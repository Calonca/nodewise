//! Builds the database from the committed files, keeps it current when files change by hand, and
//! imports the language server's links.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};

use nodewise_core::config::Project;
use nodewise_core::db::HELD_DB;
use nodewise_core::db::READ_ONLY;
use nodewise_core::db::read_only;
use nodewise_core::db::{DB_VERSION, Db, FileInfo, Kind, Link, LinkKind, Node, hash_hex};
use nodewise_core::log;
use nodewise_core::rust::{self, FileRead, RefKind};

/// A Rust source file of the project and where it sits.
#[derive(Debug, Clone)]
pub struct SourceFile {
    pub rel: String,
    pub krate: String,
    pub module: String,
}

/// The crates of the project (folders with a `Cargo.toml` holding a `[package]`) and their files: the
/// crates' own, then their integration tests'.
pub fn source_files(project: &Project) -> Result<Vec<SourceFile>> {
    let mut out = vec![];
    let mut tests = vec![];
    for entry in walkdir::WalkDir::new(&project.root).sort_by_file_name().into_iter().filter_entry(|e| {
        let rel = e.path().strip_prefix(&project.root).unwrap_or(e.path());
        rel.as_os_str().is_empty() || !project.is_excluded(rel)
    }) {
        let entry = entry?;
        if entry.file_name() != "Cargo.toml" {
            continue;
        }
        let text = std::fs::read_to_string(entry.path())?;
        let Ok(value) = text.parse::<toml::Table>() else { continue };
        let Some(name) = value.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str()) else {
            continue;
        };
        let crate_dir = entry.path().parent().unwrap();
        let krate = name.replace('-', "_");
        let src = crate_dir.join("src");
        for f in walkdir::WalkDir::new(&src).sort_by_file_name() {
            let f = f?;
            if f.path().extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let rel_in_src = f.path().strip_prefix(&src)?.to_string_lossy().replace('\\', "/");
            // A program-only crate's `main.rs` is its root; beside a `lib.rs` it is another crate.
            let module = if rel_in_src == "main.rs" && !src.join("lib.rs").is_file() {
                String::new()
            } else {
                module_of(&rel_in_src)
            };
            let rel = f.path().strip_prefix(&project.root)?.to_string_lossy().into_owned();
            if project.is_excluded(Path::new(&rel)) {
                continue;
            }
            out.push(SourceFile { rel, krate: krate.clone(), module });
        }
        for f in integration_tests(&crate_dir.join("tests")) {
            let module = format!(
                "tests::{}",
                module_of(&f.strip_prefix(crate_dir.join("tests"))?.to_string_lossy().replace('\\', "/"))
                    .trim_end_matches("::main")
            );
            let rel = f.strip_prefix(&project.root)?.to_string_lossy().into_owned();
            if !project.is_excluded(Path::new(&rel)) {
                tests.push(SourceFile { rel, krate: krate.clone(), module });
            }
        }
    }
    out.append(&mut tests);
    Ok(out)
}

/// The files of a `tests/` folder that cargo compiles: each `x.rs` and `x/main.rs`, and the modules
/// they declare. Others there are what the tests read (broken code among it).
fn integration_tests(dir: &Path) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    // A file, and the folder its modules are in.
    let mut todo: Vec<(PathBuf, PathBuf)> = entries
        .filter_map(|p| match p.is_dir() {
            true => Some((p.join("main.rs"), p)),
            false => p.extension().is_some_and(|x| x == "rs").then(|| (p, dir.to_path_buf())),
        })
        .collect();
    while let Some((file, folder)) = todo.pop() {
        let Ok(src) = std::fs::read_to_string(&file) else { continue };
        if !out.insert(file) {
            continue;
        }
        for line in src.lines() {
            let line = line.trim_start().trim_start_matches("pub(crate) ").trim_start_matches("pub ");
            let Some(name) = line.strip_prefix("mod ").and_then(|r| r.split_once(';')).map(|(n, _)| n.trim())
            else {
                continue;
            };
            let own = folder.join(name);
            todo.push((folder.join(format!("{name}.rs")), own.clone()));
            todo.push((own.join("mod.rs"), own));
        }
    }
    out
}

/// `lib.rs` → ``, `parser.rs` → `parser`, `a/mod.rs` → `a`, `a/b.rs` → `a::b`, `main.rs` → `main`.
fn module_of(rel_in_src: &str) -> String {
    let no_ext = rel_in_src.trim_end_matches(".rs");
    if no_ext == "lib" {
        return String::new();
    }
    no_ext.trim_end_matches("/mod").replace('/', "::")
}

pub fn db_path(project: &Project) -> PathBuf {
    project.state_dir().join("db.bin")
}

/// The database, current with the files on disk. Files changed since the last run (by a person's
/// hand edit, or anything else) are read again and logged.
pub fn open(project: &Project) -> Result<Db> {
    // Another process is changing the project: a read never writes beside it.
    if change_running(project) {
        return open_read(project);
    }
    open_after(project, "changed outside nodewise")
}

/// The index as the files are now, read-only: it never writes in `.nodewise/` (no `db.bin`, parse
/// cache, shared record or log line) and never starts rust-analyzer or the TypeScript server.
/// For viewers, and for any read made while a change runs.
pub fn open_read(project: &Project) -> Result<Db> {
    READ_ONLY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let db = open_after(project, "changed outside nodewise");
    READ_ONLY.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    db
}

/// The marker a running change leaves: its process id.
pub fn change_marker(project: &Project) -> PathBuf {
    project.state_dir().join("change.pid")
}

/// Whether another process is changing the project now.
pub fn change_running(project: &Project) -> bool {
    std::fs::read_to_string(change_marker(project))
        .ok()
        .and_then(|p| p.trim().parse::<u32>().ok())
        // The change itself and what it started (its link refresh) are not reads beside it.
        .is_some_and(|pid| {
            pid != std::process::id()
                && pid != std::os::unix::process::parent_id()
                && Path::new(&format!("/proc/{pid}")).exists()
        })
}

