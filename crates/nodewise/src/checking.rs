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
pub fn check_scoped(project: &Project, db: &Db, nodes: &[String], all: bool, approve: bool) -> Result<(check::Scope, Vec<CheckResult>)> {
    check_scoped_with(project, db, nodes, all, approve, false)
}

/// The same; `fresh` runs every node in scope, reusing nothing (`nodewise check --fresh`).
pub fn check_scoped_with(project: &Project, db: &Db, nodes: &[String], all: bool, approve: bool, fresh: bool) -> Result<(check::Scope, Vec<CheckResult>)> {
    check_inner(project, db, nodes, all, approve, fresh, false).map(|(s, mut r, _)| {
        if all {
            r.extend(crate::prose::check(project));
            r.extend(crate::commands::check(project));
            r.extend(own_tests(project, db, None));
        }
        (s, r)
    })
}

/// The check after a change: what the change reaches. Nodes that failed before and reach
/// nothing that changed are not run again (this change can neither fix nor break them); they are
/// returned by name, for one line.
pub fn check_after_change(project: &Project, db: &Db) -> Result<(check::Scope, Vec<CheckResult>, Vec<String>)> {
    check_inner(project, db, &[], false, false, false, true)
}

/// Held while checks are written and run: one nodewise process at a time in a project's check folder (the
/// first command's background check run, a change's verdict, a `nodewise check`). Released when dropped.
struct CheckLock(#[allow(dead_code)] std::fs::File);

impl CheckLock {
    fn take(project: &Project) -> Option<CheckLock> {
        use std::os::unix::io::AsRawFd;
        let dir = project.state_dir();
        let _ = std::fs::create_dir_all(&dir);
        let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("check.lock")).ok()?;
        // SAFETY: flock on a descriptor this File owns for as long as the lock lives.
        let r = crate::timing::part("check lock wait", || unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) });
        (r == 0).then_some(CheckLock(f))
    }
}

/// Every change is compiled: the crates of the changed files that no check of this run built
/// (no contract reaches the change) get a `cargo check` of their own, all targets; a changed
/// workspace manifest, the whole workspace. A compile error fails the verdict like a check.
pub fn compile_unbuilt(project: &Project, db: &Db, files: &[String], results: &[CheckResult]) -> Vec<CheckResult> {
    let built: BTreeSet<&str> = results.iter().filter_map(|r| db.node(&r.node)).map(|n| n.krate.as_str()).collect();
    // The crate of each changed file: a source file's, or a manifest's or build script's own.
    let mut crates: BTreeSet<String> = BTreeSet::new();
    for f in files {
        let krate = db.files.iter().find(|x| &x.path == f).map(|x| x.krate.clone()).or_else(|| db.node(f).map(|n| n.krate.clone()));
        if let Some(k) = krate {
            // (A check builds a crate's own code, not its integration tests.)
            if !built.contains(k.as_str()) || db.files.iter().any(|x| &x.path == f && nodewise_core::rust::is_integration_test(&x.path, &x.module)) {
                crates.insert(k);
            }
        }
    }
    let mut out = vec![];
    for k in crates {
        let manifest = db.nodes.iter().find(|n| n.kind == nodewise_core::db::Kind::Manifest && n.krate == k).map(|n| n.file.clone());
        // `cargo check` runs the full rustc frontend (types, traits, borrowck, const eval) without
        // LLVM codegen or linking: ~0.5 s instead of 5-14 s, catching every compile error.
        let known = crate::modules::crates(project).into_iter().find(|(name, _)| *name == k).map(|(_, c)| c);
        let mut args: Vec<String> = vec!["check".into(), "--message-format=json".into(), "--keep-going".into()];
        match (&known, &manifest, k.is_empty()) {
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
                let feats = project.rules.rust.features.get(&c.package).map(|f| f.join(",")).unwrap_or_default();
                if !feats.is_empty() {
                    args.extend(["--features".to_string(), feats]);
                }
                if no_def {
                    args.push("--no-default-features".into());
                }
            }
            (None, Some(m), false) => args.extend(["--manifest-path".to_string(), m.clone()]),
            (None, None, false) => continue,
        }
        if let Some(prof) = &project.rules.build.profile {
            args.extend(["--profile".to_string(), prof.clone()]);
        }
        let name = if k.is_empty() { "the workspace".to_string() } else { k.clone() };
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
                    if results.iter().chain(&out).any(|c| c.message.as_deref().is_some_and(|m| m.contains(&r))) {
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
                    let lines: Vec<&str> = all.lines().filter(|l| !l.starts_with('{') && !l.starts_with("nodewise-") && !l.trim().is_empty() && !l.trim_start().starts_with("Compiling ") && !l.trim_start().starts_with("Checking ")).collect();
                    let from = lines.iter().position(|l| l.starts_with("error")).unwrap_or(lines.len().saturating_sub(12));
                    let text = lines[from..].iter().take(12).copied().collect::<Vec<_>>().join("\n");
                    if text.is_empty() { format!("cargo ended with {} and said nothing", o.status) } else { text }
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
            text: format!("cargo check {name} (no check of this change built it)"),
            status,
            ms: started.elapsed().as_secs_f64() * 1000.0,
            message,
        });
    }
    out
}

