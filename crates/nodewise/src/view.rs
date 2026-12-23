//! `nodewise view`: the review data for the current change against a base commit. Changed nodes in three
//! groups (contracts changed, bodies changed, callers affected), one mark each; per node its contract
//! with changed lines marked, its checks, callers and callees, and its body diff.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::check::{Records, Status, load_records};
use crate::index::source_files;
use nodewise_core::config::Project;
use nodewise_core::db::{Db, Node};
use nodewise_core::rust;

/// One line of a diff: `" "` same, `"+"` added, `"-"` removed.
#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub mark: &'static str,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckView {
    pub check: String,
    pub text: String,
    pub status: Status,
    pub ms: f64,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeView {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: usize,
    /// `contract`, `body` or `affected`.
    pub group: &'static str,
    /// `new`, `removed` or `changed` (for `affected`: `affected`).
    pub change: &'static str,
    /// One mark: `passed`, `failed`, `slow`, or `unchecked` (no check since the last change).
    pub mark: &'static str,
    /// Why an affected node is listed: the changed contracts it reaches.
    pub because: Vec<String>,
    pub contract: Vec<Line>,
    pub checks: Vec<CheckView>,
    pub callers: Vec<String>,
    pub callees: Vec<String>,
    pub body_diff: Vec<Line>,
}

#[derive(Debug, Clone, Serialize)]
pub struct View {
    pub base: String,
    pub base_commit: String,
    pub contracts_changed: Vec<NodeView>,
    pub bodies_changed: Vec<NodeView>,
    pub callers_affected: Vec<NodeView>,
}

fn git(project: &Project, args: &[&str]) -> Result<String> {
    let out = Command::new("git").args(args).current_dir(&project.root).output().context("running git")?;
    if !out.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// The base: the given commit; else where this branch left `main` when `main` has this project;
/// else where it left the nearest local branch that has it (a project kept on branches only would
/// otherwise be all new against `main`); else `HEAD`.
pub fn base_commit(project: &Project, base: Option<&str>) -> Result<(String, String)> {
    let has_project = |c: &str| git(project, &["cat-file", "-e", &format!("{c}:./nodewise.toml")]).is_ok();
    if let Some(b) = base {
        let c = git(project, &["rev-parse", "--verify", &format!("{b}^{{commit}}")])?.trim().to_string();
        let name = if has_project(&c) {
            b.to_string()
        } else {
            format!("{b} (it has no nodewise project here: every node counts as new)")
        };
        return Ok((name, c));
    }
    for main in ["main", "master"] {
        if let Ok(mb) = git(project, &["merge-base", "HEAD", main]) {
            if has_project(mb.trim()) {
                return Ok((format!("where this branch left {main}"), mb.trim().to_string()));
            }
        }
    }
    let current = git(project, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default().trim().to_string();
    let mut best: Option<(usize, String, String)> = None;
    for b in
        git(project, &["for-each-ref", "--format=%(refname:short)", "refs/heads"]).unwrap_or_default().lines()
    {
        if b == current {
            continue;
        }
        let Ok(mb) = git(project, &["merge-base", "HEAD", b]) else { continue };
        let mb = mb.trim().to_string();
        if !has_project(&mb) {
            continue;
        }
        let ahead: usize = git(project, &["rev-list", "--count", &format!("{mb}..HEAD")])
            .ok()
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or(usize::MAX);
        if best.as_ref().is_none_or(|(a, _, _)| ahead < *a) {
            best = Some((ahead, b.to_string(), mb));
        }
    }
    if let Some((_, b, mb)) = best {
        return Ok((format!("where this branch left {b}"), mb));
    }
    Ok(("HEAD".into(), git(project, &["rev-parse", "HEAD"])?.trim().to_string()))
}

/// The nodes of the project as they were at `commit` (tree-sitter only).
fn nodes_at(project: &Project, commit: &str) -> Result<(Vec<Node>, BTreeMap<String, String>)> {
    let mut nodes = vec![];
    let mut sources = BTreeMap::new();
    for f in source_files(project)? {
        let Ok(src) = git(project, &["show", &format!("{commit}:./{}", f.rel)]) else { continue };
        let read = rust::read_file(&src, &f.rel, &f.krate, &f.module, &project.rules);
        nodes.extend(read.nodes);
        sources.insert(f.rel.clone(), src);
    }
    Ok((nodes, sources))
}

// contract diff
//   recorded diff("a\nb\nc\n", "a\nx\nc\nd\n") = [{mark: " ", text: "a"}, {mark: "-", text: "b"}, {mark: "+", text: "x"}, {mark: " ", text: "c"}, {mark: "+", text: "d"}]
/// A line diff (longest common subsequence; the texts are small).
pub fn diff(old: &str, new: &str) -> Vec<Line> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let (n, m) = (a.len(), b.len());
    let mut l = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            l[i][j] = if a[i] == b[j] { l[i + 1][j + 1] + 1 } else { l[i + 1][j].max(l[i][j + 1]) };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = vec![];
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            out.push(Line { mark: " ", text: a[i].to_string() });
            i += 1;
            j += 1;
        } else if i < n && (j == m || l[i + 1][j] >= l[i][j + 1]) {
            out.push(Line { mark: "-", text: a[i].to_string() });
            i += 1;
        } else {
            out.push(Line { mark: "+", text: b[j].to_string() });
            j += 1;
        }
    }
    out
}