/// The database, current with the files; files found changed are logged with `why`.
pub fn open_after(project: &Project, why: &str) -> Result<Db> {
    // JavaScript: from its files, stored while none changed (links from the TypeScript server).
    let mut db = if crate::ecma::is_js(project) {
        crate::timing::part("index", || crate::ecma::build_stored(project))?
    } else {
        crate::timing::part("index", || open_after_inner(project, why))?
    };
    db.root = project.root.to_string_lossy().to_string();
    if crate::store::sidecar(project) {
        crate::timing::part("contracts", || crate::store::attach(project, &mut db));
    }
    Ok(db)
}

/// Where a background run of the language server leaves its links, with the file hashes it read.
pub fn scip_file(project: &Project) -> PathBuf {
    project.state_dir().join("scip.json")
}

/// The index with rust-analyzer's links for every file as it is now ([`exact`]): for what answers who
/// uses what.
pub fn open_exact(project: &Project) -> Result<Db> {
    let mut db = open(project)?;
    exact(project, &mut db)?;
    Ok(db)
}

/// How far from the nodes a command points at it asks who uses what: who uses them, and who uses
/// those, to `up` levels; what they use, and what that uses, to `down` levels (`ALL`: as far as it goes).
#[derive(Clone, Copy, Debug)]
pub struct Around {
    pub up: usize,
    pub down: usize,
}

impl Around {
    pub const ALL: usize = usize::MAX;
    /// Who uses the nodes, and what they use: one level each way.
    pub const NEAR: Around = Around { up: 1, down: 1 };
}

/// Puts in `db.links` rust-analyzer's links around `ids` as far as `around` says, for the files as they
/// are now, asked of the project's resident rust-analyzer about those nodes only (and level by level about
/// their users or what they use): what answers who uses what for some nodes. The links of other nodes
/// are then not all there: a command reads only those it asked for. The error ([`crate::lsp::refused`])
/// when rust-analyzer does not answer.
pub fn exact_around(project: &Project, db: &mut Db, ids: &BTreeSet<String>, around: Around) -> Result<()> {
    if db.js || (db.scip_ran && db.scip_stale.is_empty()) {
        return Ok(());
    }
    if ids.is_empty() {
        db.links = Default::default();
        return Ok(());
    }
    if crate::lsp::disabled() {
        // No resident one: one `rust-analyzer scip` run gives all the links.
        return exact(project, db);
    }
    crate::lsp::require(project)?;
    let index: HashMap<&str, usize> = db.nodes.iter().enumerate().map(|(i, n)| (n.id.as_str(), i)).collect();
    let start: BTreeSet<usize> = ids.iter().filter_map(|id| index.get(id.as_str()).copied()).collect();
    let mut links: BTreeSet<Link> = BTreeSet::new();
    for (levels, up) in [(around.up, true), (around.down, false)] {
        let mut asked: BTreeSet<usize> = BTreeSet::new();
        let mut next: BTreeSet<usize> = start.clone();
        let mut level = 0;
        while level < levels && !next.is_empty() {
            let now: Vec<usize> = next.iter().copied().filter(|i| asked.insert(*i)).collect();
            let found = if up {
                crate::links::dependants(project, db, &now, crate::links::Texts::Disk)?
            } else {
                crate::links::dependencies(project, db, &now, crate::links::Texts::Disk)?
            };
            next = found
                .iter()
                .filter_map(|l| index.get(if up { l.from.as_str() } else { l.to.as_str() }).copied())
                .filter(|i| !asked.contains(i))
                .collect();
            links.extend(found);
            level += 1;
        }
    }
    db.links = Arc::new(links.into_iter().collect());
    Ok(())
}

/// A node and the methods it overrides, up the chain: who uses those may reach it.
pub fn with_bases(db: &Db, n: &Node) -> Vec<String> {
    let mut out = vec![n.id.clone()];
    let mut cur = n;
    for _ in 0..32 {
        let Some(b) = db.overridden(cur) else { break };
        out.push(b.id.clone());
        cur = b;
    }
    out
}

/// `db` when its links are all rust-analyzer's (or the TypeScript server's), else a copy with
/// rust-analyzer's links around `ids` ([`exact_around`]).
pub fn around<'a>(
    project: &Project,
    db: &'a Db,
    ids: &[String],
    a: Around,
) -> Result<std::borrow::Cow<'a, Db>> {
    if db.js || (db.scip_ran && db.scip_stale.is_empty()) {
        return Ok(std::borrow::Cow::Borrowed(db));
    }
    let mut d = db.clone();
    exact_around(project, &mut d, &ids.iter().cloned().collect(), a)?;
    Ok(std::borrow::Cow::Owned(d))
}

/// Brings the index's links up to rust-analyzer's answer for every file as it is now, from the project's
/// resident rust-analyzer: who uses every node, so only for what needs all of them (`nodewise unused`);
/// a command about some nodes asks about those ([`exact_around`]). From the resident rust-analyzer, which follows the changed files: waited for while it loads, and never a second
/// rust-analyzer beside it (`rust-analyzer scip` only when the resident one is turned off). The error
/// ([`crate::lsp::refused`]) when rust-analyzer does not answer: the links are then never taken from names.
pub fn exact(project: &Project, db: &mut Db) -> Result<()> {
    if db.js || (db.scip_ran && db.scip_stale.is_empty()) {
        return Ok(());
    }
    // A run of `rust-analyzer scip` an earlier nodewise left in the background: a second rust-analyzer
    // beside the resident one, stopped and never waited for.
    crate::warm::stop_background_scip(project);
    take_scip(project, db)?;
    if db.scip_ran && db.scip_stale.is_empty() {
        return Ok(());
    }
    if crate::lsp::disabled() {
        // The resident one is turned off (`NODEWISE_NO_DAEMON`, nodewise's own unit tests): one run
        // of `rust-analyzer scip` is then the only rust-analyzer.
        scip_now(project, db)?;
        db.merge_links();
        return db.save(&db_path(project));
    }
    crate::lsp::require(project)?;
    if !db.scip_ran {
        // No links from rust-analyzer yet: every file is asked about.
        db.scip_links = Default::default();
        db.scip_stale = db.files.iter().map(|f| f.path.clone()).collect();
    }
    crate::links::refresh_stale_links(project, db)
}