/// Runs the project's own tests (`[checks] unit_tests`, `integration_tests`): of the crates that hold
/// one of the changed `files` or use such a crate; of all without `files`.
pub fn own_tests(project: &Project, db: &Db, files: Option<&[String]>) -> Vec<CheckResult> {
    let rules = &project.rules.checks;
    if db.js || !(rules.unit_tests || rules.integration_tests) {
        return vec![];
    }
    let integration = |n: &nodewise_core::db::Node| nodewise_core::rust::is_integration_test(&n.file, &n.module);
    let tests: Vec<&nodewise_core::db::Node> = db.nodes.iter().filter(|n| n.kind == nodewise_core::db::Kind::Test && if integration(n) { rules.integration_tests } else { rules.unit_tests }).collect();
    let changed: Option<BTreeSet<String>> = files.map(|files| files.iter().filter_map(|f| db.files.iter().find(|x| &x.path == f).map(|x| x.krate.clone()).or_else(|| db.node(f).map(|n| n.krate.clone()))).collect());
    let mut krates: BTreeSet<&str> = tests.iter().map(|n| n.krate.as_str()).collect();
    if let Some(changed) = &changed {
        krates.retain(|k| crate_closure(project, db, k).iter().any(|c| changed.contains(c)));
    }
    let mut out = vec![];
    for k in krates {
        let own: Vec<&&nodewise_core::db::Node> = tests.iter().filter(|n| n.krate == k).collect();
        let Ok((pkg, dir, lib)) = crate::work::package_of(project, &own[0].file) else { continue };
        let mut args: Vec<String> = ["test", "--no-fail-fast", "--message-format=json", "-p", &pkg].map(String::from).into();
        if own.iter().any(|n| integration(n)) {
            args.extend(["--test".to_string(), "*".into()]);
        }
        if own.iter().any(|n| !integration(n)) {
            if lib {
                args.push("--lib".into());
            }
            let src = project.root.join(&dir).join("src");
            if src.join("main.rs").is_file() || src.join("bin").is_dir() {
                args.push("--bins".into());
            }
        }
        if let Some(prof) = &project.rules.build.profile {
            args.extend(["--profile".to_string(), prof.clone()]);
        }
        if let Some(f) = project.rules.rust.features.get(&pkg).filter(|f| !f.is_empty()) {
            args.extend(["--features".to_string(), f.join(",")]);
        }
        if project.rules.rust.no_default_features.contains(&pkg) {
            args.push("--no-default-features".into());
        }
        let started = std::time::Instant::now();
        nodewise_core::builddir::before(project, "tests");
        let env = project.build_env_for("tests");
        let queue = crate::work::queue_of(project);
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let run = crate::work::run_queued(project, "tests", false, |big| {
            let mut c = crate::work::queued(&queue, big, "cargo", &argv);
            c.current_dir(&project.root).envs(env.iter().map(|(k, v)| (k, v)));
            c
        });
        nodewise_core::builddir::after(project, "tests");
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        let whole = db.nodes.iter().find(|n| n.kind == nodewise_core::db::Kind::Manifest && n.krate == k).map_or("Cargo.toml", |n| n.file.as_str());
        let result = |node: &str, text: String, ms: f64, failed: Option<String>| CheckResult {
            node: node.to_string(),
            check: "test".into(),
            text,
            status: if failed.is_some() { Status::Failed } else { Status::Passed },
            ms,
            message: failed,
        };
        let o = match run {
            Ok((o, _, _)) => o,
            Err(e) => {
                out.push(result(whole, format!("the tests of {pkg}"), ms, Some(format!("they could not run: {e:#}"))));
                continue;
            }
        };
        let (errors, lines) = crate::work::read_cargo_output(&String::from_utf8_lossy(&o.stdout));
        let mut failed_here = false;
        for (name, passed) in lines.iter().filter_map(|l| test_line(l)) {
            let last = name.rsplit("::").next().unwrap_or(name);
            let named: Vec<&nodewise_core::db::Node> = db.nodes.iter().filter(|n| n.krate == k && n.name == last && n.kind == nodewise_core::db::Kind::Test).collect();
            let node = if let [n] = named.as_slice() { n.id.as_str() } else { whole };
            // What it printed: up to the next test's, or the list of those that failed.
            let said = || {
                let head = format!("---- {name} stdout ----");
                let said: Vec<&str> = lines.iter().skip_while(|l| **l != head).skip(1).take_while(|l| !l.starts_with("---- ") && *l != "failures:").map(String::as_str).filter(|l| !l.trim().is_empty() && !l.starts_with("note: run with")).collect();
                said.join("\n")
            };
            failed_here |= !passed;
            out.push(result(node, name.to_string(), 0.0, (!passed).then(said)));
        }
        // No test says why: they do not compile, or one stopped the program.
        if !o.status.success() && !failed_here {
            let why: Vec<&str> = errors.iter().map(|e| e.rendered.trim_end()).collect();
            let err = String::from_utf8_lossy(&o.stderr);
            let last: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
            let why = if why.is_empty() { last[last.len().saturating_sub(12)..].join("\n") } else { why.join("\n") };
            out.push(result(whole, format!("the tests of {pkg}"), ms, Some(format!("they did not run:\n{why}"))));
        }
    }
    out
}

