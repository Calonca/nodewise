//! The record of each change script (one transaction), kept in `.nodewise/records/` for `nodewise web`.
//!
//! A script that calls an operation that changes something gets a record: written as running at
//! its first such call, and whole when the process ends, pass or fail (from `timing::exit` and the
//! end of `main`). It holds the script, each operation with its result, the change to the model
//! (nodes and links, from the index before the first change and after the verdict), the change to
//! the code (a diff per file, from the journal), the verdict and where the time went. A script
//! that only reads leaves none. `nodewise undo` marks the record it takes back.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nodewise_view::record::{self as rec, CheckRun, FileChange, LinkRef, NodeChange, NodeRef, Placement, Record, Who};

use nodewise_core::config::Project;
use nodewise_core::db::Db;

/// The operations that only read: a script of these alone is no transaction.
const READS: &[&str] = &["find", "node", "show", "callers", "callees", "shape", "nodes", "grep", "links", "check", "debug", "time", "isolate", "view"];

/// Whether an operation only reads.
pub fn is_read(op: &str) -> bool {
    READS.contains(&op)
}

#[derive(Clone)]
struct NodeSnap {
    r: NodeRef,
    owner: Option<String>,
    fp: String,
    shape: String,
    contract: Option<String>,
    doc: String,
    lines: (usize, usize),
}

#[derive(Clone)]
struct Snap {
    nodes: BTreeMap<String, NodeSnap>,
    /// (from, to, kind), from names.
    links: BTreeSet<(String, String, String)>,
    /// The best links the index had (the language server's where its answer covers the file).
    exact: BTreeSet<(String, String, String)>,
    /// The files changed since the language server's answer (their links are by name).
    stale: BTreeSet<String>,
    placements: BTreeMap<String, Vec<(String, usize, usize)>>,
}

struct Live {
    /// The parts of the time when the operation now running started.
    op_parts: Vec<(&'static str, Duration)>,
    rec: Record,
    root: PathBuf,
    before: Option<Snap>,
    /// Files as the script left them before it was undone on an error: path -> (before, after).
    attempted: Option<BTreeMap<PathBuf, (Option<Vec<u8>>, Option<Vec<u8>>)>>,
    /// Files as the script kept them: path -> (before, after).
    written: Option<BTreeMap<PathBuf, (Option<Vec<u8>>, Option<Vec<u8>>)>>,
    cost: Duration,
    started: bool,
}

static LIVE: Mutex<Option<Live>> = Mutex::new(None);
/// The script as given, before plain text is turned into calls.
static GIVEN: Mutex<Option<String>> = Mutex::new(None);

fn live() -> std::sync::MutexGuard<'static, Option<Live>> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The script's text as the agent wrote it.
pub fn given(text: &str) {
    *GIVEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.to_string());
}

/// A script starts: nothing is written until it changes something.
pub fn begin(project: &Project, src: &str, name: &str) {
    let t = Instant::now();
    let started = rec::now_ms();
    let pid = std::process::id();
    let script = GIVEN.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_else(|| src.to_string());
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let who = Who { session: env("NODEWISE_SESSION").or_else(|| env("CLAUDE_CODE_SESSION_ID")), agent: env("AI_AGENT"), name: env("NODEWISE_AGENT") };
    let r = Record {
        version: rec::RECORD_VERSION,
        id: format!("{started}-{pid}"),
        started,
        project: project.root.to_string_lossy().to_string(),
        pid,
        who,
        script,
        script_name: name.to_string(),
        verdict: rec::Verdict { status: "running".into(), ..Default::default() },
        ..Default::default()
    };
    *live() = Some(Live { op_parts: vec![], rec: r, root: project.root.clone(), before: None, attempted: None, written: None, cost: t.elapsed(), started: false });
    // Reads in other processes see a change running and write nothing beside it.
    let _ = std::fs::create_dir_all(project.state_dir());
    let _ = std::fs::write(crate::index::change_marker(project), pid.to_string());
}

