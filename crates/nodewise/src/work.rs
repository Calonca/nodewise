//! Generated copies of the project under `.nodewise/`: checks, isolated builds and wrappers are built
//! there, never in the working files. A copy is kept between runs and only changed files are
//! rewritten, so cargo rebuilds little.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Node};

/// A change to one file of the copy: bytes `start..end` (of the original) become `text`.
#[derive(Debug, Clone)]
pub struct Edit {
    pub file: String,
    pub start: usize,
    pub end: usize,
    pub text: String,
}

pub struct Work {
    pub dir: PathBuf,
    pub target: PathBuf,
    /// The project's build environment (the shared target folder, flags).
    pub env: Vec<(String, String)>,
    /// The queue's prefixes, small and big.
    pub queue: (Vec<String>, Vec<String>),
    /// A hash of every file of the copy (path and content): what a build of it depends on.
    pub hash: String,
}

/// Folders never copied.
/// A hash of the project's sources (what `prepare` copies), of `more` files and of `salt`.
pub fn sources_hash(project: &Project, more: &[PathBuf], salt: &str) -> String {
    let mut files: BTreeMap<PathBuf, blake3::Hash> = BTreeMap::new();
    for entry in walkdir::WalkDir::new(&project.root).into_iter().filter_entry(|e| {
        let rel = e.path().strip_prefix(&project.root).unwrap_or(e.path());
        rel.as_os_str().is_empty() || !skipped(rel)
    }) {
        let Ok(entry) = entry else { continue };
        if entry.file_type().is_file() {
            files.insert(
                entry.path().to_path_buf(),
                blake3::hash(&std::fs::read(entry.path()).unwrap_or_default()),
            );
        }
    }
    for m in more {
        for entry in walkdir::WalkDir::new(m).into_iter().flatten() {
            if entry.file_type().is_file() && !entry.path().components().any(|c| c.as_os_str() == "target") {
                files.insert(
                    entry.path().to_path_buf(),
                    blake3::hash(&std::fs::read(entry.path()).unwrap_or_default()),
                );
            }
        }
    }
    let mut h = blake3::Hasher::new();
    h.update(salt.as_bytes());
    for (p, f) in &files {
        h.update(p.strip_prefix(&project.root).unwrap_or(p).to_string_lossy().as_bytes());
        h.update(f.as_bytes());
    }
    h.finalize().to_hex()[..32].to_string()
}

/// A text with the project's root put as `<root>`: a key that is the same in every worktree.
pub fn rootless(project: &Project, text: &str) -> String {
    text.replace(&project.root.to_string_lossy().to_string(), "<root>")
}

fn skipped(rel: &Path) -> bool {
    rel.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s == "target" || s == ".nodewise" || s == ".git" || s == ".wt" || s == "pictures"
    })
}

