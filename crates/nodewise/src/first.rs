//! The first answer to a change, within moments of it: the errors rust-analyzer finds in the files the
//! change wrote and in the files that use an item whose interface it changed. It is not the verdict and
//! says so: rust-analyzer does not know every error the compiler does (borrows, many trait bounds), nor
//! does it run a test. The compiler and the checks follow in the same command and give the verdict.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use anyhow::Result;

use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Node};

use crate::lsp::FoundError;

/// When the first answer is due, from the command's start: the files that use what changed are looked at
/// only in what is left of it, and the compiler looks at them all.
const DUE: Duration = Duration::from_millis(1000);
/// The least time their users get, and the most the changed files get (a macro's file can take seconds).
const USERS_LEAST: Duration = Duration::from_millis(200);
const CHANGED_MOST: Duration = Duration::from_secs(10);

/// What the first answer looked at and found.
pub struct First {
    pub errors: Vec<FoundError>,
    /// The files the change wrote.
    pub changed: usize,
    /// The files that use an item whose interface changed, when they were looked at in time.
    pub users: Option<usize>,
    pub secs: f64,
}

/// Whether a node's body is its own: a plain function's. A `const fn` may be run by the compiler where it is
/// used, and an `async fn` or an `impl Trait` it returns shows its users what the body makes.
fn own_body(n: &Node) -> bool {
    matches!(n.kind, Kind::Function | Kind::Method | Kind::Component | Kind::Test)
        && !n.returns.as_deref().is_some_and(|r| r.contains("impl "))
        && !n.signature.split_whitespace().take_while(|w| *w != "fn").any(|w| w == "const" || w == "async")
}

/// Whether what others see of a node differs: its head, or for all but a plain function anything of it.
fn interface_differs(old: &Node, new: &Node) -> bool {
    old.signature != new.signature || !own_body(new) && old.fingerprint != new.fingerprint
}