/// Runs `rust-analyzer scip` now and takes its links into `db` (kept where a background run keeps
/// its links too, so a later reload does not take an older run's links over these).
fn scip_now(project: &Project, db: &mut Db) -> Result<()> {
    let links = run_scip(project, db).map_err(|e| crate::lsp::refused(&format!("{e:#}")))?;
    let hashes: BTreeMap<String, String> =
        db.files.iter().map(|f| (f.path.clone(), f.hash.clone())).collect();
    let stamp = format!("{:?}", std::time::SystemTime::now());
    let tmp = scip_file(project).with_extension("json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec(&serde_json::json!({"stamp": stamp, "hashes": hashes, "links": links}))?,
    )?;
    std::fs::rename(&tmp, scip_file(project))?;
    db.scip_stamp = stamp;
    db.scip_hashes = hashes;
    db.scip_links = links.into();
    db.scip_stale.clear();
    db.scip_ran = true;
    Ok(())
}

/// Takes in the links of a finished background run: for the files that are as it read them.
fn take_scip(project: &Project, db: &mut Db) -> Result<bool> {
    let Ok(bytes) = std::fs::read(scip_file(project)) else { return Ok(false) };
    let v: serde_json::Value = serde_json::from_slice(&bytes)?;
    let stamp = v["stamp"].as_str().unwrap_or("").to_string();
    let hashes: BTreeMap<String, String> = serde_json::from_value(v["hashes"].clone()).unwrap_or_default();
    if stamp == db.scip_stamp {
        if db.scip_hashes.is_empty() && !hashes.is_empty() {
            db.scip_hashes = hashes;
            db.scip_stale = db
                .files
                .iter()
                .filter(|f| db.scip_hashes.get(&f.path) != Some(&f.hash))
                .map(|f| f.path.clone())
                .collect();
            db.merge_links();
            return Ok(true);
        }
        return Ok(false);
    }
    let links: Vec<Link> = serde_json::from_value(v["links"].clone())?;
    db.scip_links = links.into();
    db.scip_ran = true;
    db.scip_stamp = stamp;
    db.scip_hashes = hashes;
    db.scip_stale = db
        .files
        .iter()
        .filter(|f| db.scip_hashes.get(&f.path) != Some(&f.hash))
        .map(|f| f.path.clone())
        .collect();
    db.merge_links();
    Ok(true)
}

fn open_after_inner(project: &Project, why: &str) -> Result<Db> {
    let path = db_path(project);
    let files = source_files(project)?;
    let Some(mut db) = Db::load(&path)? else {
        // From syntax alone (well under a second); rust-analyzer's links come in when a command
        // needs them ([`exact`]).
        return build(project, &files, false);
    };
    let mut changed = vec![];
    let known: HashMap<&str, &str> = db.files.iter().map(|f| (f.path.as_str(), f.hash.as_str())).collect();
    let hashes = in_parallel(&files, |f| Ok(hash_hex(&std::fs::read(project.root.join(&f.rel))?)))?;
    for (f, hash) in files.iter().zip(&hashes) {
        if known.get(f.rel.as_str()) != Some(&hash.as_str()) {
            changed.push(f.rel.clone());
        }
    }
    let there: BTreeSet<&str> = files.iter().map(|f| f.rel.as_str()).collect();
    let gone: Vec<String> =
        db.files.iter().filter(|k| !there.contains(k.path.as_str())).map(|k| k.path.clone()).collect();
    if changed.is_empty() && gone.is_empty() {
        // The manifests and build scripts are read each time: they are few and small.
        let scip = take_scip(project, &mut db)?;
        if refresh_file_nodes(project, &mut db) || scip {
            db.save(&path)?;
        }
        return Ok(db);
    }
    if gone.is_empty() && patch(project, &mut db, &files, &changed)? {
        db.save(&path)?;
        for f in &changed {
            log::record(project, "reread", serde_json::json!({"file": f, "why": why}))?;
        }
        return Ok(db);
    }
    let scip_ran = db.scip_ran;
    let scip_links = std::mem::take(&mut db.scip_links);
    let scip_stamp = std::mem::take(&mut db.scip_stamp);
    let mut scip_hashes = std::mem::take(&mut db.scip_hashes);
    if scip_ran && scip_hashes.is_empty() {
        if let Ok(bytes) = std::fs::read(scip_file(project))
            && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
        {
            scip_hashes = serde_json::from_value(v["hashes"].clone()).unwrap_or_default();
        }
    }
    let mut stale = std::mem::take(&mut db.scip_stale);
    let mut fresh = build_names(project, &files)?;
    fresh.scip_ran = scip_ran;
    fresh.scip_links = scip_links;
    fresh.scip_stamp = scip_stamp;
    fresh.scip_hashes = scip_hashes;
    if !fresh.scip_hashes.is_empty() {
        fresh.scip_stale = fresh
            .files
            .iter()
            .filter(|f| fresh.scip_hashes.get(&f.path) != Some(&f.hash))
            .map(|f| f.path.clone())
            .collect();
    } else {
        stale.extend(changed.iter().cloned());
        fresh.scip_stale = stale;
    }
    fresh.merge_links();
    take_scip(project, &mut fresh)?;
    fresh.save(&path)?;
    for f in changed.iter().chain(&gone) {
        log::record(project, "reread", serde_json::json!({"file": f, "why": why}))?;
    }
    Ok(fresh)
}