/// Before an operation runs: the first one that changes takes the model as it is (the index
/// the operation opens anyway) and writes the record as running. Returns the count of changes so
/// far, for [`after_op`].
pub fn before_op(cx: &crate::api::Ctx, name: &str) -> usize {
    let n = cx.changes.borrow().len();
    if let Some(l) = live().as_mut() {
        l.op_parts = crate::timing::snapshot();
    }
    if READS.contains(&name) {
        return n;
    }
    let needs = live().as_ref().is_some_and(|l| !l.started);
    if !needs {
        return n;
    }
    let db = cx.db().ok();
    let t = Instant::now();
    let mut g = live();
    if let Some(l) = g.as_mut() {
        l.before = db.as_deref().map(snap);
        l.started = true;
        let _ = rec::write(&l.root, &l.rec);
        l.cost += t.elapsed();
    }
    n
}

/// After an operation: its result, and the change line it made, if any.
pub fn after_op(cx: &crate::api::Ctx, name: &str, args: &serde_json::Value, ms: u64, error: Option<String>, changes_before: usize) {
    let t = Instant::now();
    let note = cx.changes.borrow().get(changes_before..).map(|cs| cs.iter().map(|c| format!("{}: {}", c.op.replace('_', " "), c.note)).collect::<Vec<_>>().join("\n")).filter(|s| !s.is_empty());
    let mut g = live();
    if let Some(l) = g.as_mut() {
        // Where its time went, the rest as `other`.
        let mut parts = crate::timing::since(&l.op_parts);
        let counted: f64 = parts.iter().map(|(_, ms)| ms).sum();
        // The index opened before its timer started counts in it too.
        let ms = ms.max(counted.round() as u64);
        if ms as f64 - counted >= 0.5 {
            parts.push(("other".into(), ((ms as f64 - counted) * 10.0).round() / 10.0));
        }
        l.rec.ops.push(rec::Op { op: name.to_string(), args: args.clone(), ms, ok: error.is_none(), error, note, parts });
        l.cost += t.elapsed();
    }
}

/// The script stopped on an error and its files are about to be put back: what it had written.
pub fn attempted(files: &BTreeMap<PathBuf, Option<Vec<u8>>>) {
    let t = Instant::now();
    let mut g = live();
    if let Some(l) = g.as_mut() {
        let mut m = BTreeMap::new();
        for (p, before) in files {
            if p.is_dir() {
                continue;
            }
            m.insert(p.clone(), (before.clone(), std::fs::read(p).ok()));
        }
        l.attempted = Some(m);
        l.cost += t.elapsed();
    }
}

/// The script's files are kept: what each was before, and is now.
pub fn committed(files: &BTreeMap<PathBuf, Option<Vec<u8>>>) {
    let t = Instant::now();
    let mut g = live();
    if let Some(l) = g.as_mut() {
        l.written = Some(files.iter().filter(|(p, _)| !p.is_dir()).map(|(p, b)| (p.clone(), (b.clone(), std::fs::read(p).ok()))).collect());
        l.cost += t.elapsed();
    }
}

/// The checks a verdict ran, as the record keeps them: those that passed as one line per node
/// (`12 passed`), the others each with its message.
pub fn check_runs(results: &[crate::check::CheckResult]) -> Vec<CheckRun> {
    let status = |r: &crate::check::CheckResult| serde_json::to_value(r.status).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
    let mut passed: BTreeMap<&str, (usize, f64)> = BTreeMap::new();
    let mut out = vec![];
    for r in results {
        if r.status == crate::check::Status::Passed {
            let e = passed.entry(r.node.as_str()).or_default();
            e.0 += 1;
            e.1 += r.ms;
        } else {
            out.push(CheckRun { node: r.node.clone(), check: r.check.clone(), status: status(r), ms: r.ms, message: r.message.clone() });
        }
    }
    out.extend(passed.into_iter().map(|(node, (n, ms))| CheckRun { node: node.to_string(), check: format!("{n} passed"), status: "passed".into(), ms: (ms * 10.0).round() / 10.0, message: None }));
    out
}

/// A verdict line with nothing more to it.
pub fn verdict_line(status: &str, line: &str) -> rec::Verdict {
    rec::Verdict { status: status.into(), line: line.into(), ..Default::default() }
}

