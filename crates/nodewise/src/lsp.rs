//! One client for the language servers: rust-analyzer for Rust and TypeScript's own server for
//! JavaScript, each a [`Lang`] entry (its command, how nodewise gets it, file endings, root markers, how
//! it says it is ready, the files it is given). A further language is one more entry; its grammar,
//! what counts as a node and its verdict stay outside the client.
//!
//! Rust: one resident process per project keeps rust-analyzer warm behind a Unix socket and exits
//! after an idle time (`NODEWISE_DAEMON_IDLE_SECS`, default 300 s), so renames, removals and dead-code
//! reads ask it instead of a cold `rust-analyzer scip` run. JavaScript: a background run asks the
//! server about every declaration and keeps its answer (`.nodewise/ts-links.json`) with its age; reads
//! never wait for it.

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Link, LinkKind, hash_hex};

/// Short socket path under `/tmp` (avoids the 108-byte Unix socket path limit on deep worktrees).
pub fn sock_path(project: &Project) -> PathBuf {
    let key = hash_hex(project.root.to_string_lossy().as_bytes());
    PathBuf::from(format!("/tmp/nodewise-ra-{key}.sock"))
}

fn pid_path(project: &Project) -> PathBuf {
    project.state_dir().join("ra.pid")
}

/// Whether the daemon is disabled by the environment.
pub fn disabled() -> bool {
    cfg!(test) || std::env::var("NODEWISE_NO_DAEMON").is_ok_and(|v| v == "1" || v == "true" || v == "off")
}

/// Whether a live daemon is listening on the project's socket.
pub fn is_running(project: &Project) -> bool {
    let sock = sock_path(project);
    sock.exists() && UnixStream::connect(&sock).is_ok()
}

/// Whether a live daemon is running AND rust-analyzer has finished loading (non-blocking, <5 ms).
pub fn is_ready(project: &Project) -> bool {
    if disabled() {
        return false;
    }
    let sock = sock_path(project);
    let Ok(mut stream) = UnixStream::connect(&sock) else { return false };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    let Ok(mut line) = serde_json::to_string(&Req::Status) else { return false };
    line.push('\n');
    if stream.write_all(line.as_bytes()).is_err() || stream.flush().is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    if reader.read_line(&mut resp_line).is_err() {
        return false;
    }
    serde_json::from_str::<Resp>(&resp_line)
        .ok()
        .is_some_and(|r| r.ok && r.data["ready"].as_bool().unwrap_or(false))
}

/// Starts the background daemon if it is not already running (returns immediately, non-blocking).
pub fn ensure_running(project: &Project) {
    if disabled()
        || crate::ecma::is_js(project)
        || nodewise_core::db::read_only()
        || crate::index::change_running(project)
        || is_running(project)
    {
        return;
    }
    // A project in a temporary folder, or one held in memory: none unless asked (`nodewise daemon`,
    // `NODEWISE_DAEMON=1`, or a command that needs it: [`require`]).
    let asked = std::env::var("NODEWISE_DAEMON").is_ok_and(|v| v == "1");
    let temp = project.root.starts_with(std::env::temp_dir())
        || project.root.starts_with("/tmp")
        || nodewise_core::config::Project::in_memory(&project.root);
    if temp && !asked {
        return;
    }
    if make_room(project) {
        spawn(project);
    }
}

/// Starts the daemon, unless one is starting (a start less than ten seconds old).
fn spawn(project: &Project) {
    // Avoid spawning duplicates while another daemon is starting up.
    let lock = project.state_dir().join("ra.starting");
    let _ = std::fs::create_dir_all(project.state_dir());
    if let Ok(meta) = lock.metadata()
        && meta.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|e| e.as_secs() < 10)
    {
        return;
    }
    let _ = std::fs::write(&lock, std::process::id().to_string());
    let Ok(me) = std::env::current_exe() else { return };
    let mut cmd = Command::new(me);
    cmd.args(["--project", &project.root.to_string_lossy(), "daemon", "--run"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid detaches the daemon so it outlives the CLI command.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let _ = cmd.spawn();
}

/// The longest a command waits for rust-analyzer to load the project (a first load builds the build
/// scripts and procedural macros): `NODEWISE_RA_WAIT_SECS`, else 300 s.
fn ready_limit() -> Duration {
    Duration::from_secs(
        std::env::var("NODEWISE_RA_WAIT_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(300),
    )
}

/// The error of a command that needs rust-analyzer's answer and did not get it. nodewise never
/// answers by name in its place: a partial answer is not a correct one.
pub fn refused(why: &str) -> anyhow::Error {
    anyhow!(
        "rust-analyzer did not answer: {why}.\nnodewise needs its answer and puts no guess from names in its place. \
         Install rust-analyzer (`rustup component add rust-analyzer`, or set NODEWISE_RUST_ANALYZER to it), \
         see `nodewise daemon --status`, and run the command again."
    )
}

/// Whether the project's rust-analyzer can be started: why not, if it cannot.
fn startable(project: &Project) -> std::result::Result<(), String> {
    if disabled() {
        return Err("the resident rust-analyzer is turned off (NODEWISE_NO_DAEMON)".into());
    }
    match Command::new(crate::index::rust_analyzer())
        .arg("--version")
        .current_dir(&project.root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("`{} --version` failed ({s})", crate::index::rust_analyzer())),
        Err(e) => Err(format!("`{}` cannot be run: {e}", crate::index::rust_analyzer())),
    }
}

/// Starts the project's resident rust-analyzer if needed and waits while it loads, for at most
/// [`ready_limit`]: the error ([`refused`]) when it cannot be asked.
pub fn require(project: &Project) -> Result<()> {
    if is_ready(project) {
        return Ok(());
    }
    startable(project).map_err(|why| refused(&why))?;
    let until = Instant::now() + ready_limit();
    let starting = project.state_dir().join("ra.starting");
    let started = Instant::now();
    let mut said = Duration::ZERO;
    loop {
        if is_ready(project) {
            return Ok(());
        }
        let starts = std::fs::metadata(&starting)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|e| e.as_secs() < 10);
        let mut busy = false;
        if !is_running(project) && !starts {
            // Another project's resident one, in use, keeps the machine's room: wait for it.
            if make_room(project) {
                spawn(project);
            } else {
                busy = true;
            }
        }
        if Instant::now() >= until {
            let secs = ready_limit().as_secs();
            return Err(refused(&if busy {
                format!(
                    "another project's rust-analyzer stayed in use for {secs} s, and at most {} run at a time (NODEWISE_RESIDENT)",
                    std::env::var("NODEWISE_RESIDENT").unwrap_or_else(|_| "1".into())
                )
            } else if is_running(project) {
                format!(
                    "it was still loading the project after {secs} s (NODEWISE_RA_WAIT_SECS waits longer)"
                )
            } else {
                format!("it did not start within {secs} s")
            }));
        }
        // A line when the wait starts, then one every 15 s: a load can take minutes.
        let waited = started.elapsed();
        if said.is_zero() {
            eprintln!("nodewise: waiting for rust-analyzer to load the project");
            said = Duration::from_millis(1);
        } else if waited >= said + Duration::from_secs(15) {
            eprintln!("nodewise: rust-analyzer still loading the project ({} s)", waited.as_secs());
            said = waited;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The language servers resident on this machine (nodewise daemons): project, pid, idle seconds and
/// the memory of the daemon with its rust-analyzer, in MB.
pub fn residents() -> Vec<Value> {
    let mut out = vec![];
    let Ok(dir) = std::fs::read_dir("/tmp") else { return out };
    for e in dir.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !(name.starts_with("nodewise-ra-") && name.ends_with(".sock")) {
            continue;
        }
        let Ok(mut s) = UnixStream::connect(e.path()) else { continue };
        let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
        let _ = s.set_write_timeout(Some(Duration::from_millis(300)));
        let Ok(mut line) = serde_json::to_string(&Req::Status) else { continue };
        line.push('\n');
        if s.write_all(line.as_bytes()).is_err() {
            continue;
        }
        let mut answer = String::new();
        if BufReader::new(s).read_line(&mut answer).is_err() {
            continue;
        }
        let Ok(r) = serde_json::from_str::<Resp>(&answer) else { continue };
        let mut d = r.data;
        let pid = d["pid"].as_u64().unwrap_or(0) as u32;
        d["rss_mb"] = json!(tree_rss_kb(pid) / 1024);
        d["sock"] = json!(e.path());
        out.push(d);
    }
    out
}

/// The resident memory of a process and all it started, in kB.
fn tree_rss_kb(pid: u32) -> u64 {
    let rss = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        })
        .unwrap_or(0);
    let children: Vec<u32> = std::fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|t| {
            std::fs::read_to_string(t.path().join("children"))
                .unwrap_or_default()
                .split_whitespace()
                .filter_map(|c| c.parse().ok())
                .collect::<Vec<u32>>()
        })
        .collect();
    rss + children.into_iter().map(tree_rss_kb).sum::<u64>()
}

