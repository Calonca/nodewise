//! The project's own tests (`#[test]` functions): which a change reaches, and their run. A test reaches
//! what it uses, what that uses, and so on; one whose reach is as it was when it last passed is not run
//! again (`.nodewise/tests.json`). The reach errs on the wide side: a trait's method reaches every
//! implementation, a type reaches its trait impls, and where the links are not exact a name
//! reaches every node of that name.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Node};
use nodewise_core::rust::{base_type, is_integration_test};

use crate::check::{CheckResult, Status};
use crate::checking::crate_closure;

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
    /// A hash of all it reaches.
    key: String,
    passed: bool,
}

/// Runs the tests asked for, of the kinds nodewise.toml has on (`[checks] unit_tests`,
/// `integration_tests`): their results, and a line on how many ran.
pub fn run(project: &Project, db: &Db, ask: Ask) -> (Vec<CheckResult>, Option<String>) {
    let rules = &project.rules.checks;
    // (Nor in nodewise's own runs in the background.)
    if db.js || !(rules.unit_tests || rules.integration_tests) || std::env::var_os("NODEWISE_WARM_CHILD").is_some() {
        return (vec![], None);
    }
    let reach = crate::timing::part("test choice", || Reach::new(project, db));
    let tests: Vec<Test> = db
        .nodes
        .iter()
        .filter(|n| n.kind == Kind::Test && if is_integration_test(&n.file, &n.module) { rules.integration_tests } else { rules.unit_tests })
        .filter_map(|n| Test::of(project, n, reach.text(n)))
        .collect();
    if tests.is_empty() {
        return (vec![], None);
    }
    let file = project.state_dir().join("tests.json");
    let mut records: BTreeMap<String, Last> = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let changed = match ask {
        Ask::Change(files) | Ask::Broken(files) => changed(project, db, &reach, files),
        _ => Changed::default(),
    };
    let mut keys: HashMap<&str, String> = HashMap::new();
    let mut to_run: Vec<&Test> = vec![];
    let (mut unchanged, mut apart) = (0, 0);
    let mut failing: Vec<&str> = vec![];
    for t in &tests {
        let seen = reach.from(&t.node.id);
        let key = reach.key(&t.node.id, &seen);
        let last = records.get(&t.node.id);
        let same = last.is_some_and(|l| l.key == key);
        keys.insert(&t.node.id, key);
        match ask {
            Ask::Fresh => to_run.push(t),
            _ if same && last.is_some_and(|l| l.passed) => unchanged += 1,
            Ask::All => to_run.push(t),
            // It failed, and this change can neither fix nor break it.
            _ if same => failing.push(&t.node.name),
            _ if last.is_some() || changed.reaches(&seen, &reach, &t.node.krate) => to_run.push(t),
            _ => apart += 1,
        }
    }
    let mut results = vec![];
    let (mut ran, mut absent) = (0, 0);
    let mut crates: BTreeMap<&str, Vec<&Test>> = BTreeMap::new();
    for t in &to_run {
        crates.entry(t.node.krate.as_str()).or_default().push(t);
    }
    for tests in crates.into_values() {
        let said = match ask {
            Ask::Broken(_) => HashMap::new(),
            _ => run_crate(project, db, &tests, &mut results),
        };
        for t in tests {
            let passed = said.get(t.node.id.as_str()).copied();
            match (passed, matches!(ask, Ask::Broken(_))) {
                (Some(_), _) => ran += 1,
                (None, false) => absent += 1,
                _ => {}
            }
            // One with no result runs next time, whatever changes.
            let key = if passed.is_some() { keys.remove(t.node.id.as_str()).unwrap_or_default() } else { String::new() };
            records.insert(t.node.id.clone(), Last { key, passed: passed == Some(true) });
        }
    }
    records.retain(|id, _| reach.nodes.contains_key(id.as_str()));
    let _ = std::fs::write(&file, serde_json::to_vec(&records).unwrap_or_default());
    if matches!(ask, Ask::Broken(_)) {
        return (results, None);
    }
    let mut why = vec![];
    for (n, text) in [(unchanged, "unchanged since they passed"), (apart, "not reached by the change")] {
        if n > 0 {
            why.push(format!("{n} {text}"));
        }
    }
    let skipped = unchanged + apart + failing.len();
    let mut line = format!("tests: {ran} run, {skipped} skipped");
    if !why.is_empty() {
        line.push_str(&format!(" ({})", why.join(", ")));
    }
    if absent > 0 {
        line.push_str(&format!("; {absent} gave no result"));
    }
    if !failing.is_empty() {
        line.push_str(&format!("; failing from before, not reached by this change: {}", failing.join(", ")));
    }
    (results, Some(line))
}