/// Reads only the changed files again and puts what they hold in the index in place of what they held: when
/// each still has the same nodes (by id, name, kind, order and visibility) and gives the project the same
/// modules and re-exports, so that no name written elsewhere can mean another node than before. False,
/// and nothing done, when one does not (or no rust-analyzer answer is kept to be merged: `scip_ran`).
fn patch(project: &Project, db: &mut Db, files: &[SourceFile], changed: &[String]) -> Result<bool> {
    if db.scip_ran || changed.len() > 64 {
        return Ok(false);
    }
    let mut places: HashMap<&str, Vec<usize>> = changed.iter().map(|f| (f.as_str(), vec![])).collect();
    for (i, n) in db.nodes.iter().enumerate() {
        if let Some(v) = places.get_mut(n.file.as_str()) {
            v.push(i);
        }
    }
    let of = |i: usize| -> &Node { &db.nodes[i] };
    let same = |a: &Node, b: &Node| {
        a.id == b.id
            && a.name == b.name
            && a.kind == b.kind
            && a.public == b.public
            && a.owner == b.owner
            && a.trait_impl == b.trait_impl
    };
    let mut reads: Vec<(SourceFile, Arc<FileRead>)> = vec![];
    let mut hashes = vec![];
    for rel in changed {
        let (Some(f), Some(at)) =
            (files.iter().find(|f| &f.rel == rel), db.files.iter().position(|f| &f.path == rel))
        else {
            return Ok(false);
        };
        let bytes = std::fs::read(project.root.join(rel)).with_context(|| rel.clone())?;
        let hash = hash_hex(&bytes);
        let src = String::from_utf8(bytes).with_context(|| format!("{rel} is not UTF-8"))?;
        let read = rust::read_file(&src, rel, &f.krate, &f.module, &project.rules);
        let was = &places[rel.as_str()];
        let info = &db.files[at];
        if info.krate != f.krate
            || info.module != f.module
            || info.gives != gives(&read)
            || was.len() != read.nodes.len()
            || !was.iter().zip(&read.nodes).all(|(&i, n)| same(of(i), n))
        {
            return Ok(false);
        }
        hashes.push((at, hash));
        reads.push((f.clone(), Arc::new(read)));
    }
    let places: Vec<Vec<usize>> = changed.iter().map(|f| places[f.as_str()].clone()).collect();
    let nodes = Arc::make_mut(&mut db.nodes);
    for (was, (_, read)) in places.iter().zip(&reads) {
        for (&i, n) in was.iter().zip(&read.nodes) {
            nodes[i] = n.clone();
        }
    }
    for (at, hash) in hashes {
        db.files[at].hash = hash;
    }
    let paths: BTreeSet<&str> = changed.iter().map(String::as_str).collect();
    db.orphans.retain(|(_, f, _)| !paths.contains(f.as_str()));
    for (f, read) in &reads {
        db.orphans.extend(read.orphans.iter().map(|(name, line)| (name.clone(), f.rel.clone(), *line)));
    }
    let ids: BTreeSet<&str> = reads.iter().flat_map(|(_, r)| r.nodes.iter().map(|n| n.id.as_str())).collect();
    let mut links: Vec<Link> =
        db.name_links.iter().filter(|l| !ids.contains(l.from.as_str())).cloned().collect();
    links.extend(resolve_names(&db.nodes, &reads));
    links.sort();
    links.dedup();
    db.name_links = Arc::new(links);
    db.scip_stale.extend(changed.iter().cloned());
    db.merge_links();
    refresh_file_nodes(project, db);
    Ok(true)
}

/// [`FileInfo::gives`] of a file.
fn gives(read: &FileRead) -> String {
    hash_hex(format!("{:?}{:?}{:?}", read.roots, read.reexports, read.mods).as_bytes())
}

/// `one` of each file, in their order: the files shared out between the processors.
fn in_parallel<T: Send>(
    files: &[SourceFile],
    one: impl Fn(&SourceFile) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8).min(files.len());
    if threads < 2 {
        return files.iter().map(one).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut done: Vec<(usize, Result<T>)> = std::thread::scope(|s| {
        let work: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut out = vec![];
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(f) = files.get(i) else { return out };
                        out.push((i, one(f)));
                    }
                })
            })
            .collect();
        work.into_iter().flat_map(|w| w.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect()
    });
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, r)| r).collect()
}

const PARSE_CACHE_VERSION: u32 = 7;

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct ParseCache {
    version: u32,
    rules_hash: String,
    files: HashMap<String, CachedFile>,
}

static HELD_CACHE: std::sync::Mutex<Option<(PathBuf, ParseCache)>> = std::sync::Mutex::new(None);

/// The change committed: what it held is written, once.
pub fn flush_held() {
    let db = HELD_DB.lock().ok().and_then(|mut h| h.take());
    if let Some((path, db)) = db {
        let _ = crate::timing::part("index write", || db.save(&path));
    }
    let cache = HELD_CACHE.lock().ok().and_then(|mut h| h.take());
    if let Some((path, cache)) = cache {
        crate::timing::part("index write", || write_parse_cache(&path, &cache));
    }
}

/// The change was undone: what it held goes.
pub fn drop_held() {
    if let Ok(mut h) = HELD_DB.lock() {
        *h = None;
    }
    if let Ok(mut h) = HELD_CACHE.lock() {
        *h = None;
    }
}

