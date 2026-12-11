//! Builds the database from the committed files, keeps it current when files change by hand, and
//! imports the language server's links.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};

use nodewise_core::config::Project;
use nodewise_core::db::{Db, DB_VERSION, FileInfo, Kind, Link, LinkKind, Node, hash_hex};
use nodewise_core::log;
use nodewise_core::rust::{self, FileRead, RefKind};
use nodewise_core::db::HELD_DB;
use nodewise_core::db::READ_ONLY;
use nodewise_core::db::read_only;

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
        let Some(name) = value.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str()) else { continue };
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
            let module = if rel_in_src == "main.rs" && !src.join("lib.rs").is_file() { String::new() } else { module_of(&rel_in_src) };
            let rel = f.path().strip_prefix(&project.root)?.to_string_lossy().into_owned();
            if project.is_excluded(Path::new(&rel)) {
                continue;
            }
            out.push(SourceFile { rel, krate: krate.clone(), module });
        }
        for f in integration_tests(&crate_dir.join("tests")) {
            let module = format!("tests::{}", module_of(&f.strip_prefix(crate_dir.join("tests"))?.to_string_lossy().replace('\\', "/")).trim_end_matches("::main"));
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
            let Some(name) = line.strip_prefix("mod ").and_then(|r| r.split_once(';')).map(|(n, _)| n.trim()) else { continue };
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
    project.state_dir().join("db.json")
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

/// The index as the files are now, read-only: it never writes in `.nodewise/` (no `db.json`, parse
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
        .is_some_and(|pid| pid != std::process::id() && pid != std::os::unix::process::parent_id() && Path::new(&format!("/proc/{pid}")).exists())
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

/// How old the language server's last answer is (`3 min`), if there is one.
pub fn links_age(project: &Project) -> Option<String> {
    let secs = std::fs::metadata(scip_file(project)).ok()?.modified().ok()?.elapsed().ok()?.as_secs();
    Some(match secs {
        s if s < 120 => format!("{s} s"),
        s if s < 7200 => format!("{} min", s / 60),
        s => format!("{} h", s / 3600),
    })
}

/// Starts the language server in the background (`nodewise index --background-scip`), unless a run is
/// going: its links come in at the next command that opens the database.
pub fn refresh_links_later(project: &Project) {
    if read_only() || nodewise_core::background::off() || crate::ecma::is_js(project) || project.state_dir().join("scip.lock").exists() {
        return;
    }
    // One started a moment ago may not hold the lock yet: never two of the same run.
    let pid_file = project.state_dir().join("scip-bg.pid");
    if std::fs::read_to_string(&pid_file).ok().and_then(|s| s.trim().parse().ok()).is_some_and(crate::warm::alive) {
        return;
    }
    let Ok(me) = std::env::current_exe() else { return };
    use std::os::unix::process::CommandExt;
    let child = std::process::Command::new(me)
        .args(["--project", &project.root.to_string_lossy(), "index", "--background-scip"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn();
    // Its group, for a change to stop it: it holds a big slot of the queue the change's build needs.
    if let Ok(c) = child {
        let _ = std::fs::write(&pid_file, c.id().to_string());
    }
}

/// The background run: the language server over the files as they are, into `.nodewise/scip.json`.
pub fn background_scip(project: &Project) -> Result<()> {
    let lock = project.state_dir().join("scip.lock");
    std::fs::create_dir_all(project.state_dir())?;
    if std::fs::OpenOptions::new().write(true).create_new(true).open(&lock).is_err() {
        // Another run is going; a lock older than ten minutes is from a run that died.
        let old = lock.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|e| e.as_secs() > 600);
        if !old {
            return Ok(());
        }
    }
    let result = (|| -> Result<()> {
        // Files changed while it ran (the next change came): once more, so the links end current.
        for _ in 0..5 {
            let files = source_files(project)?;
            let db = build_names(project, &files)?;
            let links = run_scip(project, &db)?;
            let hashes: BTreeMap<String, String> = db.files.iter().map(|f| (f.path.clone(), f.hash.clone())).collect();
            let stamp = format!("{:?}", std::time::SystemTime::now());
            let tmp = scip_file(project).with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec(&serde_json::json!({"stamp": stamp, "hashes": hashes, "links": links}))?)?;
            std::fs::rename(&tmp, scip_file(project))?;
            let now = source_files(project)?;
            let same = now.len() == hashes.len()
                && now.iter().all(|f| std::fs::read(project.root.join(&f.rel)).is_ok_and(|b| hashes.get(&f.rel) == Some(&hash_hex(&b))));
            if same {
                break;
            }
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&lock);
    let _ = std::fs::remove_file(project.state_dir().join("scip-bg.pid"));
    result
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
            db.scip_stale = db.files.iter().filter(|f| db.scip_hashes.get(&f.path) != Some(&f.hash)).map(|f| f.path.clone()).collect();
            db.merge_links();
            return Ok(true);
        }
        return Ok(false);
    }
    let links: Vec<Link> = serde_json::from_value(v["links"].clone())?;
    db.scip_links = links;
    db.scip_ran = true;
    db.scip_stamp = stamp;
    db.scip_hashes = hashes;
    db.scip_stale = db.files.iter().filter(|f| db.scip_hashes.get(&f.path) != Some(&f.hash)).map(|f| f.path.clone()).collect();
    db.merge_links();
    Ok(true)
}

fn open_after_inner(project: &Project, why: &str) -> Result<Db> {
    let path = db_path(project);
    let files = source_files(project)?;
    let Some(mut db) = Db::load(&path)? else {
        // From syntax alone (well under a second); rust-analyzer's precise links come in the
        // background, and until they do a change checks its whole crate and the crates using it.
        let db = build(project, &files, false)?;
        refresh_links_later(project);
        return Ok(db);
    };
    let mut changed = vec![];
    let known: HashMap<&str, &str> = db.files.iter().map(|f| (f.path.as_str(), f.hash.as_str())).collect();
    for f in &files {
        let bytes = std::fs::read(project.root.join(&f.rel))?;
        if known.get(f.rel.as_str()) != Some(&hash_hex(&bytes).as_str()) {
            changed.push(f.rel.clone());
        }
    }
    let gone: Vec<String> =
        db.files.iter().filter(|k| !files.iter().any(|f| f.rel == k.path)).map(|k| k.path.clone()).collect();
    if changed.is_empty() && gone.is_empty() {
        // The manifests and build scripts are read each time: they are few and small.
        let scip = take_scip(project, &mut db)?;
        if refresh_file_nodes(project, &mut db) || scip {
            db.save(&path)?;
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
        fresh.scip_stale = fresh.files.iter().filter(|f| fresh.scip_hashes.get(&f.path) != Some(&f.hash)).map(|f| f.path.clone()).collect();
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

const PARSE_CACHE_VERSION: u32 = 6;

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
    let tmp = path.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec(cache)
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
    read: FileRead,
}

fn parse_cache_path(project: &Project) -> PathBuf {
    project.state_dir().join("parse-cache.json")
}

fn rules_parse_hash(project: &Project) -> String {
    let text = format!("{:?}{:?}", project.rules.ui.component_returns, project.rules.ui.component_attributes);
    hash_hex(text.as_bytes())
}

/// Reads files incrementally with tree-sitter (reusing cached parses for unchanged files), links
/// from names; not saved to db.json.
fn build_names(project: &Project, files: &[SourceFile]) -> Result<Db> {
    let rhash = rules_parse_hash(project);
    let cache_path = parse_cache_path(project);
    let held = HELD_CACHE.lock().ok().and_then(|mut h| h.take()).filter(|(p, _)| *p == cache_path).map(|(_, c)| c);
    let mut cache: ParseCache = held
        .or_else(|| std::fs::read(&cache_path).ok().and_then(|b| serde_json::from_slice::<ParseCache>(&b).ok()))
        .filter(|c| c.version == PARSE_CACHE_VERSION && c.rules_hash == rhash)
        .unwrap_or_else(|| ParseCache { version: PARSE_CACHE_VERSION, rules_hash: rhash.clone(), files: HashMap::new() });

    let mut db = Db { version: DB_VERSION, ..Default::default() };
    let mut reads: Vec<(SourceFile, FileRead)> = Vec::with_capacity(files.len());
    let mut dirty = false;
    let mut keep: BTreeSet<&str> = BTreeSet::new();

    for f in files {
        keep.insert(f.rel.as_str());
        let bytes = std::fs::read(project.root.join(&f.rel)).with_context(|| f.rel.clone())?;
        let hash = hash_hex(&bytes);
        let hit = cache.files.get(&f.rel).filter(|c| c.hash == hash && c.krate == f.krate && c.module == f.module);
        let read = match hit {
            Some(c) => c.read.clone(),
            None => {
                let src = String::from_utf8(bytes).with_context(|| format!("{} is not UTF-8", f.rel))?;
                let r = rust::read_file(&src, &f.rel, &f.krate, &f.module, &project.rules);
                cache.files.insert(f.rel.clone(), CachedFile { hash: hash.clone(), krate: f.krate.clone(), module: f.module.clone(), read: r.clone() });
                dirty = true;
                r
            }
        };
        db.files.push(FileInfo { path: f.rel.clone(), krate: f.krate.clone(), module: f.module.clone(), hash });
        db.nodes.extend(read.nodes.iter().cloned());
        db.roots.extend(read.roots.iter().cloned());
        db.orphans.extend(read.orphans.iter().map(|(name, line)| (name.clone(), f.rel.clone(), *line)));
        reads.push((f.clone(), read));
    }
    let before = cache.files.len();
    cache.files.retain(|k, _| keep.contains(k.as_str()));
    if cache.files.len() != before {
        dirty = true;
    }
    db.name_links = resolve_names(&db.nodes, &reads);
    crate::exports::set(&mut db, &reads);
    // A change running: kept in memory for its next operation, written when it commits.
    if crate::journal::is_open() {
        if let Ok(mut h) = HELD_CACHE.lock() {
            *h = Some((cache_path, cache));
        }
    } else if dirty {
        write_parse_cache(&cache_path, &cache);
    }
    db.nodes.extend(build_file_nodes(project));
    db.merge_links();
    Ok(db)
}

/// `nodewise index`: every file read again with tree-sitter at once, the links of the last language
/// server run kept for the files it read as they are, and a new run started in the background.
pub fn index_now(project: &Project) -> Result<Db> {
    let files = source_files(project)?;
    let mut db = build_names(project, &files)?;
    take_scip(project, &mut db)?;
    db.save(&db_path(project))?;
    refresh_links_later(project);
    Ok(db)
}

/// Reads every file (reusing cached parses for unchanged files). With `scip`, also runs the language server for links.
pub fn build(project: &Project, files: &[SourceFile], scip: bool) -> Result<Db> {
    let mut db = build_names(project, files)?;
    if scip {
        match run_scip(project, &db) {
            Ok(links) => {
                // Kept where a background run keeps its links too, so a later reload does not
                // take an older run's links over these.
                let hashes: BTreeMap<String, String> = db.files.iter().map(|f| (f.path.clone(), f.hash.clone())).collect();
                let stamp = format!("{:?}", std::time::SystemTime::now());
                let tmp = scip_file(project).with_extension("json.tmp");
                std::fs::write(&tmp, serde_json::to_vec(&serde_json::json!({"stamp": stamp, "hashes": hashes, "links": links}))?)?;
                std::fs::rename(&tmp, scip_file(project))?;
                db.scip_stamp = stamp;
                db.scip_hashes = hashes;
                db.scip_links = links;
                db.scip_stale.clear();
                db.scip_ran = true;
            }
            Err(e) => {
                eprintln!("note: links from names only; the language server did not run: {e:#}");
            }
        }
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
        let krate = package.and_then(|p| p.get("name")).and_then(|n| n.as_str()).map(|n| n.replace('-', "_"))
            // A manifest with no package (a workspace's): a name no crate can have.
            .unwrap_or_else(|| if value.contains_key("workspace") { "(workspace)".to_string() } else { String::new() });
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
fn file_node(project: &Project, path: &Path, text: &str, kind: nodewise_core::db::Kind, krate: &str) -> nodewise_core::db::Node {
    let rel = path.strip_prefix(&project.root).unwrap_or(path).to_string_lossy().replace('\\', "/");
    let whole = nodewise_core::db::Span { start_line: 1, end_line: text.lines().count().max(1), start_byte: 0, end_byte: text.len() };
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
    let is_file = |k: nodewise_core::db::Kind| matches!(k, nodewise_core::db::Kind::Manifest | nodewise_core::db::Kind::BuildScript);
    let now = build_file_nodes(project);
    let key = |ns: Vec<&nodewise_core::db::Node>| ns.iter().map(|n| format!("{}={}", n.id, n.fingerprint)).collect::<Vec<_>>();
    if key(db.nodes.iter().filter(|n| is_file(n.kind)).collect()) == key(now.iter().collect()) {
        return false;
    }
    db.nodes.retain(|n| !is_file(n.kind));
    db.nodes.extend(now);
    true
}

/// The tree-sitter name resolver: links from the names each body uses, resolved through the
/// file's `use` lines, its module, its crate and then the project.
fn resolve_names(nodes: &[Node], reads: &[(SourceFile, FileRead)]) -> Vec<Link> {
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
        let imported: BTreeSet<&str> = read.imports.values().filter_map(|p| p.first()).map(String::as_str).collect();
        let is_test = |f: &str, m: &str| rust::is_integration_test(f, m);
        // An integration test is named only in itself and what it is a module of.
        let seen = |n: &Node| {
            !is_test(&n.file, &n.module)
                || is_test(&f.rel, &f.module)
                    && n.krate == f.krate
                    && (n.module == f.module || n.module.starts_with(&format!("{}::", f.module)) || read.mods.iter().any(|(_, name, _)| n.module.split("::").any(|s| s == name)))
        };
        let has_local_glob = read.globs.iter().any(|g| matches!(g.first().map(String::as_str), Some("super" | "crate" | "self")));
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
            let elsewhere: Vec<&Node> = cands.iter().copied().filter(|n| imported.contains(n.krate.as_str())).collect();
            unique(elsewhere)
        };
        for r in &read.refs {
            let Some(from) = by_id.get(r.from.as_str()) else {
                continue;
            };
            let target: Option<String> = match &r.what {
                RefKind::Name(n) | RefKind::Type(n) => free(n),
                RefKind::Method(m) => methods_by_short.get(m.as_str()).and_then(|v| unique(v.iter().copied().filter(|n| seen(n)).collect())),
                RefKind::Path(segs) => {
                    let n = segs.len();
                    if n < 2 {
                        segs.first().and_then(|s| free(s))
                    } else {
                        let (q, last) = (&segs[n - 2], &segs[n - 1]);
                        let owner = if q == "Self" { from.owner.clone().unwrap_or_default() } else { q.clone() };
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
                                            "super" => n.krate == f.krate && f.module.rsplit_once("::").map_or("", |(p, _)| p) == n.module,
                                            m => n.module.rsplit("::").next() == Some(m) || (n.module.is_empty() && n.krate == m),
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
                    Kind::Type | Kind::Constant | Kind::Manifest | Kind::BuildScript | Kind::Macro => LinkKind::Uses,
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

/// Every place the language server sees `n`'s symbol: (file, start byte, end byte), its
/// definition first. Uses the last background run when every file is as it read them, else runs
/// the server now.
pub fn symbol_occurrences(project: &Project, db: &Db, n: &Node) -> Result<Vec<(String, usize, usize)>> {
    symbol_occurrences_at(project, db, &n.file, n.name_at.0, n.name_at.1, &n.name)
}

/// The nodes that use `n`, from where its name is written (rust-analyzer's references; syntax with
/// paths and `use` lines where a file changed since): never a parameter, a local or another item of
/// the same name. None when the references cannot be had (the name links stand then).
pub fn users_of(project: &Project, db: &Db, n: &Node) -> Option<BTreeSet<String>> {
    let occ = symbol_occurrences(project, db, n).ok()?;
    let mut out = BTreeSet::new();
    for (file, at, _) in occ {
        let user = db.nodes.iter().filter(|m| m.file == file && m.span.start_byte <= at && at < m.span.end_byte).min_by_key(|m| m.span.end_byte - m.span.start_byte);
        if let Some(u) = user
            && u.id != n.id
        {
            out.insert(u.id.clone());
        }
    }
    Some(out)
}

/// What a name at its definition is: a free item (function, type, constant, module), a method, or
/// a member (a field or a variant). It decides which uses of the name a file read by syntax holds.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum NameRole {
    Free,
    Method,
    Member,
}

/// What the name at `line` (1-based), `col` (0-based) of `src` defines.
fn name_role(src: &str, line: usize, col: usize) -> NameRole {
    let tree = nodewise_core::rust::parse(src);
    let at = tree_sitter::Point { row: line.saturating_sub(1), column: col };
    let Some(n) = tree.root_node().descendant_for_point_range(at, at) else { return NameRole::Free };
    let parent = n.parent();
    match parent.map(|p| p.kind()) {
        Some("field_declaration" | "enum_variant") => NameRole::Member,
        Some("function_item" | "function_signature_item")
            if parent.and_then(|p| p.parent()).and_then(|d| d.parent()).is_some_and(|i| matches!(i.kind(), "impl_item" | "trait_item")) =>
        {
            NameRole::Method
        }
        _ => NameRole::Free,
    }
}

/// Where `src` uses `name` as an item of that role, by syntax alone (byte ranges): for a file
/// rust-analyzer has not read as it is now. A scope tells a free item from others of its name.
fn name_uses(src: &str, name: &str, role: NameRole, scope: Option<&Scope>) -> Vec<(usize, usize)> {
    let tree = nodewise_core::rust::parse(src);
    let mut out = vec![];
    let mut stack = vec![tree.root_node()];
    while let Some(x) = stack.pop() {
        let mut c = x.walk();
        stack.extend(x.children(&mut c));
        if matches!(x.kind(), "identifier" | "type_identifier" | "field_identifier") && &src[x.byte_range()] == name && is_use(x, src, name, role, scope) {
            out.push((x.start_byte(), x.end_byte()));
        }
    }
    out.sort();
    out
}

/// Where a file read by syntax stands, to tell a free item's uses from other items of the same last
/// name: the file's module, the item's full path, the file's `use` lines.
pub struct Scope {
    /// `["nodewise", "index"]`.
    pub file_mod: Vec<String>,
    /// `["nodewise", "builddir", "members"]`.
    pub target: Vec<String>,
    pub imports: HashMap<String, Vec<String>>,
    pub globs: Vec<Vec<String>>,
}

/// The path written up to `x` (its last segment), when `x` ends one: `a::b::x`, an item of a
/// `use a::{b, x}` group, or a macro's loose tokens.
fn written_path(x: tree_sitter::Node, src: &str) -> Option<Vec<String>> {
    let split = |t: &str| t.split("::").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>();
    let name = src[x.byte_range()].to_string();
    let parent = x.parent()?;
    if matches!(parent.kind(), "scoped_identifier" | "scoped_type_identifier") && parent.child_by_field_name("name") == Some(x) {
        let mut segs = parent.child_by_field_name("path").map(|q| split(&src[q.byte_range()])).unwrap_or_default();
        segs.push(name);
        return Some(segs);
    }
    if parent.kind() == "use_list" || (parent.kind() == "use_as_clause" && parent.parent().is_some_and(|g| g.kind() == "use_list")) {
        let mut segs = vec![name];
        let mut at = Some(parent);
        while let Some(p) = at {
            if p.kind() == "scoped_use_list"
                && let Some(q) = p.child_by_field_name("path")
            {
                let mut pre = split(&src[q.byte_range()]);
                pre.extend(segs);
                segs = pre;
            }
            if p.kind() == "use_declaration" {
                break;
            }
            at = p.parent();
        }
        return Some(segs);
    }
    let mut start = None;
    let mut p = x.prev_sibling();
    while let Some(colons) = p.filter(|n| n.kind() == "::") {
        let Some(seg) = colons.prev_sibling().filter(|n| matches!(n.kind(), "identifier" | "crate" | "super" | "self")) else { break };
        start = Some(seg.start_byte());
        p = seg.prev_sibling();
    }
    start.map(|s| split(&src[s..x.end_byte()]))
}

impl Scope {
    /// The full paths a written path can stand for (`crate::a::f`, `super::f`, `a::f` as a child
    /// module or another crate, an imported first segment).
    fn full(&self, segs: &[String], with_imports: bool) -> Vec<Vec<String>> {
        let Some(first) = segs.first() else { return vec![] };
        let rest = &segs[1..];
        let join = |base: &[String], tail: &[String]| [base, tail].concat();
        match first.as_str() {
            "crate" => vec![join(&self.file_mod[..1.min(self.file_mod.len())], rest)],
            "self" => vec![join(&self.file_mod, rest)],
            "super" => {
                let mut m = self.file_mod.clone();
                m.pop();
                let mut r = rest;
                while r.first().is_some_and(|s| s == "super") {
                    m.pop();
                    r = &r[1..];
                }
                vec![join(&m, r)]
            }
            "Self" => vec![],
            _ => match self.imports.get(first) {
                Some(p) if with_imports && p.last() == Some(first) => self.full(p, false).into_iter().map(|b| join(&b, rest)).collect(),
                _ => vec![join(&self.file_mod, segs), segs.to_vec()],
            },
        }
    }
    /// Whether the path written (its last segment the name) names the item.
    fn names(&self, segs: &[String]) -> bool {
        self.full(segs, true).iter().any(|p| *p == self.target)
    }
    /// Whether the bare name names the item here: the item's own module, a `use` of it, a glob of its module.
    fn bare(&self, name: &str) -> bool {
        let home = &self.target[..self.target.len().saturating_sub(1)];
        self.file_mod == home
            || self.imports.get(name).is_some_and(|p| self.full(p, false).iter().any(|x| *x == self.target))
            || self.globs.iter().any(|g| self.full(g, false).iter().any(|x| x == home))
    }
}

/// Every place the item named at `file`:`line`:`col` is written: from the language-server daemon
/// when it runs, else from rust-analyzer's last index as it is, which is never run or waited for here (the background keeps it current). A file changed
/// since that run, or new, is read by syntax instead (`name_uses`); the change's build checks it.
pub fn symbol_occurrences_at(project: &Project, db: &Db, file: &str, line: usize, col: usize, what: &str) -> Result<Vec<(String, usize, usize)>> {
    // The warm language-server daemon first (only when already ready, never stalling cold): exact, with the files as they are now.
    if crate::lsp::is_ready(project)
        && let Ok(occ) = crate::lsp::references(project, file, line, col)
        && !occ.is_empty()
    {
        return Ok(occ);
    }
    use protobuf::Message;
    let roots = scip_roots(project, db);
    let hashes: BTreeMap<String, String> = std::fs::read(scip_file(project))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| serde_json::from_value(v["hashes"].clone()).ok())
        .unwrap_or_default();
    let fresh = |f: &str| db.files.iter().any(|k| k.path == f && hashes.get(f) == Some(&k.hash));
    let short = what.rsplit(['.', ':']).next().unwrap_or(what).to_string();
    let mut indexes = vec![];
    for (i, root) in roots.iter().enumerate() {
        let Ok(bytes) = std::fs::read(project.state_dir().join(format!("index-{i}.scip"))) else { continue };
        let Ok(index) = scip::types::Index::parse_from_bytes(&bytes) else { continue };
        indexes.push((root.strip_prefix(&project.root).unwrap_or(Path::new("")).to_path_buf(), index));
    }
    // The symbol: at the name, or (the file changed since) the nearest definition of that name in it.
    let mut def: Option<String> = None;
    let mut near: Option<(usize, String)> = None;
    for (rel_root, index) in &indexes {
        for doc in index.documents.iter().filter(|d| rel_root.join(&d.relative_path).to_string_lossy() == file) {
            for occ in doc.occurrences.iter().filter(|o| o.symbol_roles & 1 == 1 && o.range.len() >= 2) {
                let (l, c) = (occ.range[0] as usize + 1, occ.range[1] as usize);
                if fresh(file) {
                    if l == line && c == col {
                        def = Some(occ.symbol.clone());
                    }
                } else if symbol_named(&occ.symbol, &short) && near.as_ref().is_none_or(|(d, _)| l.abs_diff(line) < *d) {
                    near = Some((l.abs_diff(line), occ.symbol.clone()));
                }
            }
        }
    }
    let def = def.or(near.map(|(_, s)| s));
    if def.is_none() && fresh(file) {
        anyhow::bail!("rust-analyzer has no symbol at {what}'s name ({file}:{line})");
    }
    let mut out = vec![];
    if let Some(def) = &def {
        for (rel_root, index) in &indexes {
            for doc in &index.documents {
                let f = rel_root.join(&doc.relative_path).to_string_lossy().into_owned();
                if !fresh(&f) {
                    continue;
                }
                let Ok(src) = std::fs::read_to_string(project.root.join(&f)) else { continue };
                let line_starts: Vec<usize> = std::iter::once(0).chain(src.match_indices('\n').map(|(i, _)| i + 1)).collect();
                for occ in doc.occurrences.iter().filter(|o| &o.symbol == def && o.range.len() >= 3) {
                    let (l0, c0) = (occ.range[0] as usize, occ.range[1] as usize);
                    let (l1, c1) = if occ.range.len() == 4 { (occ.range[2] as usize, occ.range[3] as usize) } else { (l0, occ.range[2] as usize) };
                    let (Some(a), Some(b)) = (line_starts.get(l0), line_starts.get(l1)) else { continue };
                    out.push((f.clone(), a + c0, b + c1));
                }
            }
        }
    }
    // The files rust-analyzer has not read as they are now: by syntax.
    let role = std::fs::read_to_string(project.root.join(file)).map(|s| name_role(&s, line, col)).unwrap_or(NameRole::Free);
    let mod_of = |k: &nodewise_core::db::FileInfo| std::iter::once(k.krate.clone()).chain(k.module.split("::").filter(|s| !s.is_empty()).map(String::from)).collect::<Vec<_>>();
    let home = db.files.iter().find(|k| k.path == file).map(mod_of);
    // A method or field whose name another type has too: a use by syntax alone cannot tell which,
    // so those sites are unknown (said by the caller), never taken for uses.
    let shared_name = (role != NameRole::Free || what.contains('.'))
        && db.nodes.iter().any(|m| {
            let other_method = m.name.rsplit('.').next() == Some(short.as_str()) && m.name.contains('.') && !(m.file == file && m.name_at.0 == line);
            let other_field = m.kind == nodewise_core::db::Kind::Type && m.members.iter().any(|(f, _)| *f == short) && !(m.file == file && m.span.start_line <= line && line <= m.span.end_line);
            other_method || other_field
        });
    for f in db.files.iter().filter(|f| f.path.ends_with(".rs") && !fresh(&f.path)) {
        let Ok(src) = std::fs::read_to_string(project.root.join(&f.path)) else { continue };
        // A free item: its path, the file's module and `use` lines tell it from others of its name.
        let scope = home.as_ref().map(|h| {
            let read = rust::read_file(&src, &f.path, &f.krate, &f.module, &project.rules);
            Scope { file_mod: mod_of(f), target: [h.clone(), vec![short.clone()]].concat(), imports: read.imports, globs: read.globs }
        });
        for (s, e) in name_uses(&src, &short, role, scope.as_ref()) {
            if shared_name {
                let line = src[..s].matches('\n').count() + 1;
                // A definition of that name (this one, another type's) is no use of it.
                let defines = db.nodes.iter().any(|m| m.file == f.path && m.name_at.0 == line && m.name.rsplit('.').next() == Some(short.as_str()));
                if !defines {
                    UNKNOWN.with(|u| u.borrow_mut().push((f.path.clone(), line)));
                }
            } else {
                out.push((f.path.clone(), s, e));
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

thread_local! {
    /// Sites a search by syntax could not tell apart (another type has a member of the same name).
    static UNKNOWN: std::cell::RefCell<Vec<(String, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The sites the last searches left unknown, as `file:line`, and forgets them.
pub fn take_unknown() -> Vec<String> {
    let mut v: Vec<String> = UNKNOWN.with(|u| std::mem::take(&mut *u.borrow_mut())).into_iter().map(|(f, l)| format!("{f}:{l}")).collect();
    v.sort();
    v.dedup();
    v
}

/// One line naming sites left unknown by a search, if any.
pub fn unknown_line(what: &str) -> Option<String> {
    let u = take_unknown();
    (!u.is_empty()).then(|| {
        format!(
            "{what}: {} site(s) left as they are, by name only (rust-analyzer has not read these files since they changed, and another type has a member of this name; the verdict's build tells): {}",
            u.len(),
            u.join(", ")
        )
    })
}

/// The `rust-analyzer` to use: `NODEWISE_RUST_ANALYZER`, or the one on the PATH.
fn rust_analyzer() -> String {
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
            crate::work::queued(&queue, true, &rust_analyzer(), &["scip", &root_s, "--output", &out_s, "--exclude-vendored-libraries"])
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
            anyhow::bail!("rust-analyzer scip failed on {} ({status}); the end of {}:\n  {tail}", root.display(), log_path.display());
        }
        let index = scip::types::Index::parse_from_bytes(&std::fs::read(&out)?)?;
        let rel_root = root.strip_prefix(&project.root).unwrap_or(Path::new("")).to_path_buf();
        links.extend(scip_links(db, &index, &rel_root));
    }
    log::record(project, "scip", serde_json::json!({"ms": t0.elapsed().as_millis() as u64, "links": links.len()}))?;
    Ok(links.into_iter().collect())
}

fn scip_links(db: &Db, index: &scip::types::Index, rel_root: &Path) -> Vec<Link> {
    // Where each node's name is defined → the node.
    let mut at_name: HashMap<(String, usize, usize), &Node> = HashMap::new();
    for n in &db.nodes {
        at_name.insert((n.file.clone(), n.name_at.0, n.name_at.1), n);
    }
    let mut symbol_node: HashMap<&str, &Node> = HashMap::new();
    let path_of = |doc: &scip::types::Document| rel_root.join(&doc.relative_path).to_string_lossy().into_owned();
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
    for n in &db.nodes {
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
                Kind::Type | Kind::Constant | Kind::Manifest | Kind::BuildScript | Kind::Macro => LinkKind::Uses,
            };
            out.push(Link { from: from.id.clone(), to: to.id.clone(), kind });
        }
    }
    out
}

/// Whether the identifier `x` (its text `name`) is a use of an item of that role, by syntax alone.
/// A method call `.name(` is never a free item's use, nor a local, a parameter or a closure of
/// that name; with a scope, a free item's path must name it and a bare name must be in scope.
fn is_use(x: tree_sitter::Node, src: &str, name: &str, role: NameRole, scope: Option<&Scope>) -> bool {
    let parent = x.parent();
    let pk = parent.map(|p| p.kind()).unwrap_or("");
    let after_dot = x.prev_sibling().is_some_and(|p| p.kind() == ".");
    // `a::b::name`: the segment before it, when it is a type (upper case).
    let path_end = matches!(pk, "scoped_identifier" | "scoped_type_identifier") && parent.and_then(|p| p.child_by_field_name("name")) == Some(x);
    let typed = path_end
        && parent.and_then(|p| p.child_by_field_name("path")).is_some_and(|q| {
            let t = &src[q.byte_range()];
            t.rsplit("::").next().unwrap_or(t).trim().starts_with(char::is_uppercase)
        });
    let in_impl = |f: tree_sitter::Node| f.parent().and_then(|d| d.parent()).is_some_and(|i| matches!(i.kind(), "impl_item" | "trait_item"));
    let defines = matches!(pk, "function_item" | "function_signature_item");
    match role {
        NameRole::Method => (x.kind() == "field_identifier" && pk == "field_expression") || after_dot || typed || (defines && parent.is_some_and(in_impl)),
        NameRole::Member => {
            x.kind() == "field_identifier" || after_dot || typed || matches!(pk, "enum_variant" | "shorthand_field_initializer" | "field_pattern")
        }
        NameRole::Free => {
            let plain = x.kind() != "field_identifier" && !after_dot && !typed && !(defines && parent.is_some_and(in_impl)) && !bound_in_fn(x, src, name);
            plain
                && match scope {
                    None => true,
                    Some(sc) => match written_path(x, src) {
                        Some(segs) if segs.len() > 1 => sc.names(&segs),
                        _ => sc.bare(name),
                    },
                }
        }
    }
}

/// Whether `x` is a local of that name: the function around it binds the name (a parameter, a
/// `let`, a closure's parameters, a pattern), which hides any item of that name in it. A call of the
/// name is a local only when a `let` binds it to a closure (`let members = members(p)` calls the item).
fn bound_in_fn(x: tree_sitter::Node, src: &str, name: &str) -> bool {
    let mut f = x.parent();
    while let Some(p) = f {
        if p.kind() == "function_item" {
            break;
        }
        f = p.parent();
    }
    let Some(f) = f else { return false };
    let called = x.parent().is_some_and(|p| p.kind() == "call_expression" && p.child_by_field_name("function") == Some(x));
    if !called {
        return nodewise_core::rust::bound_names(f, src).contains(name);
    }
    let mut stack = vec![f];
    while let Some(y) = stack.pop() {
        let mut c = y.walk();
        stack.extend(y.named_children(&mut c));
        if y.kind() == "let_declaration"
            && y.child_by_field_name("pattern").is_some_and(|p| &src[p.byte_range()] == name)
            && y.child_by_field_name("value").is_some_and(|v| v.kind() == "closure_expression")
        {
            return true;
        }
    }
    false
}

/// Whether a SCIP symbol's last part is `name` (`... index/open().`, `... Db#resolve().`, `... Db#nodes.`).
fn symbol_named(symbol: &str, name: &str) -> bool {
    if symbol.starts_with("local ") {
        return false;
    }
    let s = symbol.trim_end_matches(['.', '#', '/', '!', '(', ')']);
    s.strip_suffix(name).is_some_and(|before| before.ends_with(['/', '#', ' ', '`', '.']))
}
