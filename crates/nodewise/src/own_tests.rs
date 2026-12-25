//! The project's own tests (`#[test]` functions): which a change reaches, and their run. The items a change
//! touched (`reach.rs`), and since the last run any file that differs, are asked of rust-analyzer: who uses
//! them, and who uses those, as far as it goes; the tests among them run, and rust-analyzer lists the tests
//! of their files only. A test that passed and that no change reached since is not run again
//! (`.nodewise/tests.json`). Nothing is chosen on a guess: without rust-analyzer no test is taken as passed
//! or not reached, and a use rust-analyzer cannot place (in a macro's body) runs the tests of its package.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::Instant;

use nodewise_core::config::Project;
use nodewise_core::db::{Db, Node};

use crate::check::{CheckResult, Status};
use crate::lsp::FoundTest;
use crate::reach::{loose_id, scan, unit_at};

/// Which tests to look at.
#[derive(Clone, Copy, PartialEq)]
pub enum Ask<'a> {
    /// After a change of these files: those it reaches.
    Change(&'a [String]),
    /// After a change of these files that does not compile: none run, and those it reaches run next time.
    Broken(&'a [String]),
    /// All but those unchanged since they passed.
    All,
    /// All.
    Fresh,
}

/// What a test's last run said.
#[derive(Clone, Serialize, Deserialize)]
struct Last {
    /// What every test depends on at its last run ([`env_key`]); empty: run it again.
    key: String,
    passed: bool,
    /// The file it is in.
    #[serde(default)]
    file: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Records {
    /// By package and name (`pkg convert::tests::adds`).
    tests: BTreeMap<String, Last>,
    /// Files changed since their tests ran: the change did not compile.
    owed: BTreeSet<String>,
    /// Packages with tests rust-analyzer does not list.
    unlisted: BTreeSet<String>,
    /// The Rust files as at the last choice (path -> hash): one that differs changed since.
    #[serde(default)]
    hashes: BTreeMap<String, String>,
    /// Each package's files that are no Rust (by its folder), as one hash, as at the last choice.
    #[serde(default)]
    data: BTreeMap<String, String>,
}

/// A Cargo package of the project.
struct Package {
    name: String,
    /// Its folder, from the project's root.
    dir: String,
    /// The folders of the project's packages it uses.
    uses: Vec<String>,
    lib: bool,
    bins: bool,
    integration: bool,
    proc_macro: bool,
}

/// A test and where it is.
struct Test {
    found: FoundTest,
    /// The unit that holds it.
    at: String,
}

impl Test {
    fn id(&self) -> String {
        format!("{} {}", self.found.package, self.found.path)
    }

    fn integration(&self) -> bool {
        self.found.target[0] == "--test"
    }
}

/// Runs the tests asked for, of the kinds nodewise.toml has on (`[checks] unit_tests`,
/// `integration_tests`): their results, and a line on how many ran.
pub fn run(project: &Project, db: &Db, ask: Ask) -> (Vec<CheckResult>, Option<String>) {
    let rules = &project.rules.checks;
    // (Nor in nodewise's own runs in the background.)
    if db.js
        || !(rules.unit_tests || rules.integration_tests)
        || std::env::var_os("NODEWISE_WARM_CHILD").is_some()
    {
        return (vec![], None);
    }
    let file = project.state_dir().join("tests.json");
    let mut rec: Records =
        std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let packages = packages(project, db);
    let out = match ask {
        Ask::Broken(files) => {
            rec.owed.extend(files.iter().cloned());
            (vec![], None)
        }
        _ if packages.is_empty() => (vec![], None),
        _ => {
            let files: Option<BTreeSet<String>> = match ask {
                Ask::Change(files) => Some(files.iter().chain(&rec.owed).cloned().collect()),
                _ => None,
            };
            let reached = reached(&packages, files.as_ref());
            match crate::timing::part("test choice", || {
                choose(project, db, ask, files.as_ref(), &packages, &reached, &rec)
            }) {
                Ok(choice) => {
                    rec.hashes = choice.hashes.clone();
                    let env = choice.env.clone();
                    let out = run_chosen(project, db, &packages, choice, &mut rec);
                    // As the run left them: a first `cargo test` writes `Cargo.lock`, which is no change.
                    rec.data = data_keys(project, &packages);
                    let now = env_key(project);
                    for l in rec.tests.values_mut().filter(|l| l.key == env) {
                        l.key = now.clone();
                    }
                    out
                }
                // No test is taken as passed or as not reached without rust-analyzer's answer: the
                // tests fail to run, and the change's files stay owed to the next run.
                Err(why) => {
                    rec.owed.extend(files.into_iter().flatten());
                    let failed = CheckResult {
                        node: "tests".into(),
                        check: "tests".into(),
                        text: "the tests the change reaches".into(),
                        status: Status::Failed,
                        ms: 0.0,
                        message: Some(why),
                    };
                    (
                        vec![failed],
                        Some("tests: none run, as rust-analyzer did not say which the change reaches".into()),
                    )
                }
            }
        }
    };
    let _ = std::fs::write(&file, serde_json::to_vec(&rec).unwrap_or_default());
    out
}

/// The packages with a changed file, and those that use them; all of them without files, or with a file of none.
fn reached(packages: &[Package], files: Option<&BTreeSet<String>>) -> BTreeSet<String> {
    let all = || packages.iter().map(|p| p.name.clone()).collect();
    let Some(files) = files else { return all() };
    let Some(changed) = files.iter().map(|f| package_of(packages, f)).collect::<Option<Vec<&Package>>>()
    else {
        return all();
    };
    packages
        .iter()
        .filter(|p| closure(packages, p).iter().any(|c| changed.iter().any(|x| x.dir == c.dir)))
        .map(|p| p.name.clone())
        .collect()
}

fn package_of<'a>(packages: &'a [Package], file: &str) -> Option<&'a Package> {
    packages
        .iter()
        .filter(|p| p.dir.is_empty() || file.strip_prefix(&p.dir).is_some_and(|r| r.starts_with('/')))
        .max_by_key(|p| p.dir.len())
}

