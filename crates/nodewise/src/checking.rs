//! Running checks and keeping their records (`.nodewise/checks.json`), for the command and for scripts.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;

use crate::check::{self, CheckResult, Record, Status};
use nodewise_core::config::Project;
use nodewise_core::db::Db;
use nodewise_core::log;

/// Checks what the scope says (asked nodes, or what changed, or all) and records the results.
/// Returns the scope's reasons and the results.
pub fn check_scoped(
    project: &Project,
    db: &Db,
    nodes: &[String],
    all: bool,
    approve: bool,
) -> Result<(check::Scope, Vec<CheckResult>)> {
    check_scoped_with(project, db, nodes, all, approve, false)
}

/// The same; `fresh` runs every node in scope, reusing nothing (`nodewise check --fresh`).
pub fn check_scoped_with(
    project: &Project,
    db: &Db,
    nodes: &[String],
    all: bool,
    approve: bool,
    fresh: bool,
) -> Result<(check::Scope, Vec<CheckResult>)> {
    check_inner(project, db, nodes, all, approve, fresh).map(|(s, mut r)| {
        if all {
            r.extend(crate::prose::check(project));
            r.extend(crate::commands::check(project));
        }
        (s, r)
    })
}

/// The check after a change: what the change reaches, and what failed at its last run.
pub fn check_after_change(project: &Project, db: &Db) -> Result<(check::Scope, Vec<CheckResult>)> {
    check_inner(project, db, &[], false, false, false)
}

/// The Rust files as at the last check (path -> hash), and the nodes a change since reached that it did
/// not check (`.nodewise/checks-seen.json`).
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Seen {
    hashes: BTreeMap<String, String>,
    owed: BTreeSet<String>,
}

fn load_seen(project: &Project) -> Seen {
    std::fs::read(project.state_dir().join("checks-seen.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_seen(project: &Project, seen: &Seen) -> Result<()> {
    std::fs::create_dir_all(project.state_dir())?;
    std::fs::write(project.state_dir().join("checks-seen.json"), serde_json::to_vec(seen)?)?;
    Ok(())
}

/// Whether a node is checked: it has a contract, or overrides a method that has one (it inherits it).
fn contracted(db: &Db, n: &nodewise_core::db::Node) -> bool {
    let mut cur = n;
    for _ in 0..33 {
        if cur.contract.is_some() {
            return true;
        }
        let Some(b) = db.overridden(cur) else { return false };
        cur = b;
    }
    false
}

/// `db` with rust-analyzer's links a check needs: who calls, as far as it goes, each node whose contract
/// changed (its checked callers run again), and what each node that may be checked runs, as far as it goes
/// (a narrow check reruns a node when that changed).
fn with_check_links<'a>(
    project: &Project,
    db: &'a Db,
    records: &check::Records,
    asked: &[String],
    all: bool,
) -> Result<std::borrow::Cow<'a, Db>> {
    use crate::index::Around;
    if db.js || (db.scip_ran && db.scip_stale.is_empty()) {
        return Ok(std::borrow::Cow::Borrowed(db));
    }
    let candidates: Vec<&nodewise_core::db::Node> = if asked.is_empty() || all {
        db.nodes.iter().filter(|n| contracted(db, n)).collect()
    } else {
        asked.iter().filter_map(|a| db.resolve(a).ok()).collect()
    };
    if crate::lsp::disabled() && !candidates.is_empty() {
        let mut d = db.clone();
        crate::index::exact(project, &mut d)?;
        return Ok(std::borrow::Cow::Owned(d));
    }
    let changed: Vec<String> = candidates
        .iter()
        .filter(|n| {
            let fp = n.contract.as_ref().map(|c| c.fingerprint.as_str()).unwrap_or("");
            records.get(&n.id).is_none_or(|r| r.contract != fp)
        })
        .map(|n| n.id.clone())
        .collect();
    // (Asked about nothing: no link.)
    let around = |ids: &[String], a: Around| -> Result<Db> {
        let mut d = db.clone();
        d.links = Default::default();
        crate::index::exact_around(project, &mut d, &ids.iter().cloned().collect(), a)?;
        Ok(d)
    };
    let up = around(&changed, Around { up: Around::ALL, down: 0 })?;
    // A node with UI examples: its pictures are of the components it reaches.
    let ui: Vec<String> = candidates
        .iter()
        .filter(|n| {
            n.contract
                .as_ref()
                .and_then(|c| nodewise_contract::parse_contract(&c.text).ok())
                .is_some_and(|c| !c.ui.is_empty() || c.size.is_some())
        })
        .map(|n| n.id.clone())
        .collect();
    let down = around(&ui, Around { up: 0, down: Around::ALL })?;
    let mut d = db.clone();
    let links: BTreeSet<nodewise_core::db::Link> =
        up.links.iter().chain(down.links.iter()).cloned().collect();
    d.links = std::sync::Arc::new(links.into_iter().collect());
    Ok(std::borrow::Cow::Owned(d))
}

/// Whether a node's last results stand for this run: its key is the same, and they passed (a failure
/// is never taken from the record: the check runs until it passes).
fn reusable(r: &check::Record, key: &str) -> bool {
    !r.key.is_empty()
        && r.key == key
        && !r.results.is_empty()
        && r.results.iter().all(|c| c.status != Status::Failed)
}

