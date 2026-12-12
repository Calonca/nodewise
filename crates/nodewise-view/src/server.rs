//! `nodewise web`: a small HTTP server (standard library only) for the viewer. Read only: it never
//! writes to a project. It binds to the loopback address unless told otherwise, answers only
//! requests addressed to that host (no DNS rebinding), and serves files only from inside a listed
//! project (pictures) or embedded in the program (the page).
//!
//! Routes: `/` and `/ui/*` (the page), `/api/projects`, `/api/txns`, `/api/txn`, `/api/events`
//! (server-sent events: records as they are written), `/api/model`, `/api/node`, `/api/picture`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::record::{self, Summary};

/// What the viewer reads of a project's model, through nodewise's own functions.
pub trait Source: Send + Sync + 'static {
    /// The whole project: modules, nodes, links, entry points, pictures, notes (JSON).
    fn model(&self, root: &Path) -> Result<Value>;
    /// One node: code, signature, contract, users, uses, pictures, notes (JSON).
    fn node(&self, root: &Path, id: &str) -> Result<Value>;
    /// The folders under the project whose PNG files the page may show (pictures).
    fn picture_dirs(&self, root: &Path) -> Vec<PathBuf>;
}

pub struct Options {
    pub host: IpAddr,
    pub port: u16,
    /// Projects to show besides the machine's list.
    pub projects: Vec<PathBuf>,
    /// A command (run with `sh -c`) that prints `folder<TAB>label` lines: the owner's spaces, such
    /// as a terminal multiplexer's sessions. Run at most once a minute, with a time limit; the page works without it.
    pub spaces: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Options { host: IpAddr::V4(Ipv4Addr::LOCALHOST), port: 7311, projects: vec![], spaces: None }
    }
}

const ASSETS: &[(&str, &str, &str)] = &[
    ("index.html", "text/html; charset=utf-8", include_str!("../ui/index.html")),
    ("style.css", "text/css; charset=utf-8", include_str!("../ui/style.css")),
    ("app.js", "text/javascript; charset=utf-8", include_str!("../ui/app.js")),
    ("util.js", "text/javascript; charset=utf-8", include_str!("../ui/util.js")),
    ("live.js", "text/javascript; charset=utf-8", include_str!("../ui/live.js")),
    ("project.js", "text/javascript; charset=utf-8", include_str!("../ui/project.js")),
    ("graph.js", "text/javascript; charset=utf-8", include_str!("../ui/graph.js")),
];

struct State {
    source: Box<dyn Source>,
    extra: Vec<PathBuf>,
    /// Record file -> (its time, its size, its summary): a record is read once while it stays.
    summaries: Mutex<HashMap<PathBuf, (SystemTime, u64, Summary)>>,
    port: u16,
    loopback: bool,
    spaces_cmd: Option<String>,
    /// The spaces as last read, and when.
    spaces: Mutex<Option<(Instant, Vec<(PathBuf, String)>)>>,
}

const SPACES_EVERY: Duration = Duration::from_secs(60);

/// The owner's spaces: the command's last answer, read again when a minute old.
fn spaces(st: &State) -> Vec<(PathBuf, String)> {
    let Some(cmd) = &st.spaces_cmd else { return vec![] };
    let mut cache = st.spaces.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, v)) = &*cache
        && at.elapsed() < SPACES_EVERY
    {
        return v.clone();
    }
    let fresh = run_spaces(cmd);
    let keep = match (fresh, cache.take()) {
        (Some(v), _) => v,
        (None, Some((_, old))) => old,
        (None, None) => vec![],
    };
    *cache = Some((Instant::now(), keep.clone()));
    keep
}

/// Runs the spaces command for at most 3 seconds; nothing when it fails.
fn run_spaces(cmd: &str) -> Option<Vec<(PathBuf, String)>> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let t = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let text = reader.join().ok()?;
                return status.success().then(|| crate::naming::parse_spaces(&text));
            }
            Ok(None) if t.elapsed() < Duration::from_secs(3) => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Serves until the process ends. `ready` is told the address once the socket is bound.