/// A package and all the project's it uses.
fn closure<'a>(packages: &'a [Package], p: &'a Package) -> Vec<&'a Package> {
    let mut out: Vec<&Package> = vec![];
    let mut todo = vec![p];
    while let Some(p) = todo.pop() {
        if !out.iter().any(|o| o.dir == p.dir) {
            out.push(p);
            todo.extend(packages.iter().filter(|o| p.uses.contains(&o.dir)));
        }
    }
    out
}

/// The project's packages that use one of these crates, through any number of others (themselves left out),
/// and whether any is a library.
pub(crate) fn dependents(project: &Project, db: &Db, crates: &BTreeSet<String>) -> (Vec<String>, bool) {
    let all = packages(project, db);
    let named = |p: &Package| crates.contains(&p.name.replace('-', "_"));
    let users: Vec<&Package> =
        all.iter().filter(|p| !named(p) && closure(&all, p).iter().any(|c| named(c))).collect();
    (users.iter().map(|p| p.name.clone()).collect(), users.iter().any(|p| p.lib))
}

/// The project's packages, as `cargo metadata` says.
fn packages(project: &Project, db: &Db) -> Vec<Package> {
    let mut out: Vec<Package> = vec![];
    for root in crate::index::scip_roots(project, db) {
        let Ok(o) = std::process::Command::new("cargo")
            .args(["metadata", "--no-deps", "--format-version", "1"])
            .current_dir(&root)
            .output()
        else {
            continue;
        };
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&o.stdout) else { continue };
        let roots = [project.root.clone(), std::fs::canonicalize(&project.root).unwrap_or_default()];
        let dir_of = |p: &str| -> Option<String> {
            roots
                .iter()
                .find_map(|r| Path::new(p).strip_prefix(r).ok())
                .map(|d| d.to_string_lossy().to_string())
        };
        for p in v["packages"].as_array().into_iter().flatten() {
            let (Some(name), Some(dir)) = (
                p["name"].as_str(),
                p["manifest_path"].as_str().and_then(|m| dir_of(m.strip_suffix("/Cargo.toml")?)),
            ) else {
                continue;
            };
            if out.iter().any(|o| o.dir == dir) {
                continue;
            }
            let has = |kinds: &[&str]| {
                p["targets"].as_array().into_iter().flatten().any(|t| {
                    t["test"].as_bool() != Some(false)
                        && t["kind"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|k| k.as_str().is_some_and(|k| kinds.contains(&k)))
                })
            };
            out.push(Package {
                name: name.into(),
                dir,
                uses: p["dependencies"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|d| dir_of(d["path"].as_str()?))
                    .collect(),
                lib: has(&["lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"]),
                bins: has(&["bin"]),
                integration: has(&["test"]),
                proc_macro: has(&["proc-macro"]),
            });
        }
    }
    out
}

/// What to run, and why the rest is not.
struct Choice {
    tests: Vec<Test>,
    /// By the test's index: what it depends on beyond the code ([`env_key`]).
    keys: Vec<String>,
    run: BTreeSet<usize>,
    unchanged: usize,
    apart: usize,
    unknown: usize,
    reached: BTreeSet<String>,
    /// The Rust files as they are now: the next choice starts from them.
    hashes: BTreeMap<String, String>,
    /// What every test depends on beyond the code, now ([`env_key`]).
    env: String,
}