/// A test and how its program names it.
struct Test<'a> {
    node: &'a Node,
    /// `convert::tests::adds`.
    path: String,
    target: Target,
    /// Its attribute may make several tests of it, named below it (`#[rstest]`).
    several: bool,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Target {
    Lib,
    Bins,
    Integration(String),
    /// A module several integration tests may hold.
    Shared,
}

impl<'a> Test<'a> {
    /// The test a node is; none for a helper of tests or one marked `#[ignore]`.
    fn of(project: &Project, node: &'a Node, text: &str) -> Option<Test<'a>> {
        let kinds = test_attributes(text)?;
        let parts: Vec<&str> = node.module.split("::").filter(|s| !s.is_empty()).collect();
        let (target, skip) = if is_integration_test(&node.file, &node.module) {
            let name = parts[1];
            let root = node.file.ends_with(&format!("tests/{}.rs", name)) || project.root.join(node.file.split("tests/").next()?).join("tests").join(name).join("main.rs").is_file();
            if root { (Target::Integration(name.to_string()), 2) } else { (Target::Shared, 1) }
        } else {
            match parts.first() {
                Some(&"main") => (Target::Bins, 1),
                Some(&"bin") => (Target::Bins, 2),
                _ if crate::work::package_of(project, &node.file).is_ok_and(|p| p.2) => (Target::Lib, 0),
                _ => (Target::Bins, 0),
            }
        };
        let path = parts.iter().skip(skip).copied().chain([node.name.as_str()]).collect::<Vec<_>>().join("::");
        Some(Test { node, path, target, several: !kinds })
    }
}

// contract test_attributes
//   example test_attributes("#[test]\nfn f() {}") = Some(true)
//   example test_attributes("/// Doc.\n#[tokio::test(flavor = \"multi_thread\")]\nasync fn f() {}") = Some(true)
//   example test_attributes("#[rstest]\n#[case(1)]\nfn f(#[case] x: u8) {}") = Some(false)
//   example test_attributes("#[test]\n#[ignore]\nfn f() {}") = None
//   example test_attributes("#[cfg(test)]\nfn f() {}") = None
//   example test_attributes("fn f() { let x = \"#[test]\"; }") = None
/// Whether the function's attributes make it a test: one test, or (false) maybe several.
fn test_attributes(text: &str) -> Option<bool> {
    let mut found = None;
    let mut rest = text.trim_start();
    loop {
        if rest.starts_with("//") {
            rest = rest.split_once('\n')?.1.trim_start();
            continue;
        }
        let Some(r) = rest.strip_prefix("#[") else { return found };
        let mut depth = 1;
        let end = r.char_indices().find(|(_, c)| {
            depth += match c {
                '[' => 1,
                ']' => -1,
                _ => 0,
            };
            depth == 0
        })?;
        let path: String = r[..end.0].chars().take_while(|c| c.is_alphanumeric() || matches!(c, '_' | ':')).collect();
        match path.rsplit("::").next()? {
            "ignore" => return None,
            "test" => found = found.or(Some(true)),
            other if other.contains("test") || other == "quickcheck" => found = Some(false),
            _ => {}
        }
        rest = r[end.0 + 1..].trim_start();
    }
}

/// Runs tests of one crate with one `cargo test`: whether each passed, by its node.
fn run_crate(project: &Project, db: &Db, tests: &[&Test], out: &mut Vec<CheckResult>) -> HashMap<String, bool> {
    let mut said: HashMap<String, bool> = HashMap::new();
    let Ok((pkg, dir, _)) = crate::work::package_of(project, &tests[0].node.file) else { return said };
    let mut args: Vec<String> = ["test", "--no-fail-fast", "--message-format=json", "-p", &pkg].map(String::from).into();
    let manifest = std::fs::read_to_string(project.root.join(&dir).join("Cargo.toml")).unwrap_or_default();
    let targets: BTreeSet<&Target> = tests.iter().map(|t| &t.target).collect();
    // Integration tests the manifest names its own way, or a module of several: any may hold it.
    let any = targets.contains(&Target::Shared) || manifest.contains("[[test]]") || manifest.contains("autotests");
    for t in &targets {
        match t {
            Target::Lib => args.push("--lib".into()),
            Target::Bins => args.push("--bins".into()),
            Target::Integration(name) if !any => args.extend(["--test".to_string(), name.clone()]),
            _ => {}
        }
    }
    if any && targets.iter().any(|t| !matches!(t, Target::Lib | Target::Bins)) {
        args.extend(["--test".to_string(), "*".into()]);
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
    args.push("--".into());
    if !tests.iter().any(|t| t.several) {
        args.push("--exact".into());
    }
    args.extend(tests.iter().map(|t| t.path.clone()));

    let started = Instant::now();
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
    let whole = db.nodes.iter().find(|n| n.kind == Kind::Manifest && n.krate == tests[0].node.krate).map_or("Cargo.toml", |n| n.file.as_str());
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
            return said;
        }
    };
    let (errors, lines) = crate::work::read_cargo_output(&String::from_utf8_lossy(&o.stdout));
    let mut failed_here = false;
    for (name, passed) in lines.iter().filter_map(|l| test_line(l)) {
        failed_here |= !passed;
        let test = tests.iter().find(|t| t.path == name || t.several && name.starts_with(&format!("{}::", t.path)));
        // A test of another that a name asked for is part of.
        if test.is_none() && passed {
            continue;
        }
        if let Some(t) = test {
            *said.entry(t.node.id.clone()).or_insert(true) &= passed;
        }
        // What it printed: up to the next test's, or the list of those that failed.
        let printed = || {
            let head = format!("---- {name} stdout ----");
            let printed: Vec<&str> = lines.iter().skip_while(|l| **l != head).skip(1).take_while(|l| !l.starts_with("---- ") && *l != "failures:").map(String::as_str).filter(|l| !l.trim().is_empty() && !l.starts_with("note: run with")).collect();
            printed.join("\n")
        };
        out.push(result(test.map_or(whole, |t| t.node.id.as_str()), name.to_string(), 0.0, (!passed).then(printed)));
    }
    // No test says why: they do not compile, or one stopped the program.
    if !o.status.success() && !failed_here {
        let why: Vec<&str> = errors.iter().map(|e| e.rendered.trim_end()).collect();
        let err = String::from_utf8_lossy(&o.stderr);
        let last: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
        let why = if why.is_empty() { last[last.len().saturating_sub(12)..].join("\n") } else { why.join("\n") };
        out.push(result(whole, format!("the tests of {pkg}"), ms, Some(format!("they did not run:\n{why}"))));
        // The program may have stopped before it ran them all.
        said.clear();
    }
    said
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

/// What a change touched.
#[derive(Default)]
struct Changed {
    nodes: HashSet<String>,
    /// Crates with a changed file that holds no nodes: any of their tests may read it.
    crates: BTreeSet<String>,
}

impl Changed {
    fn reaches(&self, seen: &BTreeSet<&str>, reach: &Reach, krate: &str) -> bool {
        seen.iter().any(|id| self.nodes.contains(*id)) || self.crates.contains(krate) || !self.crates.is_empty() && seen.iter().filter_map(|id| reach.nodes.get(id)).flatten().any(|n| self.crates.contains(&n.krate))
    }
}

/// The nodes a change of `files` touched: where the files' text before it is known, those not in it.
fn changed(project: &Project, db: &Db, reach: &Reach, files: &[String]) -> Changed {
    let before = crate::journal::originals();
    let mut out = Changed::default();
    for f in files {
        let Some(info) = db.files.iter().find(|x| &x.path == f) else {
            let krate = db.node(f).map(|n| n.krate.clone()).or_else(|| crate_of(db, f));
            out.crates.extend(krate);
            continue;
        };
        let old = before.get(&project.root.join(f)).and_then(|b| String::from_utf8(b.clone()?).ok());
        let now = reach.file(f);
        let old_loose = old.as_ref().map(|old| {
            let read = nodewise_core::rust::read_file(old, f, &info.krate, &info.module, &project.rules);
            around(old, read.nodes.iter()).loose
        });
        // What is around the nodes (a macro's call) can be in any of them.
        let whole = old_loose.is_none_or(|l| l != now.loose);
        for n in db.nodes.iter().filter(|n| &n.file == f) {
            if whole || !old.as_ref().is_some_and(|o| o.contains(reach.text(n))) {
                out.nodes.insert(n.id.clone());
            }
        }
    }
    out
}

/// The crate whose folder holds a file: the deepest.
fn crate_of(db: &Db, file: &str) -> Option<String> {
    db.nodes.iter().filter(|n| n.kind == Kind::Manifest).filter(|n| file.starts_with(n.file.trim_end_matches("Cargo.toml"))).max_by_key(|n| n.file.len()).map(|n| n.krate.clone())
}

/// A source's text around its nodes, comments and blank lines left out.
struct Around {
    full: String,
    hash: blake3::Hash,
    /// Without `use` and `mod` lines, which only the file's own nodes see.
    loose: String,
}

fn around<'a>(src: &str, nodes: impl Iterator<Item = &'a Node>) -> Around {
    let mut spans: Vec<(usize, usize)> = nodes.map(|n| (n.span.start_byte, n.span.end_byte)).collect();
    spans.sort();
    let (mut rest, mut at) = (String::new(), 0);
    for (s, e) in spans {
        if s > at {
            rest.push_str(src.get(at..s).unwrap_or(""));
        }
        at = at.max(e);
    }
    rest.push_str(src.get(at..).unwrap_or(""));
    let lines: Vec<&str> = rest.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("//")).collect();
    let mut loose = vec![];
    let mut in_use = false;
    for l in &lines {
        let bare = l.strip_prefix("pub").map_or(*l, |r| r.trim_start_matches("(crate)").trim_start_matches("(super)").trim_start());
        in_use |= bare.starts_with("use ") || bare.starts_with("mod ");
        if !in_use && !matches!(*l, "}" | "{" | "#[cfg(test)]") {
            loose.push(*l);
        }
        if l.ends_with(';') || l.ends_with('{') && bare.starts_with("mod ") {
            in_use = false;
        }
    }
    let full = lines.join("\n");
    Around { hash: blake3::hash(full.as_bytes()), full, loose: loose.join("\n") }
}

