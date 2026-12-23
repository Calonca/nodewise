//! The project's resident rust-analyzer (`nodewise daemon --run`): one per project, behind a Unix
//! socket, asked like an IDE asks it: only about what a command points at.
//!
//! Each client is served on its own thread, so a long question never blocks a short one (`--status`,
//! `--stop`). A question stops when its client goes away or the daemon is told to stop, and the server
//! is told to drop what it was asked. Answers are kept for the session, and a change drops those it may
//! have made stale (see [`Cache::changed`]).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};

use nodewise_core::config::Project;

use crate::lsp::{FoundError, FoundTest, Req, Resp, Server, Synced};

/// What the daemon shares between its clients.
struct Shared {
    stop: AtomicBool,
    /// Questions being answered: the daemon is not idle while one is.
    busy: AtomicUsize,
    last: Mutex<Instant>,
    cache: Mutex<Cache>,
    asked: Mutex<Asked>,
}

/// How many questions rust-analyzer was asked, and how many were answered from the cache.
#[derive(Default, serde::Serialize)]
struct Asked {
    references: u64,
    definitions: u64,
    runnables: u64,
    cached: u64,
}

/// One kept answer: the file and the name it was asked at, the files it names, and the answer.
struct Entry {
    file: String,
    word: String,
    files: BTreeSet<String>,
    value: Value,
}

/// The answers of this session, and what it needs to tell which a change makes stale.
#[derive(Default)]
struct Cache {
    entries: HashMap<String, Entry>,
    /// Each file's words, as rust-analyzer has the file.
    words: HashMap<String, HashSet<String>>,
    /// Each file's renaming imports (`use a::b as c`): (c, b).
    renames: HashMap<String, Vec<(String, String)>>,
}

fn words_of(text: &str) -> HashSet<String> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// The `use ... as` clauses of a file: (new name, the name it renames).
fn renames_of(text: &str) -> Vec<(String, String)> {
    if !(text.contains("use ") && text.contains(" as ")) {
        return vec![];
    }
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&tree_sitter_rust::LANGUAGE.into()).is_err() {
        return vec![];
    }
    let Some(tree) = parser.parse(text, None) else { return vec![] };
    let mut out = vec![];
    let mut stack = vec![tree.root_node()];
    while let Some(n) = stack.pop() {
        if n.kind() == "use_as_clause" {
            if let (Some(path), Some(alias)) = (n.child_by_field_name("path"), n.child_by_field_name("alias"))
            {
                let old = path.utf8_text(text.as_bytes()).unwrap_or("").rsplit("::").next().unwrap_or("");
                out.push((alias.utf8_text(text.as_bytes()).unwrap_or("").to_string(), old.to_string()));
            }
            continue;
        }
        let mut c = n.walk();
        stack.extend(n.children(&mut c));
    }
    out
}

impl Cache {
    /// The files as rust-analyzer read them at its start.
    fn new(project: &Project) -> Cache {
        let mut c = Cache::default();
        for rel in
            crate::index::source_files(project).map(|v| v.into_iter().map(|f| f.rel)).into_iter().flatten()
        {
            if let Ok(t) = std::fs::read_to_string(project.root.join(&rel)) {
                c.words.insert(rel.clone(), words_of(&t));
                c.renames.insert(rel, renames_of(&t));
            }
        }
        c
    }

    /// Drops the answers a change may have made stale: those asked in a changed file, those that name
    /// one, and those asked at a name a changed file holds, before or after the change (a new item of
    /// that name, a new use of it, an import that renames it), or a name such an import renames. What
    /// the old full sweep asked again after a change, it asked about these answers' items too.
    fn changed(&mut self, synced: &Synced) {
        if synced.is_empty() {
            return;
        }
        let files: BTreeSet<&str> = synced.iter().map(|(f, _)| f.as_str()).collect();
        let mut w: HashSet<String> = HashSet::new();
        for (rel, now) in synced {
            if let Some(old) = self.words.remove(rel) {
                w.extend(old);
            }
            match now {
                Some(t) => {
                    let nw = words_of(t);
                    w.extend(nw.iter().cloned());
                    self.words.insert(rel.clone(), nw);
                    self.renames.insert(rel.clone(), renames_of(t));
                }
                None => {
                    self.renames.remove(rel);
                }
            }
        }
        loop {
            let before = w.len();
            for (new, old) in self.renames.values().flatten() {
                if w.contains(new) && !w.contains(old) {
                    w.insert(old.clone());
                }
            }
            if w.len() == before {
                break;
            }
        }
        self.entries.retain(|_, e| {
            !files.contains(e.file.as_str())
                && !e.files.iter().any(|f| files.contains(f.as_str()))
                && !w.contains(&e.word)
        });
    }
}