fn choose(
    project: &Project,
    db: &Db,
    ask: Ask,
    files: Option<&BTreeSet<String>>,
    packages: &[Package],
    reached: &BTreeSet<String>,
    rec: &Records,
) -> Result<Choice, String> {
    let rules = &project.rules.checks;
    crate::lsp::require(project).map_err(|e| format!("{e:#}"))?;
    let env = env_key(project);
    let hashes: BTreeMap<String, String> =
        db.files.iter().map(|f| (f.path.clone(), f.hash.clone())).collect();
    let data = data_keys(project, packages);
    // What changed: the files the change names, and those that differ from the last choice.
    let mut since: BTreeSet<String> = files.cloned().unwrap_or_default();
    if !rec.hashes.is_empty() {
        since.extend(hashes.iter().filter(|(f, h)| rec.hashes.get(*f) != Some(*h)).map(|(f, _)| f.clone()));
        since.extend(rec.hashes.keys().filter(|f| !hashes.contains_key(*f)).cloned());
    }
    let was = crate::journal::originals();
    let changed = changed(project, db, &since, &rec.owed, packages, &rec.hashes, &was);
    // Packages a change reaches as a whole (an item gone, an `impl`, a `pub use`, files that are no Rust).
    let mut wide: BTreeSet<String> = changed.packages.clone();
    for (dir, h) in &data {
        if rec.data.get(dir).is_some_and(|o| o != h) {
            wide.insert(dir.clone());
        }
    }
    // Who uses what changed, and who uses those, as far as it goes: rust-analyzer's answer.
    let start: Vec<usize> =
        (0..db.nodes.len()).filter(|&i| changed.units.contains(&db.nodes[i].id)).collect();
    let found = crate::links::users_up(project, db, &start)
        .map_err(|e| format!("{:#}", crate::lsp::refused(&format!("{e:#}"))))?;
    let (up, loose) = found.unwrap_or_else(|| {
        // Too much to follow: each package that uses a changed one is reached whole.
        wide.extend(since.iter().filter_map(|f| package_of(packages, f)).map(|p| p.dir.clone()));
        (start.iter().copied().collect(), BTreeSet::new())
    });
    let wide: BTreeSet<&str> = wide.iter().map(String::as_str).collect();
    let up_ids: BTreeSet<&str> = up.iter().map(|&i| db.nodes[i].id.as_str()).collect();
    // Packages where what reaches the change is not all known: a use rust-analyzer cannot place (a
    // macro's body), a change in a procedural macro's package.
    let mut unsure: BTreeSet<&str> =
        loose.iter().filter_map(|f| package_of(packages, f)).map(|p| p.dir.as_str()).collect();
    for f in &since {
        if let Some(p) = package_of(packages, f).filter(|p| p.proc_macro) {
            unsure.insert(p.dir.as_str());
        }
    }
    let uses_any = |p: &Package, dirs: &BTreeSet<&str>| {
        closure(packages, p).iter().any(|c| dirs.contains(c.dir.as_str()))
    };
    // The files whose tests rust-analyzer lists: those the change reaches, those that failed, those of
    // the packages reached as a whole; every one for a run of all.
    let every = !matches!(ask, Ask::Change(_)) || changed.all || rec.tests.values().any(|l| l.key != env);
    let mut listed: BTreeSet<String> = BTreeSet::new();
    let has_tests = |f: &str| {
        std::fs::read_to_string(project.root.join(f)).is_ok_and(|t| t.contains("#[") && t.contains("test"))
    };
    for f in &db.files {
        let p = package_of(packages, &f.path);
        let whole =
            p.is_some_and(|p| uses_any(p, &wide) || uses_any(p, &unsure) && reached.contains(&p.name));
        if (every || whole) && has_tests(&f.path) {
            listed.insert(f.path.clone());
        }
    }
    listed.extend(up.iter().map(|&i| db.nodes[i].file.clone()).filter(|f| has_tests(f)));
    listed.extend(rec.tests.values().filter(|l| !l.passed && !l.file.is_empty()).map(|l| l.file.clone()));
    listed.retain(|f| hashes.contains_key(f));
    let listed: Vec<String> = listed.into_iter().collect();
    let found = crate::lsp::tests(project, &listed)
        .map_err(|e| format!("{:#}", crate::lsp::refused(&format!("{e:#}"))))?;
    let mut by_file: HashMap<&str, Vec<&Node>> = HashMap::new();
    for n in db.nodes.iter() {
        by_file.entry(n.file.as_str()).or_default().push(n);
    }
    let none = vec![];
    let mut tests: Vec<Test> = found
        .into_iter()
        .map(|t| Test {
            at: unit_at(by_file.get(t.file.as_str()).unwrap_or(&none), &t.file, t.byte),
            found: t,
        })
        .filter(|t| if t.integration() { rules.integration_tests } else { rules.unit_tests })
        .collect();
    tests.sort_by(|a, b| {
        (&a.found.package, &a.found.path, &a.found.target, &a.at).cmp(&(
            &b.found.package,
            &b.found.path,
            &b.found.target,
            &b.at,
        ))
    });
    tests.dedup_by(|a, b| {
        (&a.found.package, &a.found.path, &a.found.target, &a.at)
            == (&b.found.package, &b.found.path, &b.found.target, &b.at)
    });
    let mut c = Choice {
        tests: vec![],
        keys: vec![],
        run: BTreeSet::new(),
        unchanged: 0,
        apart: 0,
        unknown: 0,
        reached: reached.clone(),
        hashes,
        env: env.clone(),
    };
    for (i, t) in tests.iter().enumerate() {
        let package = packages.iter().find(|p| p.name == t.found.package);
        let reached_pkg = reached.contains(&t.found.package);
        // An integration test of a package with programs may start them: what it reaches is not known.
        let unknown = package.is_none_or(|p| t.integration() && p.bins || uses_any(p, &unsure));
        let touched =
            changed.all || up_ids.contains(t.at.as_str()) || package.is_none_or(|p| uses_any(p, &wide));
        let last = rec.tests.get(&t.id());
        let same = last.is_some_and(|l| !l.key.is_empty() && l.key == env);
        c.keys.push(env.clone());
        match pick(ask, same, last.map(|l| l.passed), unknown, reached_pkg, touched) {
            Pick::Run => {
                c.run.insert(i);
            }
            Pick::Unknown => {
                c.run.insert(i);
                c.unknown += 1;
            }
            Pick::Unchanged => c.unchanged += 1,
            Pick::Apart => c.apart += 1,
        }
    }
    c.tests = tests;
    Ok(c)
}