/// Held while checks are written and run: one nodewise process at a time in a project's check folder (the
/// first command's background check run, a change's verdict, a `nodewise check`). Released when dropped.
struct CheckLock(#[allow(dead_code)] std::fs::File);

impl CheckLock {
    fn take(project: &Project) -> Option<CheckLock> {
        use std::os::unix::io::AsRawFd;
        let dir = project.state_dir();
        let _ = std::fs::create_dir_all(&dir);
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("check.lock"))
            .ok()?;
        // SAFETY: flock on a descriptor this File owns for as long as the lock lives.
        let r =
            crate::timing::part("check lock wait", || unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) });
        (r == 0).then_some(CheckLock(f))
    }
}

/// Every change is compiled: the crates of the changed files that no check of this run built
/// (no contract reaches the change) get a `cargo check` of their own, all targets; a changed
/// workspace manifest, the whole workspace. A compile error fails the verdict like a check. `was`: the
/// files' texts at the last state that compiled.
pub fn compile_unbuilt(
    project: &Project,
    db: &Db,
    files: &[String],
    was: &BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
    results: &[CheckResult],
) -> Vec<CheckResult> {
    let built: BTreeSet<&str> =
        results.iter().filter_map(|r| db.node(&r.node)).map(|n| n.krate.as_str()).collect();
    // The crate of each changed file: a source file's, or a manifest's or build script's own.
    let mut crates: BTreeSet<String> = BTreeSet::new();
    for f in files {
        let krate = db
            .files
            .iter()
            .find(|x| &x.path == f)
            .map(|x| x.krate.clone())
            .or_else(|| db.node(f).map(|n| n.krate.clone()));
        if let Some(k) = krate {
            // (A check builds a crate's own code, not its integration tests.)
            if !built.contains(k.as_str())
                || db
                    .files
                    .iter()
                    .any(|x| &x.path == f && nodewise_core::rust::is_integration_test(&x.path, &x.module))
            {
                crates.insert(k);
            }
        }
    }
    // What a change shows outside its crate may break the crates that use it: they are compiled too, in one run.
    let seen = crate::first::crates_seen_outside(project, db, files, was);
    let (users, with_lib) =
        if seen.is_empty() { (vec![], false) } else { crate::own_tests::dependents(project, db, &seen) };
    let mut out = vec![];
    let steps = crates.into_iter().map(Some).chain((!users.is_empty()).then_some(None));
    for step in steps {
        // (Their errors would be the changed crate's own again.)
        if step.is_none() && results.iter().chain(&out).any(|c| c.status == Status::Failed) {
            break;
        }
        let k = step.clone().unwrap_or_default();
        let manifest = db
            .nodes
            .iter()
            .find(|n| n.kind == nodewise_core::db::Kind::Manifest && n.krate == k)
            .map(|n| n.file.clone());
        // `cargo check` runs the full rustc frontend (types, traits, borrowck, const eval) without
        // LLVM codegen or linking: ~0.5 s instead of 5-14 s, catching every compile error.
        let known = crate::modules::crates(project).into_iter().find(|(name, _)| *name == k).map(|(_, c)| c);
        let mut args: Vec<String> =
            vec!["check".into(), "--message-format=json".into(), "--keep-going".into()];
        match (&known, &manifest, k.is_empty()) {
            _ if step.is_none() => {
                args.extend(users.iter().flat_map(|u| ["-p".to_string(), u.clone()]));
                args.extend(["--bins", "--tests"].map(String::from));
                args.extend(with_lib.then(|| "--lib".to_string()));
            }
            (_, _, true) => {
                args.push("--workspace".into());
                args.push("--tests".into());
            }
            (Some(c), _, false) => {
                args.extend(["-p".to_string(), c.package.clone()]);
                let no_def = project.rules.rust.no_default_features.contains(&c.package);
                if c.bin {
                    args.push("--bins".into());
                    args.push("--tests".into());
                } else {
                    args.push("--lib".into());
                    if !no_def || !project.root.join(&c.dir).join("tests").is_dir() {
                        args.push("--tests".into());
                    }
                }
                let targets = args[5..].to_vec();
                args.extend(crate::modules::feature_args(project, &c.package, &targets));
            }
            (None, Some(m), false) => args.extend(["--manifest-path".to_string(), m.clone()]),
            (None, None, false) => continue,
        }
        if let Some(prof) = &project.rules.build.profile {
            args.extend(["--profile".to_string(), prof.clone()]);
        }
        let name = match &step {
            None if users.len() == 1 => users[0].clone(),
            None => format!("one of the {} crates that use what changed", users.len()),
            Some(k) if k.is_empty() => "the workspace".to_string(),
            Some(k) => k.clone(),
        };
        let started = std::time::Instant::now();
        nodewise_core::builddir::before(project, "check");
        let env = project.build_env_for("check");
        let queue = crate::work::queue_of(project);
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let run = crate::work::run_queued(project, "build", false, |big| {
            let mut c = crate::work::queued(&queue, big, "cargo", &argv);
            c.current_dir(&project.root).envs(env.iter().map(|(k, v)| (k, v)));
            c
        });
        nodewise_core::builddir::after(project, "check");
        let (status, message) = match run {
            Ok((o, _, _)) if o.status.success() => (Status::Passed, None),
            Ok((o, _, _)) => {
                let stdout = String::from_utf8_lossy(&o.stdout);
                // Each error once: cargo gives it again for each target (the program, its tests).
                let mut errors: Vec<String> = vec![];
                let mut said_above = false;
                for e in crate::work::read_cargo_output(&stdout).0 {
                    let r = e.rendered.trim_end().to_string();
                    if results
                        .iter()
                        .chain(&out)
                        .any(|c| c.message.as_deref().is_some_and(|m| m.contains(&r)))
                    {
                        said_above = true;
                    } else if !errors.contains(&r) {
                        errors.push(r);
                    }
                }
                // No compiler message (a build script failed, cargo stopped): cargo's own text, from
                // stderr or from stdout (the machine's queue may pass stderr on through it).
                let text = if errors.is_empty() && said_above {
                    "a crate it uses does not; its errors are with the other failures".to_string()
                } else if errors.is_empty() {
                    let all = format!("{}\n{}", String::from_utf8_lossy(&o.stderr), stdout);
                    let lines: Vec<&str> = all
                        .lines()
                        .filter(|l| {
                            !l.starts_with('{')
                                && !l.starts_with("nodewise-")
                                && !l.trim().is_empty()
                                && !l.trim_start().starts_with("Compiling ")
                                && !l.trim_start().starts_with("Checking ")
                        })
                        .collect();
                    let from = lines
                        .iter()
                        .position(|l| l.starts_with("error"))
                        .unwrap_or(lines.len().saturating_sub(12));
                    let text = lines[from..].iter().take(12).copied().collect::<Vec<_>>().join("\n");
                    if text.is_empty() {
                        format!("cargo ended with {} and said nothing", o.status)
                    } else {
                        text
                    }
                } else {
                    errors.join("\n")
                };
                (Status::Failed, Some(format!("{name} does not compile:\n{text}")))
            }
            Err(e) => (Status::Failed, Some(format!("{name} could not be compiled: {e:#}"))),
        };
        out.push(CheckResult {
            node: manifest.unwrap_or_else(|| "Cargo.toml".into()),
            check: "compile".into(),
            text: match &step {
                None => format!("cargo check of the crates that use what changed ({})", users.join(", ")),
                Some(_) => format!("cargo check {name} (no check of this change built it)"),
            },
            status,
            ms: started.elapsed().as_secs_f64() * 1000.0,
            message,
        });
    }
    out
}