/// The verdict of a change, one value: printed (its message when it has one, else its line) and
/// kept in the change's record with what was built and checked and the notes said before it.
pub fn say(mut v: rec::Verdict) {
    let text = v.message.clone().unwrap_or_else(|| v.line.clone());
    println!("{}", text.trim_end());
    let (built, kept) = crate::checking::programs();
    if v.built.is_empty() {
        v.built = built;
    }
    if v.kept.is_empty() {
        v.kept = kept;
    }
    if v.line.is_empty() {
        v.line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").to_string();
    }
    let mut g = live();
    if let Some(l) = g.as_mut() {
        let before = std::mem::take(&mut l.rec.verdict);
        if v.notes.is_empty() {
            v.notes = before.notes;
        }
        l.rec.verdict = v;
    }
}

/// More notes for the verdict (said after the code's own).
pub fn more_notes(notes: &[crate::notes::Note]) {
    let mut g = live();
    if let Some(l) = g.as_mut() {
        l.rec.verdict.notes.extend(notes.iter().map(|n| rec::NoteRun { node: n.node.clone(), rule: n.rule.clone(), text: n.text.clone(), refuse: n.refuse }));
    }
}

/// The notes said on the code a change wrote, for its verdict.
pub fn notes(notes: &[crate::notes::Note]) {
    let mut g = live();
    if let Some(l) = g.as_mut() {
        l.rec.verdict.notes = notes.iter().map(|n| rec::NoteRun { node: n.node.clone(), rule: n.rule.clone(), text: n.text.clone(), refuse: n.refuse }).collect();
    }
}