/// What becomes of a test.
#[derive(Debug, PartialEq)]
enum Pick {
    Run,
    /// Run: what it reaches is not all known.
    Unknown,
    /// Not run: it passed, and nothing it reaches changed since.
    Unchanged,
    /// Not run: the change does not reach it.
    Apart,
}

/// Whether a test runs. `same`: what it depends on beyond the code is as at its last run; `last`: whether
/// that run passed; `unknown`: what it reaches is not all known; `reached`: the change reaches its package;
/// `touched`: the change (or a change since its last run) reaches the test.
fn pick(ask: Ask, same: bool, last: Option<bool>, unknown: bool, reached: bool, touched: bool) -> Pick {
    let as_was = same && !touched && !(unknown && reached);
    match ask {
        Ask::Fresh => Pick::Run,
        _ if as_was && last == Some(true) => Pick::Unchanged,
        // A test that failed runs until it passes: a failure is never taken from the record.
        Ask::All => Pick::Run,
        _ if as_was => Pick::Run,
        _ if unknown && reached => Pick::Unknown,
        _ if !unknown && (touched || last.is_some() && !same) => Pick::Run,
        _ => Pick::Apart,
    }
}

fn run_chosen(
    project: &Project,
    db: &Db,
    packages: &[Package],
    c: Choice,
    rec: &mut Records,
) -> (Vec<CheckResult>, Option<String>) {
    let mut results = vec![];
    let (mut ran, mut ignored, mut absent) = (0, 0, 0);
    rec.owed.clear();
    let known: BTreeSet<String> = c.tests.iter().map(Test::id).collect();
    rec.tests.retain(|id, _| known.contains(id));
    for p in packages {
        let mine: Vec<usize> = (0..c.tests.len()).filter(|&i| c.tests[i].found.package == p.name).collect();
        let run: Vec<usize> = mine.iter().copied().filter(|i| c.run.contains(i)).collect();
        let unlisted = rec.unlisted.contains(&p.name) && c.reached.contains(&p.name);
        if run.is_empty() && !unlisted {
            continue;
        }
        let mut args: Vec<String> = vec![];
        let targets: BTreeSet<&Vec<String>> = run.iter().map(|&i| &c.tests[i].found.target).collect();
        if unlisted {
            args.extend(all_targets(project, p));
        } else {
            args.extend(targets.into_iter().flatten().cloned());
        }
        // The others are named, not those to run: a test no one listed runs.
        let wanted: BTreeSet<&str> = run.iter().map(|&i| c.tests[i].found.path.as_str()).collect();
        let skip: BTreeSet<&str> =
            mine.iter().map(|&i| c.tests[i].found.path.as_str()).filter(|n| !wanted.contains(n)).collect();
        args.extend(["--".to_string(), "--exact".into()]);
        args.extend(skip.iter().flat_map(|n| ["--skip".to_string(), n.to_string()]));
        let said = cargo_test(
            project,
            db,
            p,
            &args,
            &|name| mine.iter().map(|&i| &c.tests[i]).find(|t| t.found.path == name).map(|t| t.at.clone()),
            &mut results,
        );
        if said.keys().any(|n| !mine.iter().any(|&i| &c.tests[i].found.path == n)) {
            rec.unlisted.insert(p.name.clone());
        }
        for &i in &run {
            let t = &c.tests[i];
            let key = c.keys[i].clone();
            let last = match said.get(&t.found.path) {
                Some(Some(passed)) => {
                    ran += 1;
                    Last { key, passed: *passed, file: t.found.file.clone() }
                }
                Some(None) => {
                    ignored += 1;
                    Last { key, passed: true, file: t.found.file.clone() }
                }
                // It runs next time, whatever changes.
                None => {
                    absent += 1;
                    Last { key: String::new(), passed: false, file: t.found.file.clone() }
                }
            };
            rec.tests.insert(t.id(), last);
        }
    }
    let mut why = vec![];
    for (n, text) in [
        (c.unchanged, "unchanged since they passed"),
        (c.apart, "not reached by the change"),
        (ignored, "marked `#[ignore]`"),
    ] {
        if n > 0 {
            why.push(format!("{n} {text}"));
        }
    }
    let mut line = format!("tests: {ran} run, {} skipped", c.unchanged + c.apart + ignored);
    if !why.is_empty() {
        line.push_str(&format!(" ({})", why.join(", ")));
    }
    if c.unknown > 0 {
        line.push_str(&format!("; {} of them ran as rust-analyzer cannot tell all they reach", c.unknown));
    }
    if absent > 0 {
        line.push_str(&format!("; {absent} gave no result"));
    }
    (results, Some(line))
}