/// Room for one more resident language server: at most `NODEWISE_RESIDENT` (default 1) on the machine.
/// Another that has been idle a minute or more is stopped for this one; one in use is left, and
/// this project goes without (its reads use the index).
fn make_room(project: &Project) -> bool {
    let most: usize = std::env::var("NODEWISE_RESIDENT").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let mine = sock_path(project);
    let mut others: Vec<Value> = residents()
        .into_iter()
        .filter(|d| d["sock"].as_str().map(PathBuf::from) != Some(mine.clone()))
        .collect();
    others.sort_by_key(|d| std::cmp::Reverse(d["idle_secs"].as_u64().unwrap_or(0)));
    while others.len() >= most {
        let d = others.remove(0);
        if d["idle_secs"].as_u64().unwrap_or(0) < 60 {
            return false;
        }
        if let Some(sock) = d["sock"].as_str()
            && let Ok(mut s) = UnixStream::connect(sock)
            && let Ok(mut line) = serde_json::to_string(&Req::Stop)
        {
            line.push('\n');
            let _ = s.write_all(line.as_bytes());
        }
    }
    true
}

/// `nodewise status`: what nodewise keeps resident on this machine.
pub fn status_all() -> String {
    let r = residents();
    if r.is_empty() {
        return "resident: no language server\n".into();
    }
    let mut out = format!(
        "resident: {} language server(s) (at most {} at a time; NODEWISE_RESIDENT changes it)\n",
        r.len(),
        std::env::var("NODEWISE_RESIDENT").unwrap_or_else(|_| "1".into())
    );
    for d in r {
        out.push_str(&format!(
            "  rust-analyzer for {}: {} MB, pid {}, idle {} s (stops after 300 s idle)\n",
            d["root"].as_str().unwrap_or("?"),
            d["rss_mb"],
            d["pid"],
            d["idle_secs"]
        ));
    }
    out
}

/// Connects to the running daemon, starting it and waiting briefly for its socket if needed.
fn connect(project: &Project) -> Result<UnixStream> {
    if disabled() {
        bail!("nodewise daemon is disabled");
    }
    let sock = sock_path(project);
    if let Ok(s) = UnixStream::connect(&sock) {
        return Ok(s);
    }
    // Not up: start it for the next call. A command that needs it asks [`require`] first.
    ensure_running(project);
    bail!("nodewise daemon at {} is starting", sock.display())
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Req {
    Status,
    Stop,
    References { file: String, line: usize, col: usize },
    BatchReferences { queries: Vec<(String, usize, usize)> },
    Definitions { queries: Vec<(String, usize)> },
    Tests,
}

#[derive(Serialize, Deserialize)]
struct Resp {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    data: Value,
}

fn rpc(project: &Project, req: &Req, timeout_secs: u64) -> Result<Value> {
    let mut stream = connect(project)?;
    stream.set_read_timeout(Some(Duration::from_secs(timeout_secs)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line)?;
    if resp_line.trim().is_empty() {
        bail!("empty response from nodewise daemon");
    }
    let resp: Resp = serde_json::from_str(&resp_line)?;
    if !resp.ok {
        bail!("{}", resp.error.unwrap_or_else(|| "daemon error".into()));
    }
    Ok(resp.data)
}

/// Daemon status text for `nodewise daemon --status`.
pub fn status(project: &Project) -> String {
    let sock = sock_path(project);
    if !sock.exists() {
        return "daemon: not running".into();
    }
    match rpc(project, &Req::Status, 5) {
        Ok(v) => format!(
            "daemon: running (pid {}, ready={}, synced_files={}, idle={}s)",
            v["pid"].as_u64().unwrap_or(0),
            v["ready"].as_bool().unwrap_or(false),
            v["files"].as_u64().unwrap_or(0),
            v["idle_secs"].as_u64().unwrap_or(0),
        ),
        Err(_) => "daemon: not running (stale socket)".into(),
    }
}

/// Stops the running daemon for this project.
pub fn stop(project: &Project) -> String {
    if is_running(project) {
        let _ = rpc(project, &Req::Stop, 5);
        return "daemon: stopped".into();
    }
    let _ = std::fs::remove_file(sock_path(project));
    let _ = std::fs::remove_file(pid_path(project));
    "daemon: was not running".into()
}

/// Queries exact symbol occurrences `(rel_file, start_byte, end_byte)` via the warm LSP daemon.
pub fn references(
    project: &Project,
    file: &str,
    line: usize,
    col: usize,
) -> Result<Vec<(String, usize, usize)>> {
    let data = crate::timing::part("lsp", || {
        rpc(project, &Req::References { file: file.to_string(), line, col }, 90)
    })?;
    let occ: Vec<(String, usize, usize)> = serde_json::from_value(data)?;
    Ok(occ)
}

/// Queries exact symbol occurrences for many positions in one round-trip.
pub fn batch_references(
    project: &Project,
    queries: &[(String, usize, usize)],
) -> Result<Vec<Vec<(String, usize, usize)>>> {
    if queries.is_empty() {
        return Ok(vec![]);
    }
    let data = crate::timing::part("lsp", || {
        rpc(project, &Req::BatchReferences { queries: queries.to_vec() }, 120)
    })?;
    let occ: Vec<Vec<(String, usize, usize)>> = serde_json::from_value(data)?;
    Ok(occ)
}

/// A test rust-analyzer finds: where its name is, and how cargo runs it.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FoundTest {
    pub file: String,
    pub byte: usize,
    /// Its name in its program: `convert::tests::adds`.
    pub path: String,
    pub package: String,
    /// `--lib`, `--bin app`, `--test it`.
    pub target: Vec<String>,
}

/// Every test of the project, as rust-analyzer lists them.
pub fn tests(project: &Project) -> Result<Vec<FoundTest>> {
    Ok(serde_json::from_value(crate::timing::part("lsp", || rpc(project, &Req::Tests, 60))?)?)
}

/// Where what each place (file, byte) names is defined; a file outside the project is an empty
/// path. No place: nothing rust-analyzer can tell.
pub fn definitions(project: &Project, queries: Vec<(String, usize)>) -> Result<Vec<Vec<(String, usize)>>> {
    Ok(serde_json::from_value(crate::timing::part("lsp", || {
        rpc(project, &Req::Definitions { queries }, 120)
    })?)?)
}

/// Queries exact callers `(target_id -> set of caller node ids)` for a specific set of target
/// nodes via one warm LSP `batch_references` round-trip. Used by `node_remove` and `nodewise only` so
/// removing a node after editing a large file (like `main.rs`) never triggers a 10+ s full SCIP run.
pub fn exact_callers_for(
    project: &Project,
    db: &Db,
    target_ids: &[String],
) -> Result<HashMap<String, BTreeSet<String>>> {
    require(project)?;
    let mut queries = Vec::with_capacity(target_ids.len());
    let mut valid_ids = Vec::with_capacity(target_ids.len());
    for id in target_ids {
        if let Some(n) = db.node(id)
            && !matches!(n.kind, Kind::Manifest | Kind::BuildScript)
        {
            queries.push((n.file.clone(), n.name_at.0, n.name_at.1));
            valid_ids.push(id.clone());
        }
    }
    let all_refs = batch_references(project, &queries).map_err(|e| refused(&format!("{e:#}")))?;
    let mut by_file: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, n) in db.nodes.iter().enumerate() {
        by_file.entry(n.file.as_str()).or_default().push(i);
    }
    let mut out: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (to_id, occs) in valid_ids.into_iter().zip(all_refs) {
        let entry = out.entry(to_id.clone()).or_default();
        for (file, start_byte, _) in occs {
            let Some(here) = by_file.get(file.as_str()) else { continue };
            let from = here
                .iter()
                .map(|&i| &db.nodes[i])
                .filter(|n| n.span.start_byte <= start_byte && start_byte < n.span.end_byte)
                .min_by_key(|n| n.span.end_byte - n.span.start_byte);
            if let Some(from) = from
                && from.id != to_id
            {
                entry.insert(from.id.clone());
            }
        }
    }
    Ok(out)
}