/// The process ends with `exit` (0: passed). Writes the record whole, keeps the records within
/// bounds and the project on the machine's list. Done once; nothing for a script that only read.
pub fn finish(exit: i32, error: Option<&str>) {
    let Some(mut l) = live().take() else { return };
    // The change is over: reads may write again.
    if let Ok(p) = Project::find(Some(&l.root))
        && std::fs::read_to_string(crate::index::change_marker(&p)).is_ok_and(|t| t.trim() == std::process::id().to_string())
    {
        let _ = std::fs::remove_file(crate::index::change_marker(&p));
    }
    if !l.started {
        // An error before any change: a failed script is still worth seeing if it tried to change.
        let tried = l.rec.ops.iter().any(|o| !READS.contains(&o.op.as_str()));
        if !tried {
            return;
        }
    }
    let t = Instant::now();
    crate::timing::part("record", || {
        let project = Project::find(Some(&l.root)).ok();
        l.rec.ended = Some(rec::now_ms());
        l.rec.verdict.exit = exit;
        let undone_on_error = l.attempted.is_some();
        l.rec.verdict.status = if exit == 0 { "passed" } else if undone_on_error || l.rec.verdict.line.is_empty() && error.is_some() { "error" } else { "failed" }.into();
        if let Some(e) = error {
            if l.rec.verdict.line.is_empty() {
                l.rec.verdict.line = e.lines().next().unwrap_or("").to_string();
            }
            l.rec.verdict.message.get_or_insert_with(|| e.to_string());
        }
        // The code: what the script wrote (kept), or what it had written before it was undone.
        let files: Vec<(PathBuf, Option<Vec<u8>>, Option<Vec<u8>>)> = match l.attempted.take().or_else(|| l.written.take()) {
            Some(m) => m.into_iter().map(|(p, (b, a))| (p, b, a)).collect(),
            None => vec![],
        };
        l.rec.files = file_changes(&l.root, &files);
        // The model: the index before the first change and now.
        if undone_on_error {
            l.rec.model.note = Some("the script stopped on an error and nothing was written: the model did not change".into());
        } else if let (Some(before), Some(p)) = (l.before.as_ref(), project.as_ref()) {
            match crate::index::open(p) {
                Ok(db) => {
                    let (mut before, mut after) = (before.clone(), snap(&db));
                    let source = exact_links(p, &db, &mut before, &mut after, &l.rec.id);
                    l.rec.model = model_change(&before, &after, &db, &l.rec.ops);
                    l.rec.model.links = source;
                }
                Err(e) => l.rec.model.note = Some(format!("the index could not be read after the change: {e:#}")),
            }
        }
        // Its end and its time at the same moment: `seconds` is the wall time to here.
        l.rec.ended = Some(rec::now_ms());
        l.rec.verdict.time = crate::timing::json().unwrap_or_default();
        l.rec.record_ms = ((l.cost + t.elapsed()).as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
        let _ = rec::write(&l.root, &l.rec);
        rec::prune(&l.root);
        let _ = rec::note_project(&l.root, l.rec.started);
    });
}

/// `nodewise undo` took the last change back: its record says so.
pub fn mark_undone(project: &Project) {
    let at = rec::now_ms();
    for p in rec::list(&project.root).iter().rev() {
        let Some(mut r) = rec::read(p) else { continue };
        if r.undone.is_some() || r.verdict.status == "error" || r.verdict.status == "running" || r.files.is_empty() {
            continue;
        }
        r.undone = Some(at);
        let _ = rec::write(&project.root, &r);
        break;
    }
}

/// `nodewise setup` made a project: it goes on the machine's list.
pub fn note_project(root: &Path) {
    let _ = rec::note_project(root, rec::now_ms());
}

fn file_changes(root: &Path, files: &[(PathBuf, Option<Vec<u8>>, Option<Vec<u8>>)]) -> Vec<FileChange> {
    let mut out = vec![];
    for (path, before, after) in files {
        let rel = path.strip_prefix(root).unwrap_or(path);
        // nodewise's own state is not the project's code.
        if rel.starts_with(".nodewise") {
            continue;
        }
        if before == after {
            continue;
        }
        let text = |b: &Option<Vec<u8>>| b.as_ref().map(|b| String::from_utf8_lossy(b).into_owned());
        let (b, a) = (text(before), text(after));
        let status = match (&b, &a) {
            (None, _) => "added",
            (_, None) => "removed",
            _ => "changed",
        };
        let (bs, as_) = (b.unwrap_or_default(), a.unwrap_or_default());
        let big = bs.lines().count().max(as_.lines().count()) > rec::MAX_DIFF_LINES;
        let hunks = if big { vec![] } else { nodewise_view::diff::hunks(&bs, &as_, 3) };
        let (added, removed) = if big { (as_.lines().count(), bs.lines().count()) } else { nodewise_view::diff::counts(&hunks) };
        out.push(FileChange { path: rel.to_string_lossy().to_string(), status: status.into(), added, removed, hunks, dropped: big });
    }
    out
}

fn snap(db: &Db) -> Snap {
    let h = |s: &str| nodewise_core::db::hash_hex(s.as_bytes());
    let nodes = db
        .nodes
        .iter()
        .map(|n| {
            let s = NodeSnap {
                r: NodeRef { id: n.id.clone(), name: n.name.clone(), kind: n.kind.as_str().into(), module: module_of(n), file: n.file.clone() },
                owner: if n.kind == nodewise_core::db::Kind::Method { n.owner.clone() } else { None },
                fp: n.fingerprint.clone(),
                shape: n.shape_fingerprint.clone(),
                contract: n.contract.as_ref().map(|c| c.fingerprint.clone()),
                doc: h(&n.doc),
                lines: (n.span.start_line, n.span.end_line),
            };
            (n.id.clone(), s)
        })
        .collect();
    // Links compared the same way before and after: from names (Rust; the language server's
    // links go stale with a change), exact (JavaScript).
    let src = if db.js || db.name_links.is_empty() { &db.links } else { &db.name_links };
    let links = src.iter().filter(|l| l.from != l.to).map(|l| (l.from.clone(), l.to.clone(), link_kind(l))).collect();
    let exact = db.links.iter().filter(|l| l.from != l.to).map(|l| (l.from.clone(), l.to.clone(), link_kind(l))).collect();
    let stale = if db.js { BTreeSet::new() } else if db.scip_ran { db.scip_stale.clone() } else { db.files.iter().map(|f| f.path.clone()).collect() };
    let placements = db.placements.iter().filter(|(_, v)| v.len() > 1).map(|(k, v)| (k.clone(), v.iter().map(|(f, s)| (f.clone(), s.start_line, s.end_line)).collect())).collect();
    Snap { nodes, links, exact, stale, placements }
}

/// The links a change's record compares: exact for the nodes it touched when the language server's
/// answer covers them before and after (asked now, of the server already running, for the after
/// side), else by name on both sides. Says which, and how old the server's answer is.
fn exact_links(p: &Project, db: &Db, before: &mut Snap, after: &mut Snap, id: &str) -> String {
    if db.js {
        return "exact".into();
    }
    let touched: BTreeSet<String> = before
        .nodes
        .keys()
        .chain(after.nodes.keys())
        .filter(|id| before.nodes.get(*id).map(|s| &s.fp) != after.nodes.get(*id).map(|s| &s.fp))
        .cloned()
        .collect();
    if touched.is_empty() {
        return "exact".into();
    }
    // Before: exact when no file of a touched node, or of a node linked to one, had changed since
    // the server's answer.
    let file_of = |s: &Snap, id: &str| s.nodes.get(id).map(|n| n.r.file.clone());
    let near: BTreeSet<String> = touched
        .iter()
        .cloned()
        .chain(before.exact.iter().filter(|(f, t, _)| touched.contains(f) || touched.contains(t)).flat_map(|(f, t, _)| [f.clone(), t.clone()]))
        .filter_map(|id| file_of(before, &id))
        .collect();
    let before_ok = near.is_disjoint(&before.stale);
    // After: the index's own links when the server's answer covers every file; else asked now.
    let mut late = false;
    let after_links: Option<BTreeSet<(String, String, String)>> = if after.stale.is_empty() {
        Some(after.exact.clone())
    } else if before_ok {
        match crate::lsp::links_touching(p, db, &touched, std::time::Duration::from_millis(150)) {
            crate::lsp::Asked::Links(set) => {
                let mut all: BTreeSet<(String, String, String)> = after.exact.iter().filter(|(f, t, _)| !touched.contains(f) && !touched.contains(t)).cloned().collect();
                all.extend(set.iter().map(|l| (l.from.clone(), l.to.clone(), link_kind(l))));
                Some(all)
            }
            crate::lsp::Asked::Late => {
                late = true;
                None
            }
            crate::lsp::Asked::Not => None,
        }
    } else {
        None
    };
    // Not answered in time: the record keeps the links by name, and a process of its own fills in
    // the exact ones when the server answers.
    if late {
        let near: Vec<&(String, String, String)> = before.exact.iter().filter(|(f, t, _)| touched.contains(f) || touched.contains(t)).collect();
        let pending = serde_json::json!({"touched": touched, "before": near});
        if nodewise_core::background::off() {
            return "by name: rust-analyzer did not answer within 150 ms, and nothing runs in the background (NODEWISE_NO_BACKGROUND)".into();
        }
        let path = rec::records_dir(&p.root).join(format!("{id}.links-pending.json"));
        if std::fs::write(&path, pending.to_string()).is_ok()
            && let Ok(me) = std::env::current_exe()
        {
            use std::os::unix::process::CommandExt;
            let _ = std::process::Command::new(me)
                .args(["--project", &p.root.to_string_lossy(), "record-links", id])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .process_group(0)
                .spawn();
        }
        return "by name for now: rust-analyzer did not answer within 150 ms; the exact links follow in the background".into();
    }
    let age = crate::index::links_age(p).map(|s| format!("; rust-analyzer's last full answer is {s} old")).unwrap_or_default();
    match after_links {
        Some(a) if before_ok => {
            before.links = before.exact.clone();
            after.links = a;
            "exact".into()
        }
        _ if !before_ok => format!("by name: files near the change had changed since rust-analyzer's answer before it{age}"),
        _ => format!("by name: rust-analyzer was not ready to answer for the changed files when the change ended{age}"),
    }
}

/// `nodewise record-links <id>` (run in the background by a change whose record could not wait for the
/// server): asks it for the exact links of the nodes the change touched, and puts them into the
/// record in place of the links by name.
pub fn fill_links(p: &Project, id: &str) -> anyhow::Result<()> {
    let dir = rec::records_dir(&p.root);
    let pending_path = dir.join(format!("{id}.links-pending.json"));
    let pending: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&pending_path)?)?;
    let _ = std::fs::remove_file(&pending_path);
    let touched: BTreeSet<String> = serde_json::from_value(pending["touched"].clone())?;
    let lb: BTreeSet<(String, String, String)> = serde_json::from_value(pending["before"].clone())?;
    let t0 = Instant::now();
    let db = crate::index::open_read(p)?;
    let asked = crate::lsp::links_touching(p, &db, &touched, Duration::from_secs(90));
    let path = dir.join(format!("{id}.json"));
    let Some(mut r) = rec::read(&path) else { return Ok(()) };
    let set = match asked {
        crate::lsp::Asked::Links(set) => set,
        other => {
            let why = if matches!(other, crate::lsp::Asked::Late) { "did not answer within 90 s" } else { "was not ready, or the change reaches too many names" };
            r.model.links = format!("by name: rust-analyzer {why} (asked after the change)");
            rec::write(&p.root, &r)?;
            return Ok(());
        }
    };
    let la: BTreeSet<(String, String, String)> = set.iter().map(|l| (l.from.clone(), l.to.clone(), link_kind(l))).collect();
    let lr = |(f, t, k): &(String, String, String)| LinkRef { from: f.clone(), to: t.clone(), kind: k.clone() };
    r.model.links_added = la.difference(&lb).map(lr).collect();
    r.model.links_removed = lb.difference(&la).map(lr).collect();
    r.model.links_kept = la.intersection(&lb).map(lr).collect();
    r.model.links = format!("exact (filled in {:.1} s after the change)", t0.elapsed().as_secs_f64());
    rec::write(&p.root, &r)?;
    Ok(())
}