fn write_parse_cache(path: &Path, cache: &ParseCache) {
    if read_only() {
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    if let Ok(bytes) = postcard::to_stdvec(cache)
        && std::fs::write(&tmp, bytes).is_ok()
    {
        let _ = std::fs::rename(&tmp, path);
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedFile {
    hash: String,
    krate: String,
    module: String,
    read: Arc<FileRead>,
}

fn parse_cache_path(project: &Project) -> PathBuf {
    project.state_dir().join("parse-cache.bin")
}

fn rules_parse_hash(project: &Project) -> String {
    let text = format!("{:?}{:?}", project.rules.ui.component_returns, project.rules.ui.component_attributes);
    hash_hex(text.as_bytes())
}

/// Each file's hash, and what it holds when the cache does not have it as it is.
fn read_changed(
    project: &Project,
    files: &[SourceFile],
    cache: &ParseCache,
) -> Result<Vec<(String, Option<FileRead>)>> {
    in_parallel(files, |f| {
        let bytes = std::fs::read(project.root.join(&f.rel)).with_context(|| f.rel.clone())?;
        let hash = hash_hex(&bytes);
        let known = cache
            .files
            .get(&f.rel)
            .is_some_and(|c| c.hash == hash && c.krate == f.krate && c.module == f.module);
        if known {
            return Ok((hash, None));
        }
        let src = String::from_utf8(bytes).with_context(|| format!("{} is not UTF-8", f.rel))?;
        Ok((hash, Some(rust::read_file(&src, &f.rel, &f.krate, &f.module, &project.rules))))
    })
}

/// Reads files incrementally with tree-sitter (reusing cached parses for unchanged files), links
/// from names; not saved to db.bin.
fn build_names(project: &Project, files: &[SourceFile]) -> Result<Db> {
    let rhash = rules_parse_hash(project);
    let cache_path = parse_cache_path(project);
    let held =
        HELD_CACHE.lock().ok().and_then(|mut h| h.take()).filter(|(p, _)| *p == cache_path).map(|(_, c)| c);
    let mut cache: ParseCache = held
        .or_else(|| std::fs::read(&cache_path).ok().and_then(|b| postcard::from_bytes::<ParseCache>(&b).ok()))
        .filter(|c| c.version == PARSE_CACHE_VERSION && c.rules_hash == rhash)
        .unwrap_or_else(|| ParseCache {
            version: PARSE_CACHE_VERSION,
            rules_hash: rhash.clone(),
            files: HashMap::new(),
        });

    let mut db = Db { version: DB_VERSION, ..Default::default() };
    let mut nodes: Vec<Node> = vec![];
    let mut reads: Vec<(SourceFile, Arc<FileRead>)> = Vec::with_capacity(files.len());
    let keep: BTreeSet<&str> = files.iter().map(|f| f.rel.as_str()).collect();
    let fresh = read_changed(project, files, &cache)?;
    let mut dirty = false;
    for (f, (hash, read)) in files.iter().zip(fresh) {
        let read = match read {
            None => cache.files[&f.rel].read.clone(),
            Some(r) => {
                let r = Arc::new(r);
                cache.files.insert(
                    f.rel.clone(),
                    CachedFile {
                        hash: hash.clone(),
                        krate: f.krate.clone(),
                        module: f.module.clone(),
                        read: r.clone(),
                    },
                );
                dirty = true;
                r
            }
        };
        db.files.push(FileInfo {
            path: f.rel.clone(),
            krate: f.krate.clone(),
            module: f.module.clone(),
            hash,
            gives: gives(&read),
        });
        nodes.extend(read.nodes.iter().cloned());
        db.roots.extend(read.roots.iter().cloned());
        db.orphans.extend(read.orphans.iter().map(|(name, line)| (name.clone(), f.rel.clone(), *line)));
        reads.push((f.clone(), read));
    }
    db.nodes = Arc::new(nodes);
    let before = cache.files.len();
    cache.files.retain(|k, _| keep.contains(k.as_str()));
    if cache.files.len() != before {
        dirty = true;
    }
    db.name_links = Arc::new(resolve_names(&db.nodes, &reads));
    crate::exports::set(&mut db, &reads);
    // A change running: kept in memory for its next operation, written when it commits.
    if crate::journal::is_open() {
        if let Ok(mut h) = HELD_CACHE.lock() {
            *h = Some((cache_path, cache));
        }
    } else if dirty {
        write_parse_cache(&cache_path, &cache);
    }
    Arc::make_mut(&mut db.nodes).extend(build_file_nodes(project));
    db.merge_links();
    Ok(db)
}

/// `nodewise index`: every file read again with tree-sitter at once, the links rust-analyzer gave kept
/// for the files that are as it read them; the rest come in when a command needs them ([`exact`]).
pub fn index_now(project: &Project) -> Result<Db> {
    let files = source_files(project)?;
    let mut db = build_names(project, &files)?;
    take_scip(project, &mut db)?;
    db.save(&db_path(project))?;
    Ok(db)
}

/// Reads every file (reusing cached parses for unchanged files). With `scip`, also takes rust-analyzer's
/// links for every file ([`exact`]), and fails when it does not answer.
pub fn build(project: &Project, files: &[SourceFile], scip: bool) -> Result<Db> {
    let mut db = build_names(project, files)?;
    if scip {
        exact(project, &mut db)?;
    }
    db.merge_links();
    db.save(&db_path(project))?;
    Ok(db)
}

/// The workspace's and each crate's Cargo.toml, and each crate's build script: nodes of their
/// own kind, each a whole file, named by its path (`crates/app/build.rs`).
pub fn build_file_nodes(project: &Project) -> Vec<nodewise_core::db::Node> {
    let mut out = vec![];
    let walk = walkdir::WalkDir::new(&project.root).sort_by_file_name().into_iter().filter_entry(|e| {
        let rel = e.path().strip_prefix(&project.root).unwrap_or(e.path());
        rel.as_os_str().is_empty() || !project.is_excluded(rel)
    });
    for entry in walk.flatten() {
        if entry.file_name() != "Cargo.toml" {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        let Ok(value) = text.parse::<toml::Table>() else { continue };
        let package = value.get("package");
        let krate = package
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
            .map(|n| n.replace('-', "_"))
            // A manifest with no package (a workspace's): a name no crate can have.
            .unwrap_or_else(|| {
                if value.contains_key("workspace") { "(workspace)".to_string() } else { String::new() }
            });
        out.push(file_node(project, entry.path(), &text, nodewise_core::db::Kind::Manifest, &krate));
        if package.is_some() {
            let build = package.and_then(|p| p.get("build")).and_then(|b| b.as_str()).unwrap_or("build.rs");
            let b = entry.path().parent().unwrap_or(&project.root).join(build);
            if let Ok(code) = std::fs::read_to_string(&b) {
                out.push(file_node(project, &b, &code, nodewise_core::db::Kind::BuildScript, &krate));
            }
        }
    }
    out
}

/// A node that is a whole file.
fn file_node(
    project: &Project,
    path: &Path,
    text: &str,
    kind: nodewise_core::db::Kind,
    krate: &str,
) -> nodewise_core::db::Node {
    let rel = path.strip_prefix(&project.root).unwrap_or(path).to_string_lossy().replace('\\', "/");
    let whole = nodewise_core::db::Span {
        start_line: 1,
        end_line: text.lines().count().max(1),
        start_byte: 0,
        end_byte: text.len(),
    };
    nodewise_core::db::Node {
        id: rel.clone(),
        name: rel.clone(),
        kind,
        krate: krate.to_string(),
        module: String::new(),
        file: rel.clone(),
        span: whole.clone(),
        body: whole,
        name_at: (1, 0),
        signature: format!("{} {rel}", kind.as_str()),
        params: vec![],
        returns: None,
        owner: None,
        trait_impl: None,
        public: true,
        fingerprint: hash_hex(text.as_bytes()),
        shape_fingerprint: String::new(),
        contract: None,
        members: vec![],
        doc: String::new(),
    }
}

/// Puts the file nodes as the files are now; whether they changed.
fn refresh_file_nodes(project: &Project, db: &mut Db) -> bool {
    let is_file = |k: nodewise_core::db::Kind| {
        matches!(k, nodewise_core::db::Kind::Manifest | nodewise_core::db::Kind::BuildScript)
    };
    let now = build_file_nodes(project);
    let key = |ns: Vec<&nodewise_core::db::Node>| {
        ns.iter().map(|n| format!("{}={}", n.id, n.fingerprint)).collect::<Vec<_>>()
    };
    if key(db.nodes.iter().filter(|n| is_file(n.kind)).collect()) == key(now.iter().collect()) {
        return false;
    }
    let nodes = Arc::make_mut(&mut db.nodes);
    nodes.retain(|n| !is_file(n.kind));
    nodes.extend(now);
    true
}

/// The tree-sitter name resolver: links from the names each body uses, resolved through the
/// file's `use` lines, its module, its crate and then the project.
fn resolve_names(nodes: &[Node], reads: &[(SourceFile, Arc<FileRead>)]) -> Vec<Link> {
    let by_id: HashMap<&str, &Node> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut by_name: HashMap<&str, Vec<&Node>> = HashMap::new();
    let mut non_methods: HashMap<&str, Vec<&Node>> = HashMap::new();
    let mut methods_by_short: HashMap<&str, Vec<&Node>> = HashMap::new();
    for n in nodes {
        by_name.entry(n.name.as_str()).or_default().push(n);
        if n.kind == Kind::Method {
            if let Some((_, short)) = n.name.rsplit_once('.') {
                methods_by_short.entry(short).or_default().push(n);
            }
        } else {
            non_methods.entry(n.name.as_str()).or_default().push(n);
        }
    }
    let unique = |cands: Vec<&Node>| -> Option<String> { (cands.len() == 1).then(|| cands[0].id.clone()) };
    let mut out: BTreeSet<Link> = BTreeSet::new();
    for (f, read) in reads {
        let imported: BTreeSet<&str> =
            read.imports.values().filter_map(|p| p.first()).map(String::as_str).collect();
        let is_test = |f: &str, m: &str| rust::is_integration_test(f, m);
        // An integration test is named only in itself and what it is a module of.
        let seen = |n: &Node| {
            !is_test(&n.file, &n.module)
                || is_test(&f.rel, &f.module)
                    && n.krate == f.krate
                    && (n.module == f.module
                        || n.module.starts_with(&format!("{}::", f.module))
                        || read.mods.iter().any(|(_, name, _)| n.module.split("::").any(|s| s == name)))
        };
        let has_local_glob = read
            .globs
            .iter()
            .any(|g| matches!(g.first().map(String::as_str), Some("super" | "crate" | "self")));
        let free = |name: &str| -> Option<String> {
            let cands: Vec<&Node> = non_methods.get(name)?.iter().copied().filter(|n| seen(n)).collect();
            // Same module, then an import, then the same crate, then anywhere.
            if let Some(n) = cands.iter().find(|n| n.krate == f.krate && n.module == f.module) {
                return Some(n.id.clone());
            }
            if let Some(path) = read.imports.get(name) {
                let first = path.first().map(String::as_str).unwrap_or("");
                let krate = match first {
                    "crate" | "self" | "super" => f.krate.as_str(),
                    other => other,
                };
                let in_crate: Vec<&Node> = cands.iter().copied().filter(|n| n.krate == krate).collect();
                if let Some(id) = unique(in_crate) {
                    return Some(id);
                }
            }
            if has_local_glob {
                let in_crate: Vec<&Node> = cands.iter().copied().filter(|n| n.krate == f.krate).collect();
                if let Some(id) = unique(in_crate) {
                    return Some(id);
                }
            }
            let in_crate: Vec<&Node> = cands.iter().copied().filter(|n| n.krate == f.krate).collect();
            if let Some(id) = unique(in_crate) {
                return Some(id);
            }
            // Another crate of the project, when the file imports from it.
            let elsewhere: Vec<&Node> =
                cands.iter().copied().filter(|n| imported.contains(n.krate.as_str())).collect();
            unique(elsewhere)
        };
        for r in &read.refs {
            let Some(from) = by_id.get(r.from.as_str()) else {
                continue;
            };
            let target: Option<String> = match &r.what {
                RefKind::Name(n) | RefKind::Type(n) => free(n),
                RefKind::Method(m) => methods_by_short
                    .get(m.as_str())
                    .and_then(|v| unique(v.iter().copied().filter(|n| seen(n)).collect())),
                RefKind::Path(segs) => {
                    let n = segs.len();
                    if n < 2 {
                        segs.first().and_then(|s| free(s))
                    } else {
                        let (q, last) = (&segs[n - 2], &segs[n - 1]);
                        let owner =
                            if q == "Self" { from.owner.clone().unwrap_or_default() } else { q.clone() };
                        let method = format!("{owner}.{last}");
                        if let Some(v) = by_name.get(method.as_str()) {
                            unique(v.iter().copied().filter(|n| seen(n)).collect()).or_else(|| free(&owner))
                        } else if let Some(t) = free(&owner) {
                            // `Type::Variant`: the type is used.
                            Some(t)
                        } else if owner.starts_with(char::is_uppercase) {
                            // `Iterator::map`, `String::from`: a type outside the project, not a free
                            // function of that name.
                            None
                        } else {
                            // `a::b::f`: an `f` in a module that path ends with (`crate::f`,
                            // `self::f`, `super::f` in this crate); never one elsewhere (`std::fs::rename`).
                            let in_module: Vec<&Node> = by_name
                                .get(last.as_str())
                                .map(|v| {
                                    v.iter()
                                        .copied()
                                        .filter(|n| n.kind != Kind::Method && seen(n))
                                        .filter(|n| match q.as_str() {
                                            "crate" => n.krate == f.krate && n.module.is_empty(),
                                            "self" => n.krate == f.krate && n.module == f.module,
                                            "super" => {
                                                n.krate == f.krate
                                                    && f.module.rsplit_once("::").map_or("", |(p, _)| p)
                                                        == n.module
                                            }
                                            m => {
                                                n.module.rsplit("::").next() == Some(m)
                                                    || (n.module.is_empty() && n.krate == m)
                                            }
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            unique(in_module)
                        }
                    }
                }
            };
            if let Some(to) = target
                && to != from.id
                && let Some(t) = by_id.get(to.as_str())
            {
                let kind = match t.kind {
                    Kind::Function | Kind::Method | Kind::Component | Kind::Test => LinkKind::Calls,
                    Kind::Type | Kind::Constant | Kind::Manifest | Kind::BuildScript | Kind::Macro => {
                        LinkKind::Uses
                    }
                };
                out.insert(Link { from: from.id.clone(), to, kind });
            }
        }
    }
    out.into_iter().collect()
}

/// The Cargo workspace roots of the project (a folder whose Cargo.toml has [workspace], or a lone
/// crate): one language server run each, `index-<i>.scip` in this order.
pub fn scip_roots(project: &Project, db: &Db) -> BTreeSet<PathBuf> {
    let mut roots: BTreeSet<PathBuf> = BTreeSet::new();
    for f in &db.files {
        let mut at = project.root.join(&f.path);
        let mut found = None;
        while let Some(p) = at.parent() {
            let toml = p.join("Cargo.toml");
            if toml.is_file() {
                let text = std::fs::read_to_string(&toml).unwrap_or_default();
                if text.contains("[workspace]") {
                    found = Some(p.to_path_buf());
                    break;
                }
                if found.is_none() {
                    found = Some(p.to_path_buf());
                }
            }
            if p == project.root {
                break;
            }
            at = p.to_path_buf();
        }
        if let Some(r) = found {
            roots.insert(r);
        }
    }
    roots
}

/// Every place rust-analyzer sees `n`'s symbol: (file, start byte, end byte).
pub fn symbol_occurrences(project: &Project, n: &Node) -> Result<Vec<(String, usize, usize)>> {
    symbol_occurrences_at(project, &n.file, n.name_at.0, n.name_at.1, &n.name)
}

/// Every place the item named at `file`:`line`:`col` is written, as the project's rust-analyzer sees
/// the files now: the error ([`crate::lsp::refused`]) when it cannot be asked.
pub fn symbol_occurrences_at(
    project: &Project,
    file: &str,
    line: usize,
    col: usize,
    what: &str,
) -> Result<Vec<(String, usize, usize)>> {
    crate::lsp::require(project)?;
    let occ = crate::lsp::references_at(project, file, line, col)
        .map_err(|e| crate::lsp::refused(&format!("{e:#}")))?;
    if occ.is_empty() {
        anyhow::bail!("rust-analyzer has no symbol at {what}'s name ({file}:{line})");
    }
    Ok(occ)
}

/// The `rust-analyzer` to use: `NODEWISE_RUST_ANALYZER`, or the one on the PATH.
pub fn rust_analyzer() -> String {
    std::env::var("NODEWISE_RUST_ANALYZER").unwrap_or_else(|_| "rust-analyzer".into())
}

/// Runs `rust-analyzer scip` on every workspace of the project and turns its references into links.
fn run_scip(project: &Project, db: &Db) -> Result<Vec<Link>> {
    crate::timing::part("scip", || run_scip_inner(project, db))
}

fn run_scip_inner(project: &Project, db: &Db) -> Result<Vec<Link>> {
    use protobuf::Message;
    let t0 = Instant::now();
    let dir = project.state_dir();
    std::fs::create_dir_all(&dir)?;
    let roots = scip_roots(project, db);
    nodewise_core::builddir::before(project, "scip");
    let mut links: BTreeSet<Link> = BTreeSet::new();
    for (i, root) in roots.iter().enumerate() {
        let out = dir.join(format!("index-{i}.scip"));
        // The language server builds the build scripts too: into the shared target folder.
        // Through the queue, as a big request: the language server builds and holds the project.
        let queue = crate::work::queue_of(project);
        let root_s = root.to_string_lossy().to_string();
        let out_s = out.to_string_lossy().to_string();
        // Its messages go to a log, whose end the error quotes.
        let log_path = dir.join(format!("scip-{i}.log"));
        let run = || -> Result<std::process::ExitStatus> {
            let log_file = std::fs::File::create(&log_path)?;
            crate::work::queued(
                &queue,
                true,
                &rust_analyzer(),
                &["scip", &root_s, "--output", &out_s, "--exclude-vendored-libraries"],
            )
            .envs(project.build_env_for("scip"))
            .stdout(log_file.try_clone()?)
            .stderr(log_file)
            .status()
            .with_context(|| format!("starting {}", rust_analyzer()))
        };
        let mut status = run()?;
        // 75: the machine's queue stopped it. rust-analyzer loads the project quietly first, then
        // needs its memory at once; when several run together the queue can lower its cap during
        // the quiet part. Once more: its build scripts are built now, so the quiet part is short.
        if status.code() == Some(75) {
            status = run()?;
        }
        if !status.success() {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            let tail: Vec<&str> = log.lines().filter(|l| !l.trim().is_empty()).collect();
            let tail = tail[tail.len().saturating_sub(6)..].join("\n  ");
            anyhow::bail!(
                "rust-analyzer scip failed on {} ({status}); the end of {}:\n  {tail}",
                root.display(),
                log_path.display()
            );
        }
        let index = scip::types::Index::parse_from_bytes(&std::fs::read(&out)?)?;
        let rel_root = root.strip_prefix(&project.root).unwrap_or(Path::new("")).to_path_buf();
        links.extend(scip_links(db, &index, &rel_root));
    }
    log::record(
        project,
        "scip",
        serde_json::json!({"ms": t0.elapsed().as_millis() as u64, "links": links.len()}),
    )?;
    Ok(links.into_iter().collect())
}

fn scip_links(db: &Db, index: &scip::types::Index, rel_root: &Path) -> Vec<Link> {
    // Where each node's name is defined → the node.
    let mut at_name: HashMap<(String, usize, usize), &Node> = HashMap::new();
    for n in db.nodes.iter() {
        at_name.insert((n.file.clone(), n.name_at.0, n.name_at.1), n);
    }
    let mut symbol_node: HashMap<&str, &Node> = HashMap::new();
    let path_of =
        |doc: &scip::types::Document| rel_root.join(&doc.relative_path).to_string_lossy().into_owned();
    for doc in &index.documents {
        let file = path_of(doc);
        for occ in &doc.occurrences {
            if occ.symbol_roles & 1 == 1 && occ.range.len() >= 2 {
                let key = (file.clone(), occ.range[0] as usize + 1, occ.range[1] as usize);
                if let Some(n) = at_name.get(&key) {
                    symbol_node.insert(occ.symbol.as_str(), n);
                }
            }
        }
    }
    let mut by_file: BTreeMap<&str, Vec<&Node>> = BTreeMap::new();
    for n in db.nodes.iter() {
        by_file.entry(n.file.as_str()).or_default().push(n);
    }
    let mut out = vec![];
    for doc in &index.documents {
        let file = path_of(doc);
        let Some(here) = by_file.get(file.as_str()) else { continue };
        for occ in &doc.occurrences {
            if occ.symbol_roles & 1 == 1 || occ.range.is_empty() {
                continue;
            }
            let Some(to) = symbol_node.get(occ.symbol.as_str()) else { continue };
            let line = occ.range[0] as usize + 1;
            // The innermost node around the reference.
            let from = here
                .iter()
                .filter(|n| n.span.start_line <= line && line <= n.span.end_line)
                .min_by_key(|n| n.span.end_line - n.span.start_line);
            let Some(from) = from else { continue };
            if from.id == to.id {
                continue;
            }
            let kind = match to.kind {
                Kind::Function | Kind::Method | Kind::Component | Kind::Test => LinkKind::Calls,
                Kind::Type | Kind::Constant | Kind::Manifest | Kind::BuildScript | Kind::Macro => {
                    LinkKind::Uses
                }
            };
            out.push(Link { from: from.id.clone(), to: to.id.clone(), kind });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, file: &str, text: &str) {
        let f = root.join(file);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    }

    /// The index, comparable: its files, nodes, links, roots, re-exports and orphan contracts.
    fn all(mut db: Db) -> String {
        db.orphans.sort();
        serde_json::to_string_pretty(&(db.files, db.nodes, db.links, db.roots, db.reexports, db.orphans))
            .unwrap()
    }

    #[test]
    fn a_refresh_after_an_edit_gives_what_reading_everything_gives() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-fixtures/index-refresh");
        let _ = std::fs::remove_dir_all(&root);
        write(&root, "nodewise.toml", "");
        write(&root, "Cargo.toml", "[package]\nname = \"k\"\nversion = \"0.1.0\"\nedition = \"2024\"\n");
        write(&root, "src/b.rs", "pub fn used() {}\npub fn other() {}\n");
        let p = Project::open(&root).unwrap();
        let edits = [
            // (what it is, whether only the edited file is read again, the text)
            ("the start", false, "mod b;\nuse b::used;\npub fn f() { used() }\npub struct S;\n"),
            ("a body", true, "mod b;\nuse b::used;\npub fn f() {\n    b::other()\n}\npub struct S;\n"),
            (
                "a body with lines before it",
                true,
                "//! Doc.\n\nmod b;\nuse b::used;\npub fn f() { used(); b::other() }\npub struct S;\n",
            ),
            (
                "a contract of nothing",
                true,
                "mod b;\nuse b::used;\n// contract gone\n//   example gone() = 1\n\npub fn f() { used() }\npub struct S;\n",
            ),
            (
                "a new item",
                false,
                "mod b;\nuse b::used;\npub fn f() { g() }\nfn g() { used() }\npub struct S;\n",
            ),
            (
                "a re-export",
                false,
                "mod b;\npub use b::used;\npub fn f() { g() }\nfn g() { used() }\npub struct S;\n",
            ),
            (
                "less visible",
                false,
                "mod b;\npub use b::used;\nfn f() { g() }\nfn g() { used() }\npub struct S;\n",
            ),
        ];
        for (i, (what, partly, text)) in edits.into_iter().enumerate() {
            write(&root, "src/lib.rs", text);
            if i > 0 {
                let mut db = Db::load(&db_path(&p)).unwrap().unwrap();
                let files = source_files(&p).unwrap();
                assert_eq!(
                    patch(&p, &mut db, &files, &["src/lib.rs".to_string()]).unwrap(),
                    partly,
                    "{what}"
                );
            }
            let refreshed = all(open(&p).unwrap());
            let whole = all(build_names(&p, &source_files(&p).unwrap()).unwrap());
            assert_eq!(refreshed, whole, "{what}");
            assert_eq!(all(open(&p).unwrap()), whole, "{what}, as stored");
        }
    }
}