/// Brings `db.scip_links` up to the resident rust-analyzer's answer for the files in `db.scip_stale` (all of
/// them when it never answered), whatever their number: it was given the files as they are (didChange). The
/// error ([`refused`]) when it cannot be asked or does not answer.
pub fn refresh_stale_links(project: &Project, db: &mut Db) -> Result<()> {
    if db.scip_ran && db.scip_stale.is_empty() {
        return Ok(());
    }
    require(project)?;
    let stale_files: BTreeSet<String> = db.scip_stale.clone();
    // Collect all words appearing in stale files so we catch any new call from a stale file to
    // any node in the project.
    let mut stale_words: BTreeSet<String> = BTreeSet::new();
    for f in &stale_files {
        if let Ok(src) = std::fs::read_to_string(project.root.join(f)) {
            for w in src.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
                if !w.is_empty() {
                    stale_words.insert(w.to_string());
                }
            }
        }
    }
    with_renamed(project, db, &mut stale_words);
    // Nodes that previously had a link from or to a stale file.
    let stale_node_ids: BTreeSet<&str> =
        db.nodes.iter().filter(|n| stale_files.contains(&n.file)).map(|n| n.id.as_str()).collect();
    let mut previously_linked: BTreeSet<&str> = BTreeSet::new();
    for l in &db.scip_links {
        if stale_node_ids.contains(l.from.as_str()) || stale_node_ids.contains(l.to.as_str()) {
            previously_linked.insert(l.to.as_str());
        }
    }
    // Candidate target nodes to query via LSP references:
    // 1) every code node defined in a stale file,
    // 2) every code node previously targeted by a stale file,
    // 3) every code node whose short name appears in a stale file.
    let mut targets: Vec<usize> = vec![];
    for (idx, n) in db.nodes.iter().enumerate() {
        if matches!(n.kind, Kind::Manifest | Kind::BuildScript) {
            continue;
        }
        let short = n.name.rsplit('.').next().unwrap_or(&n.name);
        if stale_files.contains(&n.file)
            || previously_linked.contains(n.id.as_str())
            || stale_words.contains(short)
        {
            targets.push(idx);
        }
    }
    let all_refs = references_of(project, db, &targets)?;
    let queried_ids: BTreeSet<String> = targets.iter().map(|&i| db.nodes[i].id.clone()).collect();
    let mut new_links: BTreeSet<Link> = db
        .scip_links
        .iter()
        .filter(|l| !queried_ids.contains(&l.to) && !stale_node_ids.contains(l.from.as_str()))
        .cloned()
        .collect();
    new_links.extend(reference_links(project, db, &targets, &all_refs));
    db.scip_links = new_links.into_iter().collect();
    for f in &db.files {
        db.scip_hashes.insert(f.path.clone(), f.hash.clone());
    }
    db.scip_stale.clear();
    db.scip_ran = true;
    db.merge_links();
    db.save(&crate::index::db_path(project))
}

/// The exact links of some nodes (who uses them and what they use), from the project's rust-analyzer
/// as the files are now: the error ([`refused`]) when it cannot be asked or does not answer.
pub fn links_touching(project: &Project, db: &Db, ids: &BTreeSet<String>) -> Result<BTreeSet<Link>> {
    if ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    require(project)?;
    // The names each node's code mentions: what it may use.
    let mut words: BTreeSet<String> = BTreeSet::new();
    for n in db.nodes.iter().filter(|n| ids.contains(&n.id)) {
        let src = std::fs::read_to_string(project.root.join(&n.file))
            .with_context(|| format!("reading {}", n.file))?;
        let body = src.get(n.span.start_byte..n.span.end_byte.min(src.len())).unwrap_or("");
        words.extend(
            body.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .filter(|w| !w.is_empty())
                .map(str::to_string),
        );
    }
    with_renamed(project, db, &mut words);
    let targets: Vec<usize> = db
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| !matches!(n.kind, Kind::Manifest | Kind::BuildScript))
        .filter(|(_, n)| ids.contains(&n.id) || words.contains(n.name.rsplit('.').next().unwrap_or(&n.name)))
        .map(|(i, _)| i)
        .collect();
    let refs = references_of(project, db, &targets)?;
    Ok(reference_links(project, db, &targets, &refs)
        .into_iter()
        .filter(|l| ids.contains(&l.from) || ids.contains(&l.to))
        .collect())
}

/// A place rust-analyzer found a name: the file, and the name's first byte and the byte after it.
type Occurrence = (String, usize, usize);

/// Every place rust-analyzer finds each target node used, as `rust-analyzer scip` gives them. A
/// `references` request looks for the item's own name, so a use through a new name (`use a::b as c`,
/// `pub use a::b as c`) comes only as the `use` line: each place the new name is written is then asked
/// where it leads (`textDocument/definition`), and kept when it leads to the target; and so on for a name
/// given to that one.
fn references_of(project: &Project, db: &Db, targets: &[usize]) -> Result<Vec<Vec<Occurrence>>> {
    let queries: Vec<(String, usize, usize)> = targets
        .iter()
        .map(|&i| (db.nodes[i].file.clone(), db.nodes[i].name_at.0, db.nodes[i].name_at.1))
        .collect();
    let mut refs = batch_references(project, &queries).map_err(|e| refused(&format!("{e:#}")))?;
    let mut sources = Sources::new(project);
    let mut searched = BTreeSet::new();
    let mut pending = vec![];
    for (t, occs) in refs.iter().enumerate() {
        renames_in(&mut sources, &mut searched, t, occs, &mut pending);
    }
    while !pending.is_empty() {
        // Each place a new name is written, asked where it leads: a use of the target when it leads
        // to the target's own name.
        let mut places: Vec<(usize, String, usize, usize)> = vec![];
        for (t, name) in &pending {
            for f in db.files.iter().filter(|f| f.path.ends_with(".rs")) {
                let Some(src) = sources.text(&f.path) else { continue };
                for at in word_places(src, name) {
                    places.push((*t, f.path.clone(), at, at + name.len()));
                }
            }
        }
        let answers = definitions(project, places.iter().map(|(_, f, at, _)| (f.clone(), *at)).collect())
            .map_err(|e| refused(&format!("{e:#}")))?;
        let mut found: Vec<Vec<Occurrence>> = vec![vec![]; refs.len()];
        for ((t, file, at, end), leads) in places.into_iter().zip(answers) {
            let n = &db.nodes[targets[t]];
            let Some(name) = sources.byte_at(&n.file, n.name_at) else { continue };
            if leads.iter().any(|(f, b)| *f == n.file && *b == name) {
                found[t].push((file, at, end));
            }
        }
        let mut next = vec![];
        for (t, occs) in found.into_iter().enumerate() {
            renames_in(&mut sources, &mut searched, t, &occs, &mut next);
            refs[t].extend(occs);
        }
        pending = next;
    }
    Ok(refs)
}

/// The new names that the `use ... as` lines holding the occurrences give the target (its place in the
/// list), each searched for once.
fn renames_in(
    sources: &mut Sources,
    searched: &mut BTreeSet<(usize, String)>,
    t: usize,
    occs: &[Occurrence],
    out: &mut Vec<(usize, String)>,
) {
    for (file, at, end) in occs {
        let Some(name) = sources.renamed_at(file, *at, *end) else { continue };
        if searched.insert((t, name.clone())) {
            out.push((t, name));
        }
    }
}