pub fn serve(opts: Options, source: Box<dyn Source>, ready: impl FnOnce(SocketAddr)) -> Result<()> {
    let listener = TcpListener::bind(SocketAddr::new(opts.host, opts.port))
        .map_err(|e| anyhow!("cannot listen on {}:{}: {e}", opts.host, opts.port))?;
    let addr = listener.local_addr()?;
    let state = Arc::new(State {
        source,
        extra: opts.projects.iter().filter_map(|p| p.canonicalize().ok()).collect(),
        summaries: Mutex::new(HashMap::new()),
        port: addr.port(),
        loopback: addr.ip().is_loopback(),
        spaces_cmd: opts.spaces.clone().filter(|c| !c.trim().is_empty()),
        spaces: Mutex::new(None),
    });
    ready(addr);
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let st = state.clone();
        std::thread::spawn(move || {
            let _ = handle(&st, stream);
        });
    }
    Ok(())
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    host: Option<String>,
}

fn read_request(stream: &mut TcpStream) -> Result<Request> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut r = BufReader::new(stream.take(16 * 1024));
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut host = None;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.trim().eq_ignore_ascii_case("host")
        {
            host = Some(v.trim().to_string());
        }
    }
    let (path, q) = target.split_once('?').unwrap_or((&target, ""));
    let query = q
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (decode(k), decode(v))
        })
        .collect();
    Ok(Request { method, path: decode(path), query, host })
}

/// Percent-decoding (`+` as a space in a query).
pub fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether a request's Host names this server as bound to the loopback address: a page on
/// another site that resolves its own name to 127.0.0.1 is refused.
pub fn host_allowed(host: Option<&str>, port: u16) -> bool {
    let Some(h) = host else { return false };
    let names = ["127.0.0.1", "localhost", "[::1]"];
    names.iter().any(|n| h == format!("{n}:{port}") || (port == 80 && h == *n))
}

fn send(stream: &mut TcpStream, status: &str, ctype: &str, body: &[u8]) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; connect-src 'self'\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    Ok(())
}

fn send_json(stream: &mut TcpStream, v: &Value) -> Result<()> {
    send(stream, "200 OK", "application/json", &serde_json::to_vec(v)?)
}

fn fail(stream: &mut TcpStream, status: &str, msg: &str) -> Result<()> {
    send(stream, status, "application/json", json!({"error": msg}).to_string().as_bytes())
}

fn handle(st: &State, mut stream: TcpStream) -> Result<()> {
    let req = read_request(&mut stream)?;
    if st.loopback && !host_allowed(req.host.as_deref(), st.port) {
        return fail(&mut stream, "403 Forbidden", "this server answers only to its own loopback address");
    }
    if req.method != "GET" {
        return fail(&mut stream, "405 Method Not Allowed", "read only: GET only");
    }
    let p = req.path.as_str();
    if p == "/" {
        return send(&mut stream, "200 OK", ASSETS[0].1, ASSETS[0].2.as_bytes());
    }
    if let Some(name) = p.strip_prefix("/ui/") {
        return match ASSETS.iter().find(|a| a.0 == name) {
            Some(a) => send(&mut stream, "200 OK", a.1, a.2.as_bytes()),
            None => fail(&mut stream, "404 Not Found", "no such file"),
        };
    }
    if p == "/api/events" {
        return events(st, stream);
    }
    let res = api(st, &req);
    match res {
        Ok(Reply::Json(v)) => send_json(&mut stream, &v),
        Ok(Reply::Bytes(ct, b)) => send(&mut stream, "200 OK", ct, &b),
        Err(ApiError::NotFound(m)) => fail(&mut stream, "404 Not Found", &m),
        Err(ApiError::Refused(m)) => fail(&mut stream, "403 Forbidden", &m),
        Err(ApiError::Other(e)) => fail(&mut stream, "500 Internal Server Error", &format!("{e:#}")),
    }
}

enum Reply {
    Json(Value),
    Bytes(&'static str, Vec<u8>),
}

enum ApiError {
    NotFound(String),
    Refused(String),
    Other(anyhow::Error),
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError::Other(e)
    }
}