fn check_inner(
    project: &Project,
    db: &Db,
    nodes: &[String],
    all: bool,
    approve: bool,
    fresh: bool,
) -> Result<(check::Scope, Vec<CheckResult>)> {
    crate::warm::yield_to_change(project);
    let _lock = CheckLock::take(project);
    let mut records = check::load_records(project);
    // Who calls what (the scope, and what each result depends on) from rust-analyzer for the files as
    // they are, asked about the nodes checked: the check is refused without its answer.
    let current = with_check_links(project, db, &records, nodes, all)?;
    let db = current.as_ref();
    // What changed since the last check, and who uses it, as far as it goes: the nodes it reaches run
    // again. (Links that are all known, a JavaScript project's, say it themselves.)
    let mut seen = load_seen(project);
    let asks = !db.js && !crate::lsp::disabled();
    // (No contract anywhere: nothing to choose, so nothing is asked.)
    let keys = if !asks {
        Keys::new(project, db)
    } else if all || !db.nodes.iter().any(|n| n.contract.is_some()) {
        Keys::since(
            project,
            db,
            crate::own_tests::Since { nodes: Some(BTreeSet::new()), names: BTreeSet::new() },
        )
    } else {
        let was = crate::journal::originals();
        let mut since = crate::own_tests::since(project, db, &seen.hashes, &was, &|start| {
            crate::links::users_up(project, db, start)
        })?;
        if let Some(n) = since.nodes.as_mut() {
            n.extend(seen.owed.iter().cloned());
        }
        Keys::since(project, db, since)
    };
    let mut scope = check::scope(db, &records, nodes, all, &|id| keys.reach(id))?;
    if asks {
        // The snapshot moves on; what a change reached and this check left out stays owed.
        let checked: BTreeSet<&String> = scope.nodes.iter().collect();
        seen.owed = db
            .nodes
            .iter()
            .filter(|n| contracted(db, n) && !checked.contains(&n.id) && keys.touched(&n.id))
            .map(|n| n.id.clone())
            .collect();
        seen.hashes = db.files.iter().map(|f| (f.path.clone(), f.hash.clone())).collect();
    }
    // (Kept once the results are: a check that stops keeps what it owes.)
    let keep_seen = || if asks { save_seen(project, &seen) } else { Ok(()) };
    if scope.nodes.is_empty() {
        keep_seen()?;
        return Ok((scope, vec![]));
    }
    let t0 = std::time::Instant::now();
    // A node whose sources are all as at its last run (its crate and the crates it depends on,
    // the build files, nodewise) keeps that run's results.
    let reuse: BTreeMap<String, String> = scope.nodes.iter().map(|id| (id.clone(), keys.reuse(id))).collect();
    let mut results: Vec<CheckResult> = vec![];
    let mut to_run: Vec<String> = vec![];
    for id in scope.nodes.iter() {
        match records.get(id) {
            Some(r) if !approve && !fresh && reusable(r, &reuse[id]) => {
                // A build's timing checks (`rebuild <crate>`, `harness start`) are kept with the node
                // that had them, so the total does not move with what was reused; a build of this
                // run measures them again and its result replaces these (below).
                results.extend(r.results.iter().cloned());
                scope.reused += 1;
            }
            _ => to_run.push(id.clone()),
        }
    }
    if to_run.is_empty() {
        keep_seen()?;
        one_timing_each(&mut results);
        return Ok((scope, results));
    }
    // The logic checks and the UI checks at once: two builds in their own folders, each through
    // the machine's queue, and the harness's pictures while the checks run.
    // The background build is waited for once, here, not by both builds below.
    crate::warm::wait(project);
    let (logic, ui) = std::thread::scope(|s| {
        let ui = s.spawn(|| crate::uicheck::run(project, db, &to_run, approve));
        let logic = check::run(project, db, &to_run);
        (logic, ui.join().unwrap_or_else(|_| Err(anyhow::anyhow!("the UI checks stopped"))))
    });
    results.extend(logic?);
    match ui {
        Ok(ui) => results.extend(ui),
        Err(e) => {
            // The harness could not run: every UI node fails with why.
            for id in &to_run {
                if let Some(n) = db.node(id) {
                    if n.contract
                        .as_ref()
                        .and_then(|c| nodewise_contract::parse_contract(&c.text).ok())
                        .is_some_and(|c| !c.ui.is_empty() || c.size.is_some())
                    {
                        results.push(CheckResult {
                            node: id.clone(),
                            check: "ui".into(),
                            text: "the UI examples".into(),
                            status: Status::Failed,
                            ms: 0.0,
                            message: Some(format!("{e:#}")),
                        });
                    }
                }
            }
        }
    }
    crate::exceptions::apply(db, &to_run, &mut results);
    for id in &to_run {
        if let Some(n) = db.node(id) {
            records.insert(
                id.clone(),
                Record {
                    fingerprint: n.fingerprint.clone(),
                    contract: n.contract.as_ref().map(|c| c.fingerprint.clone()).unwrap_or_default(),
                    key: reuse[id].clone(),
                    reach: keys.kept_reach(id),
                    // An approval happened in this run; reused later, the picture is the approved one.
                    results: results
                        .iter()
                        .filter(|r| &r.node == id)
                        .cloned()
                        .map(|mut r| {
                            if r.message.as_deref().is_some_and(|m| m.starts_with("approved: ")) {
                                r.message = None;
                            }
                            r
                        })
                        .collect(),
                },
            );
        }
    }
    // Records of nodes that are gone (renamed, removed) go too.
    records.retain(|id, _| db.node(id).is_some());
    check::save_records(project, &records)?;
    keep_seen()?;
    one_timing_each(&mut results);
    let count = |st: Status| results.iter().filter(|r| r.status == st).count();
    log::record(
        project,
        "check",
        serde_json::json!({
            "nodes": scope.nodes.len(), "ms": t0.elapsed().as_millis() as u64,
            "passed": count(Status::Passed), "failed": count(Status::Failed), "slow": count(Status::Slow),
        }),
    )?;
    Ok((scope, results))
}