/// Where `name` is written in `src` as a whole word: its first bytes.
fn word_places(src: &str, name: &str) -> Vec<usize> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    src.match_indices(name)
        .map(|(at, _)| at)
        .filter(|&at| {
            !src[..at].chars().next_back().is_some_and(word)
                && !src[at + name.len()..].chars().next().is_some_and(word)
        })
        .collect()
}

/// The links the occurrences make: from the smallest node each is in, to its target. Not a use, as
/// `rust-analyzer scip` has it: the `Self` keyword, and another node's own name (a trait method's
/// implementation, which a `references` request gives with the method's uses).
fn reference_links(
    project: &Project,
    db: &Db,
    targets: &[usize],
    refs: &[Vec<Occurrence>],
) -> BTreeSet<Link> {
    let mut by_file: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, n) in db.nodes.iter().enumerate() {
        by_file.entry(n.file.as_str()).or_default().push(i);
    }
    let mut texts = Sources::new(project);
    let mut out = BTreeSet::new();
    for (&t, occs) in targets.iter().zip(refs) {
        let to = &db.nodes[t];
        let kind = match to.kind {
            Kind::Function | Kind::Method | Kind::Component | Kind::Test => LinkKind::Calls,
            _ => LinkKind::Uses,
        };
        for (file, at, end) in occs {
            let Some(here) = by_file.get(file.as_str()) else { continue };
            let from = here
                .iter()
                .map(|&i| &db.nodes[i])
                .filter(|n| n.span.start_byte <= *at && *at < n.span.end_byte)
                .min_by_key(|n| n.span.end_byte - n.span.start_byte);
            let Some(from) = from else { continue };
            if from.id == to.id {
                continue;
            }
            let Some(src) = texts.text(file) else { continue };
            let word = src.get(*at..*end).unwrap_or("");
            if word == "Self" {
                continue;
            }
            if word == from.name.rsplit('.').next().unwrap_or(&from.name) {
                let line_start = src[..*at].rfind('\n').map_or(0, |i| i + 1);
                if (src[..*at].matches('\n').count() + 1, *at - line_start) == from.name_at {
                    continue;
                }
            }
            out.insert(Link { from: from.id.clone(), to: to.id.clone(), kind });
        }
    }
    out
}

/// Adds to `words` the names that a `use ... as` anywhere in the project gives a new name in `words`
/// (`number`, for `format_number` after `pub use print::number as format_number`), until none is new:
/// code that names only the new name uses the item.
fn with_renamed(project: &Project, db: &Db, words: &mut BTreeSet<String>) {
    let mut renames: Vec<(String, String)> = vec![];
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&tree_sitter_rust::LANGUAGE.into()).is_err() {
        return;
    }
    for f in db.files.iter().filter(|f| f.path.ends_with(".rs")) {
        let Ok(src) = std::fs::read_to_string(project.root.join(&f.path)) else { continue };
        if !(src.contains("use ") && src.contains(" as ")) {
            continue;
        }
        let Some(tree) = parser.parse(&src, None) else { continue };
        let mut stack = vec![tree.root_node()];
        while let Some(n) = stack.pop() {
            if n.kind() == "use_as_clause" {
                if let (Some(path), Some(alias)) =
                    (n.child_by_field_name("path"), n.child_by_field_name("alias"))
                {
                    let old = path.utf8_text(src.as_bytes()).unwrap_or("").rsplit("::").next().unwrap_or("");
                    let new = alias.utf8_text(src.as_bytes()).unwrap_or("");
                    renames.push((new.to_string(), old.to_string()));
                }
                continue;
            }
            let mut c = n.walk();
            stack.extend(n.children(&mut c));
        }
    }
    loop {
        let before = words.len();
        for (new, old) in &renames {
            if words.contains(new) {
                words.insert(old.clone());
            }
        }
        if words.len() == before {
            break;
        }
    }
}

/// The project's files, each read (and parsed, when needed) once.
struct Sources<'a> {
    root: &'a Path,
    files: HashMap<String, Option<(String, Option<tree_sitter::Tree>)>>,
}

impl<'a> Sources<'a> {
    fn new(project: &'a Project) -> Self {
        Sources { root: &project.root, files: HashMap::new() }
    }

    fn entry(&mut self, file: &str) -> Option<&mut (String, Option<tree_sitter::Tree>)> {
        let root = self.root;
        self.files
            .entry(file.to_string())
            .or_insert_with(|| std::fs::read_to_string(root.join(file)).ok().map(|t| (t, None)))
            .as_mut()
    }

    fn text(&mut self, file: &str) -> Option<&str> {
        Some(self.entry(file)?.0.as_str())
    }

    /// The new name when the occurrence `at..end` ends the path of a `use ... as <name>`.
    fn renamed_at(&mut self, file: &str, at: usize, end: usize) -> Option<String> {
        let (src, tree) = self.entry(file)?;
        // Most occurrences are no import: the text after them says so before any parse.
        let rest = src.get(end..)?.trim_start().strip_prefix("as")?;
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        if tree.is_none() {
            let mut parser = tree_sitter::Parser::new();
            parser.set_language(&tree_sitter_rust::LANGUAGE.into()).ok()?;
            *tree = parser.parse(src.as_str(), None);
        }
        let mut node = tree.as_ref()?.root_node().descendant_for_byte_range(at, end)?;
        loop {
            let parent = node.parent()?;
            if parent.kind() == "use_as_clause" {
                let path = parent.child_by_field_name("path")?;
                let alias = parent.child_by_field_name("alias")?;
                if path.end_byte() != end {
                    return None;
                }
                return Some(alias.utf8_text(src.as_bytes()).ok()?.to_string());
            }
            if !matches!(parent.kind(), "scoped_identifier" | "identifier") {
                return None;
            }
            node = parent;
        }
    }

    /// The byte a name starts at, from its line (from 1) and column.
    fn byte_at(&mut self, file: &str, (line, col): (usize, usize)) -> Option<usize> {
        let src = self.text(file)?;
        let start: usize = src.split_inclusive('\n').take(line.checked_sub(1)?).map(str::len).sum();
        Some(start + col)
    }
}

// ---------------------------------------------------------------------------------------------
// Daemon server process (`nodewise daemon --run`).

struct LspState {
    ready: bool,
    pending: HashMap<u64, Value>,
    closed: bool,
}

/// How a server says it has read the project.
#[derive(Clone, Copy, PartialEq)]
pub enum Ready {
    /// rust-analyzer: `experimental/serverStatus` with `quiescent`.
    ServerStatus,
    /// It answers once initialized and given the files.
    Initialized,
}

/// One language's server: all the client knows of it. A further language is one more of these
/// (with, outside the client, its grammar, what counts as a node and its verdict).
pub struct Lang {
    pub name: &'static str,
    /// `languageId` of the files it is given.
    pub language_id: &'static str,
    pub endings: &'static [&'static str],
    /// Files that mark a project's root for it.
    pub root_markers: &'static [&'static str],
    /// The command that starts it (the client pipes its stdio).
    pub command: fn(&Project) -> Result<Command>,
    /// Whether it is there to start.
    pub present: fn() -> bool,
    /// Gets it when it is missing (where, and which version: the entry's own).
    pub install: fn() -> Result<()>,
    pub version: fn() -> String,
    pub init_options: fn() -> Value,
    pub ready: Ready,
    /// The files it is given: all opened at start (`open_all`), else only those that change.
    pub files: fn(&Project) -> Vec<String>,
    pub open_all: bool,
    /// The background run that keeps its last answer (`nodewise <command>`), and where, in `.nodewise/`.
    pub answer_command: &'static str,
    pub answer_file: &'static str,
}

fn rust_command(project: &Project) -> Result<Command> {
    nodewise_core::builddir::before(project, "scip");
    let mut cmd = Command::new(crate::index::rust_analyzer());
    cmd.current_dir(&project.root).envs(project.build_env_for("scip"));
    Ok(cmd)
}

fn rust_files(project: &Project) -> Vec<String> {
    crate::index::source_files(project).map(|v| v.into_iter().map(|f| f.rel).collect()).unwrap_or_default()
}