/// What reaches what, and the hashes of it.
struct Reach<'a> {
    project: &'a Project,
    db: &'a Db,
    texts: HashMap<&'a str, String>,
    nodes: HashMap<&'a str, Vec<&'a Node>>,
    to: HashMap<&'a str, BTreeSet<&'a str>>,
    env: String,
    hashes: RefCell<HashMap<String, blake3::Hash>>,
    files: RefCell<HashMap<String, Rc<Around>>>,
    crates: RefCell<HashMap<String, blake3::Hash>>,
    closures: RefCell<HashMap<String, Rc<BTreeSet<String>>>>,
}

impl<'a> Reach<'a> {
    fn new(project: &'a Project, db: &'a Db) -> Self {
        let mut r = Reach {
            project,
            db,
            texts: db.files.iter().map(|f| (f.path.as_str(), std::fs::read_to_string(project.root.join(&f.path)).unwrap_or_default())).collect(),
            nodes: HashMap::new(),
            to: HashMap::new(),
            env: env_key(project),
            hashes: Default::default(),
            files: Default::default(),
            crates: Default::default(),
            closures: Default::default(),
        };
        for n in db.nodes.iter().filter(|n| !matches!(n.kind, Kind::Manifest | Kind::BuildScript)) {
            r.nodes.entry(n.id.as_str()).or_default().push(n);
        }
        let mut to: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        for l in &db.links {
            to.entry(l.from.as_str()).or_default().insert(l.to.as_str());
        }
        let mut types: HashMap<&str, Vec<&Node>> = HashMap::new();
        let mut methods: HashMap<&str, Vec<&Node>> = HashMap::new();
        let mut free: HashMap<&str, Vec<&Node>> = HashMap::new();
        for n in r.nodes.values().flatten() {
            match n.kind {
                Kind::Method => methods.entry(n.name.rsplit('.').next().unwrap_or(&n.name)).or_default().push(n),
                _ if n.name.contains('.') => methods.entry(n.name.rsplit('.').next().unwrap_or(&n.name)).or_default().push(n),
                kind => {
                    if kind == Kind::Type {
                        types.entry(n.name.as_str()).or_default().push(n);
                    }
                    free.entry(n.name.as_str()).or_default().push(n);
                }
            }
        }
        // A method reaches its type; a type, its trait impls (no link tells a `Drop`, an operator, a
        // `Display`); a trait, its implementations.
        for n in methods.values().flatten() {
            for t in n.owner.iter().flat_map(|o| types.get(o.as_str())).flatten().filter(|t| t.krate == n.krate) {
                to.entry(n.id.as_str()).or_default().insert(t.id.as_str());
            }
            if let Some(tr) = &n.trait_impl {
                for t in [n.owner.clone().unwrap_or_default(), base_type(tr)].iter().flat_map(|t| types.get(t.as_str())).flatten() {
                    to.entry(t.id.as_str()).or_default().insert(n.id.as_str());
                }
            }
        }
        // By name: a test's whole text, that of a file the links are older than, and constants (a format
        // string holds some).
        let mut imports: HashMap<&str, HashSet<String>> = HashMap::new();
        for n in r.nodes.values().flatten() {
            let exact = db.scip_ran && !db.scip_stale.contains(&n.file) && n.kind != Kind::Test;
            let mine = to.entry(n.id.as_str()).or_default();
            for w in words(r.text(n)) {
                if exact && !w.text.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') {
                    continue;
                }
                let found: Vec<&&Node> = match w.after {
                    After::Dot => methods.get(w.text).into_iter().flatten().collect(),
                    After::Type(ty) => {
                        let ty = if ty == "Self" { n.owner.as_deref().unwrap_or(ty) } else { ty };
                        let named: Vec<&&Node> = methods.get(w.text).into_iter().flatten().collect();
                        // The type's own; any type's for a parameter (`T::new`), an alias, a `<T as X>`.
                        let own = named.iter().any(|m| m.owner.as_deref() == Some(ty));
                        let any = ty.len() < 2 || !own && types.contains_key(ty);
                        named.into_iter().filter(|m| any || m.owner.as_deref() == Some(ty)).collect()
                    }
                    // In the module the path names.
                    After::Module(m) => {
                        let named: Vec<&&Node> = free.get(w.text).into_iter().flatten().collect();
                        let there: Vec<&&Node> = match m {
                            "self" | "super" | "crate" => named.iter().copied().filter(|t| t.krate == n.krate).collect(),
                            m => named.iter().copied().filter(|t| if t.module.is_empty() { t.krate == m } else { t.module.rsplit("::").next() == Some(m) }).collect(),
                        };
                        if there.is_empty() { named } else { there }
                    }
                    // Its own module's (a test's: those around it too), unless the file imports the name.
                    After::Other => {
                        let named: Vec<&&Node> = free.get(w.text).into_iter().flatten().collect();
                        let own = |t: &Node| t.krate == n.krate && (t.module == n.module || n.kind == Kind::Test && t.file == n.file);
                        let here: Vec<&&Node> = named.iter().copied().filter(|t| own(t)).collect();
                        let imported = imports.entry(n.file.as_str()).or_insert_with(|| words(&r.file(&n.file).full).into_iter().map(|w| w.text.to_string()).collect());
                        if here.is_empty() || imported.contains(w.text) { named } else { here }
                    }
                };
                // Another file's tests are not what it names.
                mine.extend(found.into_iter().filter(|m| m.id != n.id && (m.kind != Kind::Test || m.file == n.file || is_integration_test(&m.file, &m.module) && m.krate == n.krate)).map(|m| m.id.as_str()));
            }
        }
        r.to = to;
        r
    }

    fn text(&self, n: &Node) -> &str {
        self.texts.get(n.file.as_str()).and_then(|t| t.get(n.span.start_byte..n.span.end_byte)).unwrap_or("")
    }

    /// A node and all it reaches.
    fn from(&self, id: &'a str) -> BTreeSet<&'a str> {
        let mut seen = BTreeSet::new();
        let mut todo = vec![id];
        while let Some(at) = todo.pop() {
            if seen.insert(at) {
                todo.extend(self.to.get(at).into_iter().flatten().copied());
            }
        }
        seen
    }

    /// A hash of all a test's result depends on.
    fn key(&self, id: &str, seen: &BTreeSet<&str>) -> String {
        let mut h = blake3::Hasher::new();
        h.update(self.env.as_bytes());
        h.update(id.as_bytes());
        let (mut files, mut crates) = (BTreeSet::new(), BTreeSet::new());
        for at in seen {
            h.update(at.as_bytes());
            let mut hashes = self.hashes.borrow_mut();
            h.update(
                hashes
                    .entry(at.to_string())
                    .or_insert_with(|| {
                        let mut h = blake3::Hasher::new();
                        for n in self.nodes.get(at).into_iter().flatten() {
                            h.update(self.text(n).as_bytes());
                        }
                        h.finalize()
                    })
                    .as_bytes(),
            );
            for n in self.nodes.get(at).into_iter().flatten() {
                files.insert(n.file.as_str());
                crates.insert(n.krate.as_str());
            }
        }
        for f in files {
            h.update(self.file(f).hash.as_bytes());
        }
        // What its crates build from besides nodes.
        let closures: Vec<Rc<BTreeSet<String>>> = crates.iter().map(|k| self.closures.borrow_mut().entry(k.to_string()).or_insert_with(|| Rc::new(crate_closure(self.project, self.db, k))).clone()).collect();
        let all: BTreeSet<&String> = closures.iter().flat_map(|c| c.iter()).collect();
        for k in all {
            let known = self.crates.borrow().get(k).copied();
            let hash = known.unwrap_or_else(|| self.crate_hash(k));
            self.crates.borrow_mut().insert(k.clone(), hash);
            h.update(hash.as_bytes());
        }
        h.finalize().to_hex()[..32].to_string()
    }

    /// A file's text around its nodes (`around`).
    fn file(&self, path: &str) -> Rc<Around> {
        self.files.borrow_mut().entry(path.to_string()).or_insert_with(|| Rc::new(around(self.texts.get(path).map_or("", String::as_str), self.db.nodes.iter().filter(|n| n.file == path)))).clone()
    }

    /// The code of a crate that is in no node, and its files that hold none (its manifest, what its
    /// tests read).
    fn crate_hash(&self, krate: &str) -> blake3::Hash {
        let mut h = blake3::Hasher::new();
        for f in self.db.files.iter().filter(|f| f.krate == krate) {
            h.update(self.file(&f.path).loose.as_bytes());
        }
        let manifest = self.db.nodes.iter().find(|n| n.kind == Kind::Manifest && n.krate == krate);
        let Some(dir) = manifest.map(|n| self.project.root.join(n.file.trim_end_matches("Cargo.toml"))) else { return h.finalize() };
        let walk = walkdir::WalkDir::new(&dir).sort_by_file_name().into_iter().filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            e.depth() == 0 || !(e.file_type().is_dir() && (name.starts_with('.') || name == "target" || name == "node_modules" || e.path().join("Cargo.toml").is_file()))
        });
        for e in walk.flatten().filter(|e| e.file_type().is_file()) {
            let rel = e.path().strip_prefix(&self.project.root).unwrap_or(e.path()).to_string_lossy().to_string();
            if !self.texts.contains_key(rel.as_str()) {
                h.update(rel.as_bytes());
                h.update(content(e.path()).as_bytes());
            }
        }
        h.finalize()
    }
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
    for f in ["Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml", ".cargo/config.toml", ".cargo/config"] {
        h.update(content(&project.root.join(f)).as_bytes());
    }
    h.finalize().to_hex().to_string()
}