/// The targets of a package whose tests are on.
fn all_targets(project: &Project, p: &Package) -> Vec<String> {
    let rules = &project.rules.checks;
    let mut args: Vec<String> = vec![];
    if rules.unit_tests && p.lib {
        args.push("--lib".into());
    }
    if rules.unit_tests && p.bins {
        args.push("--bins".into());
    }
    if rules.integration_tests && p.integration {
        args.extend(["--test".to_string(), "*".into()]);
    }
    args
}

/// One `cargo test` of a package: whether each test passed, by its name (none: it is ignored). `at` is the
/// node a test is in.
fn cargo_test(
    project: &Project,
    db: &Db,
    p: &Package,
    targets: &[String],
    at: &dyn Fn(&str) -> Option<String>,
    out: &mut Vec<CheckResult>,
) -> BTreeMap<String, Option<bool>> {
    let mut said: BTreeMap<String, Option<bool>> = BTreeMap::new();
    let mut args: Vec<String> =
        ["test", "--no-fail-fast", "--message-format=json", "-p", &p.name].map(String::from).into();
    if let Some(prof) = &project.rules.build.profile {
        args.extend(["--profile".to_string(), prof.clone()]);
    }
    args.extend(crate::modules::feature_args(project, &p.name, targets));
    args.extend(targets.iter().cloned());

    let dir = project.root.join(&p.dir);
    let started = Instant::now();
    nodewise_core::builddir::before(project, "tests");
    let env = project.build_env_for("tests");
    let queue = crate::work::queue_of(project);
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let run = crate::work::run_queued(project, "tests", false, |big| {
        let mut c = crate::work::queued(&queue, big, "cargo", &argv);
        c.current_dir(&dir).envs(env.iter().map(|(k, v)| (k, v)));
        c
    });
    nodewise_core::builddir::after(project, "tests");
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    let manifest = if p.dir.is_empty() { "Cargo.toml".to_string() } else { format!("{}/Cargo.toml", p.dir) };
    let result = |node: &str, text: String, ms: f64, failed: Option<String>| CheckResult {
        // (The report is by node: one it knows.)
        node: if db.node(node).is_some() { node.to_string() } else { manifest.clone() },
        check: "test".into(),
        text,
        status: if failed.is_some() { Status::Failed } else { Status::Passed },
        ms,
        message: failed,
    };
    let o = match run {
        Ok((o, _, _)) => o,
        Err(e) => {
            out.push(result(
                &manifest,
                format!("the tests of {}", p.name),
                ms,
                Some(format!("they could not run: {e:#}")),
            ));
            return said;
        }
    };
    let (errors, lines) = crate::work::read_cargo_output(&String::from_utf8_lossy(&o.stdout));
    let mut failed_here = false;
    for (name, passed) in lines.iter().filter_map(|l| test_line(l)) {
        // (The same name in two targets.)
        let was = said.entry(name.to_string()).or_insert(passed);
        *was = match (*was, passed) {
            (Some(a), Some(b)) => Some(a && b),
            (a, b) => a.or(b),
        };
        let Some(passed) = passed else { continue };
        failed_here |= !passed;
        // What it printed: up to the next test's, or the list of those that failed.
        let printed = || {
            let head = format!("---- {name} stdout ----");
            let printed: Vec<&str> = lines
                .iter()
                .skip_while(|l| **l != head)
                .skip(1)
                .take_while(|l| !l.starts_with("---- ") && *l != "failures:")
                .map(String::as_str)
                .filter(|l| !l.trim().is_empty() && !l.starts_with("note: run with"))
                .collect();
            printed.join("\n")
        };
        out.push(result(&at(name).unwrap_or_default(), name.to_string(), 0.0, (!passed).then(printed)));
    }
    // No test says why: they do not compile, or one stopped the program.
    if !o.status.success() && !failed_here {
        let why: Vec<&str> = errors.iter().map(|e| e.rendered.trim_end()).collect();
        let err = String::from_utf8_lossy(&o.stderr);
        let last: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
        let why =
            if why.is_empty() { last[last.len().saturating_sub(12)..].join("\n") } else { why.join("\n") };
        out.push(result(
            &manifest,
            format!("the tests of {}", p.name),
            ms,
            Some(format!("they did not run:\n{why}")),
        ));
        // The program may have stopped before it ran them all.
        said.clear();
    }
    said
}