fn rust_init() -> Value {
    json!({
        "checkOnSave": false,
        "cargo": { "buildScripts": { "enable": true } },
        "procMacro": { "enable": true },
        "cachePriming": { "enable": true }
    })
}

fn on_path() -> bool {
    true
}

fn nothing_to_install() -> Result<()> {
    Ok(())
}

fn rust_version() -> String {
    "rust-analyzer".into()
}

fn no_options() -> Value {
    json!({})
}

/// Where nodewise keeps its own TypeScript (`~/.cache/nodewise/ts`), never installed globally.
pub fn ts_home() -> PathBuf {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache"));
    cache.join("nodewise").join("ts")
}

/// TypeScript 7's own server (`tsc --lsp`), when installed.
fn ts_server() -> Option<PathBuf> {
    let dir = ts_home().join("node_modules").join("@typescript");
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path().join("lib").join("tsc")).find(|p| p.is_file())
}

fn ts_present() -> bool {
    ts_server().is_some()
}

fn ts_version() -> String {
    let t =
        std::fs::read_to_string(ts_home().join("node_modules/typescript/package.json")).unwrap_or_default();
    let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
    format!("typescript {}", v["version"].as_str().unwrap_or("?"))
}

/// Installs TypeScript with npm into [`ts_home`] when it is not there.
fn ts_install() -> Result<()> {
    if ts_server().is_some() {
        return Ok(());
    }
    std::fs::create_dir_all(ts_home())?;
    let out = Command::new("npm")
        .args(["install", "--no-audit", "--no-fund", "--prefix"])
        .arg(ts_home())
        .arg("typescript")
        .output()
        .map_err(|e| anyhow!("npm: {e}"))?;
    if !out.status.success() || ts_server().is_none() {
        bail!(
            "npm could not install typescript: {}",
            String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("")
        );
    }
    Ok(())
}

fn ts_command(project: &Project) -> Result<Command> {
    let exe = ts_server().ok_or_else(|| anyhow!("no TypeScript server in {}", ts_home().display()))?;
    let mut cmd = Command::new(exe);
    cmd.args(["--lsp", "--stdio"]).current_dir(&project.root);
    Ok(cmd)
}

fn js_files(project: &Project) -> Vec<String> {
    crate::ecma::layout(project).files.into_iter().map(|f| f.rel).collect()
}

pub static RUST: Lang = Lang {
    name: "rust-analyzer",
    language_id: "rust",
    endings: &[".rs"],
    root_markers: &["Cargo.toml"],
    command: rust_command,
    present: on_path,
    install: nothing_to_install,
    version: rust_version,
    init_options: rust_init,
    ready: Ready::ServerStatus,
    files: rust_files,
    open_all: false,
    answer_command: "",
    answer_file: "",
};

pub static TYPESCRIPT: Lang = Lang {
    name: "the TypeScript server",
    language_id: "javascript",
    endings: &[".js", ".mjs"],
    root_markers: &["mod.json", "jsconfig.json", "package.json"],
    command: ts_command,
    present: ts_present,
    install: ts_install,
    version: ts_version,
    init_options: no_options,
    ready: Ready::Initialized,
    files: js_files,
    open_all: true,
    answer_command: "ts-links",
    answer_file: "ts-links.json",
};

/// What a server last said about a project, kept in its `answer_file`.
#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Answer {
    /// Seconds since 1970 when it answered.
    pub stamp: u64,
    /// `typescript 7.0.2`.
    pub server: String,
    /// The files as it read them: path → hash (the caller's hash).
    pub hashes: std::collections::BTreeMap<String, String>,
    /// Each declaration (file, byte of its name) with its uses (file, byte of the name used).
    pub refs: Vec<((String, usize), Vec<(String, usize)>)>,
    /// Names (file, byte) whose definition it found, in the project or outside it.
    pub resolved: BTreeSet<(String, usize)>,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Answer {
    /// Seconds since it answered.
    pub fn age(&self) -> u64 {
        now_secs().saturating_sub(self.stamp)
    }
}

/// The last answer of a language's server, when there is one.
pub fn load(project: &Project, lang: &Lang) -> Option<Answer> {
    serde_json::from_str(&std::fs::read_to_string(project.state_dir().join(lang.answer_file)).ok()?).ok()
}

/// Starts a background answer when the last one is missing or older than `hashes` (the files
/// now). Never waits; one run at a time; after a failure, none for an hour.
pub fn refresh_later(
    project: &Project,
    lang: &Lang,
    ans: Option<&Answer>,
    hashes: &std::collections::BTreeMap<String, String>,
) {
    if nodewise_core::db::read_only()
        || lang.answer_command.is_empty()
        || ans.is_some_and(|a| &a.hashes == hashes)
    {
        return;
    }
    let dir = project.state_dir();
    let pid = dir.join(format!("{}.pid", lang.answer_command));
    if let Ok(p) = std::fs::read_to_string(&pid)
        && Path::new(&format!("/proc/{}", p.trim())).exists()
    {
        return;
    }
    if let Ok(m) = std::fs::metadata(dir.join(format!("{}.err", lang.answer_command)))
        && m.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|e| e.as_secs() < 3600)
    {
        return;
    }
    let Ok(me) = std::env::current_exe() else { return };
    let _ = std::fs::create_dir_all(&dir);
    use std::os::unix::process::CommandExt;
    let child = Command::new(me)
        .args(["--project", &project.root.to_string_lossy(), lang.answer_command])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    if let Ok(c) = child {
        let _ = std::fs::write(pid, c.id().to_string());
    }
}

/// Line and UTF-16 column of a byte.
fn position_of(src: &str, byte: usize) -> (usize, usize) {
    let before = &src[..byte.min(src.len())];
    let line = before.matches('\n').count();
    let start = before.rfind('\n').map_or(0, |i| i + 1);
    (line, byte_col_to_utf16(&before[start..], before.len() - start))
}

/// The byte of a line and UTF-16 column.
fn byte_of(src: &str, line: usize, col: usize) -> Option<usize> {
    let start: usize = if line == 0 { 0 } else { src.match_indices('\n').nth(line - 1)?.0 + 1 };
    let text = src[start..].split('\n').next().unwrap_or("");
    Some(start + utf16_col_to_byte(text, col))
}

/// Asks a language's server for each declaration's uses and each name's definition, and keeps
/// the answer (run in the background: `nodewise <answer_command>`). `srcs` are the files' texts and
/// `hashes` how the caller hashes them.
pub fn answer(
    project: &Project,
    lang: &'static Lang,
    srcs: &std::collections::BTreeMap<String, String>,
    hashes: std::collections::BTreeMap<String, String>,
    decls: &[(String, usize)],
    names: &[(String, usize)],
) -> Result<()> {
    let err = project.state_dir().join(format!("{}.err", lang.answer_command));
    let r = answer_inner(project, lang, srcs, hashes, decls, names);
    match &r {
        Ok(()) => {
            let _ = std::fs::remove_file(&err);
        }
        Err(e) => {
            let _ = std::fs::write(&err, e.to_string());
        }
    }
    r
}