/// Every project the viewer may show: the machine's list and those given, that still have nodewise.
/// A folder reached by two paths (`/home` and `/var/home`) is listed once.
fn projects(st: &State) -> Vec<(PathBuf, u64)> {
    let mut out: Vec<(PathBuf, u64)> = vec![];
    let mut ids: Vec<Option<(u64, u64)>> = vec![];
    let known = record::projects().into_iter().map(|p| (PathBuf::from(&p.root), p.last));
    for (root, last) in known.chain(st.extra.iter().map(|r| (r.clone(), 0))) {
        if !root.join("nodewise.toml").is_file() {
            continue;
        }
        let id = crate::naming::file_id(&root);
        if let Some(i) =
            out.iter().zip(&ids).position(|((r, _), rid)| *r == root || (id.is_some() && *rid == id))
        {
            out[i].1 = out[i].1.max(last);
            continue;
        }
        out.push((root, last));
        ids.push(id);
    }
    out
}

/// The project a request names, only if it is one of the listed ones.
fn project_of(st: &State, req: &Request) -> Result<PathBuf, ApiError> {
    let want = req.query.get("project").ok_or_else(|| ApiError::NotFound("no project given".into()))?;
    projects(st)
        .into_iter()
        .map(|(r, _)| r)
        .find(|r| r.to_string_lossy() == want.as_str())
        .ok_or_else(|| ApiError::Refused("not a listed project".into()))
}

/// A path given by a page, inside `root` (and under one of `dirs`), or nothing: no absolute
/// path, no `..`, and no link that leads out once resolved.
pub fn inside(root: &Path, dirs: &[PathBuf], rel: &str) -> Option<PathBuf> {
    let relp = Path::new(rel);
    if rel.is_empty() || relp.is_absolute() || relp.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let full = root.join(relp).canonicalize().ok()?;
    if !full.starts_with(&root) {
        return None;
    }
    let ok = dirs
        .iter()
        .filter_map(|d| d.canonicalize().ok())
        .any(|d| d.starts_with(&root) && full.starts_with(&d));
    ok.then_some(full)
}

fn summary(st: &State, path: &Path) -> Option<Summary> {
    let meta = std::fs::metadata(path).ok()?;
    let (mt, len) = (meta.modified().ok()?, meta.len());
    let mut cache = st.summaries.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((t, l, s)) = cache.get(path)
        && *t == mt
        && *l == len
    {
        return Some(s.clone());
    }
    let mut s = record::read(path)?.summary();
    // Named by the listed root it was read under (`<root>/.nodewise/records/<id>.json`), not by the
    // path the change was run from: the same folder may be reached by two paths.
    if let Some(root) = path.parent().and_then(Path::parent).and_then(Path::parent) {
        s.project = root.to_string_lossy().to_string();
    }
    cache.insert(path.to_path_buf(), (mt, len, s.clone()));
    Some(s)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() < 64 && id.bytes().all(|b| b.is_ascii_digit() || b == b'-')
}