/// The name written from a byte of a text on (empty when none).
fn word_at(text: &str, byte: usize) -> String {
    let rest = text.get(byte..).unwrap_or("");
    rest[..rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len())].to_string()
}

/// Whether a client has gone away (closed its end): its question is then dropped.
fn gone(s: &UnixStream) -> bool {
    let mut b = 0u8;
    // SAFETY: a one-byte peek into a local buffer on a descriptor the stream owns.
    let n = unsafe {
        libc::recv(
            s.as_raw_fd(),
            &mut b as *mut u8 as *mut libc::c_void,
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    n == 0 || n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::WouldBlock
}

/// Runs the daemon (invoked by `nodewise daemon --run`).
pub fn serve(project: &Project) -> Result<()> {
    let sock = crate::lsp::sock_path(project);
    // If another daemon is already healthy on this socket, exit quietly.
    if sock.exists() && UnixStream::connect(&sock).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::create_dir_all(project.state_dir());
    let listener = UnixListener::bind(&sock).with_context(|| format!("binding {}", sock.display()))?;
    listener.set_nonblocking(true)?;
    let _ = std::fs::write(crate::lsp::pid_path(project), std::process::id().to_string());
    let _ = std::fs::remove_file(project.state_dir().join("ra.starting"));

    let ra = match Server::start(project, &crate::lsp::RUST) {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_file(&sock);
            let _ = std::fs::remove_file(crate::lsp::pid_path(project));
            return Err(e);
        }
    };
    let sh = Shared {
        stop: AtomicBool::new(false),
        busy: AtomicUsize::new(0),
        last: Mutex::new(Instant::now()),
        cache: Mutex::new(Cache::new(project)),
        asked: Mutex::new(Asked::default()),
    };
    let idle_secs: u64 =
        std::env::var("NODEWISE_DAEMON_IDLE_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(300);

    std::thread::scope(|s| {
        // Looked at beside the clients: one that fills the memory does so while it answers.
        s.spawn(|| {
            while !sh.stop.load(Ordering::Relaxed) && ra.alive() {
                if let Some(why) = crate::memory::must_stop(crate::lsp::tree_rss_kb(ra.pid()) / 1024) {
                    crate::memory::stopped(project, &why);
                    ra.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        // The names its first question needs take the longest (a minute on a large workspace): read ahead for
        // the file last edited, the likeliest to be asked about.
        s.spawn(|| {
            let stop = || sh.stop.load(Ordering::Relaxed);
            if ra.wait_ready(crate::lsp::ready_limit(), &stop).is_ok()
                && let Some(f) = last_edited(project)
            {
                sh.busy.fetch_add(1, Ordering::Relaxed);
                let _ = errors(&ra, &[f], &stop);
                sh.busy.fetch_sub(1, Ordering::Relaxed);
            }
        });
        while !sh.stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let (ra, sh) = (&ra, &sh);
                    s.spawn(move || handle(project, ra, sh, stream));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let idle = sh.last.lock().map(|t| t.elapsed()).unwrap_or_default();
                    if sh.busy.load(Ordering::Relaxed) == 0 && idle >= Duration::from_secs(idle_secs) {
                        break;
                    }
                    if !ra.alive() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
        // The questions still being answered see it stop and end.
        sh.stop.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_file(&sock);
        ra.shutdown();
    });
    let _ = std::fs::remove_file(crate::lsp::pid_path(project));
    Ok(())
}

/// The project's Rust file written last.
fn last_edited(project: &Project) -> Option<String> {
    crate::lsp::rust_files(project)
        .into_iter()
        .filter_map(|f| Some((std::fs::metadata(project.root.join(&f)).ok()?.modified().ok()?, f)))
        .max()
        .map(|(_, f)| f)
}

fn handle(project: &Project, ra: &Server, sh: &Shared, mut stream: UnixStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut line = String::new();
    {
        let Ok(s) = stream.try_clone() else { return };
        if BufReader::new(s).read_line(&mut line).is_err() || line.trim().is_empty() {
            return;
        }
    }
    let resp = match serde_json::from_str::<Req>(&line) {
        Err(e) => Resp { ok: false, error: Some(format!("bad request: {e}")), data: Value::Null },
        Ok(Req::Status) => Resp {
            ok: true,
            error: None,
            data: json!({
                "pid": std::process::id(),
                "ready": ra.is_ready(),
                "progress": ra.progress(),
                "busy": sh.busy.load(Ordering::Relaxed),
                "idle_secs": sh.last.lock().map(|t| t.elapsed().as_secs()).unwrap_or(0),
                "root": project.root.to_string_lossy(),
                "asked": sh.asked.lock().map(|a| json!(*a)).unwrap_or(Value::Null),
                "cached": sh.cache.lock().map(|c| c.entries.len()).unwrap_or(0),
            }),
        },
        Ok(Req::Stop) => {
            sh.stop.store(true, Ordering::Relaxed);
            Resp { ok: true, error: None, data: json!("stopping") }
        }
        Ok(req) => {
            sh.busy.fetch_add(1, Ordering::Relaxed);
            let cancel = || sh.stop.load(Ordering::Relaxed) || gone(&stream);
            let r = work(project, ra, sh, req, &cancel);
            sh.busy.fetch_sub(1, Ordering::Relaxed);
            if let Ok(mut t) = sh.last.lock() {
                *t = Instant::now();
            }
            match r {
                Ok(v) => Resp { ok: true, error: None, data: v },
                Err(e) => {
                    // Stopped for memory while it answered: that is why.
                    let why = crate::memory::resting(project).filter(|_| !ra.alive());
                    Resp {
                        ok: false,
                        error: Some(why.unwrap_or_else(|| format!("{e:#}"))),
                        data: Value::Null,
                    }
                }
            }
        }
    };
    if let Ok(mut out) = serde_json::to_string(&resp) {
        out.push('\n');
        let _ = stream.write_all(out.as_bytes());
        let _ = stream.flush();
    }
}

/// Answers a question about the files as they are on disk (or, for [`Req::WithTexts`], as given).
fn work(project: &Project, ra: &Server, sh: &Shared, req: Req, cancel: &dyn Fn() -> bool) -> Result<Value> {
    if let Ok(mut t) = sh.last.lock() {
        *t = Instant::now();
    }
    ra.wait_ready(crate::lsp::ready_limit(), cancel)?;
    let synced = ra.sync_files(project)?;
    if let Ok(mut c) = sh.cache.lock() {
        c.changed(&synced);
    }
    match req {
        Req::WithTexts { texts, req } => {
            ra.with_texts(&texts, || answer(project, ra, sh, *req, false, cancel))
        }
        req => answer(project, ra, sh, req, true, cancel),
    }
}

fn answer(
    project: &Project,
    ra: &Server,
    sh: &Shared,
    req: Req,
    keep: bool,
    cancel: &dyn Fn() -> bool,
) -> Result<Value> {
    match req {
        Req::References { queries } => Ok(json!(references(ra, sh, &queries, keep, cancel)?)),
        Req::Definitions { queries } => Ok(json!(definitions(ra, sh, &queries, keep, cancel)?)),
        Req::Tests { files } => Ok(json!(tests(project, ra, sh, files, cancel)?)),
        Req::Errors { files } => Ok(json!(errors(ra, &files, cancel)?)),
        _ => Err(anyhow!("not a question for rust-analyzer")),
    }
}

/// The answers kept for these keys (None: not kept), and counts the rest as asked.
fn kept(sh: &Shared, keys: &[String], keep: bool) -> Vec<Option<Value>> {
    let got: Vec<Option<Value>> = if keep {
        let c = sh.cache.lock();
        keys.iter().map(|k| c.as_ref().ok().and_then(|c| c.entries.get(k)).map(|e| e.value.clone())).collect()
    } else {
        vec![None; keys.len()]
    };
    if let Ok(mut a) = sh.asked.lock() {
        a.cached += got.iter().filter(|g| g.is_some()).count() as u64;
    }
    got
}

fn keep_answer(sh: &Shared, key: String, file: &str, word: String, files: BTreeSet<String>, value: &Value) {
    if let Ok(mut c) = sh.cache.lock() {
        c.entries.insert(key, Entry { file: file.to_string(), word, files, value: value.clone() });
    }
}

/// Where each name (file, line from 1, byte column) is used, its own place included: (file, first
/// byte, byte after).
fn references(
    ra: &Server,
    sh: &Shared,
    queries: &[(String, usize, usize)],
    keep: bool,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<Vec<(String, usize, usize)>>> {
    let keys: Vec<String> = queries.iter().map(|(f, l, c)| format!("r|{f}|{l}|{c}")).collect();
    let mut got = kept(sh, &keys, keep);
    let todo: Vec<usize> = (0..queries.len()).filter(|&i| got[i].is_none()).collect();
    if !todo.is_empty() {
        let mut texts = crate::lsp::Texts::new(&ra.root);
        let mut reqs = vec![];
        let mut words = vec![];
        for &i in &todo {
            let (file, line, col) = &queries[i];
            let (text, starts) = texts.get(file);
            let start = starts.get(line.saturating_sub(1)).copied().unwrap_or(0);
            let byte = (start + col).min(text.len());
            words.push(word_at(text, byte));
            let (l, c) = texts.position(file, byte);
            reqs.push((
                "textDocument/references",
                json!({
                    "textDocument": { "uri": crate::lsp::file_uri(&ra.root.join(file)) },
                    "position": { "line": l, "character": c },
                    "context": { "includeDeclaration": true }
                }),
            ));
        }
        if let Ok(mut a) = sh.asked.lock() {
            a.references += reqs.len() as u64;
        }
        let answers = ra.ask(&reqs, cancel)?;
        for ((&i, a), word) in todo.iter().zip(answers).zip(words) {
            let mut occ: Vec<(String, usize, usize)> = a
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|loc| {
                    let (file, start) = texts.place(loc)?;
                    if file.is_empty() {
                        return None;
                    }
                    let mut end_loc = loc.clone();
                    end_loc["range"]["start"] = loc["range"]["end"].clone();
                    let (_, end) = texts.place(&end_loc)?;
                    Some((file, start, end))
                })
                .collect();
            occ.sort();
            occ.dedup();
            let v = json!(occ);
            if keep {
                let files = occ.iter().map(|(f, _, _)| f.clone()).collect();
                keep_answer(sh, keys[i].clone(), &queries[i].0, word, files, &v);
            }
            got[i] = Some(v);
        }
    }
    got.into_iter().map(|g| Ok(serde_json::from_value(g.unwrap_or(Value::Null))?)).collect()
}

/// Where what each place (file, byte) names is defined; a file outside the project is an empty path.
fn definitions(
    ra: &Server,
    sh: &Shared,
    queries: &[(String, usize)],
    keep: bool,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<Vec<(String, usize)>>> {
    let keys: Vec<String> = queries.iter().map(|(f, b)| format!("d|{f}|{b}")).collect();
    let mut got = kept(sh, &keys, keep);
    let todo: Vec<usize> = (0..queries.len()).filter(|&i| got[i].is_none()).collect();
    if !todo.is_empty() {
        let mut texts = crate::lsp::Texts::new(&ra.root);
        let mut reqs = vec![];
        let mut words = vec![];
        for &i in &todo {
            let (f, b) = &queries[i];
            words.push(word_at(&texts.get(f).0, *b));
            let (line, col) = texts.position(f, *b);
            reqs.push((
                "textDocument/definition",
                json!({"textDocument": {"uri": crate::lsp::file_uri(&ra.root.join(f))}, "position": {"line": line, "character": col}}),
            ));
        }
        if let Ok(mut a) = sh.asked.lock() {
            a.definitions += reqs.len() as u64;
        }
        let answers = ra.ask(&reqs, cancel)?;
        for ((&i, a), word) in todo.iter().zip(answers).zip(words) {
            let places: Vec<(String, usize)> = match &a {
                Value::Array(v) => v.iter().filter_map(|l| texts.place(l)).collect(),
                Value::Null => vec![],
                v => texts.place(v).into_iter().collect(),
            };
            let v = json!(places);
            if keep {
                let files = places.iter().map(|(f, _)| f.clone()).filter(|f| !f.is_empty()).collect();
                keep_answer(sh, keys[i].clone(), &queries[i].0, word, files, &v);
            }
            got[i] = Some(v);
        }
    }
    got.into_iter().map(|g| Ok(serde_json::from_value(g.unwrap_or(Value::Null))?)).collect()
}

/// The errors rust-analyzer finds in these files (its warnings and hints left out).
fn errors(ra: &Server, files: &[String], cancel: &dyn Fn() -> bool) -> Result<Vec<FoundError>> {
    let reqs: Vec<(&str, Value)> = files
        .iter()
        .map(|f| {
            let uri = crate::lsp::file_uri(&ra.root.join(f));
            ("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}))
        })
        .collect();
    let answers = ra.ask(&reqs, cancel)?;
    let mut out = vec![];
    for (file, a) in files.iter().zip(&answers) {
        for d in a["items"].as_array().into_iter().flatten().filter(|d| d["severity"] == 1) {
            out.push(FoundError {
                file: file.clone(),
                line: d["range"]["start"]["line"].as_u64().unwrap_or(0) as usize + 1,
                code: d["code"].as_str().unwrap_or("").to_string(),
                message: d["message"].as_str().unwrap_or("").to_string(),
            });
        }
    }
    Ok(out)
}

/// The tests rust-analyzer finds in these files (every file of the project: None).
fn tests(
    project: &Project,
    ra: &Server,
    sh: &Shared,
    files: Option<Vec<String>>,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<FoundTest>> {
    let files = match files {
        Some(f) => f,
        None => crate::lsp::rust_files(project),
    };
    let reqs: Vec<(&str, Value)> = files
        .iter()
        .map(|f| {
            (
                "experimental/runnables",
                json!({"textDocument": {"uri": crate::lsp::file_uri(&ra.root.join(f))}}),
            )
        })
        .collect();
    if let Ok(mut a) = sh.asked.lock() {
        a.runnables += reqs.len() as u64;
    }
    let answers = ra.ask(&reqs, cancel)?;
    let mut texts = crate::lsp::Texts::new(&ra.root);
    let mut out = vec![];
    for r in answers.iter().filter_map(Value::as_array).flatten() {
        let text = |v: &Value| -> Vec<String> {
            v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
        };
        let (cargo, exe) = (text(&r["args"]["cargoArgs"]), text(&r["args"]["executableArgs"]));
        let Some((file, byte)) =
            r["label"].as_str().filter(|l| l.starts_with("test ")).and_then(|_| texts.place(&r["location"]))
        else {
            continue;
        };
        if !exe.iter().any(|a| a == "--exact") || file.is_empty() {
            continue;
        }
        let Some(package) = cargo.iter().position(|a| a == "--package").and_then(|i| cargo.get(i + 1)) else {
            continue;
        };
        let target: Vec<String> =
            match cargo.iter().position(|a| matches!(a.as_str(), "--lib" | "--bin" | "--test")) {
                Some(i) if cargo[i] == "--lib" => vec!["--lib".into()],
                Some(i) => cargo[i..(i + 2).min(cargo.len())].to_vec(),
                // An example's, a benchmark's.
                None => continue,
            };
        out.push(FoundTest { file, byte, path: exe[0].clone(), package: package.clone(), target });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache_with(files: &[(&str, &str)]) -> Cache {
        let mut c = Cache::default();
        for (f, t) in files {
            c.words.insert(f.to_string(), words_of(t));
            c.renames.insert(f.to_string(), renames_of(t));
        }
        c
    }

    fn entry(c: &mut Cache, key: &str, file: &str, word: &str, files: &[&str]) {
        c.entries.insert(
            key.into(),
            Entry {
                file: file.into(),
                word: word.into(),
                files: files.iter().map(|f| f.to_string()).collect(),
                value: Value::Null,
            },
        );
    }

    #[test]
    fn a_change_drops_only_the_answers_it_may_make_stale() {
        let mut c = cache_with(&[
            ("src/a.rs", "pub fn alpha() {}\npub fn beta() {}\n"),
            ("src/b.rs", "use crate::a::alpha;\npub fn uses() { alpha() }\n"),
            ("src/c.rs", "pub fn gamma() {}\n"),
            ("src/d.rs", "pub use crate::a::beta as renamed;\n"),
        ]);
        entry(&mut c, "alpha", "src/a.rs", "alpha", &["src/a.rs", "src/b.rs"]);
        entry(&mut c, "gamma", "src/c.rs", "gamma", &["src/c.rs"]);
        entry(&mut c, "beta", "src/a.rs", "beta", &["src/a.rs"]);
        entry(&mut c, "in-c", "src/c.rs", "Vec", &[]);
        // b.rs changes: the answer that names it goes, and so does what is asked at a name it holds.
        c.changed(&vec![("src/b.rs".into(), Some("pub fn uses() {}\n".into()))]);
        assert!(!c.entries.contains_key("alpha"));
        assert!(
            c.entries.contains_key("gamma")
                && c.entries.contains_key("beta")
                && c.entries.contains_key("in-c")
        );
        // A use through a renaming import counts as a use of the name it renames.
        c.changed(&vec![("src/e.rs".into(), Some("fn f() { renamed() }\n".into()))]);
        assert!(!c.entries.contains_key("beta"));
        // A change in the file an answer was asked in drops it.
        c.changed(&vec![("src/c.rs".into(), Some("pub fn gamma() {}\n\n".into()))]);
        assert!(c.entries.is_empty());
    }

    #[test]
    fn the_word_at_a_byte_is_the_whole_name() {
        assert_eq!(word_at("let x = format_number(1);", 8), "format_number");
        assert_eq!(word_at("a.b", 1), "");
    }
}