/// A file's text without the bodies that are their function's own (one that holds an `impl` or a macro's
/// definition is not: what it declares is seen outside).
fn without_bodies(src: &str, nodes: &[Node]) -> String {
    let mut spans: Vec<(usize, usize)> = nodes
        .iter()
        .filter(|n| own_body(n) && n.body.end_byte > n.body.start_byte)
        .map(|n| (n.body.start_byte, n.body.end_byte))
        .filter(|&(a, b)| {
            src.get(a..b).is_some_and(|t| {
                !t.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .any(|w| w == "impl" || w == "macro_rules")
            })
        })
        .collect();
    spans.sort();
    let (mut out, mut at) = (String::new(), 0);
    for (a, b) in spans {
        if a >= at {
            out.push_str(&src[at..a]);
            out.push_str("{}");
            at = b;
        }
    }
    out.push_str(&src[at..]);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The crates with a changed file in which more than the inside of plain functions changed: what depends on
/// one may no longer compile. A file whose text before is not known counts.
pub fn crates_seen_outside(
    project: &Project,
    db: &Db,
    files: &[String],
    was: &BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for f in files {
        let Some(info) = db.files.iter().find(|x| &x.path == f) else {
            out.extend(db.node(f).map(|n| n.krate.clone()).filter(|k| !k.starts_with('(')));
            continue;
        };
        if nodewise_core::rust::is_integration_test(&info.path, &info.module) {
            continue;
        }
        let bare = |src: &str| {
            let read = nodewise_core::rust::read_file(src, f, &info.krate, &info.module, &project.rules);
            without_bodies(src, &read.nodes)
        };
        let old = was.get(&project.root.join(f)).and_then(|b| b.as_deref()).map(String::from_utf8_lossy);
        let now = std::fs::read_to_string(project.root.join(f)).ok();
        if !matches!((&old, &now), (Some(o), Some(n)) if bare(o) == bare(n)) {
            out.insert(info.krate.clone());
        }
    }
    out
}

/// The nodes (indexes) of the changed files whose interface the change touched: those there before it
/// that differ in what others see. A node that is new has no users but those the change wrote.
pub fn interfaces(
    project: &Project,
    db: &Db,
    was: &BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
) -> Vec<usize> {
    let mut out = vec![];
    for (path, old) in was {
        let (Ok(rel), Some(old)) = (path.strip_prefix(&project.root), old) else { continue };
        let rel = rel.to_string_lossy();
        let Some(info) = db.files.iter().find(|f| f.path == rel) else { continue };
        let old = String::from_utf8_lossy(old);
        let read = nodewise_core::rust::read_file(&old, &rel, &info.krate, &info.module, &project.rules);
        let before: BTreeMap<&str, &Node> = read.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        out.extend((0..db.nodes.len()).filter(|&i| {
            let n = &db.nodes[i];
            n.file == rel && before.get(n.id.as_str()).is_some_and(|o| interface_differs(o, n))
        }));
    }
    out
}

/// The first answer for a change of `files`; none when rust-analyzer is not ready (it is never waited
/// for here) or none of them is Rust.
pub fn answer(project: &Project, db: &Db, files: &[String]) -> Option<Result<First>> {
    let changed: BTreeSet<String> =
        files.iter().filter(|f| f.ends_with(".rs") && project.root.join(f).is_file()).cloned().collect();
    if db.js || changed.is_empty() || crate::lsp::disabled() || !crate::lsp::is_ready(project) {
        return None;
    }
    let started = Instant::now();
    let ask: Vec<String> = changed.iter().cloned().collect();
    let mut errors = match crate::lsp::errors(project, &ask, CHANGED_MOST) {
        Ok(e) => e,
        Err(e) => return Some(Err(e)),
    };
    let left = || DUE.saturating_sub(crate::timing::elapsed()).max(USERS_LEAST);
    let at: Vec<(String, usize, usize)> = interfaces(project, db, &crate::journal::originals())
        .iter()
        .map(|&i| (db.nodes[i].file.clone(), db.nodes[i].name_at.0, db.nodes[i].name_at.1))
        .collect();
    let users = crate::lsp::references_within(project, &at, left()).and_then(|found| {
        let users: BTreeSet<String> =
            found.into_iter().flatten().map(|(f, _, _)| f).filter(|f| !changed.contains(f)).collect();
        let users: Vec<String> = users.into_iter().collect();
        errors.extend(crate::lsp::errors(project, &users, left()).ok()?);
        Some(users.len())
    });
    Some(Ok(First { errors, changed: changed.len(), users, secs: started.elapsed().as_secs_f64() }))
}

impl First {
    /// What is printed: what it is, what was looked at, and each error.
    pub fn text(&self) -> String {
        let changed = if self.changed == 1 { "file".to_string() } else { format!("{} files", self.changed) };
        let looked = match self.users {
            Some(0) => format!("the {changed} it changed"),
            Some(1) => format!("the {changed} it changed and the file that names what changed"),
            Some(n) => format!("the {changed} it changed and the {n} files that name what changed"),
            None => format!(
                "the {changed} it changed (the files that name what changed are left to the compiler)"
            ),
        };
        let mut out = format!(
            "first answer (rust-analyzer's, not the verdict; {:.2} s): {} in {looked}; the compiler and the checks come next\n",
            self.secs,
            match self.errors.len() {
                0 => "no error found".to_string(),
                1 => "1 error".to_string(),
                n => format!("{n} errors"),
            },
        );
        for e in self.errors.iter().take(10) {
            let first = e.message.lines().next().unwrap_or("");
            out.push_str(&format!("  {}:{}  {first} ({})\n", e.file, e.line, e.code));
        }
        if self.errors.len() > 10 {
            out.push_str(&format!("  and {} more\n", self.errors.len() - 10));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_is_no_interface_unless_others_see_through_it() {
        let read = |src: &str| {
            nodewise_core::rust::read_file(src, "src/lib.rs", "k", "", &Default::default()).nodes.remove(0)
        };
        let differs = |a: &str, b: &str| interface_differs(&read(a), &read(b));
        assert!(!differs("pub fn f() -> u8 { 1 }", "pub fn f() -> u8 { 2 }"));
        assert!(differs("pub fn f() -> u8 { 1 }", "pub fn f() -> u16 { 1 }"));
        assert!(differs("pub const fn f() -> u8 { 1 }", "pub const fn f() -> u8 { 2 }"));
        assert!(differs("pub async fn f() { a() }", "pub async fn f() { b() }"));
        assert!(differs("pub fn f() -> impl Fn() { a }", "pub fn f() -> impl Fn() { b }"));
        assert!(differs("pub struct S { a: u8 }", "pub struct S { a: u16 }"));
        assert!(differs("macro_rules! m { () => { 1 } }", "macro_rules! m { () => { 2 } }"));
        let bare = |src: &str| {
            let read = nodewise_core::rust::read_file(src, "src/lib.rs", "k", "", &Default::default());
            without_bodies(src, &read.nodes)
        };
        let seen = |a: &str, b: &str| bare(a) != bare(b);
        assert!(!seen("fn f() { 1 }\nfn g() {}", "fn f() { 2 }\n\nfn g() { 3 }"));
        assert!(seen("fn f() { 1 }", "fn f() { 1 }\npub fn g() {}"), "a new item");
        assert!(seen("impl S { fn f() {} }", "impl T for S { fn f() {} }"), "an impl's head");
        assert!(seen("const fn f() -> u8 { 1 }", "const fn f() -> u8 { 2 }"));
        assert!(seen("fn f() { impl T for S {} }", "fn f() { impl T for R {} }"), "an impl inside a body");
    }
}