/// A build's timing checks (`rebuild <crate>`, `rebuild harness`, `harness start`) are one per
/// build, kept in the record of the node that had them; reused records may hold several. One of
/// each name is kept, the newest (this run's results come after the reused ones), so the total does
/// not move with what was reused.
fn one_timing_each(results: &mut Vec<CheckResult>) {
    let timing = |c: &CheckResult| c.check.starts_with("rebuild") || c.check == "harness start";
    let mut seen = std::collections::BTreeSet::new();
    let mut keep = vec![true; results.len()];
    for (i, r) in results.iter().enumerate().rev() {
        if timing(r) && !seen.insert(r.check.clone()) {
            keep[i] = false;
        }
    }
    let mut k = keep.into_iter();
    results.retain(|_| k.next().unwrap_or(true));
}

/// The programs this run took as kept instead of building them (`kept_program`).
static KEPT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Programs this run built (`the test program of nodewise`).
static BUILT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// A program this run built, for the verdict.
pub fn built_program(what: &str) {
    if let Ok(mut b) = BUILT.lock()
        && !b.iter().any(|x| x == what)
    {
        b.push(what.to_string());
    }
}

/// What this run built, and what it took from builds kept for the same sources.
pub fn programs() -> (Vec<String>, Vec<String>) {
    (BUILT.lock().map(|b| b.clone()).unwrap_or_default(), KEPT.lock().map(|k| k.clone()).unwrap_or_default())
}

/// Notes a program this run ran as kept, built earlier from exactly the same sources.
pub fn kept_program(what: &str) {
    if let Ok(mut k) = KEPT.lock() {
        if !k.iter().any(|x| x == what) {
            k.push(what.to_string());
        }
    }
}

/// What a fresh check says it reused: every check ran again; the programs it ran were built from
/// exactly these sources (their key is a hash of every source file, the lock, the flags, the
/// environment and the compiler), so building them again would give the same program.
pub fn fresh_line() -> String {
    let k = KEPT.lock().map(|k| k.clone()).unwrap_or_default();
    if k.is_empty() {
        return "fresh: every check ran again, with every program built for this run".into();
    }
    format!(
        "fresh: every check ran again; not built again: {} (kept from a build of exactly these sources, lock, flags, environment and compiler, by a hash of all of them: the same program a build would give)",
        k.join(", ")
    )
}

/// The keys of a check run, computed once per node or crate.
pub struct Keys<'a> {
    project: &'a Project,
    db: &'a Db,
    env: String,
    tree: OnceCell<String>,
    crates: RefCell<BTreeMap<String, String>>,
    reach: RefCell<BTreeMap<String, String>>,
    /// Every node by its last name (`new` for `Modes.new`), for the names a contract uses.
    names: OnceCell<BTreeMap<String, Vec<String>>>,
    /// What changed since the last check may reach (rust-analyzer's answer); None: what a node reaches
    /// is all in `db`'s links.
    since: Option<crate::own_tests::Since>,
}