// contract test_line
//   example test_line("test common::adds ... ok") = Some(("common::adds", Some(true)))
//   example test_line("test adds ... FAILED") = Some(("adds", Some(false)))
//   example test_line("test adds - should panic ... ok") = Some(("adds", Some(true)))
//   example test_line("test slow ... ignored, why") = Some(("slow", None))
//   example test_line("test result: ok. 1 passed") = None
/// A line of a test program: the test, and whether it passed (none: it is not to be run).
fn test_line(line: &str) -> Option<(&str, Option<bool>)> {
    let (name, how) = line.strip_prefix("test ")?.split_once(" ... ")?;
    let name = name.trim_end_matches(" - should panic");
    match how.trim() {
        "ok" => Some((name, Some(true))),
        how if how.starts_with("FAILED") => Some((name, Some(false))),
        how if how.starts_with("ignored") => Some((name, None)),
        _ => None,
    }
}

/// What a change touched.
#[derive(Default)]
struct Changed {
    units: BTreeSet<String>,
    /// Folders of packages with a change any of their tests may see.
    packages: BTreeSet<String>,
    /// So for all: a change in a file of no package.
    all: bool,
}

/// What the changes since a run may reach: the nodes that use what changed, as far as it goes (None:
/// all of them), and the names of the items that changed (a contract that writes one may mean another
/// item now).
pub(crate) struct Since {
    pub nodes: Option<BTreeSet<String>>,
    pub names: BTreeSet<String>,
}

/// Who uses some nodes (by index), as far as it goes, and the files with a use that cannot be placed:
/// [`crate::links::users_up`] in use.
pub(crate) type UsersUp<'a> =
    &'a dyn Fn(&[usize]) -> anyhow::Result<Option<(BTreeSet<usize>, BTreeSet<String>)>>;

/// What the changes since a run may reach. `before`: each Rust file's hash at that run (empty: not
/// known, so all); `was`: what the last change wrote over ([`crate::journal::originals`]). Every node of a package a change reaches as a whole (an item gone, an `impl`, a
/// `pub use`, a procedural macro), or where a use cannot be placed, is reached.
pub(crate) fn since(
    project: &Project,
    db: &Db,
    before: &BTreeMap<String, String>,
    was: &BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
    users_up: UsersUp,
) -> anyhow::Result<Since> {
    let mut out = Since { nodes: None, names: BTreeSet::new() };
    if before.is_empty() {
        return Ok(out);
    }
    let mut files: BTreeSet<String> =
        db.files.iter().filter(|f| before.get(&f.path) != Some(&f.hash)).map(|f| f.path.clone()).collect();
    files.extend(before.keys().filter(|f| !db.files.iter().any(|x| &x.path == *f)).cloned());
    if files.is_empty() {
        out.nodes = Some(BTreeSet::new());
        return Ok(out);
    }
    let packages = packages(project, db);
    let changed = changed(project, db, &files, &BTreeSet::new(), &packages, before, was);
    if changed.all {
        return Ok(out);
    }
    let start: Vec<usize> =
        (0..db.nodes.len()).filter(|&i| changed.units.contains(&db.nodes[i].id)).collect();
    out.names = start
        .iter()
        .map(|&i| db.nodes[i].name.rsplit(['.', ':']).next().unwrap_or(&db.nodes[i].name).to_string())
        .collect();
    let mut wide: BTreeSet<&str> = changed.packages.iter().map(String::as_str).collect();
    let (up, loose) = users_up(&start)?.unwrap_or_else(|| {
        // Too much to follow: each package that uses a changed one is reached whole.
        wide.extend(files.iter().filter_map(|f| package_of(&packages, f)).map(|p| p.dir.as_str()));
        (start.iter().copied().collect(), BTreeSet::new())
    });
    for f in loose.iter().chain(&files) {
        match package_of(&packages, f) {
            Some(p) if loose.contains(f) || p.proc_macro => {
                wide.insert(p.dir.as_str());
            }
            _ => {}
        }
    }
    let mut nodes: BTreeSet<String> = up.iter().map(|&i| db.nodes[i].id.clone()).collect();
    if !wide.is_empty() {
        for n in db.nodes.iter() {
            let reached = package_of(&packages, &n.file)
                .is_none_or(|p| closure(&packages, p).iter().any(|c| wide.contains(c.dir.as_str())));
            if reached {
                nodes.insert(n.id.clone());
            }
        }
    }
    out.nodes = Some(nodes);
    Ok(out)
}

