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
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use nodewise_core::config::Project;
use nodewise_core::db::hash_hex;

/// Short socket path under `/tmp` (avoids the 108-byte Unix socket path limit on deep worktrees).
pub fn sock_path(project: &Project) -> PathBuf {
    let key = hash_hex(project.root.to_string_lossy().as_bytes());
    PathBuf::from(format!("/tmp/nodewise-ra-{key}.sock"))
}

pub(crate) fn pid_path(project: &Project) -> PathBuf {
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

/// What the live daemon says of itself (non-blocking, <5 ms): None when none answers.
fn status_data(project: &Project) -> Option<Value> {
    if disabled() {
        return None;
    }
    let mut stream = UnixStream::connect(sock_path(project)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let mut line = serde_json::to_string(&Req::Status).ok()?;
    line.push('\n');
    stream.write_all(line.as_bytes()).ok()?;
    stream.flush().ok()?;
    let mut resp_line = String::new();
    BufReader::new(stream).read_line(&mut resp_line).ok()?;
    serde_json::from_str::<Resp>(&resp_line).ok().filter(|r| r.ok).map(|r| r.data)
}

/// What the live daemon says of itself, for `nodewise daemon --status --json` (null when none runs).
pub fn status_json(project: &Project) -> Value {
    status_data(project).unwrap_or(Value::Null)
}

/// Whether a live daemon is running AND rust-analyzer has finished loading (non-blocking, <5 ms).
pub fn is_ready(project: &Project) -> bool {
    status_data(project).is_some_and(|d| d["ready"].as_bool().unwrap_or(false))
}

/// Starts the background daemon if it is not already running (returns immediately, non-blocking).
pub fn ensure_running(project: &Project) {
    if disabled()
        || crate::ecma::is_js(project)
        || nodewise_core::db::read_only()
        || crate::index::change_running(project)
        || is_running(project)
        || crate::memory::resting(project).is_some()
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
pub(crate) fn ready_limit() -> Duration {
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
    let resting = || crate::memory::resting(project).filter(|_| !is_running(project));
    if let Some(why) = resting() {
        return Err(refused(&why));
    }
    let until = Instant::now() + ready_limit();
    let starting = project.state_dir().join("ra.starting");
    let started = Instant::now();
    let mut said = Duration::ZERO;
    loop {
        if is_ready(project) {
            return Ok(());
        }
        // Stopped for memory while this waited for it.
        if let Some(why) = resting() {
            return Err(refused(&why));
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
        // A line when the wait starts, then one every 15 s with what it says it is doing: a load can
        // take minutes.
        let waited = started.elapsed();
        if said.is_zero() {
            eprintln!("nodewise: waiting for rust-analyzer to load the project");
            said = Duration::from_millis(1);
        } else if waited >= said + Duration::from_secs(15) {
            let doing = status_data(project)
                .and_then(|d| {
                    let p: Vec<String> = serde_json::from_value(d["progress"].clone()).ok()?;
                    (!p.is_empty()).then(|| format!(": {}", p.join("; ")))
                })
                .unwrap_or_default();
            eprintln!("nodewise: rust-analyzer still loading the project ({} s){doing}", waited.as_secs());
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
pub(crate) fn tree_rss_kb(pid: u32) -> u64 {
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

/// A question to the resident rust-analyzer.
#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Req {
    Status,
    Stop,
    /// Where each name (file, line from 1, byte column) is used, its own place included.
    References {
        queries: Vec<(String, usize, usize)>,
    },
    /// Where what each place (file, byte) names is defined.
    Definitions {
        queries: Vec<(String, usize)>,
    },
    /// The tests in these files (None: in every file).
    Tests {
        files: Option<Vec<String>>,
    },
    /// The errors it finds in these files.
    Errors {
        files: Vec<String>,
    },
    /// `req`, asked with these files' texts in place of those on disk (as they were before a change).
    WithTexts {
        texts: Vec<(String, String)>,
        req: Box<Req>,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Resp {
    pub(crate) ok: bool,
    #[serde(default)]
    pub(crate) error: Option<String>,
    #[serde(default)]
    pub(crate) data: Value,
}

fn rpc(project: &Project, req: &Req, timeout_secs: u64) -> Result<Value> {
    rpc_within(project, req, Duration::from_secs(timeout_secs))
}

/// [`rpc`] for at most `limit`: the question is dropped after it (the daemon sees its client gone).
fn rpc_within(project: &Project, req: &Req, limit: Duration) -> Result<Value> {
    let mut stream = connect(project)?;
    stream.set_read_timeout(Some(limit))?;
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
        Ok(v) => {
            let progress: Vec<String> = serde_json::from_value(v["progress"].clone()).unwrap_or_default();
            format!(
                "daemon: running (pid {}, ready={}, busy={}, idle={}s){}\n  asked: {} references, {} definitions, {} test lists; {} answered from the {} kept",
                v["pid"].as_u64().unwrap_or(0),
                v["ready"].as_bool().unwrap_or(false),
                v["busy"].as_u64().unwrap_or(0),
                v["idle_secs"].as_u64().unwrap_or(0),
                if progress.is_empty() { String::new() } else { format!(": {}", progress.join("; ")) },
                v["asked"]["references"].as_u64().unwrap_or(0),
                v["asked"]["definitions"].as_u64().unwrap_or(0),
                v["asked"]["runnables"].as_u64().unwrap_or(0),
                v["asked"]["cached"].as_u64().unwrap_or(0),
                v["cached"].as_u64().unwrap_or(0),
            )
        }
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

/// A place rust-analyzer found a name: the file, and the name's first byte and the byte after it.
pub type Occurrence = (String, usize, usize);

/// How long a question may take: a part of a minute for each name asked about, after a load.
fn question_secs(n: usize) -> u64 {
    ready_limit().as_secs() + 120 + n as u64
}

/// Where each name (file, line from 1, byte column) is used, its own place included.
pub fn references(project: &Project, queries: &[(String, usize, usize)]) -> Result<Vec<Vec<Occurrence>>> {
    if queries.is_empty() {
        return Ok(vec![]);
    }
    let req = Req::References { queries: queries.to_vec() };
    let data = crate::timing::part("lsp", || rpc(project, &req, question_secs(queries.len())))?;
    Ok(serde_json::from_value(data)?)
}

/// [`references`], given up after `limit` (none then): for an answer that is of use only at once.
pub fn references_within(
    project: &Project,
    queries: &[(String, usize, usize)],
    limit: Duration,
) -> Option<Vec<Vec<Occurrence>>> {
    if queries.is_empty() {
        return Some(vec![]);
    }
    let req = Req::References { queries: queries.to_vec() };
    let data = crate::timing::part("lsp", || rpc_within(project, &req, limit)).ok()?;
    serde_json::from_value(data).ok()
}

/// Where the name at one place is used: [`references`] for one name.
pub fn references_at(project: &Project, file: &str, line: usize, col: usize) -> Result<Vec<Occurrence>> {
    Ok(references(project, &[(file.to_string(), line, col)])?.pop().unwrap_or_default())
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

/// The tests rust-analyzer finds in these files.
pub fn tests(project: &Project, files: &[String]) -> Result<Vec<FoundTest>> {
    if files.is_empty() {
        return Ok(vec![]);
    }
    let req = Req::Tests { files: Some(files.to_vec()) };
    Ok(serde_json::from_value(crate::timing::part("lsp", || {
        rpc(project, &req, question_secs(files.len()))
    })?)?)
}

/// An error rust-analyzer finds: it does not know all the compiler does.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FoundError {
    pub file: String,
    /// From 1.
    pub line: usize,
    /// `E0308`.
    pub code: String,
    pub message: String,
}

/// The errors rust-analyzer finds in these files, given up after `limit`.
pub fn errors(project: &Project, files: &[String], limit: Duration) -> Result<Vec<FoundError>> {
    if files.is_empty() {
        return Ok(vec![]);
    }
    let req = Req::Errors { files: files.to_vec() };
    Ok(serde_json::from_value(crate::timing::part("lsp", || rpc_within(project, &req, limit))?)?)
}

/// Where what each place (file, byte) names is defined; a file outside the project is an empty
/// path. No place: nothing rust-analyzer can tell.
pub fn definitions(project: &Project, queries: Vec<(String, usize)>) -> Result<Vec<Vec<(String, usize)>>> {
    if queries.is_empty() {
        return Ok(vec![]);
    }
    let n = queries.len();
    let req = Req::Definitions { queries };
    Ok(serde_json::from_value(crate::timing::part("lsp", || rpc(project, &req, question_secs(n)))?)?)
}

/// [`references`] and [`definitions`] asked of the files as `texts` has them (as they were before a
/// change) instead of as they are on disk; the server has them as on disk again after.
pub fn references_in(
    project: &Project,
    texts: &[(String, String)],
    queries: &[(String, usize, usize)],
) -> Result<Vec<Vec<Occurrence>>> {
    if queries.is_empty() {
        return Ok(vec![]);
    }
    let req = Req::WithTexts {
        texts: texts.to_vec(),
        req: Box::new(Req::References { queries: queries.to_vec() }),
    };
    Ok(serde_json::from_value(crate::timing::part("lsp", || {
        rpc(project, &req, question_secs(queries.len()))
    })?)?)
}

/// [`definitions`] of the files as `texts` has them: see [`references_in`].
pub fn definitions_in(
    project: &Project,
    texts: &[(String, String)],
    queries: Vec<(String, usize)>,
) -> Result<Vec<Vec<(String, usize)>>> {
    if queries.is_empty() {
        return Ok(vec![]);
    }
    let n = queries.len();
    let req = Req::WithTexts { texts: texts.to_vec(), req: Box::new(Req::Definitions { queries }) };
    Ok(serde_json::from_value(crate::timing::part("lsp", || rpc(project, &req, question_secs(n)))?)?)
}

// ---------------------------------------------------------------------------------------------
// Daemon server process (`nodewise daemon --run`).

#[derive(Default)]
struct LspState {
    /// Since when it says it is quiescent (has loaded the project); None while it loads.
    quiet_since: Option<Instant>,
    /// What it says it is doing (`$/progress`): its title and last message, by token.
    progress: std::collections::BTreeMap<String, (String, String)>,
    pending: HashMap<u64, Value>,
    closed: bool,
}

impl LspState {
    fn ready(&self) -> bool {
        self.quiet_since.is_some_and(|t| t.elapsed() >= SETTLE)
    }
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

pub(crate) fn rust_files(project: &Project) -> Vec<String> {
    crate::index::source_files(project).map(|v| v.into_iter().map(|f| f.rel).collect()).unwrap_or_default()
}

fn rust_init() -> Value {
    json!({
        "checkOnSave": false,
        "cargo": { "buildScripts": { "enable": true } },
        "procMacro": { "enable": true },
        // Like an IDE that opened no file yet: what a question needs is read when it is asked, not the
        // whole workspace and its dependencies first.
        "cachePriming": { "enable": false }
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
    let srv = Server::start(project, lang)?;
    srv.wait_ready(Duration::from_secs(120), &|| false)?;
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

pub(crate) fn file_uri(path: &Path) -> String {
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
pub(crate) struct Texts {
    roots: [PathBuf; 2],
    read: HashMap<String, (String, Vec<usize>)>,
}

impl Texts {
    pub(crate) fn new(root: &Path) -> Self {
        Texts {
            roots: [root.to_path_buf(), std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())],
            read: HashMap::new(),
        }
    }

    pub(crate) fn get(&mut self, rel: &str) -> &(String, Vec<usize>) {
        let root = &self.roots[0];
        self.read.entry(rel.to_string()).or_insert_with(|| {
            let text = std::fs::read_to_string(root.join(rel)).unwrap_or_default();
            let starts = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
            (text, starts)
        })
    }

    /// Line and UTF-16 column of a byte.
    pub(crate) fn position(&mut self, rel: &str, byte: usize) -> (usize, usize) {
        let (text, starts) = self.get(rel);
        let line = starts.partition_point(|&s| s <= byte).saturating_sub(1);
        (line, byte_col_to_utf16(&text[starts[line]..], byte - starts[line]))
    }

    /// The file and byte of a `Location` or a `LocationLink`; an empty path outside the project.
    pub(crate) fn place(&mut self, v: &Value) -> Option<(String, usize)> {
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

/// A server's file: its hash as the server last read it, and its version once opened.
#[derive(Default)]
struct Files {
    hashes: HashMap<String, String>,
    opened: HashMap<String, i32>,
    /// Its time and size when it was last read, once the time was old enough that a later write shows.
    stats: HashMap<String, (SystemTime, u64)>,
}

/// How old a file's time must be for the same time to mean the same text.
const STAT_AGE: Duration = Duration::from_secs(2);

/// What changed when the server was given the files as they are: each file with its text now (None:
/// gone).
pub(crate) type Synced = Vec<(String, Option<String>)>;

/// How long rust-analyzer must stay quiescent before it counts as loaded: it says it is quiescent for
/// a moment between reading the workspace and building its build scripts.
const SETTLE: Duration = Duration::from_secs(2);

pub(crate) struct Server {
    lang: &'static Lang,
    child: Mutex<Child>,
    stdin: Arc<Mutex<ChildStdin>>,
    state: Arc<(Mutex<LspState>, Condvar)>,
    next_id: AtomicU64,
    pub(crate) root: PathBuf,
    /// The files as the server has them; held while they are given to it, so that a request
    /// never sees a file half given.
    files: Mutex<Files>,
}

impl Server {
    pub(crate) fn start(project: &Project, lang: &'static Lang) -> Result<Self> {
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
        let state = Arc::new((Mutex::new(LspState::default()), Condvar::new()));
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
                    let (lock, cv) = &*reader_state;
                    let Ok(mut st) = lock.lock() else { continue };
                    match method {
                        "experimental/serverStatus" => {
                            if let Some(q) = msg["params"]["quiescent"].as_bool() {
                                st.quiet_since =
                                    if q { st.quiet_since.or(Some(Instant::now())) } else { None };
                            }
                        }
                        "$/progress" => {
                            let token = msg["params"]["token"].to_string();
                            let v = &msg["params"]["value"];
                            match v["kind"].as_str() {
                                Some("end") => {
                                    st.progress.remove(&token);
                                }
                                Some(kind) => {
                                    let e = st.progress.entry(token).or_default();
                                    if kind == "begin" {
                                        e.0 = v["title"].as_str().unwrap_or("").to_string();
                                    }
                                    let mut said = v["message"].as_str().unwrap_or("").to_string();
                                    if let Some(p) = v["percentage"].as_u64() {
                                        said = format!("{said} {p}%").trim().to_string();
                                    }
                                    e.1 = said;
                                }
                                None => {}
                            }
                        }
                        _ => {}
                    }
                    cv.notify_all();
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
        let mut files = Files::default();
        if !lang.open_all {
            for rel in (lang.files)(project) {
                if let Ok(bytes) = std::fs::read(project.root.join(&rel)) {
                    files.hashes.insert(rel, hash_hex(&bytes));
                }
            }
        }
        let srv = Server {
            lang,
            child: Mutex::new(child),
            stdin,
            state,
            next_id: AtomicU64::new(1),
            root: project.root.clone(),
            files: Mutex::new(files),
        };
        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": file_uri(&project.root),
            "capabilities": {
                "window": { "workDoneProgress": true },
                "workspace": { "didChangeWatchedFiles": { "dynamicRegistration": false } },
                // Errors are asked for, not sent after every change.
                "textDocument": { "diagnostic": {} },
                "experimental": { "serverStatusNotification": true }
            },
            "initializationOptions": (lang.init_options)()
        });
        let _ = srv.request("initialize", init_params, Duration::from_secs(30))?;
        srv.notify("initialized", json!({}))?;
        if lang.ready == Ready::Initialized {
            let (lock, cv) = &*srv.state;
            if let Ok(mut st) = lock.lock() {
                st.quiet_since = Some(Instant::now() - SETTLE);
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

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let mut answers = self.request_many(vec![(method, params)], timeout)?;
        Ok(answers.pop().unwrap_or(Value::Null))
    }

    /// Sends every request at once, then waits for all the answers (in order).
    fn request_many(&self, reqs: Vec<(&str, Value)>, timeout: Duration) -> Result<Vec<Value>> {
        let first = self.next_id.fetch_add(reqs.len() as u64, Ordering::Relaxed);
        for (k, (m, p)) in reqs.iter().enumerate() {
            self.send(&json!({"jsonrpc": "2.0", "id": first + k as u64, "method": m, "params": p}))?;
        }
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + timeout;
        let mut out = vec![Value::Null; reqs.len()];
        let mut ids: Vec<u64> = (0..reqs.len()).map(|k| first + k as u64).collect();
        let mut left = reqs.len();
        let mut st = lock.lock().map_err(|_| anyhow!("state lock poisoned"))?;
        while left > 0 {
            let mut again = vec![];
            for (k, slot) in out.iter_mut().enumerate() {
                if let Some(msg) = st.pending.remove(&ids[k]) {
                    if let Some(err) = msg.get("error") {
                        // Content modified, cancelled by the server: asked again until the deadline.
                        let dropped = matches!(err["code"].as_i64(), Some(-32801 | -32802));
                        if !dropped || Instant::now() >= deadline {
                            bail!("{} error: {err}", self.lang.name);
                        }
                        again.push(k);
                        continue;
                    }
                    *slot = msg.get("result").cloned().unwrap_or(Value::Null);
                    left -= 1;
                }
            }
            if !again.is_empty() {
                drop(st);
                std::thread::sleep(Duration::from_millis(100));
                for k in again {
                    ids[k] = self.next_id.fetch_add(1, Ordering::Relaxed);
                    let (m, p) = &reqs[k];
                    self.send(&json!({"jsonrpc": "2.0", "id": ids[k], "method": m, "params": p}))?;
                }
                st = lock.lock().map_err(|_| anyhow!("state lock poisoned"))?;
                continue;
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

    /// Whether it has loaded the project: quiescent, and so for [`SETTLE`].
    pub(crate) fn is_ready(&self) -> bool {
        let (lock, _) = &*self.state;
        lock.lock().map(|s| s.ready()).unwrap_or(false)
    }

    /// What it says it is doing while it loads (`Building build-artifacts 12/40`), each once.
    pub(crate) fn progress(&self) -> Vec<String> {
        let (lock, _) = &*self.state;
        let Ok(st) = lock.lock() else { return vec![] };
        let mut out: Vec<String> = st
            .progress
            .values()
            .map(|(t, m)| if m.is_empty() { t.clone() } else { format!("{t} {m}") })
            .filter(|s| !s.trim().is_empty())
            .collect();
        out.dedup();
        out
    }

    /// Waits until it has loaded the project, for at most `timeout`, or until `cancel` says to stop.
    pub(crate) fn wait_ready(&self, timeout: Duration, cancel: &dyn Fn() -> bool) -> Result<()> {
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + timeout;
        let mut st = lock.lock().map_err(|_| anyhow!("state lock poisoned"))?;
        while !st.ready() {
            if st.closed {
                bail!("{} exited while loading", self.lang.name);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("{} did not finish loading the project within {}s", self.lang.name, timeout.as_secs());
            }
            drop(st);
            if cancel() {
                bail!("cancelled");
            }
            st = lock.lock().map_err(|_| anyhow!("state lock poisoned"))?;
            let (guard, _) = cv
                .wait_timeout(st, left.min(Duration::from_millis(250)))
                .map_err(|_| anyhow!("condvar poisoned"))?;
            st = guard;
        }
        Ok(())
    }

    /// Gives it every added, changed or removed file, and says which changed and how.
    pub(crate) fn sync_files(&self, project: &Project) -> Result<Synced> {
        let mut fs = self.files.lock().map_err(|_| anyhow!("files lock poisoned"))?;
        let files: Vec<String> = (self.lang.files)(project)
            .into_iter()
            .filter(|f| self.lang.endings.iter().any(|e| f.ends_with(e)))
            .collect();
        let mut current: BTreeSet<String> = BTreeSet::new();
        let mut watched_changes: Vec<Value> = vec![];
        let mut synced: Synced = vec![];
        for rel in files.iter().cloned() {
            current.insert(rel.clone());
            let abs = project.root.join(&rel);
            let stat = std::fs::metadata(&abs).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
            if stat.is_some() && fs.stats.get(&rel) == stat.as_ref() && fs.hashes.contains_key(&rel) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&abs) else { continue };
            match stat {
                Some(s) if s.0.elapsed().is_ok_and(|age| age >= STAT_AGE) => fs.stats.insert(rel.clone(), s),
                _ => fs.stats.remove(&rel),
            };
            let h = hash_hex(&bytes);
            if fs.hashes.get(&rel).is_some_and(|old| *old == h) {
                continue;
            }
            let is_new = !fs.hashes.contains_key(&rel);
            fs.hashes.insert(rel.clone(), h);
            let text = String::from_utf8_lossy(&bytes).into_owned();
            synced.push((rel.clone(), Some(text.clone())));
            if is_new {
                watched_changes.push(json!({ "uri": file_uri(&abs), "type": 1 }));
            }
            self.give(&mut fs, &rel, text)?;
        }
        let gone: Vec<String> = fs.hashes.keys().filter(|k| !current.contains(*k)).cloned().collect();
        for g in gone {
            let uri = file_uri(&project.root.join(&g));
            if fs.opened.remove(&g).is_some() {
                let _ = self.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri } }));
            }
            watched_changes.push(json!({ "uri": uri, "type": 3 }));
            fs.hashes.remove(&g);
            fs.stats.remove(&g);
            synced.push((g, None));
        }
        if !watched_changes.is_empty() {
            let _ = self.notify("workspace/didChangeWatchedFiles", json!({ "changes": watched_changes }));
        }
        Ok(synced)
    }

    /// Gives it a file's text (opened the first time).
    fn give(&self, fs: &mut Files, rel: &str, text: String) -> Result<()> {
        let uri = file_uri(&self.root.join(rel));
        if let Some(&ver) = fs.opened.get(rel) {
            self.notify(
                "textDocument/didChange",
                json!({"textDocument": { "uri": uri, "version": ver + 1 }, "contentChanges": [{ "text": text }]}),
            )?;
            fs.opened.insert(rel.to_string(), ver + 1);
        } else {
            self.notify(
                "textDocument/didOpen",
                json!({"textDocument": { "uri": uri, "languageId": self.lang.language_id, "version": 1, "text": text }}),
            )?;
            fs.opened.insert(rel.to_string(), 1);
        }
        Ok(())
    }

    /// Runs `ask` with some files as `texts` gives them instead of as they are on disk (what a change
    /// replaced), then gives the server the files as they are again. No other request sees those
    /// texts: the files are held meanwhile.
    pub(crate) fn with_texts<T>(
        &self,
        texts: &[(String, String)],
        ask: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let mut fs = self.files.lock().map_err(|_| anyhow!("files lock poisoned"))?;
        for (rel, text) in texts {
            self.give(&mut fs, rel, text.clone())?;
        }
        let out = ask();
        for (rel, _) in texts {
            let now = std::fs::read(self.root.join(rel)).map(|b| String::from_utf8_lossy(&b).into_owned());
            match now {
                Ok(t) => self.give(&mut fs, rel, t)?,
                // Not on disk now: the server is told it is gone.
                Err(_) => {
                    if fs.opened.remove(rel).is_some() {
                        let uri = file_uri(&self.root.join(rel));
                        let _ =
                            self.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri } }));
                    }
                }
            }
        }
        out
    }

    /// The answers to many requests, in order, a part at a time: an error is an error, after a retry
    /// of those it dropped as the files changed. Stops when `cancel` says so, and tells the server.
    pub(crate) fn ask(&self, reqs: &[(&str, Value)], cancel: &dyn Fn() -> bool) -> Result<Vec<Value>> {
        let mut out = vec![];
        for part in reqs.chunks(64) {
            let mut got: Vec<Option<Value>> = vec![None; part.len()];
            for _ in 0..20 {
                let todo: Vec<usize> = (0..part.len()).filter(|&i| got[i].is_none()).collect();
                if todo.is_empty() {
                    break;
                }
                if cancel() {
                    bail!("cancelled");
                }
                let first = self.next_id.fetch_add(todo.len() as u64, Ordering::Relaxed);
                for (k, &i) in todo.iter().enumerate() {
                    self.send(
                        &json!({"jsonrpc": "2.0", "id": first + k as u64, "method": part[i].0, "params": part[i].1}),
                    )?;
                }
                let deadline = Instant::now() + Duration::from_secs(120);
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
                        st = cv
                            .wait_timeout(st, left.min(Duration::from_millis(250)))
                            .map_err(|_| anyhow!("condvar poisoned"))?
                            .0;
                        if !st.pending.contains_key(&id) {
                            drop(st);
                            if cancel() {
                                // The server stops working on what is left of this part.
                                for kk in k..todo.len() {
                                    let _ = self.notify("$/cancelRequest", json!({"id": first + kk as u64}));
                                }
                                if let Ok(mut s) = lock.lock() {
                                    for kk in 0..todo.len() {
                                        s.pending.remove(&(first + kk as u64));
                                    }
                                }
                                bail!("cancelled");
                            }
                            st = lock.lock().map_err(|_| anyhow!("state lock poisoned"))?;
                        }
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

    pub(crate) fn pid(&self) -> u32 {
        self.child.lock().map(|c| c.id()).unwrap_or(0)
    }

    /// Ends it at once, with what it started asked nothing more.
    pub(crate) fn kill(&self) {
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Whether the server is still running.
    pub(crate) fn alive(&self) -> bool {
        self.child.lock().map(|mut c| matches!(c.try_wait(), Ok(None))).unwrap_or(false)
    }

    pub(crate) fn shutdown(&self) {
        let _ = self.request("shutdown", Value::Null, Duration::from_secs(2));
        let _ = self.notify("exit", Value::Null);
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