impl<'a> Keys<'a> {
    pub fn new(project: &'a Project, db: &'a Db) -> Self {
        Keys {
            project,
            db,
            env: env_key(project),
            tree: OnceCell::new(),
            crates: Default::default(),
            reach: Default::default(),
            names: OnceCell::new(),
            since: None,
        }
    }

    /// Keys where what a node reaches is not in `db`'s links: a node runs again when a change since the
    /// last check reaches it.
    pub fn since(project: &'a Project, db: &'a Db, since: crate::own_tests::Since) -> Self {
        Keys { since: Some(since), ..Keys::new(project, db) }
    }

    /// Whether a change since the last check reaches the node (with [`Keys::since`]): it uses what
    /// changed, or its contract writes the name of an item that changed.
    pub fn touched(&self, id: &str) -> bool {
        let Some(s) = &self.since else { return false };
        s.nodes.as_ref().is_none_or(|n| n.contains(id))
            || self
                .db
                .node(id)
                .and_then(|n| n.contract.as_ref())
                .is_some_and(|c| contract_words(&c.text).iter().any(|w| s.names.contains(w)))
    }

    /// What a node's results depend on beyond the code: as [`Keys::reach`] gives it, with what a change
    /// since the last check reaches left out; it is what a record keeps.
    pub fn kept_reach(&self, id: &str) -> String {
        let k = self.reach(id);
        k.strip_suffix(" changed").map(str::to_string).unwrap_or(k)
    }

    /// What a node runs: its code and contract, those of everything it calls (helpers without a
    /// contract too), and the whole files they sit in (`use` lines, items no link names). A
    /// narrow `nodewise check` reruns the node when this changes.
    pub fn reach(&self, id: &str) -> String {
        if let Some(k) = self.reach.borrow().get(id) {
            return k.clone();
        }
        // (With what changed since the last check, the node's own key; what reaches it is asked.)
        let seen = if self.since.is_some() { BTreeSet::from([id.to_string()]) } else { reached(self.db, id) };
        let mut h = blake3::Hasher::new();
        h.update(self.env.as_bytes());
        let mut files = BTreeSet::new();
        for at in &seen {
            if let Some(n) = self.db.node(at) {
                h.update(at.as_bytes());
                h.update(n.fingerprint.as_bytes());
                h.update(n.contract.as_ref().map(|c| c.fingerprint.as_str()).unwrap_or("").as_bytes());
                files.insert(n.file.clone());
            }
        }
        for f in &files {
            h.update(f.as_bytes());
            h.update(
                self.db.files.iter().find(|x| &x.path == f).map(|x| x.hash.as_str()).unwrap_or("").as_bytes(),
            );
        }
        // What the names in its contract can mean: a new node of one of those names (a second
        // `new`) can change the checks the contract makes without changing anything it reaches.
        if let Some(c) = self.db.node(id).and_then(|n| n.contract.as_ref()) {
            let names = self.names.get_or_init(|| {
                let mut m: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for n in self.db.nodes.iter() {
                    let last = n.name.rsplit(['.', ':']).next().unwrap_or(&n.name).to_string();
                    m.entry(last).or_default().push(n.id.clone());
                }
                m
            });
            for w in contract_words(&c.text) {
                if let Some(ids) = names.get(&w) {
                    h.update(w.as_bytes());
                    for i in ids {
                        h.update(i.as_bytes());
                    }
                }
            }
        }
        let mut k = h.finalize().to_hex().to_string();
        if self.touched(id) {
            k.push_str(" changed");
        }
        self.reach.borrow_mut().insert(id.to_string(), k.clone());
        k
    }

    /// What a node's results depend on: every file of its crate and of the crates it depends on
    /// (what its check compiles), the project's build files and nodewise; for a node with UI examples,
    /// every file of the project (the harness) and its pictures. The same key reuses the results.
    pub fn reuse(&self, id: &str) -> String {
        let Some(n) = self.db.node(id) else { return String::new() };
        let mut h = blake3::Hasher::new();
        h.update(self.env.as_bytes());
        h.update(id.as_bytes());
        h.update(n.contract.as_ref().map(|c| c.fingerprint.as_str()).unwrap_or("").as_bytes());
        for k in crate_closure(self.project, self.db, &n.krate) {
            let ck = self.crates.borrow().get(&k).cloned();
            let ck = ck.unwrap_or_else(|| {
                let v = crate_key(self.project, self.db, &k);
                self.crates.borrow_mut().insert(k.clone(), v.clone());
                v
            });
            h.update(k.as_bytes());
            h.update(ck.as_bytes());
        }
        let ui = n
            .contract
            .as_ref()
            .and_then(|c| nodewise_contract::parse_contract(&c.text).ok())
            .is_some_and(|c| !c.ui.is_empty() || c.size.is_some());
        if ui {
            h.update(self.tree.get_or_init(|| tree_key(self.project)).as_bytes());
            for at in reached(self.db, id) {
                if let Some(m) = self.db.node(&at).filter(|m| m.kind == nodewise_core::db::Kind::Component) {
                    let dir = crate::uicheck::picture_dir(
                        &self.project.root.join(&self.project.rules.ui.pictures),
                        m,
                    );
                    h.update(dir_key(&dir).as_bytes());
                }
            }
        }
        h.finalize().to_hex().to_string()
    }
}