fn mark_of(n: &Node, records: &Records) -> (&'static str, Vec<CheckView>) {
    let Some(r) = records.get(&n.id) else { return ("unchecked", vec![]) };
    let checks: Vec<CheckView> = r
        .results
        .iter()
        .map(|c| CheckView {
            check: c.check.clone(),
            text: c.text.clone(),
            status: c.status,
            ms: c.ms,
            message: c.message.clone(),
        })
        .collect();
    let current = r.fingerprint == n.fingerprint
        && r.contract == n.contract.as_ref().map(|c| c.fingerprint.clone()).unwrap_or_default();
    if !current {
        return ("unchecked", checks);
    }
    let mark = if checks.iter().any(|c| c.status == Status::Failed) {
        "failed"
    } else if checks.iter().any(|c| c.status == Status::Slow) {
        "slow"
    } else {
        "passed"
    };
    (mark, checks)
}

pub fn build(project: &Project, db: &Db, base: Option<&str>) -> Result<View> {
    let (base_name, commit) = base_commit(project, base)?;
    let (old_nodes, old_src) = nodes_at(project, &commit)?;
    let old: BTreeMap<&str, &Node> = old_nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let records = load_records(project);
    let mut cur_src: BTreeMap<&str, String> = BTreeMap::new();
    for f in &db.files {
        cur_src.insert(&f.path, std::fs::read_to_string(project.root.join(&f.path)).unwrap_or_default());
    }
    let text_of = |src: &BTreeMap<&str, String>, n: &Node| -> String {
        src.get(n.file.as_str())
            .and_then(|s| s.get(n.span.start_byte..n.span.end_byte))
            .unwrap_or("")
            .to_string()
    };
    let old_text = |n: &Node| -> String {
        old_src.get(&n.file).and_then(|s| s.get(n.span.start_byte..n.span.end_byte)).unwrap_or("").to_string()
    };
    let contract_text =
        |n: Option<&Node>| n.and_then(|n| n.contract.as_ref()).map(|c| c.text.clone()).unwrap_or_default();
    let mut view = View {
        base: base_name,
        base_commit: commit.clone(),
        contracts_changed: vec![],
        bodies_changed: vec![],
        callers_affected: vec![],
    };
    let make = |n: &Node,
                o: Option<&Node>,
                group: &'static str,
                change: &'static str,
                because: Vec<String>|
     -> NodeView {
        let (mark, checks) = mark_of(n, &records);
        NodeView {
            id: n.id.clone(),
            name: n.name.clone(),
            kind: n.kind.as_str().into(),
            file: n.file.clone(),
            line: n.span.start_line,
            group,
            change,
            mark,
            because,
            contract: diff(&contract_text(o), &contract_text(Some(n))),
            checks,
            callers: db.callers(&n.id).iter().map(|l| l.from.clone()).collect(),
            callees: db.callees(&n.id).iter().map(|l| l.to.clone()).collect(),
            body_diff: if group == "affected" {
                vec![]
            } else {
                diff(&o.map(&old_text).unwrap_or_default(), &text_of(&cur_src, n))
            },
        }
    };
    let mut contract_changed: Vec<String> = vec![];
    let mut listed: BTreeSet<String> = BTreeSet::new();
    for n in db.nodes.iter() {
        let o = old.get(n.id.as_str()).copied();
        let c_new = n.contract.as_ref().map(|c| c.fingerprint.as_str());
        let c_old = o.and_then(|o| o.contract.as_ref()).map(|c| c.fingerprint.as_str());
        match o {
            None => {
                let group = if c_new.is_some() { "contract" } else { "body" };
                let v = make(n, None, group, "new", vec![]);
                if c_new.is_some() {
                    contract_changed.push(n.id.clone());
                    view.contracts_changed.push(v);
                } else {
                    view.bodies_changed.push(v);
                }
                listed.insert(n.id.clone());
            }
            Some(o) if c_new != c_old => {
                contract_changed.push(n.id.clone());
                view.contracts_changed.push(make(n, Some(o), "contract", "changed", vec![]));
                listed.insert(n.id.clone());
            }
            Some(o) if o.fingerprint != n.fingerprint || o.shape_fingerprint != n.shape_fingerprint => {
                view.bodies_changed.push(make(n, Some(o), "body", "changed", vec![]));
                listed.insert(n.id.clone());
            }
            _ => {}
        }
    }
    for o in &old_nodes {
        if db.node(&o.id).is_none() {
            let mut v = make(o, Some(o), "body", "removed", vec![]);
            v.mark = "unchecked";
            v.checks.clear();
            v.contract = diff(&contract_text(Some(o)), "");
            v.body_diff = diff(&old_text(o), "");
            v.callers = vec![];
            v.callees = vec![];
            view.bodies_changed.push(v);
        }
    }
    let mut affected: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for id in &contract_changed {
        let short = db.node(id).map(|n| n.name.clone()).unwrap_or(id.clone());
        for c in db.callers_transitive(id) {
            if !listed.contains(&c) {
                affected.entry(c).or_default().push(short.clone());
            }
        }
    }
    for (id, because) in affected {
        if let Some(n) = db.node(&id) {
            view.callers_affected.push(make(
                n,
                old.get(id.as_str()).copied(),
                "affected",
                "affected",
                because,
            ));
        }
    }
    Ok(view)
}