/// Makes (or refreshes) the copy `.nodewise/<name>/` with `edits` applied and `extra` files added.
pub fn prepare(
    project: &Project,
    name: &str,
    edits: &[Edit],
    extra: &BTreeMap<String, String>,
) -> Result<Work> {
    let dir = project.state_dir().join(name);
    // The copy's own build folder, with the shared dependency units (`nodewise_core::builddir`); final
    // artifacts in this checkout's own folder.
    nodewise_core::builddir::before(project, name);
    let target = project.final_dir();
    std::fs::create_dir_all(&dir)?;
    let mut by_file: BTreeMap<&str, Vec<&Edit>> = BTreeMap::new();
    for e in edits {
        by_file.entry(e.file.as_str()).or_default().push(e);
    }
    let mut wanted: BTreeSet<PathBuf> = BTreeSet::new();
    let mut files: BTreeMap<PathBuf, blake3::Hash> = BTreeMap::new();
    for entry in walkdir::WalkDir::new(&project.root).into_iter().filter_entry(|e| {
        let rel = e.path().strip_prefix(&project.root).unwrap_or(e.path());
        rel.as_os_str().is_empty() || !skipped(rel)
    }) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(&project.root)?.to_path_buf();
        let rel_s = rel.to_string_lossy().replace('\\', "/");
        let mut bytes = std::fs::read(entry.path())?;
        let edited = by_file.contains_key(rel_s.as_str());
        if let Some(es) = by_file.get(rel_s.as_str()) {
            let mut src = String::from_utf8(bytes).with_context(|| format!("{rel_s} is not UTF-8"))?;
            let mut es: Vec<&&Edit> = es.iter().collect();
            es.sort_by_key(|e| std::cmp::Reverse((e.start, e.end)));
            for e in es {
                src.replace_range(e.start..e.end, &e.text);
            }
            bytes = src.into_bytes();
        }
        if edited {
            write_if_changed(&dir.join(&rel), &bytes)?;
        } else {
            copy_if_changed(entry.path(), &dir.join(&rel), &bytes)?;
        }
        files.insert(rel.clone(), blake3::hash(&bytes));
        // A file the code includes from outside the project (`include_str!("../../../../skill/x")`)
        // is put where the same path leads from the copy, so the copy builds.
        if rel_s.ends_with(".rs") {
            for inc in outside_includes(&bytes) {
                let from_dir = rel.parent().unwrap_or(Path::new(""));
                let src = normal(&project.root.join(from_dir).join(&inc));
                if !src.starts_with(&project.root) && src.is_file() {
                    let to = normal(&dir.join(from_dir).join(&inc));
                    if let Ok(b) = std::fs::read(&src) {
                        write_if_changed(&to, &b)?;
                        files.insert(to.clone(), blake3::hash(&b));
                    }
                }
            }
        }
        wanted.insert(rel);
    }
    for (rel, text) in extra {
        write_if_changed(&dir.join(rel), text.as_bytes())?;
        files.insert(PathBuf::from(rel), blake3::hash(text.as_bytes()));
        wanted.insert(PathBuf::from(rel));
    }
    let mut h = blake3::Hasher::new();
    for (rel, f) in &files {
        h.update(rel.to_string_lossy().as_bytes());
        h.update(f.as_bytes());
    }
    // Files gone from the project go from the copy too.
    for entry in walkdir::WalkDir::new(&dir).into_iter().filter_map(|e| e.ok()) {
        if entry.file_type().is_file() {
            let rel = entry.path().strip_prefix(&dir)?.to_path_buf();
            if !wanted.contains(&rel) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(Work {
        dir,
        target,
        env: project.build_env_for(name),
        queue: queue_of(project),
        hash: h.finalize().to_hex().to_string(),
    })
}

/// The relative paths of `include_str!` / `include_bytes!` in a source.
fn outside_includes(src: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(src);
    let mut out = vec![];
    for mac in ["include_str!(\"", "include_bytes!(\""] {
        for (at, _) in text.match_indices(mac) {
            let rest = &text[at + mac.len()..];
            if let Some(end) = rest.find('"') {
                let p = &rest[..end];
                if p.starts_with("..") {
                    out.push(p.to_string());
                }
            }
        }
    }
    out
}

/// A path with its `.` and `..` resolved, without the file system.
fn normal(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// Copies a file whose content is `bytes`: where the file system can, the two share their blocks.
fn copy_if_changed(from: &Path, to: &Path, bytes: &[u8]) -> Result<()> {
    if std::fs::read(to).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    if let Some(d) = to.parent() {
        std::fs::create_dir_all(d)?;
    }
    // (A copy keeps the file's mode: a read-only one could not be written again.)
    let _ = std::fs::remove_file(to);
    std::fs::copy(from, to)?;
    Ok(())
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<()> {
    if std::fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, bytes)?;
    Ok(())
}

/// Where the item's own text starts (after its doc comments and attributes).
pub fn head_start(src: &str, n: &Node) -> usize {
    let mut at = n.span.start_byte;
    let mut depth = 0i32;
    for line in src[n.span.start_byte..n.span.end_byte].split_inclusive('\n') {
        let t = line.trim_start();
        if depth > 0 || t.starts_with("#[") || t.starts_with("//") || t.is_empty() {
            if t.starts_with("#[") || depth > 0 {
                depth += t.matches('[').count() as i32 - t.matches(']').count() as i32;
            }
            at += line.len();
            continue;
        }
        return at + (line.len() - t.len());
    }
    n.span.start_byte
}

/// The edits every copy gets: private items become `pub(crate)` (so a module at the crate root can
/// call them), and types without `Debug` get it (the checks read values through `Debug`).
pub fn base_edits(project: &Project, db: &Db) -> Result<Vec<Edit>> {
    let mut out = vec![];
    let mut sources: BTreeMap<&str, String> = BTreeMap::new();
    for f in &db.files {
        sources.insert(&f.path, std::fs::read_to_string(project.root.join(&f.path)).unwrap_or_default());
    }
    let crate_text: BTreeMap<&str, String> = db.files.iter().fold(BTreeMap::new(), |mut m, f| {
        m.entry(f.krate.as_str()).or_insert_with(String::new).push_str(&sources[f.path.as_str()]);
        m
    });
    // Types that cannot derive `Debug`: a field that is a trait object or a function, or that holds
    // such a type of the project (followed until nothing more is found).
    let words = |t: &str| -> Vec<String> {
        t.split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    };
    let structs: Vec<&nodewise_core::db::Node> = db
        .nodes
        .iter()
        .filter(|n| n.kind == Kind::Type && matches!(n.owner.as_deref(), Some("struct" | "enum")))
        .collect();
    let mut unprintable: std::collections::BTreeSet<String> = structs
        .iter()
        .filter(|n| {
            n.members.iter().any(|(_, ty)| ty.contains("dyn ") || ty.contains("fn(") || ty.contains("impl "))
        })
        .map(|n| n.name.clone())
        .collect();
    loop {
        let more: Vec<String> = structs
            .iter()
            .filter(|n| {
                !unprintable.contains(&n.name)
                    && n.members.iter().any(|(_, ty)| words(ty).iter().any(|w| unprintable.contains(w)))
            })
            .map(|n| n.name.clone())
            .collect();
        if more.is_empty() {
            break;
        }
        unprintable.extend(more);
    }
    for n in db.nodes.iter() {
        let Some(src) = sources.get(n.file.as_str()) else { continue };
        if n.trait_impl.is_some()
            || n.name == "main"
            || matches!(n.kind, Kind::Test | Kind::Macro)
            || n.module.split("::").any(|m| m == "tests")
        {
            continue;
        }
        // Items of a trait, and fields, keep their visibility.
        let head = head_start(src, n);
        let head_text = &src[head..n.span.end_byte.min(head + 40)];
        if !head_text.starts_with("pub") && !head_text.starts_with("impl") && !head_text.starts_with("macro")
        {
            // An item of a trait, or of a trait's impl (`type Error = ...;`), keeps the trait's.
            if !(in_trait(src, head) || in_trait_impl(src, head)) {
                out.push(Edit { file: n.file.clone(), start: head, end: head, text: "pub(crate) ".into() });
            }
        }
        // A private field of a struct becomes `pub(crate)` too, so a contract can read `x.field`.
        if n.kind == Kind::Type && n.owner.as_deref() == Some("struct") {
            let body_start = src[head..n.span.end_byte].find('{').map(|i| head + i + 1);
            if let Some(mut at) = body_start {
                for line in src[at..n.span.end_byte].split_inclusive('\n') {
                    let t = line.trim_start();
                    let named = n.members.iter().any(|(m, _)| {
                        t.strip_prefix(m.as_str()).is_some_and(|rest| {
                            rest.trim_start().starts_with(':') && !rest.trim_start().starts_with("::")
                        })
                    });
                    if named && !t.starts_with("pub") {
                        out.push(Edit {
                            file: n.file.clone(),
                            start: at + (line.len() - t.len()),
                            end: at + (line.len() - t.len()),
                            text: "pub(crate) ".into(),
                        });
                    }
                    at += line.len();
                }
            }
        }
        if n.kind == Kind::Type && matches!(n.owner.as_deref(), Some("struct" | "enum")) {
            let own = &src[n.span.start_byte..head];
            let has = own.lines().any(|l| l.contains("derive") && l.contains("Debug"))
                || crate_text[n.krate.as_str()].contains(&format!("Debug for {}", n.name));
            // A field that cannot be printed (a trait object, a function) keeps the type as it is.
            if !has && !unprintable.contains(&n.name) {
                out.push(Edit {
                    file: n.file.clone(),
                    start: head,
                    end: head,
                    text: "#[derive(Debug)] ".into(),
                });
            }
        }
    }
    Ok(out)
}

/// Whether the byte `at` sits inside a `trait ... { }` block (its items take no visibility).
fn in_trait(src: &str, at: usize) -> bool {
    let before = &src[..at];
    match (before.rfind("trait "), before.rfind("impl")) {
        (Some(t), Some(i)) => t > i && before[t..].matches('{').count() > before[t..].matches('}').count(),
        (Some(t), None) => before[t..].matches('{').count() > before[t..].matches('}').count(),
        _ => false,
    }
}

// contract in_trait_impl
//   example in_trait_impl("impl From<u8> for X {\n    type Error = ();\n", 33) = true
//   example in_trait_impl("impl X {\n    type T = u8;\n", 13) = false
//   example in_trait_impl("impl A for X {\n    fn f() {\n        struct S;\n", 36) = false
//   example in_trait_impl("impl A for X {}\nstruct S;\n", 16) = false
/// Whether `at` lies directly in the block of a trait's impl (`impl A for X { here }`), not
/// deeper in a function of it: an item there takes the trait's visibility and may not have its own.
fn in_trait_impl(src: &str, at: usize) -> bool {
    let before = &src[..at];
    let Some(i) = before.rfind("impl") else { return false };
    let rest = &before[i..];
    let Some(open) = rest.find('{') else { return false };
    rest[..open].contains(" for ") && rest.matches('{').count() == rest.matches('}').count() + 1
}

/// The package that holds a file: (package name, crate folder relative to the root, has lib.rs).
/// The files under `dir` (from the project's root; empty: the root) that are the project's, as paths
/// from the root, sorted. In a git repository, what git lists: tracked files and new ones it does not
/// ignore (every `.gitignore`, `.git/info/exclude`, the user's rules), so what a test writes into an
/// ignored folder is never an input. Outside git, or in a folder git ignores, every file but those in `target`, `.nodewise`, `.git`,
/// `node_modules` and what nodewise.toml excludes.
pub fn files_under(project: &Project, dir: &str) -> Vec<String> {
    let root = &project.root;
    let keep = |f: &str| !project.is_excluded(Path::new(f));
    let pathspec = if dir.is_empty() { "." } else { dir };
    // (A project in a folder its enclosing repository ignores is none of git's.)
    let ignored = Command::new("git")
        .args(["check-ignore", "-q", "."])
        .current_dir(root)
        .status()
        .is_ok_and(|s| s.success());
    let listed = Command::new("git")
        .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", pathspec])
        .current_dir(root)
        .output();
    let mut out: Vec<String> = match listed {
        Ok(o) if o.status.success() && !ignored => String::from_utf8_lossy(&o.stdout)
            .split('\0')
            .filter(|f| !f.is_empty() && keep(f) && root.join(f).is_file())
            .map(str::to_string)
            .collect(),
        _ => walkdir::WalkDir::new(root.join(dir))
            .into_iter()
            .filter_entry(|e| {
                e.depth() == 0
                    || !(e.file_type().is_dir()
                        && matches!(
                            e.file_name().to_str(),
                            Some("target" | ".nodewise" | ".git" | "node_modules")
                        ))
            })
            .flatten()
            .filter(|e| e.file_type().is_file())
            .map(|e| e.path().strip_prefix(root).unwrap_or(e.path()).to_string_lossy().to_string())
            .filter(|f| keep(f))
            .collect(),
    };
    out.sort();
    out.dedup();
    out
}

pub fn package_of(project: &Project, file: &str) -> Result<(String, String, bool)> {
    let mut at = project.root.join(file);
    while at.pop() {
        let toml = at.join("Cargo.toml");
        if toml.is_file() {
            let t: toml::Table = std::fs::read_to_string(&toml)?.parse()?;
            if let Some(name) = t.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str()) {
                let rel = at.strip_prefix(&project.root).unwrap_or(&at).to_string_lossy().into_owned();
                return Ok((name.to_string(), rel, at.join("src/lib.rs").is_file()));
            }
        }
        if at == project.root {
            break;
        }
    }
    bail!("no Cargo package holds {file}")
}

/// A command run through the project's queue: small when `big` is false. Inside the queue it
/// first prints `nodewise-start <ns>` on stderr, so the time spent waiting can be told from the work.
pub fn queued(
    project_queue: &(Vec<String>, Vec<String>),
    big: bool,
    program: &str,
    args: &[&str],
) -> Command {
    let prefix = sized(if big { &project_queue.1 } else { &project_queue.0 }, WANT_MEM.with(|w| w.get()));
    let prefix = &prefix;
    // Around the command: its start and end, and the CPU time of all it ran (`times`), on stderr.
    const WRAP: &str = "printf 'nodewise-start %s\\n' \"$(date +%s%N)\" >&2; \"$@\"; r=$?; \
        printf 'nodewise-end %s\\nnodewise-cpu\\n' \"$(date +%s%N)\" >&2; times >&2; exit $r";
    let mut c = match prefix.split_first() {
        None => Command::new("sh"),
        Some((first, rest)) => {
            let mut c = Command::new(first);
            c.args(rest).arg("sh");
            c
        }
    };
    c.args(["-c", WRAP, "sh", program]).args(args);
    c
}

/// Seconds from a `times` line: `0m1.234s 0m0.567s` (user and system).
fn times_secs(line: &str) -> Option<f64> {
    let mut total = 0.0;
    for part in line.split_whitespace() {
        let (m, s) = part.trim_end_matches('s').split_once('m')?;
        total += m.parse::<f64>().ok()? * 60.0 + s.parse::<f64>().ok()?;
    }
    Some(total)
}

/// The queue's two prefixes (small, big): `NODEWISE_WRAP` for both when set, else the machine's `[queue]`.
/// Runs `f` (a cargo command in the project's own folder) and puts the project's lock file back
/// as it was: it also holds the harness's packages, which cargo in the project would prune.
pub fn keeping_lock<T>(project: &Project, f: impl FnOnce() -> T) -> T {
    let path = project.root.join("Cargo.lock");
    let before = std::fs::read(&path).ok();
    let out = f();
    if let Some(b) = before
        && std::fs::read(&path).ok().as_ref() != Some(&b)
    {
        let _ = std::fs::write(&path, b);
    }
    out
}

pub fn queue_of(project: &Project) -> (Vec<String>, Vec<String>) {
    match std::env::var("NODEWISE_WRAP").ok().filter(|w| !w.trim().is_empty()) {
        Some(w) => {
            let v: Vec<String> = w.split_whitespace().map(String::from).collect();
            (v.clone(), v)
        }
        None => (project.rules.queue.small.clone(), project.rules.queue.big.clone()),
    }
}

thread_local! {
    /// The memory (MiB) the next queued command asks for; 0: the queue's own size, at least 2G.
    static WANT_MEM: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The smallest size a queued build of a crate gets (MiB).
const MIN_MEM_MIB: u64 = 2048;

/// A `--mem` value in MiB (`1G`, `1024M`, `512`).
fn mem_mib(v: &str) -> Option<u64> {
    let v = v.trim();
    let (n, unit) = v.split_at(v.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(v.len()));
    let n: f64 = n.parse().ok()?;
    Some(match unit.to_ascii_uppercase().as_str() {
        "G" | "GB" | "GIB" => n * 1024.0,
        "K" | "KB" | "KIB" => n / 1024.0,
        _ => n,
    } as u64)
}

/// The queue's prefix with its `--mem` at least `want` MiB (and at least 2G).
fn sized(prefix: &[String], want: u64) -> Vec<String> {
    let mut out = prefix.to_vec();
    if let Some(i) = out.iter().position(|a| a == "--mem")
        && let Some(v) = out.get(i + 1)
    {
        let now = mem_mib(v).unwrap_or(0);
        let need = now.max(want).max(MIN_MEM_MIB);
        if need != now {
            out[i + 1] = format!("{need}M");
        }
    }
    out
}

/// The cap of a prefix, in MiB.
fn cap_of(prefix: &[String]) -> Option<u64> {
    let i = prefix.iter().position(|a| a == "--mem")?;
    mem_mib(prefix.get(i + 1)?)
}

/// Runs a queued command; returns its output, the milliseconds of the work itself (the queue's
/// wait left out) and whether it ran big. A small run the queue stopped as too small runs again big.
pub fn run_queued(
    project: &Project,
    what: &'static str,
    big: bool,
    make: impl Fn(bool) -> Command,
) -> Result<(std::process::Output, f64, bool)> {
    // A background dependency build running: wait for it, not a second cold build.
    crate::warm::wait(project);
    let mut big = big;
    let mut tries = 0;
    let mut more_mem = 0u64;
    loop {
        tries += 1;
        let t0 = std::time::SystemTime::now();
        let i0 = std::time::Instant::now();
        // Sized from what this kind of job took here before, at least 2G.
        let want = MIN_MEM_MIB.max(more_mem);
        let (q_small, q_big) = queue_of(project);
        let cap = cap_of(&sized(if big { &q_big } else { &q_small }, want));
        WANT_MEM.with(|w| w.set(want));
        let out = make(big).output();
        WANT_MEM.with(|w| w.set(0));
        let out = out.context("starting a build")?;
        let total = i0.elapsed().as_secs_f64() * 1000.0;
        // The queue may pass the command's stderr on through its stdout: the stamps from either.
        let stderr =
            format!("{}\n{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
        let stamp = |key: &str| {
            stderr.lines().find_map(|l| l.strip_prefix(key).and_then(|n| n.trim().parse::<u128>().ok()))
        };
        // Inside the queue: from the command's start to its end, the wait and the queue's own setup
        // and teardown left out.
        let wall = match (stamp("nodewise-start "), stamp("nodewise-end ")) {
            (Some(a), Some(b)) if b >= a => (b - a) as f64 / 1e6,
            _ => total,
        };
        // The CPU time of the command and all it started: on a busy machine the wall clock also
        // counts the time spent waiting for a core; the CPU time does not.
        let cpu = stderr
            .lines()
            .skip_while(|l| *l != "nodewise-cpu")
            .nth(2)
            .and_then(times_secs)
            .map(|s| s * 1000.0);
        let work = match cpu {
            Some(c) if c > 0.0 => wall.min(c),
            _ => wall,
        };
        nodewise_core::log::record(
            project,
            "build-time",
            serde_json::json!({"wall_ms": wall as u64, "cpu_ms": cpu.map(|c| c as u64), "big": big}),
        )?;
        let _ = t0;
        crate::timing::add(
            "queue wait",
            std::time::Duration::from_secs_f64(((total - wall) / 1000.0).max(0.0)),
        );
        crate::timing::add(what, std::time::Duration::from_secs_f64(wall / 1000.0));
        let code = out.status.code().unwrap_or(-1);
        // Ended by the kernel at its memory cap: said, and run once more, larger.
        if code == 137 && more_mem == 0 && cap.is_some() {
            let c = cap.unwrap_or(0);
            let next = (c * 2).div_ceil(256) * 256;
            eprintln!("nodewise: {what}: ended for memory at {c}M; again at {next}M");
            nodewise_core::log::record(
                project,
                "queue-memory",
                serde_json::json!({"what": what, "cap_mib": c, "again_mib": next}),
            )?;
            more_mem = next;
            tries -= 1;
            continue;
        }
        if code == 137 && cap.is_some() {
            anyhow::bail!(
                "{what}: ended for memory at {}M, twice; no check ran (the machine's queue, not the code)",
                cap.unwrap_or(0)
            );
        }
        // Stopped by the queue as too small (out of memory, or its core use changed partway in a
        // cold build): again, big; cargo keeps what it built.
        if !out.status.success() && project.rules.queue.retry_big_on.contains(&code) && tries < 3 {
            nodewise_core::log::record(project, "queue-retry-big", serde_json::json!({"exit": code}))?;
            big = true;
            continue;
        }
        // Stopped by the machine's queue again: that is the queue's verdict, never a failed check.
        let queued = !project.rules.queue.small.is_empty()
            || !project.rules.queue.big.is_empty()
            || std::env::var("NODEWISE_WRAP").is_ok_and(|w| !w.trim().is_empty());
        if !out.status.success() && queued && project.rules.queue.retry_big_on.contains(&code) {
            let said: Vec<&str> =
                stderr.lines().filter(|l| !l.trim().is_empty() && !l.starts_with("nodewise-")).collect();
            let said = said[said.len().saturating_sub(6)..].join("\n");
            anyhow::bail!(
                "the machine's queue stopped this build (exit {code}, {tries} tries); no check ran. The queue said:\n{said}"
            );
        }
        // The wrapper's own lines out of the build's output.
        fn strip(bytes: &[u8]) -> Vec<u8> {
            let text = String::from_utf8_lossy(bytes);
            let mut kept = vec![];
            let mut skip = 0;
            for l in text.lines() {
                if skip > 0 {
                    skip -= 1;
                } else if l == "nodewise-cpu" {
                    skip = 2;
                } else if !l.starts_with("nodewise-start ") && !l.starts_with("nodewise-end ") {
                    kept.push(l);
                }
            }
            (kept.join("\n") + "\n").into_bytes()
        }
        let mut out = out;
        out.stderr = strip(&out.stderr);
        out.stdout = strip(&out.stdout);
        return Ok((out, work, big));
    }
}

/// Whether the dependencies of a kind of build (`check-<package>`, `harness`) are already in the
/// shared target folder for the current profile, flags and lock file: then a small queue request
/// is enough.
fn warm_stamp(project: &Project, kind: &str) -> PathBuf {
    let lock = std::fs::read(project.root.join("Cargo.lock")).unwrap_or_default();
    let mut h = blake3::Hasher::new();
    h.update(kind.as_bytes());
    // Without this worktree's own paths: a worktree started from another is as warm as it.
    h.update(
        crate::work::rootless(project, &format!("{:?}{:?}", project.rules.build, project.build_env()))
            .as_bytes(),
    );
    h.update(&lock);
    project.target_dir().join("nodewise-warm").join(&h.finalize().to_hex()[..16])
}

pub fn is_warm(project: &Project, kind: &str) -> bool {
    warm_stamp(project, kind).is_file()
}

pub fn mark_warm(project: &Project, kind: &str) {
    let p = warm_stamp(project, kind);
    let _ = std::fs::create_dir_all(p.parent().unwrap()).and_then(|_| std::fs::write(&p, kind));
}

/// A cargo command in the copy, with the shared target folder, through the project's queue.
pub fn cargo(work: &Work, args: &[&str], big: bool) -> Command {
    let mut cmd = queued(&work.queue, big, "cargo", args);
    cmd.current_dir(&work.dir)
        .envs(work.env.iter().map(|(k, v)| (k, v)))
        .env("CARGO_TARGET_DIR", &work.target)
        .env("CARGO_TERM_COLOR", "never");
    cmd
}

// contract missing_crates
//   example missing_crates("error[E0463]: can't find crate for `serde`") = ["serde"]
//   example missing_crates("all good") = []
/// The crates rustc could not load, from its messages (`can't find crate for `serde``).
pub fn missing_crates(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for part in text.split("can't find crate for `").skip(1) {
        if let Some(name) = part.split('`').next()
            && !name.is_empty()
            && !out.iter().any(|n| n == name)
        {
            out.push(name.to_string());
        }
    }
    out
}

/// Forgets every unit of these crates in a build's folder (their fingerprints), so cargo builds
/// them again. Returns how many went.
pub fn forget_units(work: &Work, crates: &[String]) -> usize {
    let root = work
        .env
        .iter()
        .find(|(k, _)| k == "CARGO_BUILD_BUILD_DIR")
        .map(|(_, v)| PathBuf::from(v))
        .unwrap_or_else(|| work.target.clone());
    let root = if root.is_absolute() { root } else { work.dir.join(root) };
    let mut gone = 0;
    for profile in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        for e in std::fs::read_dir(profile.path().join(".fingerprint")).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Some((stem, _)) = name.rsplit_once('-') else { continue };
            if crates.iter().any(|c| c == stem || c.replace('_', "-") == stem)
                && std::fs::remove_dir_all(e.path()).is_ok()
            {
                gone += 1;
            }
        }
    }
    gone
}

/// A compiler error from cargo's JSON messages.
#[derive(Debug, Clone)]
pub struct CompileError {
    pub file: String,
    pub line: usize,
    pub message: String,
    pub rendered: String,
}

/// How many dependencies (crates not of the workspace) a cargo run compiled: more than none is a
/// cold build, filling the shared target folder once, not a rebuild.
pub fn deps_built(stdout: &str) -> usize {
    stdout
        .lines()
        .filter(|l| l.starts_with('{'))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| {
            v["reason"] == "compiler-artifact"
                && v["fresh"] == false
                && !v["package_id"].as_str().unwrap_or("").starts_with("path+")
        })
        .count()
}

/// Reads cargo's `--message-format=json` lines: the errors, and the other lines as they came.
pub fn read_cargo_output(stdout: &str) -> (Vec<CompileError>, Vec<String>) {
    let mut errors = vec![];
    let mut other = vec![];
    for line in stdout.lines() {
        if !line.starts_with('{') {
            other.push(line.to_string());
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            other.push(line.to_string());
            continue;
        };
        if v["reason"] != "compiler-message" || v["message"]["level"] != "error" {
            continue;
        }
        let m = &v["message"];
        let span =
            m["spans"].as_array().and_then(|s| s.iter().find(|s| s["is_primary"] == true).or(s.first()));
        errors.push(CompileError {
            file: span.and_then(|s| s["file_name"].as_str()).unwrap_or("").to_string(),
            line: span.and_then(|s| s["line_start"].as_u64()).unwrap_or(0) as usize,
            message: m["message"].as_str().unwrap_or("").to_string(),
            rendered: m["rendered"].as_str().unwrap_or("").to_string(),
        });
    }
    (errors, other)
}