/// The names the `use` and `mod` lines that differ between two texts of them bring in or took away;
/// None for a glob (`*`): any name may.
fn use_names(old: &str, now: &str) -> Option<BTreeSet<String>> {
    let a: BTreeSet<&str> = old.lines().map(str::trim).collect();
    let b: BTreeSet<&str> = now.lines().map(str::trim).collect();
    let mut out = BTreeSet::new();
    for line in a.symmetric_difference(&b) {
        if line.contains('*') {
            return None;
        }
        out.extend(
            line.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .filter(|w| {
                    !w.is_empty() && !["use", "mod", "pub", "crate", "self", "super", "as", "in"].contains(w)
                })
                .map(str::to_string),
        );
    }
    Some(out)
}

/// What a change of `files` touched: where a file's text before it is known, what differs.
/// `before`: each file's hash at the last run (empty: not known); a file's text before the last change
/// is its text then only if it has that hash, else it is not known.
fn changed(
    project: &Project,
    db: &Db,
    files: &BTreeSet<String>,
    owed: &BTreeSet<String>,
    packages: &[Package],
    before_run: &BTreeMap<String, String>,
    before: &BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
) -> Changed {
    let mut out = Changed::default();
    for f in files {
        let package = package_of(packages, f);
        let Some(info) = db.files.iter().find(|x| &x.path == f) else {
            match package {
                Some(p) => out.packages.insert(p.dir.clone()),
                None => std::mem::replace(&mut out.all, true),
            };
            continue;
        };
        let nodes: Vec<&Node> = db.nodes.iter().filter(|n| &n.file == f).collect();
        let now = scan(&std::fs::read_to_string(project.root.join(f)).unwrap_or_default(), f, &nodes);
        let old = if owed.contains(f) {
            None
        } else {
            before
                .get(&project.root.join(f))
                .and_then(|b| b.clone())
                .filter(|b| before_run.get(f).is_none_or(|h| *h == nodewise_core::db::hash_hex(b)))
                .and_then(|b| String::from_utf8(b).ok())
        };
        let old = old.map(|old| {
            let read = nodewise_core::rust::read_file(&old, f, &info.krate, &info.module, &project.rules);
            scan(&old, f, &read.nodes.iter().collect::<Vec<_>>())
        });
        let whole = old.as_ref().is_none_or(|o| o.uses != now.uses);
        for (id, u) in &now.units {
            if whole || old.as_ref().is_some_and(|o| o.units.get(id).is_none_or(|x| x.hash != u.hash)) {
                out.units.insert(id.clone());
            }
        }
        out.units.extend(whole.then(|| loose_id(f)));
        // A module's `use` reaches those below it that write a name it brings or took away (all of them
        // for a glob, or when the file's text before is not known).
        if whole {
            let below = |x: &&Node| {
                x.krate == info.krate
                    && (x.module == info.module
                        || info.module.is_empty()
                        || x.module.starts_with(&format!("{}::", info.module)))
            };
            let names = old.as_ref().and_then(|o| use_names(&o.uses, &now.uses));
            let mut texts: HashMap<&str, String> = HashMap::new();
            for n in db.nodes.iter().filter(below) {
                let named = names.as_ref().is_none_or(|names| {
                    let src = texts.entry(n.file.as_str()).or_insert_with(|| {
                        std::fs::read_to_string(project.root.join(&n.file)).unwrap_or_default()
                    });
                    let code = src.get(n.span.start_byte..n.span.end_byte.min(src.len())).unwrap_or("");
                    code.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|w| names.contains(w))
                });
                if named {
                    out.units.insert(n.id.clone());
                }
            }
        }
        // An item gone, an `impl`, a `pub use`: what other names mean may have changed.
        let wide = old.as_ref().is_none_or(|o| {
            o.loose != now.loose
                || o.headers() != now.headers()
                || o.units.keys().any(|k| !now.units.contains_key(k))
        });
        if wide && let Some(p) = package {
            out.packages.insert(p.dir.clone());
        }
    }
    out
}

/// Each package's files that are no Rust nodewise reads (fixtures, data), as one hash by the package's
/// folder; the project's own when no package is at its root (as `""`).
fn data_keys(project: &Project, packages: &[Package]) -> BTreeMap<String, String> {
    let dirs: Vec<&str> = packages.iter().map(|p| p.dir.as_str()).collect();
    let rust = |rel: &str| rel.ends_with(".rs");
    let key = |dir: &str| {
        let mut h = blake3::Hasher::new();
        for rel in data_files(project, dir, &dirs).into_iter().filter(|r| !rust(r)) {
            h.update(rel.as_bytes());
            h.update(content(&project.root.join(&rel)).as_bytes());
        }
        h.finalize().to_hex().to_string()
    };
    let mut out: BTreeMap<String, String> = packages.iter().map(|p| (p.dir.clone(), key(&p.dir))).collect();
    if !packages.iter().any(|p| p.dir.is_empty()) {
        out.insert(String::new(), key(""));
    }
    out
}