fn answer_inner(
    project: &Project,
    lang: &'static Lang,
    srcs: &std::collections::BTreeMap<String, String>,
    hashes: std::collections::BTreeMap<String, String>,
    decls: &[(String, usize)],
    names: &[(String, usize)],
) -> Result<()> {
    let mut srv = Server::start(project, lang)?;
    srv.wait_ready(Duration::from_secs(120))?;
    srv.sync_files(project)?;
    let root = std::fs::canonicalize(&project.root)?;
    let at = |rel: &str, b: usize| -> Value {
        let (l, c) = position_of(&srcs[rel], b);
        json!({"textDocument": {"uri": file_uri(&root.join(rel))}, "position": {"line": l, "character": c}})
    };
    let mut reqs: Vec<(&str, Value)> = vec![];
    for (rel, b) in decls {
        let mut p = at(rel, *b);
        p["context"] = json!({"includeDeclaration": false});
        reqs.push(("textDocument/references", p));
    }
    for (rel, b) in names {
        reqs.push(("textDocument/definition", at(rel, *b)));
    }
    let answers = srv.request_many(reqs, Duration::from_secs(120));
    srv.shutdown();
    let answers = answers?;
    let place = |v: &Value| -> Option<(String, usize)> {
        let u = v.get("uri").or_else(|| v.get("targetUri"))?.as_str()?;
        let range = v.get("range").or_else(|| v.get("targetSelectionRange"))?;
        let path = uri_to_path(u)?;
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        let rel = path.strip_prefix(&root).ok()?.to_string_lossy().to_string();
        let src = srcs.get(&rel)?;
        byte_of(
            src,
            range["start"]["line"].as_u64()? as usize,
            range["start"]["character"].as_u64()? as usize,
        )
        .map(|b| (rel, b))
    };
    let mut ans = Answer { stamp: now_secs(), server: (lang.version)(), hashes, ..Answer::default() };
    for (i, a) in answers.iter().enumerate() {
        let list: Vec<&Value> = match a {
            Value::Array(v) => v.iter().collect(),
            Value::Null => vec![],
            v => vec![v],
        };
        if i < decls.len() {
            ans.refs.push((decls[i].clone(), list.iter().filter_map(|v| place(v)).collect()));
        } else if !list.is_empty() {
            ans.resolved.insert(names[i - decls.len()].clone());
        }
    }
    std::fs::write(project.state_dir().join(lang.answer_file), serde_json::to_string(&ans)?)?;
    Ok(())
}

fn write_lsp(w: &mut impl Write, msg: &Value) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    write!(w, "Content-Length: {}\r\n\r\n", body.len())?;
    w.write_all(&body)?;
    w.flush()?;
    Ok(())
}

fn read_lsp(r: &mut BufReader<impl Read>) -> Option<Value> {
    let mut len: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = r.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let t = line.trim();
        if t.is_empty() {
            break;
        }
        if let Some(v) = t.strip_prefix("Content-Length:").or_else(|| t.strip_prefix("content-length:")) {
            len = v.trim().parse().ok();
        }
    }
    let len = len?;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

fn file_uri(path: &Path) -> String {
    format!("file://{}", path.to_string_lossy())
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let mut out = Vec::with_capacity(rest.len());
    let b = rest.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(hex) = std::str::from_utf8(&b[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    Some(PathBuf::from(String::from_utf8_lossy(&out).into_owned()))
}

fn byte_col_to_utf16(line: &str, byte_col: usize) -> usize {
    let mut end = byte_col.min(line.len());
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].encode_utf16().count()
}

fn utf16_col_to_byte(line: &str, utf16_col: usize) -> usize {
    let mut u16_at = 0;
    for (b_idx, ch) in line.char_indices() {
        if u16_at >= utf16_col {
            return b_idx;
        }
        u16_at += ch.len_utf16();
    }
    line.len()
}

/// The project's files as text, to turn a server's places into bytes and back.
struct Texts {
    roots: [PathBuf; 2],
    read: HashMap<String, (String, Vec<usize>)>,
}

impl Texts {
    fn new(root: &Path) -> Self {
        Texts {
            roots: [root.to_path_buf(), std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())],
            read: HashMap::new(),
        }
    }

    fn get(&mut self, rel: &str) -> &(String, Vec<usize>) {
        let root = &self.roots[0];
        self.read.entry(rel.to_string()).or_insert_with(|| {
            let text = std::fs::read_to_string(root.join(rel)).unwrap_or_default();
            let starts = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
            (text, starts)
        })
    }

    /// Line and UTF-16 column of a byte.
    fn position(&mut self, rel: &str, byte: usize) -> (usize, usize) {
        let (text, starts) = self.get(rel);
        let line = starts.partition_point(|&s| s <= byte).saturating_sub(1);
        (line, byte_col_to_utf16(&text[starts[line]..], byte - starts[line]))
    }

    /// The file and byte of a `Location` or a `LocationLink`; an empty path outside the project.
    fn place(&mut self, v: &Value) -> Option<(String, usize)> {
        let uri = v.get("uri").or_else(|| v.get("targetUri"))?.as_str()?;
        let range = v.get("range").or_else(|| v.get("targetSelectionRange"))?;
        let path = uri_to_path(uri)?;
        let Some(rel) = self
            .roots
            .iter()
            .find_map(|r| path.strip_prefix(r).ok())
            .map(|r| r.to_string_lossy().to_string())
        else {
            return Some((String::new(), 0));
        };
        let (line, col) =
            (range["start"]["line"].as_u64()? as usize, range["start"]["character"].as_u64()? as usize);
        let (text, starts) = self.get(&rel);
        let at = starts.get(line).copied().unwrap_or(0);
        let byte = at + utf16_col_to_byte(text[at..].split('\n').next().unwrap_or(""), col);
        Some((rel, byte))
    }
}

struct Server {
    lang: &'static Lang,
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    state: Arc<(Mutex<LspState>, Condvar)>,
    next_id: u64,
    root: PathBuf,
    /// Last known on-disk hash of every `.rs` file (populated on first sync without spurious didOpen).
    known_hashes: HashMap<String, String>,
    /// Files we have opened in LSP: rel_path -> version.
    opened: HashMap<String, i32>,
}