/// The node and everything it reaches through links.
/// The words of a contract outside its strings, each once.
fn contract_words(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in text.lines() {
        let mut in_str = false;
        let mut word = String::new();
        let mut prev = ' ';
        for ch in line.chars().chain(std::iter::once(' ')) {
            if ch == '"' && prev != '\\' {
                in_str = !in_str;
            }
            if !in_str && (ch.is_alphanumeric() || ch == '_') {
                word.push(ch);
            } else if !word.is_empty() {
                out.insert(std::mem::take(&mut word));
            }
            prev = ch;
        }
    }
    out
}

fn reached(db: &Db, id: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut queue = vec![id.to_string()];
    while let Some(at) = queue.pop() {
        if seen.insert(at.clone()) {
            for l in db.callees(&at) {
                queue.push(l.to.clone());
            }
        }
    }
    seen
}

/// What every node's results depend on beyond its crates: nodewise itself and the files at the
/// project's root (Cargo.toml, Cargo.lock, nodewise.toml, a toolchain file), and `.cargo/`.
fn env_key(project: &Project) -> String {
    let me = std::env::current_exe().ok().and_then(|e| e.metadata().ok()).and_then(|m| m.modified().ok());
    let mut h = blake3::Hasher::new();
    h.update(format!("{} {:?}", env!("CARGO_PKG_VERSION"), me).as_bytes());
    if let Ok(rd) = std::fs::read_dir(&project.root) {
        let mut files: Vec<std::path::PathBuf> =
            rd.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
        files.sort();
        for f in files {
            h.update(f.to_string_lossy().as_bytes());
            h.update(&std::fs::read(&f).unwrap_or_default());
        }
    }
    h.update(dir_key(&project.root.join(".cargo")).as_bytes());
    h.finalize().to_hex().to_string()
}

/// A crate's folder (`crates/calc-app`), from where its source files are.
fn crate_dir(db: &Db, krate: &str) -> Option<String> {
    let f = db.files.iter().find(|f| f.krate == krate)?;
    let top = if nodewise_core::rust::is_integration_test(&f.path, &f.module) { "tests/" } else { "src/" };
    Some(match f.path.find(top) {
        Some(0) => String::new(),
        Some(i) => f.path[..i].trim_end_matches('/').to_string(),
        None => f.path.rsplit_once('/').map(|x| x.0.to_string()).unwrap_or_default(),
    })
}

/// The crate and the project's crates it depends on (its `path` dependencies, all the way down).
pub fn crate_closure(project: &Project, db: &Db, krate: &str) -> BTreeSet<String> {
    let dirs: BTreeMap<String, String> =
        db.files.iter().filter_map(|f| crate_dir(db, &f.krate).map(|d| (d, f.krate.clone()))).collect();
    let mut out = BTreeSet::new();
    let mut queue = vec![krate.to_string()];
    while let Some(k) = queue.pop() {
        if !out.insert(k.clone()) {
            continue;
        }
        let Some(dir) = crate_dir(db, &k) else { continue };
        let toml = std::fs::read_to_string(project.root.join(&dir).join("Cargo.toml")).unwrap_or_default();
        for part in toml.split("path").skip(1) {
            let Some(rest) = part.trim_start().strip_prefix('=') else { continue };
            let Some(p) = rest.trim_start().strip_prefix('"').and_then(|r| r.split('"').next()) else {
                continue;
            };
            let mut parts: Vec<&str> = if dir.is_empty() { vec![] } else { dir.split('/').collect() };
            for c in p.split('/') {
                match c {
                    ".." => {
                        parts.pop();
                    }
                    "." | "" => {}
                    c => parts.push(c),
                }
            }
            if let Some(dep) = dirs.get(&parts.join("/")) {
                queue.push(dep.clone());
            }
        }
    }
    out
}

/// Every file of a crate's folder, by content.
fn crate_key(project: &Project, db: &Db, krate: &str) -> String {
    match crate_dir(db, krate) {
        Some(d) if !d.is_empty() => code_key(project, &project.root.join(d)),
        // A crate at the root: its source files (the rest of the root is in the environment).
        _ => {
            let mut h = blake3::Hasher::new();
            for f in db.files.iter().filter(|f| f.krate == krate) {
                h.update(f.path.as_bytes());
                h.update(f.hash.as_bytes());
            }
            h.update(code_key(project, &project.root.join("src")).as_bytes());
            h.finalize().to_hex().to_string()
        }
    }
}

/// Every file under a folder, by path and content: approved pictures and cargo's settings count
/// whether git ignores them or not.
fn dir_key(dir: &std::path::Path) -> String {
    let mut entries: Vec<(String, String)> = walkdir::WalkDir::new(dir)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .map(|e| {
            (
                e.path().to_string_lossy().to_string(),
                blake3::hash(&std::fs::read(e.path()).unwrap_or_default()).to_hex().to_string(),
            )
        })
        .collect();
    entries.sort();
    let mut h = blake3::Hasher::new();
    for (p, c) in entries {
        h.update(p.as_bytes());
        h.update(c.as_bytes());
    }
    h.finalize().to_hex().to_string()
}

/// Every file of the project under a folder, by path and content (not what git ignores: `work::files_under`).
fn code_key(project: &Project, dir: &std::path::Path) -> String {
    let rel = dir.strip_prefix(&project.root).unwrap_or(dir).to_string_lossy().to_string();
    let mut h = blake3::Hasher::new();
    for f in crate::work::files_under(project, &rel) {
        h.update(f.as_bytes());
        h.update(blake3::hash(&std::fs::read(project.root.join(&f)).unwrap_or_default()).as_bytes());
    }
    h.finalize().to_hex().to_string()
}