/// The files under `dir` (from the project's root; empty: the root) that are no other package's
/// (`packages`: their folders), as paths from the root, sorted; not those git ignores.
fn data_files(project: &Project, dir: &str, packages: &[&str]) -> Vec<String> {
    let theirs = |rel: &str| {
        packages.iter().any(|p| {
            p.len() > dir.len()
                && (dir.is_empty() || p.starts_with(&format!("{dir}/")))
                && rel.starts_with(&format!("{p}/"))
        })
    };
    crate::work::files_under(project, dir).into_iter().filter(|f| !theirs(f)).collect()
}

/// A file's content; of a big one, its size and time.
fn content(p: &Path) -> blake3::Hash {
    match std::fs::metadata(p) {
        Ok(m) if m.len() > 1 << 20 => blake3::hash(format!("{} {:?}", m.len(), m.modified().ok()).as_bytes()),
        _ => blake3::hash(&std::fs::read(p).unwrap_or_default()),
    }
}

/// What every test depends on: the compiler, the workspace's build files, how nodewise builds.
fn env_key(project: &Project) -> String {
    let mut h = blake3::Hasher::new();
    h.update(nodewise_core::builddir::compiler().as_bytes());
    h.update(serde_json::to_string(&project.rules.build).unwrap_or_default().as_bytes());
    h.update(serde_json::to_string(&project.rules.rust).unwrap_or_default().as_bytes());
    for f in [
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain",
        "rust-toolchain.toml",
        ".cargo/config.toml",
        ".cargo/config",
    ] {
        h.update(content(&project.root.join(f)).as_bytes());
    }
    h.finalize().to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_git_ignores_is_no_input() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-fixtures/ignored-inputs");
        let _ = std::fs::remove_dir_all(&root);
        for d in ["crates/a/src", "crates/a/tmp", "crates/a/data/out", "crates/b", "tmp"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&root)
                    .output()
                    .unwrap()
                    .status
                    .success()
            )
        };
        git(&["init", "-q"]);
        let files = [
            (".gitignore", "tmp/\n"),
            ("crates/a/data/.gitignore", "out/\n"),
            (".git/info/exclude", "*.log\n"),
            ("Cargo.toml", "[workspace]\n"),
            ("crates/a/Cargo.toml", "[package]\n"),
            ("crates/a/src/lib.rs", ""),
            ("crates/a/fixture.json", "{}"),
            ("crates/a/data/input.txt", "in"),
            ("crates/a/data/out/result.txt", "written by a test"),
            ("crates/a/tmp/result.txt", "written by a test"),
            ("crates/a/run.log", "written by a test"),
            ("crates/b/Cargo.toml", "[package]\n"),
            ("tmp/result.txt", "written by a test"),
            ("notes.txt", "kept"),
        ];
        for (f, text) in files {
            std::fs::write(root.join(f), text).unwrap();
        }
        let p = Project::open(&root).unwrap();
        let packages = ["", "crates/a", "crates/b"];
        assert_eq!(
            data_files(&p, "crates/a", &packages),
            [
                "crates/a/Cargo.toml",
                "crates/a/data/.gitignore",
                "crates/a/data/input.txt",
                "crates/a/fixture.json",
                "crates/a/src/lib.rs"
            ]
        );
        assert_eq!(data_files(&p, "", &packages), [".gitignore", "Cargo.toml", "notes.txt"]);
    }

    #[test]
    fn a_test_that_failed_runs_again_though_nothing_it_reaches_changed() {
        let change = Ask::Change(&[]);
        assert_eq!(pick(change, true, Some(false), false, true, false), Pick::Run);
        assert_eq!(pick(change, true, Some(false), false, false, false), Pick::Run);
        assert_eq!(pick(Ask::All, true, Some(false), false, true, false), Pick::Run);
    }

    #[test]
    fn only_a_test_that_passed_is_skipped_as_unchanged() {
        let change = Ask::Change(&[]);
        assert_eq!(pick(change, true, Some(true), false, true, false), Pick::Unchanged);
        assert_eq!(pick(Ask::All, true, Some(true), false, true, false), Pick::Unchanged);
        assert_eq!(pick(Ask::Fresh, true, Some(true), false, true, false), Pick::Run);
        assert_eq!(pick(change, false, None, false, true, false), Pick::Apart);
    }

    #[test]
    fn a_test_the_change_reaches_runs_though_it_passed() {
        let change = Ask::Change(&[]);
        assert_eq!(pick(change, true, Some(true), false, true, true), Pick::Run);
        assert_eq!(pick(change, false, None, false, true, true), Pick::Run);
        // What it reaches is not all known: it runs when the change reaches its package.
        assert_eq!(pick(change, true, Some(true), true, true, false), Pick::Unknown);
        assert_eq!(pick(change, true, Some(true), true, false, false), Pick::Unchanged);
    }
}