fn sym(mark: &str) -> &'static str {
    match mark {
        "passed" => "✓",
        "failed" => "✗",
        "slow" => "!",
        _ => "?",
    }
}

/// The plain-text rendering.
pub fn text(v: &View, full: bool) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "against {} ({})", v.base, &v.base_commit[..v.base_commit.len().min(10)]);
    let _ = writeln!(s, "marks: ✓ checks pass, ✗ a check fails, ! slow, ? not checked since the change\n");
    for (title, list) in [
        ("contracts changed", &v.contracts_changed),
        ("bodies changed", &v.bodies_changed),
        ("callers affected", &v.callers_affected),
    ] {
        let _ = writeln!(s, "{title} ({})", list.len());
        for n in list.iter() {
            let extra = match n.change {
                "new" => " (new)".to_string(),
                "removed" => " (removed)".to_string(),
                _ if !n.because.is_empty() => {
                    let more = n.because.len().saturating_sub(3);
                    let first = n.because.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
                    if more > 0 {
                        format!(" (reaches {first} and {more} more)")
                    } else {
                        format!(" (reaches {first})")
                    }
                }
                _ => String::new(),
            };
            let _ = writeln!(s, "  {} {:<28} {}:{}{extra}", sym(n.mark), n.name, n.file, n.line);
        }
        let _ = writeln!(s);
    }
    if !full {
        let _ = writeln!(
            s,
            "`nodewise view --full` adds each node's contract, checks, callers, callees and body diff"
        );
        return s;
    }
    for n in v.contracts_changed.iter().chain(&v.bodies_changed).chain(&v.callers_affected) {
        let _ = writeln!(s, "── {} {} ({}, {}) ──", sym(n.mark), n.name, n.kind, n.group);
        if n.contract.iter().any(|l| !l.text.is_empty()) {
            let _ = writeln!(s, "contract:");
            for l in &n.contract {
                let _ = writeln!(s, "  {} {}", l.mark, l.text);
            }
        }
        if !n.checks.is_empty() {
            let _ = writeln!(s, "checks:");
            for c in &n.checks {
                let _ = writeln!(
                    s,
                    "  {} {:<11} {}{}",
                    sym(match c.status {
                        Status::Passed => "passed",
                        Status::Failed => "failed",
                        Status::Slow => "slow",
                    }),
                    c.check,
                    c.text,
                    c.message
                        .as_ref()
                        .filter(|_| c.status != Status::Passed)
                        .map(|m| format!("  — {m}"))
                        .unwrap_or_default()
                );
            }
        }
        let short = |ids: &[String]| {
            ids.iter().map(|i| i.rsplit("::").next().unwrap_or(i).to_string()).collect::<Vec<_>>().join(", ")
        };
        let _ = writeln!(s, "callers: {}", short(&n.callers));
        let _ = writeln!(s, "callees: {}", short(&n.callees));
        let changed: Vec<&Line> = n.body_diff.iter().filter(|l| l.mark != " ").collect();
        if !changed.is_empty() {
            let _ = writeln!(s, "body ({} lines changed):", changed.len());
            for l in &n.body_diff {
                let _ = writeln!(s, "  {} {}", l.mark, l.text);
            }
        }
        let _ = writeln!(s);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::diff;

    #[test]
    fn line_diff() {
        let d: Vec<String> =
            diff("a\nb\nc\n", "a\nx\nc\nd\n").iter().map(|l| format!("{}{}", l.mark, l.text)).collect();
        assert_eq!(d, vec![" a", "-b", "+x", " c", "+d"]);
    }
}