fn api(st: &State, req: &Request) -> Result<Reply, ApiError> {
    match req.path.as_str() {
        "/api/projects" => {
            let sp = spaces(st);
            let list: Vec<Value> = projects(st)
                .iter()
                .map(|(root, last)| {
                    let recs = record::list(root);
                    let newest = recs.last().and_then(|p| summary(st, p)).map(|s| s.started).unwrap_or(*last);
                    let n = crate::naming::name_of(root);
                    let space = crate::naming::space_of(root, &sp);
                    json!({"root": root, "name": n.name, "repo": n.repo, "branch": n.branch, "sub": n.sub, "given": n.given,
                        "temporary": n.temporary, "space": space, "last": newest, "records": recs.len()})
                })
                .collect();
            Ok(Reply::Json(json!(list)))
        }
        "/api/txns" => {
            let only = req.query.get("project");
            let limit: usize = req.query.get("limit").and_then(|v| v.parse().ok()).unwrap_or(200).min(2000);
            let mut all: Vec<Summary> = vec![];
            for (root, _) in projects(st) {
                if only.is_some_and(|o| !o.is_empty() && *o != root.to_string_lossy()) {
                    continue;
                }
                let files = record::list(&root);
                for p in files.iter().rev().take(limit) {
                    if let Some(s) = summary(st, p) {
                        all.push(s);
                    }
                }
            }
            all.sort_by(|a, b| b.started.cmp(&a.started).then(b.id.cmp(&a.id)));
            all.truncate(limit);
            Ok(Reply::Json(serde_json::to_value(all).map_err(anyhow::Error::from)?))
        }
        "/api/txn" => {
            let root = project_of(st, req)?;
            let id = req.query.get("id").cloned().unwrap_or_default();
            if !valid_id(&id) {
                return Err(ApiError::Refused("not a record id".into()));
            }
            let r = record::read(&record::records_dir(&root).join(format!("{id}.json")))
                .ok_or_else(|| ApiError::NotFound("no such record".into()))?;
            let mut v = serde_json::to_value(&r).map_err(anyhow::Error::from)?;
            v["running_dead"] = json!(r.verdict.status == "running" && !record::alive(r.pid));
            v["project"] = json!(root);
            Ok(Reply::Json(v))
        }
        "/api/model" => {
            let root = project_of(st, req)?;
            Ok(Reply::Json(st.source.model(&root)?))
        }
        "/api/node" => {
            let root = project_of(st, req)?;
            let id = req.query.get("id").cloned().unwrap_or_default();
            st.source.node(&root, &id).map(Reply::Json).map_err(|e| ApiError::NotFound(format!("{e:#}")))
        }
        "/api/picture" => {
            let root = project_of(st, req)?;
            let rel = req.query.get("path").cloned().unwrap_or_default();
            if !rel.ends_with(".png") {
                return Err(ApiError::Refused("pictures only".into()));
            }
            let dirs = st.source.picture_dirs(&root);
            let path = inside(&root, &dirs, &rel)
                .ok_or_else(|| ApiError::Refused("not a picture of this project".into()))?;
            let bytes = std::fs::read(&path).map_err(|_| ApiError::NotFound("no such picture".into()))?;
            Ok(Reply::Bytes("image/png", bytes))
        }
        _ => Err(ApiError::NotFound("no such route".into())),
    }
}