fn link_kind(l: &nodewise_core::db::Link) -> String {
    match l.kind {
        nodewise_core::db::LinkKind::Calls => "calls".into(),
        nodewise_core::db::LinkKind::Uses => "uses".into(),
    }
}

/// `crate::module` (or the crate alone), as a node's place.
fn module_of(n: &nodewise_core::db::Node) -> String {
    if n.module.is_empty() { n.krate.clone() } else { format!("{}::{}", n.krate, n.module) }
}

/// The nodes added, removed, changed, renamed and moved, and the links that changed among them.
fn model_change(b: &Snap, a: &Snap, db: &Db, ops: &[rec::Op]) -> rec::Model {
    let mut removed: Vec<&NodeSnap> = b.nodes.values().filter(|n| !a.nodes.contains_key(&n.r.id)).collect();
    let mut added: Vec<&NodeSnap> = a.nodes.values().filter(|n| !b.nodes.contains_key(&n.r.id)).collect();
    // Old id -> new id, for a node renamed or moved.
    let mut pairs: Vec<(&NodeSnap, &NodeSnap)> = vec![];
    let renames: Vec<(String, String)> = ops
        .iter()
        .filter(|o| o.op == "rename" && o.ok)
        .filter_map(|o| Some((o.args.get(0)?.as_str()?.to_string(), o.args.get(1)?.as_str()?.to_string())))
        .collect();
    let short = |s: &str| s.rsplit(['.', ':']).next().unwrap_or(s).to_string();
    fn take<'a>(removed: &mut Vec<&'a NodeSnap>, added: &mut Vec<&'a NodeSnap>, pairs: &mut Vec<(&'a NodeSnap, &'a NodeSnap)>, same: &dyn Fn(&NodeSnap, &NodeSnap) -> bool) {
        let mut i = 0;
        while i < removed.len() {
            if let Some(j) = added.iter().position(|a| a.r.kind == removed[i].r.kind && same(removed[i], a)) {
                pairs.push((removed.remove(i), added.remove(j)));
            } else {
                i += 1;
            }
        }
    }
    // A rename the script asked for; then the same name in another module (moved); then the same
    // code under another name (renamed, perhaps moved too).
    take(&mut removed, &mut added, &mut pairs, &|o, n| renames.iter().any(|(from, to)| (o.r.id.ends_with(from.as_str()) || short(from) == short(&o.r.name)) && short(to) == short(&n.r.name)));
    take(&mut removed, &mut added, &mut pairs, &|o, n| o.r.name == n.r.name && o.r.module != n.r.module);
    take(&mut removed, &mut added, &mut pairs, &|o, n| o.fp == n.fp && !o.fp.is_empty());
    let mut nodes: Vec<NodeChange> = vec![];
    let mut renamed_to: HashMap<String, String> = HashMap::new();
    let what = |o: &NodeSnap, n: &NodeSnap| {
        let mut w = vec![];
        if o.fp != n.fp {
            w.push("body".to_string());
        }
        if o.shape != n.shape {
            w.push("signature".to_string());
        }
        if o.doc != n.doc {
            w.push("doc".to_string());
        }
        if o.contract != n.contract {
            w.push("contract".to_string());
        }
        w
    };
    let change = |kind: &str, n: &NodeSnap, o: Option<&NodeSnap>| NodeChange {
        change: kind.into(),
        id: n.r.id.clone(),
        name: n.r.name.clone(),
        kind: n.r.kind.clone(),
        module: n.r.module.clone(),
        file: n.r.file.clone(),
        owner: n.owner.clone(),
        from: o.map(|o| o.r.clone()),
        what: o.map(|o| what(o, n)).unwrap_or_default(),
        lines: if kind == "removed" { None } else { Some(n.lines) },
        lines_before: if kind == "added" { None } else { Some(o.unwrap_or(n).lines) },
        file_before: o.map(|o| o.r.file.clone()),
        used_by: vec![],
        uses: vec![],
    };
    for (o, n) in &pairs {
        renamed_to.insert(o.r.id.clone(), n.r.id.clone());
        let kind = if o.r.module != n.r.module { "moved" } else { "renamed" };
        nodes.push(change(kind, n, Some(o)));
    }
    for n in &added {
        nodes.push(change("added", n, None));
    }
    for o in &removed {
        let mut c = change("removed", o, None);
        c.lines_before = Some(o.lines);
        c.lines = None;
        nodes.push(c);
    }
    for (id, n) in &a.nodes {
        if let Some(o) = b.nodes.get(id) {
            let w = what(o, n);
            if !w.is_empty() {
                let mut c = change("changed", n, Some(o));
                c.from = None;
                c.what = w;
                nodes.push(c);
            }
        }
    }
    // The links that touch a touched node, before (old ids as they are now) and after.
    let touched: BTreeSet<String> = nodes.iter().map(|n| n.id.clone()).collect();
    let map = |id: &String| renamed_to.get(id).cloned().unwrap_or_else(|| id.clone());
    let lb: BTreeSet<(String, String, String)> = b.links.iter().map(|(f, t, k)| (map(f), map(t), k.clone())).filter(|(f, t, _)| touched.contains(f) || touched.contains(t)).collect();
    let la: BTreeSet<(String, String, String)> = a.links.iter().filter(|(f, t, _)| touched.contains(f) || touched.contains(t)).cloned().collect();
    let lr = |(f, t, k): &(String, String, String)| LinkRef { from: f.clone(), to: t.clone(), kind: k.clone() };
    const CAP: usize = 200;
    let links_added: Vec<LinkRef> = la.difference(&lb).take(CAP).map(lr).collect();
    let links_removed: Vec<LinkRef> = lb.difference(&la).take(CAP).map(lr).collect();
    let links_kept: Vec<LinkRef> = la.intersection(&lb).take(CAP).map(lr).collect();
    // Who uses each touched node now, and what it uses (the best links the index has).
    let best: Vec<&nodewise_core::db::Link> = db.links.iter().filter(|l| l.from != l.to).collect();
    for c in nodes.iter_mut().filter(|c| c.change != "removed") {
        c.used_by = best.iter().filter(|l| l.to == c.id).map(|l| l.from.clone()).collect::<BTreeSet<_>>().into_iter().take(30).collect();
        c.uses = best.iter().filter(|l| l.from == c.id).map(|l| l.to.clone()).collect::<BTreeSet<_>>().into_iter().take(30).collect();
    }
    // The neighbours, for the drawing: the other ends of those links, as they are now (or were).
    let mut ctx: BTreeSet<String> = BTreeSet::new();
    for l in links_added.iter().chain(&links_removed).chain(&links_kept) {
        for id in [&l.from, &l.to] {
            if !touched.contains(id) {
                ctx.insert(id.clone());
            }
        }
    }
    for c in &nodes {
        for id in c.used_by.iter().chain(&c.uses) {
            if !touched.contains(id) {
                ctx.insert(id.clone());
            }
        }
    }
    let context: Vec<NodeRef> = ctx.iter().filter_map(|id| a.nodes.get(id).or_else(|| b.nodes.get(id)).map(|n| n.r.clone())).take(80).collect();
    let placements: Vec<Placement> = touched.iter().filter_map(|id| a.placements.get(id).map(|f| Placement { id: id.clone(), files: f.iter().map(|s| s.0.clone()).collect(), spans: f.clone() })).collect();
    nodes.sort_by(|x, y| (order(&x.change), &x.module, &x.name).cmp(&(order(&y.change), &y.module, &y.name)));
    rec::Model { nodes, links_added, links_removed, links_kept, context, placements, note: None, links: String::new() }
}

fn order(change: &str) -> usize {
    ["added", "renamed", "moved", "changed", "removed"].iter().position(|c| *c == change).unwrap_or(9)
}