// contract test_line
//   example test_line("test common::adds ... ok") = Some(("common::adds", true))
//   example test_line("test adds ... FAILED") = Some(("adds", false))
//   example test_line("test adds - should panic ... ok") = Some(("adds", true))
//   example test_line("test slow ... ignored") = None
//   example test_line("test result: ok. 1 passed") = None
/// A line of a test program: the test, and whether it passed.
fn test_line(line: &str) -> Option<(&str, bool)> {
    let (name, how) = line.strip_prefix("test ")?.split_once(" ... ")?;
    let name = name.trim_end_matches(" - should panic");
    match how.trim() {
        "ok" => Some((name, true)),
        how if how.starts_with("FAILED") => Some((name, false)),
        _ => None,
    }
}

fn check_inner(project: &Project, db: &Db, nodes: &[String], all: bool, approve: bool, fresh: bool, after_change: bool) -> Result<(check::Scope, Vec<CheckResult>, Vec<String>)> {
    crate::warm::yield_to_change(project);
    let _lock = CheckLock::take(project);
    let mut records = check::load_records(project);
    let keys = Keys::new(project, db);
    let mut scope = check::scope(db, &records, nodes, all, &|id| keys.reach(id))?;
        // Without the precise links (rust-analyzer's, still to come or stale), who calls what is known
        // from names only, which can miss a caller: a change then checks every node of its crate and of
        // the crates that use it. Wider, never narrower.
        if !all && (!db.scip_ran || !db.scip_stale.is_empty()) {
            let changed: BTreeSet<String> = scope
                .why
                .iter()
                .filter(|(_, w)| ["body changed", "contract changed", "code it runs changed"].contains(&w.as_str()))
                .filter_map(|(id, _)| db.node(id).map(|n| n.krate.clone()))
                .collect();
            if !changed.is_empty() {
                let crates: BTreeSet<String> = db.files.iter().map(|f| f.krate.clone()).collect();
                let users: BTreeSet<String> = crates.into_iter().filter(|k| crate_closure(project, db, k).iter().any(|c| changed.contains(c))).collect();
                for n in db.nodes.iter().filter(|n| n.contract.is_some() && users.contains(&n.krate)) {
                    scope.why.entry(n.id.clone()).or_insert_with(|| "in a crate the change reaches (the precise links are not built yet)".into());
                }
                scope.nodes = scope.why.keys().cloned().collect();
            }
        }
    let mut before: Vec<String> = vec![];
    if after_change {
        // Not those that failed because their package did not build: any change may have fixed that.
                let old: Vec<String> = scope
                    .nodes
                    .iter()
                    .filter(|id| scope.why.get(*id).is_some_and(|w| w == "failed at its last run"))
                    .filter(|id| !records.get(*id).is_some_and(|r| r.results.iter().any(|c| c.message.as_deref().is_some_and(|m| m.contains("does not build") || m.contains("does not compile")))))
                    .cloned()
                    .collect();
        scope.nodes.retain(|id| !old.contains(id));
        before = old;
    }
    if scope.nodes.is_empty() {
        return Ok((scope, vec![], before));
    }
    let t0 = std::time::Instant::now();
    // A node whose sources are all as at its last run (its crate and the crates it depends on,
    // the build files, nodewise) keeps that run's results.
    let reuse: BTreeMap<String, String> = scope.nodes.iter().map(|id| (id.clone(), keys.reuse(id))).collect();
    let mut results: Vec<CheckResult> = vec![];
    let mut to_run: Vec<String> = vec![];
    for id in &scope.nodes {
        match records.get(id) {
            Some(r) if !approve && !fresh && !r.key.is_empty() && r.key == reuse[id] && !r.results.is_empty() => {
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
            one_timing_each(&mut results);
            return Ok((scope, results, before));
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
                    if n.contract.as_ref().and_then(|c| nodewise_contract::parse_contract(&c.text).ok()).is_some_and(|c| !c.ui.is_empty() || c.size.is_some()) {
                        results.push(CheckResult { node: id.clone(), check: "ui".into(), text: "the UI examples".into(), status: Status::Failed, ms: 0.0, message: Some(format!("{e:#}")) });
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
                    reach: keys.reach(id),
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
    Ok((scope, results, before))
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
}

impl<'a> Keys<'a> {
    pub fn new(project: &'a Project, db: &'a Db) -> Self {
        Keys { project, db, env: env_key(project), tree: OnceCell::new(), crates: Default::default(), reach: Default::default(), names: OnceCell::new() }
    }

    /// What a node runs: its code and contract, those of everything it calls (helpers without a
    /// contract too), and the whole files they sit in (`use` lines, items no link names). A
    /// narrow `nodewise check` reruns the node when this changes.
    pub fn reach(&self, id: &str) -> String {
        if let Some(k) = self.reach.borrow().get(id) {
            return k.clone();
        }
        let seen = reached(self.db, id);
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
            h.update(self.db.files.iter().find(|x| &x.path == f).map(|x| x.hash.as_str()).unwrap_or("").as_bytes());
        }
        // What the names in its contract can mean: a new node of one of those names (a second
        // `new`) can change the checks the contract makes without changing anything it reaches.
        if let Some(c) = self.db.node(id).and_then(|n| n.contract.as_ref()) {
            let names = self.names.get_or_init(|| {
                let mut m: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for n in &self.db.nodes {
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
        let k = h.finalize().to_hex().to_string();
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
        let ui = n.contract.as_ref().and_then(|c| nodewise_contract::parse_contract(&c.text).ok()).is_some_and(|c| !c.ui.is_empty() || c.size.is_some());
        if ui {
            h.update(self.tree.get_or_init(|| tree_key(self.project)).as_bytes());
            for at in reached(self.db, id) {
                if let Some(m) = self.db.node(&at).filter(|m| m.kind == nodewise_core::db::Kind::Component) {
                    let dir = crate::uicheck::picture_dir(&self.project.root.join(&self.project.rules.ui.pictures), m);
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
        let mut files: Vec<std::path::PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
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
fn crate_closure(project: &Project, db: &Db, krate: &str) -> BTreeSet<String> {
    let dirs: BTreeMap<String, String> = db.files.iter().filter_map(|f| crate_dir(db, &f.krate).map(|d| (d, f.krate.clone()))).collect();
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
            let Some(p) = rest.trim_start().strip_prefix('"').and_then(|r| r.split('"').next()) else { continue };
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
        Some(d) if !d.is_empty() => dir_key(&project.root.join(d)),
        // A crate at the root: its source files (the rest of the root is in the environment).
        _ => {
            let mut h = blake3::Hasher::new();
            for f in db.files.iter().filter(|f| f.krate == krate) {
                h.update(f.path.as_bytes());
                h.update(f.hash.as_bytes());
            }
            h.update(dir_key(&project.root.join("src")).as_bytes());
            h.finalize().to_hex().to_string()
        }
    }
}

/// Every file under a folder (not `target`), by path and content.
fn dir_key(dir: &std::path::Path) -> String {
    let mut entries = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if p.file_name().is_some_and(|n| n != "target" && n != ".nodewise" && n != ".git") {
                    stack.push(p);
                }
            } else {
                entries.push((p.to_string_lossy().to_string(), blake3::hash(&std::fs::read(&p).unwrap_or_default()).to_hex().to_string()));
            }
        }
    }
    entries.sort();
    let mut h = blake3::Hasher::new();
    for (p, c) in entries {
        h.update(p.as_bytes());
        h.update(c.as_bytes());
    }
    h.finalize().to_hex().to_string()
}

/// Every file under the project (path, size, time), but `.git`, `.nodewise`, the target folder and the
/// pictures (those are in the key of their component).
fn tree_key(project: &Project) -> String {
    let skip: Vec<std::path::PathBuf> = vec![
        project.root.join(".git"),
        project.state_dir(),
        project.target_dir(),
        project.root.join("target"),
        project.root.join(&project.rules.ui.pictures),
    ];
    let mut entries = vec![];
    let mut stack = vec![project.root.clone()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if skip.contains(&p) {
                continue;
            }
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                stack.push(p);
            } else {
                entries.push(format!("{} {} {:?}", p.display(), m.len(), m.modified().ok()));
            }
        }
    }
    entries.sort();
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
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-fixtures").join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("crates/a/src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/a\"]\n").unwrap();
        std::fs::write(root.join("nodewise.toml"), "exclude = [\"target\", \".nodewise\"]\n").unwrap();
        std::fs::write(root.join("crates/a/Cargo.toml"), "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n").unwrap();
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
        assert_eq!(after("no-check", "shout", |s| s.replace("bang(&up(s))", "bang(&up(s.trim()))")), (true, true));
    }

    #[test]
    fn a_change_of_use_lines_reruns() {
        assert_eq!(after("use", "shout", |s| s.replace("use std::fmt::Write as _;", "use std::fmt::Write;")), (true, true));
    }

    #[test]
    fn a_change_to_a_helper_without_a_contract_reruns_its_callers() {
        assert_eq!(after("helper", "shout", |s| s.replace("\"{s}!\"", "\"{s}!!\"")), (true, true));
    }

    #[test]
    fn a_change_to_a_callee_body_reruns_its_callers() {
        assert_eq!(after("callee", "shout", |s| s.replace("s.to_uppercase()", "s.to_ascii_uppercase()")), (true, true));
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
}