/// Server-sent events: each record written or rewritten in any listed project, as its summary,
/// and the list of projects when it changes. The records' folders are looked at every 400 ms
/// (a folder listing each: cheap), so nothing needs a file watcher.
fn events(st: &State, mut stream: TcpStream) -> Result<()> {
    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nX-Accel-Buffering: no\r\nConnection: keep-alive\r\n\r\nretry: 2000\n\n")?;
    let mut seen: HashMap<PathBuf, (SystemTime, u64)> = HashMap::new();
    let mut roots: Vec<PathBuf> = vec![];
    let mut first = true;
    let mut ping = Instant::now();
    loop {
        let now: Vec<PathBuf> = projects(st).into_iter().map(|(r, _)| r).collect();
        if now != roots {
            if !first {
                stream.write_all(b"event: projects\ndata: {}\n\n")?;
            }
            roots = now;
        }
        for root in &roots {
            let dir = record::records_dir(root);
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().is_none_or(|x| x != "json")
                    || e.file_name().to_string_lossy().starts_with('.')
                {
                    continue;
                }
                let Ok(m) = e.metadata() else { continue };
                let key = (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len());
                if seen.get(&p) == Some(&key) {
                    continue;
                }
                seen.insert(p.clone(), key);
                if first {
                    continue;
                }
                if let Some(s) = summary(st, &p) {
                    let data = serde_json::to_string(&s)?;
                    stream.write_all(format!("event: txn\ndata: {data}\n\n").as_bytes())?;
                }
            }
        }
        first = false;
        if ping.elapsed() > Duration::from_secs(15) {
            stream.write_all(b": ping\n\n")?;
            ping = Instant::now();
        }
        stream.flush()?;
        std::thread::sleep(Duration::from_millis(400));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_to_loopback_by_default() {
        assert!(Options::default().host.is_loopback());
    }

    #[test]
    fn refuses_other_hosts() {
        assert!(host_allowed(Some("127.0.0.1:7311"), 7311));
        assert!(host_allowed(Some("localhost:7311"), 7311));
        assert!(!host_allowed(Some("evil.example:7311"), 7311));
        assert!(!host_allowed(Some("127.0.0.1:80"), 7311));
        assert!(!host_allowed(None, 7311));
    }

    #[test]
    fn decodes() {
        assert_eq!(decode("a%2Fb+c"), "a/b c");
        assert_eq!(decode("%2"), "%2");
        assert_eq!(decode("%zz"), "%zz");
    }

    #[test]
    fn refuses_paths_outside_the_project() {
        let base = std::env::temp_dir().join(format!("nodewise-view-inside-{}", std::process::id()));
        let root = base.join("proj");
        let pics = root.join("pictures");
        std::fs::create_dir_all(pics.join("a")).unwrap();
        std::fs::write(pics.join("a/x.png"), b"png").unwrap();
        std::fs::write(root.join("secret.png"), b"no").unwrap();
        std::fs::write(base.join("outside.png"), b"no").unwrap();
        std::os::unix::fs::symlink(base.join("outside.png"), pics.join("link.png")).unwrap();
        let dirs = vec![pics.clone()];
        assert!(inside(&root, &dirs, "pictures/a/x.png").is_some());
        assert!(inside(&root, &dirs, "secret.png").is_none(), "outside the picture folders");
        assert!(inside(&root, &dirs, "../outside.png").is_none());
        assert!(inside(&root, &dirs, "pictures/../../outside.png").is_none());
        assert!(inside(&root, &dirs, &base.join("outside.png").to_string_lossy()).is_none());
        assert!(inside(&root, &dirs, "pictures/link.png").is_none(), "a link that leads out");
        assert!(inside(&root, &[base.clone()], "../outside.png").is_none(), "a folder above the project");
        assert!(inside(&root, &dirs, "").is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    struct NoModel;
    impl Source for NoModel {
        fn model(&self, _: &Path) -> Result<Value> {
            Ok(json!({}))
        }
        fn node(&self, _: &Path, _: &str) -> Result<Value> {
            Ok(json!({}))
        }
        fn picture_dirs(&self, _: &Path) -> Vec<PathBuf> {
            vec![]
        }
    }

    #[test]
    fn refuses_projects_not_listed() {
        let base = std::env::temp_dir().join(format!("nodewise-view-listed-{}", std::process::id()));
        let (a, b) = (base.join("a"), base.join("b"));
        for d in [&a, &b] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("nodewise.toml"), "").unwrap();
        }
        // SAFETY: tests of this crate read no other variable while this runs.
        unsafe { std::env::set_var("XDG_STATE_HOME", base.join("state")) };
        let st = State {
            source: Box::new(NoModel),
            extra: vec![a.canonicalize().unwrap()],
            summaries: Mutex::new(HashMap::new()),
            port: 1,
            loopback: true,
            spaces_cmd: None,
            spaces: Mutex::new(None),
        };
        let ask = |project: &Path, path: &str| {
            let req = Request {
                method: "GET".into(),
                path: path.into(),
                query: [
                    ("project".to_string(), project.to_string_lossy().to_string()),
                    ("path".to_string(), "nodewise.toml".to_string()),
                ]
                .into(),
                host: None,
            };
            api(&st, &req)
        };
        assert!(matches!(ask(&a.canonicalize().unwrap(), "/api/model"), Ok(_)));
        assert!(matches!(ask(&b.canonicalize().unwrap(), "/api/model"), Err(ApiError::Refused(_))));
        assert!(matches!(ask(Path::new("/"), "/api/model"), Err(ApiError::Refused(_))));
        assert!(
            matches!(ask(&a.canonicalize().unwrap(), "/api/picture"), Err(ApiError::Refused(_))),
            "not a picture"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn record_ids_only() {
        assert!(valid_id("1796717560924-2319825"));
        assert!(!valid_id("../x"));
        assert!(!valid_id(""));
    }
}