impl Server {
    fn start(project: &Project, lang: &'static Lang) -> Result<Self> {
        if nodewise_core::db::read_only() {
            anyhow::bail!("read-only: no {} started", lang.name);
        }
        // A folder that holds none of its root markers (within three levels) is not its project.
        let marked = walkdir::WalkDir::new(&project.root)
            .max_depth(3)
            .into_iter()
            .filter_entry(|e| {
                !matches!(e.file_name().to_str(), Some("target" | "node_modules" | ".git" | ".nodewise"))
            })
            .flatten()
            .any(|e| lang.root_markers.iter().any(|m| e.file_name() == *m));
        if !marked {
            bail!("{} has no {} for {}", project.root.display(), lang.root_markers.join(" or "), lang.name);
        }
        (lang.install)()?;
        let mut cmd = (lang.command)(project)?;
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        // SAFETY: PR_SET_PDEATHSIG ensures the server dies if the client exits or is killed.
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let mut child = cmd.spawn().with_context(|| format!("spawning {}", lang.name))?;
        let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?));
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let state = Arc::new((
            Mutex::new(LspState { ready: false, pending: HashMap::new(), closed: false }),
            Condvar::new(),
        ));
        let reader_state = state.clone();
        let reader_stdin = stdin.clone();
        std::thread::spawn(move || {
            let mut r = BufReader::new(stdout);
            while let Some(msg) = read_lsp(&mut r) {
                if let Some(method) = msg.get("method").and_then(Value::as_str) {
                    if let Some(id) = msg.get("id") {
                        let reply = json!({"jsonrpc": "2.0", "id": id, "result": null});
                        if let Ok(mut w) = reader_stdin.lock() {
                            let _ = write_lsp(&mut *w, &reply);
                        }
                    }
                    if method == "experimental/serverStatus" {
                        if let Some(q) = msg["params"]["quiescent"].as_bool() {
                            let (lock, cv) = &*reader_state;
                            if let Ok(mut st) = lock.lock() {
                                st.ready = q;
                                cv.notify_all();
                            }
                        }
                    }
                } else if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                    let (lock, cv) = &*reader_state;
                    if let Ok(mut st) = lock.lock() {
                        st.pending.insert(id, msg);
                        cv.notify_all();
                    }
                }
            }
            let (lock, cv) = &*reader_state;
            if let Ok(mut st) = lock.lock() {
                st.closed = true;
                cv.notify_all();
            }
        });

        // A server that reads the files from disk is given only those that change after it starts.
        let mut known_hashes = HashMap::new();
        if !lang.open_all {
            for rel in (lang.files)(project) {
                if let Ok(bytes) = std::fs::read(project.root.join(&rel)) {
                    known_hashes.insert(rel, hash_hex(&bytes));
                }
            }
        }
        let mut srv = Server {
            lang,
            child,
            stdin,
            state,
            next_id: 1,
            root: project.root.clone(),
            known_hashes,
            opened: HashMap::new(),
        };
        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": file_uri(&project.root),
            "capabilities": {
                "window": { "workDoneProgress": true },
                "workspace": { "didChangeWatchedFiles": { "dynamicRegistration": false } },
                "experimental": { "serverStatusNotification": true }
            },
            "initializationOptions": (lang.init_options)()
        });
        let _ = srv.request("initialize", init_params, Duration::from_secs(30))?;
        srv.notify("initialized", json!({}))?;
        if lang.ready == Ready::Initialized {
            let (lock, cv) = &*srv.state;
            if let Ok(mut st) = lock.lock() {
                st.ready = true;
                cv.notify_all();
            }
        }
        Ok(srv)
    }

    fn send(&self, msg: &Value) -> Result<()> {
        let mut w = self.stdin.lock().map_err(|_| anyhow!("stdin lock poisoned"))?;
        write_lsp(&mut *w, msg)
    }

    fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + timeout;
        let mut st = lock.lock().map_err(|_| anyhow!("state lock poisoned"))?;
        loop {
            if let Some(msg) = st.pending.remove(&id) {
                if let Some(err) = msg.get("error") {
                    bail!("{} error: {err}", self.lang.name);
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
            if st.closed {
                bail!("{} exited unexpectedly", self.lang.name);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("{} timed out on {method}", self.lang.name);
            }
            let (guard, _) = cv.wait_timeout(st, left).map_err(|_| anyhow!("condvar poisoned"))?;
            st = guard;
        }
    }

    /// Sends every request at once, then waits for all the answers (in order).
    fn request_many(&mut self, reqs: Vec<(&str, Value)>, timeout: Duration) -> Result<Vec<Value>> {
        let first = self.next_id;
        for (m, p) in &reqs {
            let id = self.next_id;
            self.next_id += 1;
            self.send(&json!({"jsonrpc": "2.0", "id": id, "method": m, "params": p}))?;
        }
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + timeout;
        let mut out = vec![Value::Null; reqs.len()];
        let mut left = reqs.len();
        let mut st = lock.lock().map_err(|_| anyhow!("state lock poisoned"))?;
        while left > 0 {
            for (k, slot) in out.iter_mut().enumerate() {
                if let Some(msg) = st.pending.remove(&(first + k as u64)) {
                    *slot = msg.get("result").cloned().unwrap_or(Value::Null);
                    left -= 1;
                }
            }
            if left == 0 {
                break;
            }
            if st.closed {
                bail!("{} exited unexpectedly", self.lang.name);
            }
            let rest = deadline.saturating_duration_since(Instant::now());
            if rest.is_zero() {
                bail!("{} timed out", self.lang.name);
            }
            let (guard, _) = cv.wait_timeout(st, rest).map_err(|_| anyhow!("condvar poisoned"))?;
            st = guard;
        }
        Ok(out)
    }

    fn is_ready(&self) -> bool {
        let (lock, _) = &*self.state;
        lock.lock().map(|s| s.ready).unwrap_or(false)
    }

    fn wait_ready(&self, timeout: Duration) -> Result<()> {
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + timeout;
        let mut st = lock.lock().map_err(|_| anyhow!("state lock poisoned"))?;
        while !st.ready {
            if st.closed {
                bail!("{} exited while loading", self.lang.name);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("{} did not become ready within {}s", self.lang.name, timeout.as_secs());
            }
            let (guard, _) = cv.wait_timeout(st, left).map_err(|_| anyhow!("condvar poisoned"))?;
            st = guard;
        }
        Ok(())
    }

    /// Syncs any added, changed, or removed `.rs` files into rust-analyzer's VFS.
    fn sync_files(&mut self, project: &Project) -> Result<()> {
        let files: Vec<String> = (self.lang.files)(project)
            .into_iter()
            .filter(|f| self.lang.endings.iter().any(|e| f.ends_with(e)))
            .collect();
        let mut current: BTreeSet<String> = BTreeSet::new();
        let mut watched_changes: Vec<Value> = vec![];
        for rel in files.iter().cloned() {
            current.insert(rel.clone());
            let abs = project.root.join(&rel);
            let Ok(bytes) = std::fs::read(&abs) else { continue };
            let h = hash_hex(&bytes);
            if self.known_hashes.get(&rel).is_some_and(|old| *old == h) {
                continue;
            }
            let is_new = !self.known_hashes.contains_key(&rel);
            self.known_hashes.insert(rel.clone(), h);
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let uri = file_uri(&abs);
            if let Some(&ver) = self.opened.get(&rel) {
                let next_ver = ver + 1;
                self.notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument": { "uri": uri, "version": next_ver },
                        "contentChanges": [{ "text": text }]
                    }),
                )?;
                self.opened.insert(rel.clone(), next_ver);
            } else {
                if is_new {
                    watched_changes.push(json!({ "uri": uri, "type": 1 }));
                }
                self.notify(
                    "textDocument/didOpen",
                    json!({
                        "textDocument": { "uri": uri, "languageId": self.lang.language_id, "version": 1, "text": text }
                    }),
                )?;
                self.opened.insert(rel.clone(), 1);
            }
        }
        let gone: Vec<String> = self.known_hashes.keys().filter(|k| !current.contains(*k)).cloned().collect();
        for g in gone {
            let abs = project.root.join(&g);
            let uri = file_uri(&abs);
            if self.opened.remove(&g).is_some() {
                let _ = self.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri } }));
            }
            watched_changes.push(json!({ "uri": uri, "type": 3 }));
            self.known_hashes.remove(&g);
        }
        if !watched_changes.is_empty() {
            let _ = self.notify("workspace/didChangeWatchedFiles", json!({ "changes": watched_changes }));
        }
        Ok(())
    }

    fn query_references(
        &mut self,
        file: &str,
        line: usize,
        col: usize,
    ) -> Result<Vec<(String, usize, usize)>> {
        let abs = self.root.join(file);
        let src = std::fs::read_to_string(&abs).with_context(|| format!("reading {file}"))?;
        let line0 = line.saturating_sub(1);
        let line_str = src.lines().nth(line0).unwrap_or("");
        let utf16_col = byte_col_to_utf16(line_str, col);
        let res = self.request(
            "textDocument/references",
            json!({
                "textDocument": { "uri": file_uri(&abs) },
                "position": { "line": line0, "character": utf16_col },
                "context": { "includeDeclaration": true }
            }),
            Duration::from_secs(60),
        )?;
        let Some(arr) = res.as_array() else {
            return Ok(vec![]);
        };
        let mut cache: HashMap<String, (String, Vec<usize>)> = HashMap::new();
        let mut out = vec![];
        for loc in arr {
            let Some(uri) = loc["uri"].as_str() else { continue };
            let Some(path) = uri_to_path(uri) else { continue };
            let Ok(rel) = path.strip_prefix(&self.root) else { continue };
            let rel_s = rel.to_string_lossy().replace('\\', "/");
            let r = &loc["range"];
            let (Some(l0), Some(c0), Some(l1), Some(c1)) = (
                r["start"]["line"].as_u64(),
                r["start"]["character"].as_u64(),
                r["end"]["line"].as_u64(),
                r["end"]["character"].as_u64(),
            ) else {
                continue;
            };
            let entry = cache.entry(rel_s.clone()).or_insert_with(|| {
                let text = std::fs::read_to_string(self.root.join(&rel_s)).unwrap_or_default();
                let starts: Vec<usize> =
                    std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
                (text, starts)
            });
            let (text, starts) = (&entry.0, &entry.1);
            let (Some(&a_line), Some(&b_line)) = (starts.get(l0 as usize), starts.get(l1 as usize)) else {
                continue;
            };
            let line_a = text[a_line..].split('\n').next().unwrap_or("");
            let line_b = text[b_line..].split('\n').next().unwrap_or("");
            let sb = a_line + utf16_col_to_byte(line_a, c0 as usize);
            let eb = b_line + utf16_col_to_byte(line_b, c1 as usize);
            out.push((rel_s, sb, eb));
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// The answers to many requests, in order: an error is an error, after a retry of those it dropped
    /// as the files changed.
    fn ask(&mut self, reqs: &[(&str, Value)]) -> Result<Vec<Value>> {
        let mut out = vec![];
        for part in reqs.chunks(400) {
            let mut got: Vec<Option<Value>> = vec![None; part.len()];
            for _ in 0..20 {
                let todo: Vec<usize> = (0..part.len()).filter(|&i| got[i].is_none()).collect();
                if todo.is_empty() {
                    break;
                }
                let first = self.next_id;
                for &i in &todo {
                    let id = self.next_id;
                    self.next_id += 1;
                    self.send(
                        &json!({"jsonrpc": "2.0", "id": id, "method": part[i].0, "params": part[i].1}),
                    )?;
                }
                let deadline = Instant::now() + Duration::from_secs(60);
                let (lock, cv) = &*self.state;
                let mut st = lock.lock().map_err(|_| anyhow!("state lock poisoned"))?;
                let mut dropped = false;
                for (k, &i) in todo.iter().enumerate() {
                    let id = first + k as u64;
                    let msg = loop {
                        if let Some(m) = st.pending.remove(&id) {
                            break m;
                        }
                        let left = deadline.saturating_duration_since(Instant::now());
                        if st.closed || left.is_zero() {
                            bail!("{} gave no answer", self.lang.name);
                        }
                        st = cv.wait_timeout(st, left).map_err(|_| anyhow!("condvar poisoned"))?.0;
                    };
                    match msg.get("error").map(|e| e["code"].as_i64().unwrap_or(0)) {
                        None => got[i] = Some(msg.get("result").cloned().unwrap_or(Value::Null)),
                        // Content modified, cancelled by the server.
                        Some(-32801 | -32802) => dropped = true,
                        Some(_) => bail!("{} error: {}", self.lang.name, msg["error"]),
                    }
                }
                drop(st);
                if dropped {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            for g in got {
                out.push(g.ok_or_else(|| anyhow!("{} kept dropping a request", self.lang.name))?);
            }
        }
        Ok(out)
    }

    fn query_definitions(&mut self, queries: &[(String, usize)]) -> Result<Vec<Vec<(String, usize)>>> {
        let mut texts = Texts::new(&self.root);
        let reqs: Vec<(&str, Value)> = queries
            .iter()
            .map(|(f, b)| {
                let (line, col) = texts.position(f, *b);
                ("textDocument/definition", json!({"textDocument": {"uri": file_uri(&self.root.join(f))}, "position": {"line": line, "character": col}}))
            })
            .collect();
        let answers = self.ask(&reqs)?;
        Ok(answers
            .iter()
            .map(|a| match a {
                Value::Array(v) => v.iter().filter_map(|l| texts.place(l)).collect(),
                Value::Null => vec![],
                v => texts.place(v).into_iter().collect(),
            })
            .collect())
    }

    fn query_tests(&mut self, project: &Project) -> Result<Vec<FoundTest>> {
        let files = (self.lang.files)(project);
        let reqs: Vec<(&str, Value)> = files
            .iter()
            .map(|f| {
                ("experimental/runnables", json!({"textDocument": {"uri": file_uri(&self.root.join(f))}}))
            })
            .collect();
        let answers = self.ask(&reqs)?;
        let mut texts = Texts::new(&self.root);
        let mut out = vec![];
        for r in answers.iter().filter_map(Value::as_array).flatten() {
            let text = |v: &Value| -> Vec<String> {
                v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
            };
            let (cargo, exe) = (text(&r["args"]["cargoArgs"]), text(&r["args"]["executableArgs"]));
            let Some((file, byte)) = r["label"]
                .as_str()
                .filter(|l| l.starts_with("test "))
                .and_then(|_| texts.place(&r["location"]))
            else {
                continue;
            };
            if !exe.iter().any(|a| a == "--exact") || file.is_empty() {
                continue;
            }
            let Some(package) = cargo.iter().position(|a| a == "--package").and_then(|i| cargo.get(i + 1))
            else {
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

    fn shutdown(&mut self) {
        let _ = self.request("shutdown", Value::Null, Duration::from_secs(2));
        let _ = self.notify("exit", Value::Null);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs the daemon loop (invoked by `nodewise daemon --run`).
pub fn serve(project: &Project) -> Result<()> {
    let sock = sock_path(project);
    // If another daemon is already healthy on this socket, exit quietly.
    if sock.exists() && UnixStream::connect(&sock).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::create_dir_all(project.state_dir());
    let listener = UnixListener::bind(&sock).with_context(|| format!("binding {}", sock.display()))?;
    listener.set_nonblocking(true)?;
    let _ = std::fs::write(pid_path(project), std::process::id().to_string());
    let _ = std::fs::remove_file(project.state_dir().join("ra.starting"));

    let mut ra = match Server::start(project, &RUST) {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_file(&sock);
            let _ = std::fs::remove_file(pid_path(project));
            return Err(e);
        }
    };

    let idle_secs: u64 =
        std::env::var("NODEWISE_DAEMON_IDLE_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(300);
    let mut last_activity = Instant::now();
    let stop_flag = AtomicBool::new(false);

    while !stop_flag.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                handle_client(project, &mut ra, stream, &stop_flag, &mut last_activity);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if last_activity.elapsed() >= Duration::from_secs(idle_secs) {
                    break;
                }
                // Check if rust-analyzer died.
                if let Ok(Some(_)) = ra.child.try_wait() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }

    ra.shutdown();
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_file(pid_path(project));
    Ok(())
}

fn handle_client(
    project: &Project,
    ra: &mut Server,
    mut stream: UnixStream,
    stop_flag: &AtomicBool,
    last_activity: &mut Instant,
) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
        return;
    }
    // Work keeps it resident; a question about its state does not.
    if !matches!(serde_json::from_str::<Req>(&line), Ok(Req::Status)) {
        *last_activity = Instant::now();
    }
    let resp = match serde_json::from_str::<Req>(&line) {
        Err(e) => Resp { ok: false, error: Some(format!("bad request: {e}")), data: Value::Null },
        Ok(Req::Status) => Resp {
            ok: true,
            error: None,
            data: json!({
                "pid": std::process::id(),
                "ready": ra.is_ready(),
                "files": ra.opened.len(),
                "idle_secs": last_activity.elapsed().as_secs(),
                "root": project.root.to_string_lossy(),
            }),
        },
        Ok(Req::Stop) => {
            stop_flag.store(true, Ordering::Relaxed);
            Resp { ok: true, error: None, data: json!("stopping") }
        }
        Ok(Req::References { file, line, col }) => {
            match ra
                .wait_ready(Duration::from_secs(1))
                .and_then(|_| ra.sync_files(project))
                .and_then(|_| ra.query_references(&file, line, col))
            {
                Ok(occ) => Resp { ok: true, error: None, data: json!(occ) },
                Err(e) => Resp { ok: false, error: Some(format!("{e:#}")), data: Value::Null },
            }
        }
        Ok(Req::Definitions { queries }) => {
            match ra
                .wait_ready(Duration::from_secs(1))
                .and_then(|_| ra.sync_files(project))
                .and_then(|_| ra.query_definitions(&queries))
            {
                Ok(v) => Resp { ok: true, error: None, data: json!(v) },
                Err(e) => Resp { ok: false, error: Some(format!("{e:#}")), data: Value::Null },
            }
        }
        Ok(Req::Tests) => match ra
            .wait_ready(Duration::from_secs(1))
            .and_then(|_| ra.sync_files(project))
            .and_then(|_| ra.query_tests(project))
        {
            Ok(v) => Resp { ok: true, error: None, data: json!(v) },
            Err(e) => Resp { ok: false, error: Some(format!("{e:#}")), data: Value::Null },
        },
        Ok(Req::BatchReferences { queries }) => {
            match ra.wait_ready(Duration::from_secs(1)).and_then(|_| ra.sync_files(project)) {
                Err(e) => Resp { ok: false, error: Some(format!("{e:#}")), data: Value::Null },
                Ok(()) => {
                    let mut all = Vec::with_capacity(queries.len());
                    let mut err: Option<String> = None;
                    for (file, line, col) in queries {
                        match ra.query_references(&file, line, col) {
                            Ok(occ) => all.push(occ),
                            Err(e) => {
                                err = Some(format!("{e:#}"));
                                break;
                            }
                        }
                    }
                    match err {
                        Some(e) => Resp { ok: false, error: Some(e), data: Value::Null },
                        None => Resp { ok: true, error: None, data: json!(all) },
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