struct Word<'a> {
    text: &'a str,
    after: After<'a>,
}

#[derive(PartialEq)]
enum After<'a> {
    Dot,
    /// `Type::`
    Type(&'a str),
    /// `module::`
    Module(&'a str),
    Other,
}

/// The words of a code, each with what it follows.
fn words(code: &str) -> Vec<Word<'_>> {
    let mut out: Vec<Word> = vec![];
    let part = |c: char| c.is_alphanumeric() || c == '_';
    let mut at = 0;
    while let Some(i) = code[at..].find(part) {
        let s = at + i;
        let e = code[s..].find(|c| !part(c)).map_or(code.len(), |n| s + n);
        let before = code[..s].trim_end();
        let after = if before.ends_with('.') && !before.ends_with("..") {
            After::Dot
        } else if let Some(b) = before.strip_suffix("::") {
            let q = &b[b.rfind(|c| !part(c)).map_or(0, |i| i + b[i..].chars().next().map_or(1, char::len_utf8))..];
            // `Vec::<u8>::new`, `<T as Trait>::f`: some type.
            if q.is_empty() || q.starts_with(char::is_uppercase) { After::Type(q) } else { After::Module(q) }
        } else {
            After::Other
        };
        out.push(Word { text: &code[s..e], after });
        at = e;
    }
    out
}
