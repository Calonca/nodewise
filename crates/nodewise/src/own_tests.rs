//! The project's own tests (`#[test]` functions): which a change reaches, and their run. rust-analyzer
//! says which there are and what each reaches (`reach.rs`); one whose reach is as it was when it last passed is not
//! run again (`.nodewise/tests.json`). Nothing is chosen on a guess: without rust-analyzer, every test of the
//! crates the change reaches runs, and so does a test that uses something rust-analyzer cannot resolve.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::Instant;

use nodewise_core::config::Project;
use nodewise_core::db::{Db, Node};

use crate::check::{CheckResult, Status};
use crate::lsp::FoundTest;
use crate::reach::{Graph, loose_id, scan, unit_at};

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
    /// A hash of all it reaches; empty: run it again.
    key: String,
    passed: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Records {
    /// By package and name (`pkg convert::tests::adds`).
    tests: BTreeMap<String, Last>,
    /// Files changed since their tests ran: the change did not compile.
    owed: BTreeSet<String>,
    /// Packages with tests rust-analyzer does not list.
    unlisted: BTreeSet<String>,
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
                Ok(choice) => run_chosen(project, db, &packages, choice, &mut rec),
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
    /// By the test's index: what it reaches, as a hash (empty: not known).
    keys: Vec<String>,
    run: BTreeSet<usize>,
    unchanged: usize,
    apart: usize,
    unknown: usize,
    reached: BTreeSet<String>,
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
    let graph = Graph::now(project, db)?;
    let found =
        crate::lsp::tests(project).map_err(|e| format!("{:#}", crate::lsp::refused(&format!("{e:#}"))))?;
    let mut by_file: HashMap<&str, Vec<&Node>> = HashMap::new();
    for n in &db.nodes {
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
    let keys = Keys::new(project, db, &graph, packages, &env);
    let changed = files.map(|files| changed(project, db, files, &rec.owed, packages));
    let mut c = Choice {
        tests: vec![],
        keys: vec![],
        run: BTreeSet::new(),
        unchanged: 0,
        apart: 0,
        unknown: 0,
        reached: reached.clone(),
    };
    for (i, t) in tests.iter().enumerate() {
        let seen = graph.from(&t.at);
        let package = packages.iter().find(|p| p.name == t.found.package);
        // Not all it reaches is known: a name rust-analyzer does not resolve, code a project's own
        // procedural macro writes, a program an integration test may start.
        let unknown = package.is_none_or(|p| t.integration() && p.bins)
            || !graph.units.contains_key(&t.at)
            || seen.iter().any(|u| {
                graph
                    .units
                    .get(*u)
                    .is_some_and(|x| x.unknown || package_of(packages, &x.file).is_some_and(|p| p.proc_macro))
            });
        // What it reaches not all known: all its package and those it uses may be.
        let mine: BTreeSet<&str> = if unknown {
            let dirs: Vec<&str> = package
                .map(|p| closure(packages, p))
                .unwrap_or_default()
                .iter()
                .map(|p| p.dir.as_str())
                .collect();
            graph
                .units
                .iter()
                .filter(|(_, u)| {
                    package_of(packages, &u.file).is_some_and(|p| dirs.contains(&p.dir.as_str()))
                })
                .map(|(id, _)| id.as_str())
                .collect()
        } else {
            BTreeSet::new()
        };
        let key = if unknown && package.is_none() {
            String::new()
        } else {
            keys.of(t, package, if unknown { &mine } else { &seen })
        };
        let last = rec.tests.get(&t.id());
        let same = !key.is_empty() && last.is_some_and(|l| l.key == key);
        c.keys.push(key);
        let touched = || changed.as_ref().is_some_and(|c| c.reaches(&seen, &graph, packages, package));
        match pick(ask, same, last.map(|l| l.passed), unknown, reached.contains(&t.found.package), touched) {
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

/// Whether a test runs. `same`: what it reaches is as at its last run; `last`: whether that run passed;
/// `reached`: the change reaches its package; `touched`: the change reaches the test.
fn pick(
    ask: Ask,
    same: bool,
    last: Option<bool>,
    unknown: bool,
    reached: bool,
    touched: impl Fn() -> bool,
) -> Pick {
    match ask {
        Ask::Fresh => Pick::Run,
        _ if same && last == Some(true) => Pick::Unchanged,
        // A test that failed runs until it passes: a failure is never taken from the record.
        Ask::All => Pick::Run,
        _ if same => Pick::Run,
        _ if unknown && reached => Pick::Unknown,
        _ if !unknown && (last.is_some() || touched()) => Pick::Run,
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
                    Last { key, passed: *passed }
                }
                Some(None) => {
                    ignored += 1;
                    Last { key, passed: true }
                }
                // It runs next time, whatever changes.
                None => {
                    absent += 1;
                    Last { key: String::new(), passed: false }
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

impl Changed {
    fn reaches(
        &self,
        seen: &BTreeSet<&str>,
        graph: &Graph,
        packages: &[Package],
        own: Option<&Package>,
    ) -> bool {
        let touched = |p: Option<&Package>| p.is_none_or(|p| self.packages.contains(&p.dir));
        self.all
            || seen.iter().any(|u| self.units.contains(*u))
            || !self.packages.is_empty()
                && (touched(own)
                    || seen
                        .iter()
                        .filter_map(|u| graph.units.get(*u))
                        .any(|u| touched(package_of(packages, &u.file))))
    }
}

/// What a change of `files` touched: where a file's text before it is known, what differs.
fn changed(
    project: &Project,
    db: &Db,
    files: &BTreeSet<String>,
    owed: &BTreeSet<String>,
    packages: &[Package],
) -> Changed {
    let before = crate::journal::originals();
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
            before.get(&project.root.join(f)).and_then(|b| String::from_utf8(b.clone()?).ok())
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
        // A module's `use` reaches those below it.
        if whole {
            let below = |x: &&Node| {
                x.krate == info.krate
                    && (info.module.is_empty() || x.module.starts_with(&format!("{}::", info.module)))
            };
            out.units.extend(db.nodes.iter().filter(below).map(|n| n.id.clone()));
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

/// The hashes of what tests reach.
struct Keys<'a> {
    graph: &'a Graph,
    packages: &'a [Package],
    env: &'a str,
    /// By a file's path: its package's folder, and the files of its module's ancestors.
    above: HashMap<&'a str, Vec<&'a str>>,
    around: HashMap<&'a str, String>,
    /// By a package's folder: its code outside items, and its files that are no Rust nodewise reads.
    whole: HashMap<&'a str, String>,
    outside: String,
}

impl<'a> Keys<'a> {
    fn new(project: &Project, db: &'a Db, graph: &'a Graph, packages: &'a [Package], env: &'a str) -> Self {
        let known: BTreeSet<&str> = db.files.iter().map(|f| f.path.as_str()).collect();
        let mut above: HashMap<&str, Vec<&str>> = HashMap::new();
        for f in &db.files {
            let up = db.files.iter().filter(|o| {
                o.krate == f.krate
                    && (o.module.is_empty()
                        || f.module == o.module
                        || f.module.starts_with(&format!("{}::", o.module)))
            });
            above.insert(&f.path, up.map(|o| o.path.as_str()).collect());
        }
        let around = db.files.iter().map(|f| (f.path.as_str(), graph.around(&f.path).0)).collect();
        let dirs: Vec<&str> = packages.iter().map(|p| p.dir.as_str()).collect();
        let data = |dir: &Path| -> blake3::Hasher {
            let mut h = blake3::Hasher::new();
            let dir = dir.strip_prefix(&project.root).unwrap_or(dir).to_string_lossy().to_string();
            for rel in data_files(project, &dir, &dirs) {
                if !known.contains(rel.as_str()) {
                    h.update(rel.as_bytes());
                    h.update(content(&project.root.join(&rel)).as_bytes());
                }
            }
            h
        };
        let mut whole = HashMap::new();
        for p in packages {
            let mut h = data(&project.root.join(&p.dir));
            for f in db.files.iter().filter(|f| package_of(packages, &f.path).is_some_and(|x| x.dir == p.dir))
            {
                h.update(graph.around(&f.path).1.as_bytes());
            }
            whole.insert(p.dir.as_str(), h.finalize().to_hex().to_string());
        }
        let outside = if packages.iter().any(|p| p.dir.is_empty()) {
            String::new()
        } else {
            data(&project.root).finalize().to_hex().to_string()
        };
        Keys { graph, packages, env, above, around, whole, outside }
    }

    /// A hash of all a test's result depends on.
    fn of(&self, t: &Test, package: Option<&Package>, seen: &BTreeSet<&str>) -> String {
        let mut h = blake3::Hasher::new();
        h.update(self.env.as_bytes());
        h.update(self.outside.as_bytes());
        h.update(t.id().as_bytes());
        let mut files: BTreeSet<&str> = BTreeSet::new();
        for id in seen {
            let Some(u) = self.graph.units.get(*id) else { continue };
            h.update(id.as_bytes());
            h.update(u.hash.as_bytes());
            files.extend(self.above.get(u.file.as_str()).into_iter().flatten());
        }
        for f in files {
            h.update(self.around.get(f).map_or("", String::as_str).as_bytes());
        }
        for p in package.map(|p| closure(self.packages, p)).unwrap_or_default() {
            h.update(self.whole.get(p.dir.as_str()).map_or("", String::as_str).as_bytes());
        }
        h.finalize().to_hex()[..32].to_string()
    }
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
        assert_eq!(pick(change, true, Some(false), false, true, || false), Pick::Run);
        assert_eq!(pick(change, true, Some(false), false, false, || false), Pick::Run);
        assert_eq!(pick(Ask::All, true, Some(false), false, true, || false), Pick::Run);
    }

    #[test]
    fn only_a_test_that_passed_is_skipped_as_unchanged() {
        let change = Ask::Change(&[]);
        assert_eq!(pick(change, true, Some(true), false, true, || true), Pick::Unchanged);
        assert_eq!(pick(Ask::All, true, Some(true), false, true, || false), Pick::Unchanged);
        assert_eq!(pick(Ask::Fresh, true, Some(true), false, true, || false), Pick::Run);
        assert_eq!(pick(change, false, None, false, true, || false), Pick::Apart);
    }
}