/// Every file of the project (path, size, time), but the pictures (those are in the key of their
/// component) and what git ignores (what a run writes into an ignored folder changes no result).
fn tree_key(project: &Project) -> String {
    let pictures = project.root.join(&project.rules.ui.pictures);
    let mut entries = vec![];
    for f in crate::work::files_under(project, "") {
        let p = project.root.join(&f);
        if p.starts_with(&pictures) {
            continue;
        }
        let Ok(m) = p.metadata() else { continue };
        entries.push(format!("{f} {} {:?}", m.len(), m.modified().ok()));
    }
    blake3::hash(entries.join("\n").as_bytes()).to_hex().to_string()
}

#[cfg(test)]
mod tests {
    //! Item: a result is never reused, and a node never left out of a narrow check, after a change
    //! to what it compiles or runs. Each case records a fixture as checked, makes one change, and
    //! asks whether `shout` (or `T.get`) runs again.
    use super::*;

    const LIB: &str = r#"use std::fmt::Write as _;

pub mod other;

// contract shout
//   example shout("a") = "A!"
pub fn shout(s: &str) -> String {
    bang(&up(s))
}

fn bang(s: &str) -> String {
    let mut out = String::new();
    let _ = write!(out, "{s}!");
    out
}

// contract up
//   example up("a") = "A"
pub fn up(s: &str) -> String {
    s.to_uppercase()
}

#[derive(Clone, Copy)]
pub struct T;

impl T {
    // contract T.get
    //   example T.get() = 1
    pub fn get(self) -> u8 {
        1
    }
}
"#;

    fn fixture(name: &str) -> Project {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-fixtures").join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("crates/a/src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/a\"]\n").unwrap();
        std::fs::write(root.join("nodewise.toml"), "exclude = [\"target\", \".nodewise\"]\n").unwrap();
        std::fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(root.join("crates/a/src/lib.rs"), LIB).unwrap();
        std::fs::write(root.join("crates/a/src/other.rs"), "//! Another file.\n").unwrap();
        Project::open(&root).unwrap()
    }

    fn index(p: &Project) -> Db {
        crate::index::build(p, &crate::index::source_files(p).unwrap(), false).unwrap()
    }

    /// Records every contracted node as checked, as a run would.
    fn checked(p: &Project, db: &Db) -> check::Records {
        let keys = Keys::new(p, db);
        let mut r = check::Records::new();
        for n in db.nodes.iter().filter(|n| n.contract.is_some()) {
            r.insert(
                n.id.clone(),
                Record {
                    fingerprint: n.fingerprint.clone(),
                    contract: n.contract.as_ref().unwrap().fingerprint.clone(),
                    key: keys.reuse(&n.id),
                    reach: keys.reach(&n.id),
                    results: vec![],
                },
            );
        }
        r
    }

    /// After `change` to the fixture's lib.rs: whether `node` is in a narrow check's scope, and
    /// whether its reuse key changed.
    fn after(name: &str, node: &str, change: impl Fn(&str) -> String) -> (bool, bool) {
        let p = fixture(name);
        let db = index(&p);
        let records = checked(&p, &db);
        let lib = p.root.join("crates/a/src/lib.rs");
        let new = change(&std::fs::read_to_string(&lib).unwrap());
        std::fs::write(&lib, new).unwrap();
        let db = index(&p);
        let keys = Keys::new(&p, &db);
        let id = db.resolve(node).unwrap().id.clone();
        let scope = check::scope(&db, &records, &[], false, &|i| keys.reach(i)).unwrap();
        (scope.nodes.contains(&id), records[&id].key != keys.reuse(&id))
    }

    #[test]
    fn a_failed_result_is_never_reused() {
        let p = fixture("reuse");
        let db = index(&p);
        let mut records = checked(&p, &db);
        let id = db.resolve("shout").unwrap().id.clone();
        let key = Keys::new(&p, &db).reuse(&id);
        let r = records.get_mut(&id).unwrap();
        r.key = key.clone();
        let result = |status| CheckResult {
            node: id.clone(),
            check: "example 1".into(),
            text: String::new(),
            status,
            ms: 0.0,
            message: None,
        };
        r.results = vec![result(Status::Passed)];
        assert!(reusable(r, &key));
        r.results.push(result(Status::Failed));
        assert!(!reusable(r, &key));
    }

    #[test]
    fn a_node_that_failed_runs_again_with_nothing_changed() {
        let p = fixture("failed");
        let db = index(&p);
        let mut records = checked(&p, &db);
        let id = db.resolve("shout").unwrap().id.clone();
        records.get_mut(&id).unwrap().results.push(CheckResult {
            node: id.clone(),
            check: "example 1".into(),
            text: String::new(),
            status: Status::Failed,
            ms: 0.0,
            message: None,
        });
        let keys = Keys::new(&p, &db);
        let scope = check::scope(&db, &records, &[], false, &|i| keys.reach(i)).unwrap();
        assert_eq!(scope.nodes, vec![id]);
    }

    #[test]
    fn nothing_changed_reruns_nothing() {
        assert_eq!(after("same", "shout", |s| s.to_string()), (false, false));
    }

    #[test]
    fn a_signature_change_reruns() {
        assert_eq!(after("signature", "T.get", |s| s.replace("get(self)", "get(&self)")), (true, true));
    }

    #[test]
    fn an_edit_made_without_its_check_reruns() {
        // `--no-check` leaves the records as they were: the next check sees the change.
        assert_eq!(
            after("no-check", "shout", |s| s.replace("bang(&up(s))", "bang(&up(s.trim()))")),
            (true, true)
        );
    }

    #[test]
    fn a_change_of_use_lines_reruns() {
        assert_eq!(
            after("use", "shout", |s| s.replace("use std::fmt::Write as _;", "use std::fmt::Write;")),
            (true, true)
        );
    }

    #[test]
    fn a_change_to_a_helper_without_a_contract_reruns_its_callers() {
        assert_eq!(after("helper", "shout", |s| s.replace("\"{s}!\"", "\"{s}!!\"")), (true, true));
    }

    #[test]
    fn a_change_to_a_callee_body_reruns_its_callers() {
        assert_eq!(
            after("callee", "shout", |s| s.replace("s.to_uppercase()", "s.to_ascii_uppercase()")),
            (true, true)
        );
    }

    #[test]
    fn a_new_node_of_a_name_a_contract_uses_reruns_it() {
        // A second `get`, in another file: what `T.get()` in the contract means can change with
        // nothing it reaches changed. A new node of a name no contract uses reruns nothing.
        for (name, code, reruns) in [
            ("name", "pub struct U;\n\nimpl U {\n    pub fn get(&self) -> u8 {\n        2\n    }\n}\n", true),
            ("other_name", "pub fn unrelated() {}\n", false),
        ] {
            let p = fixture(name);
            let db = index(&p);
            let records = checked(&p, &db);
            let other = p.root.join("crates/a/src/other.rs");
            std::fs::write(&other, format!("//! Another file.\n\n{code}")).unwrap();
            let db = index(&p);
            let keys = Keys::new(&p, &db);
            let id = db.resolve("T.get").unwrap().id.clone();
            let scope = check::scope(&db, &records, &[], false, &|i| keys.reach(i)).unwrap();
            assert_eq!(scope.nodes.contains(&id), reruns, "{name}");
        }
    }

    /// With what changed since the last check (the files' hashes then) and who uses it, as far as it
    /// goes (here by the index's name links, rust-analyzer in use): whether each node runs again.
    fn since_scope(name: &str, file: &str, change: impl Fn(&str) -> String, ids: &[&str]) -> Vec<bool> {
        let p = fixture(name);
        let lib = p.root.join("crates/a/src/lib.rs");
        let src = std::fs::read_to_string(&lib).unwrap();
        let src = src
            .replace("pub mod other;", "pub mod other;\npub mod third;")
            .replace("write!(out, \"{s}!\")", "write!(out, \"{s}{}\", other::tail())");
        std::fs::write(&lib, src).unwrap();
        std::fs::write(
            p.root.join("crates/a/src/other.rs"),
            "//! Another file.\n\npub fn tail() -> &'static str {\n    \"!\"\n}\n",
        )
        .unwrap();
        std::fs::write(p.root.join("crates/a/src/third.rs"), "pub fn unrelated() -> u8 {\n    1\n}\n")
            .unwrap();
        let db = index(&p);
        let nothing = crate::own_tests::Since { nodes: Some(BTreeSet::new()), names: BTreeSet::new() };
        let keys = Keys::since(&p, &db, nothing);
        let mut records = checked(&p, &db);
        for (id, r) in records.iter_mut() {
            r.reach = keys.kept_reach(id);
        }
        let hashes: BTreeMap<String, String> =
            db.files.iter().map(|f| (f.path.clone(), f.hash.clone())).collect();
        let path = p.root.join(file);
        // As a change writes it: its text before is known.
        let was = std::fs::read(&path).unwrap();
        std::fs::write(&path, change(&String::from_utf8_lossy(&was))).unwrap();
        let was = BTreeMap::from([(path.clone(), Some(was))]);
        let db = index(&p);
        let up = |start: &[usize]| -> anyhow::Result<Option<(BTreeSet<usize>, BTreeSet<String>)>> {
            let mut seen = BTreeSet::new();
            let mut todo = start.to_vec();
            while let Some(i) = todo.pop() {
                if seen.insert(i) {
                    for l in db.callers(&db.nodes[i].id) {
                        todo.extend(db.nodes.iter().position(|n| n.id == l.from));
                    }
                }
            }
            Ok(Some((seen, BTreeSet::new())))
        };
        let since = crate::own_tests::since(&p, &db, &hashes, &was, &up).unwrap();
        let keys = Keys::since(&p, &db, since);
        let scope = check::scope(&db, &records, &[], false, &|i| keys.reach(i)).unwrap();
        ids.iter().map(|i| scope.nodes.contains(&db.resolve(i).unwrap().id)).collect()
    }

    #[test]
    fn a_change_reruns_the_checked_nodes_that_use_it_and_only_those() {
        let ids = ["shout", "up", "T.get"];
        let tail = since_scope("since-tail", "crates/a/src/other.rs", |s| s.replace("\"!\"", "\"!!\""), &ids);
        assert_eq!(tail, [true, false, false], "shout uses bang, which uses tail");
        let apart = since_scope("since-apart", "crates/a/src/third.rs", |s| s.replace('1', "2"), &ids);
        assert_eq!(apart, [false, false, false], "nothing uses unrelated");
        let same = since_scope("since-same", "crates/a/src/third.rs", |s| s.to_string(), &ids);
        assert_eq!(same, [false, false, false]);
    }
}
