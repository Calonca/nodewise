//! UI checks through the project's harness: one long-lived program that renders components, applies
//! events and draws pictures (four messages: render, picture, event, stop; JSON lines).
//!
//! Per UI example: render the component in the example's state, apply its event, then check what it
//! shows, hides, emits, and the state's fields. Every render also gets the project's layout rules,
//! the component's `size` line, the render-time limit and a picture compared with the approved one.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use nodewise_contract::{Contract, Dim, Elem, Expr, Outcome, UiExample, parse_contract};
use serde_json::{Value, json};

use crate::check::{CheckResult, Status};
use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Node};
use nodewise_core::value::{self, V, literal};

pub struct Harness {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    pub start_ms: f64,
}

impl Harness {
    pub fn start(project: &Project) -> Result<Harness> {
        let cmd = &project.rules.ui.harness;
        let (prog, args) = cmd.split_first().ok_or_else(|| {
            anyhow!("the rules file names no harness: set `[ui] harness = [\"<command>\"]` in nodewise.toml")
        })?;
        let prog_path = project.root.join(prog);
        let prog = if prog_path.exists() { prog_path.to_string_lossy().into_owned() } else { prog.clone() };
        let mut cmd = Command::new(&prog);
        cmd.args(args).current_dir(&project.root);
        Self::spawn(cmd).with_context(|| {
            format!(
                "starting the harness `{prog}` (build it: `nodewise check` runs `[ui] harness_build` first)"
            )
        })
    }

    /// Starts a harness that nodewise owns: in a process group of its own, which ends with it (Xvfb and
    /// the painter too), and which ends if nodewise itself is killed.
    fn spawn(cmd: Command) -> Result<Harness> {
        crate::timing::part("harness start", || Self::spawn_timed(cmd))
    }

    fn spawn_timed(mut cmd: Command) -> Result<Harness> {
        use std::os::unix::process::CommandExt;
        let t0 = Instant::now();
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).process_group(0);
        // SAFETY: prctl is async-signal-safe; nothing else runs between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut first = String::new();
        let start_ms = t0.elapsed().as_secs_f64() * 1000.0;
        // From here a failure drops the harness, which ends its group.
        let read = stdout.read_line(&mut first);
        let h = Harness { child, stdin, stdout, start_ms };
        read?;
        let v: Value = serde_json::from_str(first.trim())
            .map_err(|_| anyhow!("the harness said `{}` instead of ready", first.trim()))?;
        if v["ready"] != true {
            bail!("the harness did not start: {first}");
        }
        Ok(h)
    }

    pub fn ask(&mut self, req: &Value) -> Result<Value> {
        let part = match req["op"].as_str() {
            Some("render") => "render",
            Some("picture") => "paint",
            _ => "events",
        };
        crate::timing::part(part, || self.ask_timed(req))
    }

    fn ask_timed(&mut self, req: &Value) -> Result<Value> {
        writeln!(self.stdin, "{req}")?;
        self.stdin.flush()?;
        let mut line = String::new();
        if self.stdout.read_line(&mut line)? == 0 {
            bail!("the harness stopped (on {req})");
        }
        let v: Value = serde_json::from_str(line.trim())
            .with_context(|| format!("the harness answered `{}`", line.trim()))?;
        if v["ok"] != true {
            bail!("{}", v["error"].as_str().unwrap_or("the harness failed"));
        }
        Ok(v)
    }

    /// Asks the harness to stop, gives it a moment, then ends its group (what it left running).
    pub fn stop(self) {
        crate::timing::part("harness stop", || self.stop_timed())
    }

    fn stop_timed(mut self) {
        let _ = writeln!(self.stdin, "{}", json!({"op": "stop"}));
        let _ = self.stdin.flush();
        let begun = Instant::now();
        while begun.elapsed() < std::time::Duration::from_secs(5) {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

impl Drop for Harness {
    /// Everything the harness started goes with it: its process group is killed.
    fn drop(&mut self) {
        let group = self.child.id() as libc::pid_t;
        // SAFETY: a plain kill(2) of the group this harness leads.
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
        let _ = self.child.wait();
    }
}

/// Builds the harness with the rules file's command, through `NODEWISE_WRAP` when set. Returns its
/// time and how many dependencies it built (a line `nodewise: built N dependencies` from the command).
pub fn build(project: &Project) -> Result<Option<(f64, usize)>> {
    let cmd = &project.rules.ui.harness_build;
    if cmd.is_empty() {
        return Ok(None);
    }
    crate::nshharness::write(project)?;
    nodewise_core::builddir::before(project, "main");
    let mut env = project.build_env();
    env.push((
        "NODEWISE_PROFILE".into(),
        project.rules.build.profile.clone().unwrap_or_else(|| "dev".into()),
    ));
    if project.rules.ui.registry.is_some() {
        env.push(("NODEWISE_COMPONENTS".into(), components_path(project)));
    }
    // The harness and painter built from exactly these sources are kept: a revert, or a change
    // undone, takes them back without a build.
    let bin = project.state_dir().join("bin");
    let kept = project.target_dir().join("nodewise-harness-programs").join(crate::work::sources_hash(
        project,
        &[project.state_dir().join("harness"), nodewise_core::registry::path(project)],
        &crate::work::rootless(project, &format!("{cmd:?}{env:?}{}", nodewise_core::builddir::compiler())),
    ));
    let names = ["nodewise-harness", "nodewise-painter"];
    if names.iter().all(|n| kept.join(n).is_file()) {
        std::fs::create_dir_all(&bin)?;
        for n in names {
            let _ = std::fs::remove_file(bin.join(n));
            std::fs::copy(kept.join(n), bin.join(n))?;
        }
        let _ = std::fs::File::options()
            .append(true)
            .open(kept.join(names[0]))
            .and_then(|f| f.set_modified(std::time::SystemTime::now()));
        crate::checking::kept_program("the UI harness");
        nodewise_core::builddir::after(project, "main");
        return Ok(Some((0.0, 0)));
    }
    let queue = crate::work::queue_of(project);
    let args: Vec<&str> = cmd[1..].iter().map(String::as_str).collect();
    let run = || {
        crate::work::run_queued(project, "build harness", !crate::work::is_warm(project, "harness"), |big| {
            let mut c = crate::work::queued(&queue, big, &cmd[0], &args);
            c.current_dir(&project.root).envs(env.iter().map(|(k, v)| (k, v)));
            c
        })
    };
    let (mut out, mut ms, _) = run()?;
    // The app's library without its `nodewise_components`: one built by another build in this folder
    // (cargo names a cdylib's library without a hash, and judges it by file times). Its own units
    // are compiled again, once.
    let text = |o: &std::process::Output| {
        format!("{}{}", String::from_utf8_lossy(&o.stderr), String::from_utf8_lossy(&o.stdout))
    };
    if !out.status.success() && text(&out).contains("nodewise_components") {
        let gone = nodewise_core::builddir::forget_members(project, "main");
        nodewise_core::log::record(project, "harness-stale-app", json!({"removed": gone}))?;
        eprintln!(
            "nodewise: the harness found the app built without its components (another build in its folder); the app is compiled again"
        );
        let (o, m, _) = run()?;
        out = o;
        ms += m;
    }
    nodewise_core::builddir::after(project, "main");
    nodewise_core::log::record(
        project,
        "harness-build",
        json!({"ms": ms as u64, "ok": out.status.success()}),
    )?;
    if !out.status.success() {
        // A queue in front of the build may pass its output on stdout: the end of both, less the
        // queue's own lines.
        let err =
            format!("{}\n{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
        let lines: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
        let first_error =
            lines.iter().position(|l| l.starts_with("error")).unwrap_or(lines.len().saturating_sub(20));
        bail!("the harness does not build:\n{}", lines[first_error..].join("\n"));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let deps = stdout
        .lines()
        .find_map(|l| l.strip_prefix("nodewise: built ")?.split_whitespace().next()?.parse::<usize>().ok())
        .unwrap_or(0);
    crate::work::mark_warm(project, "harness");
    if std::fs::create_dir_all(&kept).is_ok() {
        for n in names {
            let _ = std::fs::copy(bin.join(n), kept.join(n));
        }
        prune_kept(&kept.parent().unwrap().to_path_buf(), 2 << 30);
    }
    Ok(Some((ms, deps)))
}

/// The components file as the app crate's build script reads it: relative to that crate's folder
/// (a build script runs there), so the value, which cargo keeps to decide on a rerun, is the same
/// in every worktree and a new one does not build the app again. Absolute when the crate is not found.
fn components_path(project: &Project) -> String {
    let file = nodewise_core::registry::path(project);
    let krate = project.rules.ui.registry.as_ref().map(|r| r.krate.clone()).unwrap_or_default();
    let dir = crate::modules::crates(project)
        .into_iter()
        .map(|(_, c)| c)
        .find(|c| c.package.replace('-', "_") == krate)
        .map(|c| c.dir);
    match (dir, file.strip_prefix(&project.root)) {
        (Some(d), Ok(rel)) => {
            let ups = d.trim_matches('/').split('/').filter(|p| !p.is_empty()).count();
            format!("{}{}", "../".repeat(ups), rel.to_string_lossy())
        }
        _ => file.to_string_lossy().to_string(),
    }
}

/// Keeps the folders under `dir` under `limit` bytes: the least recently used go first.
fn prune_kept(dir: &std::path::PathBuf, limit: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut all: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .flatten()
        .map(|e| {
            let files: Vec<std::fs::Metadata> = std::fs::read_dir(e.path())
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|f| f.metadata().ok())
                .collect();
            let newest =
                files.iter().filter_map(|m| m.modified().ok()).max().unwrap_or(std::time::UNIX_EPOCH);
            (newest, files.iter().map(|m| m.len()).sum(), e.path())
        })
        .collect();
    let mut total: u64 = all.iter().map(|a| a.1).sum();
    all.sort();
    for (_, len, p) in all {
        if total <= limit {
            break;
        }
        if std::fs::remove_dir_all(&p).is_ok() {
            total -= len;
        }
    }
}

/// A hash of the project's files nodewise does not index (the harness crate, build scripts,
/// manifests under `crates/`) and of nodewise's list for the harness.
fn harness_own_key(project: &Project, db: &Db) -> String {
    let indexed: std::collections::BTreeSet<&str> = db.files.iter().map(|f| f.path.as_str()).collect();
    let mut h = blake3::Hasher::new();
    let mut stack = vec![project.root.join("crates")];
    let mut files = vec![];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if name != "target" && !name.starts_with('.') {
                    stack.push(p);
                }
            } else if name.ends_with(".rs") || name == "Cargo.toml" {
                let rel = p.strip_prefix(&project.root).unwrap_or(&p).to_string_lossy().to_string();
                if !indexed.contains(rel.as_str()) {
                    files.push((rel, p));
                }
            }
        }
    }
    files.sort();
    for (rel, p) in files {
        h.update(rel.as_bytes());
        h.update(&std::fs::read(&p).unwrap_or_default());
    }
    h.update(&std::fs::read(nodewise_core::registry::path(project)).unwrap_or_default());
    h.finalize().to_hex().to_string()
}

/// A panic's message, with the node it is in when it is a `todo!()`: a UI check runs the real
/// code, so a callee without a body stops it (its own checks run on a stand-in).
fn panic_note(project: &Project, msg: &str) -> String {
    let msg = msg.trim().to_string();
    if !msg.contains("not yet implemented") {
        return msg;
    }
    let at = msg.split("panicked at ").nth(1).and_then(|r| {
        let mut parts = r.split(':');
        let file = parts.next()?.trim().to_string();
        let line: usize = parts.next()?.trim().parse().ok()?;
        Some((file, line))
    });
    let node = at.and_then(|(file, line)| {
        let db = crate::index::open(project).ok()?;
        db.nodes
            .iter()
            .filter(|n| project.root.join(&n.file).ends_with(&file) || file.ends_with(&n.file))
            .filter(|n| n.span.start_line <= line && line <= n.span.end_line)
            .min_by_key(|n| n.span.end_line - n.span.start_line)
            .map(|n| n.name.clone())
    });
    match node {
        Some(name) => format!(
            "{name} has no body yet (todo!()). A UI check runs the real code, so it waits for that body (`nodewise.body_set`); {name}'s own checks run on its stand-in. ({})",
            msg.replace('\n', " ")
        ),
        None => msg,
    }
}

/// `new() |> edit("2+") |> press("=")` as the harness's list of calls.
pub fn state_calls(e: &Expr) -> Result<Vec<Value>> {
    let arg = |a: &Expr| -> Result<Value> {
        Ok(match literal(a).ok_or_else(|| anyhow!("`{a}`: a state call takes values"))? {
            V::Num(n) => json!(n),
            V::Str(s) => json!(s),
            V::Bool(b) => json!(b),
            V::Variant(n, xs) if xs.is_empty() => json!(n),
            v => json!(v.to_string()),
        })
    };
    Ok(match e {
        Expr::Call { name, args } => {
            let mut c = vec![json!(name)];
            for a in args {
                c.push(arg(a)?);
            }
            vec![Value::Array(c)]
        }
        Expr::Name { name } => vec![json!([name])],
        Expr::Pipe { target, name, args } | Expr::Method { target, name, args } => {
            let mut out = state_calls(target)?;
            let mut c = vec![json!(name)];
            for a in args {
                c.push(arg(a)?);
            }
            out.push(Value::Array(c));
            out
        }
        e => bail!("`{e}` is not a state: write `new() |> edit(\"2+\") |> evaluate`"),
    })
}

fn elem_json(e: &Elem) -> Value {
    let mut o = json!({"kind": e.kind});
    if let Some(a) = &e.arg {
        match literal(a) {
            Some(V::Str(s)) => o["label"] = json!(s),
            Some(V::Num(n)) => o["label"] = json!(nodewise_contract::format_number(n)),
            _ => {}
        }
    }
    o
}

/// Every element of a tree, depth first.
fn walk<'a>(t: &'a Value, out: &mut Vec<&'a Value>) {
    out.push(t);
    if let Some(cs) = t["children"].as_array() {
        for c in cs {
            walk(c, out);
        }
    }
}

fn label_matches(have: &str, want: &str) -> bool {
    have.trim() == want.trim()
        || have.split_whitespace().collect::<Vec<_>>() == want.split_whitespace().collect::<Vec<_>>()
}

/// Whether the tree shows the element: `button("7")`, `text("= 5")`, `list(3)`, `row`.
fn shows(tree: &Value, e: &Elem) -> bool {
    let mut all = vec![];
    walk(tree, &mut all);
    all.iter().any(|x| {
        if x["kind"].as_str() != Some(e.kind.as_str()) {
            return false;
        }
        match e.arg.as_ref().and_then(literal) {
            None => true,
            Some(V::Str(s)) => x["label"].as_str().is_some_and(|l| label_matches(l, &s)),
            Some(V::Num(n)) if e.kind == "list" => {
                x["items"].as_f64().or_else(|| x["children"].as_array().map(|c| c.len() as f64)) == Some(n)
            }
            Some(V::Num(n)) => {
                x["label"].as_str().is_some_and(|l| label_matches(l, &nodewise_contract::format_number(n)))
            }
            Some(_) => false,
        }
    })
}

/// The project's layout rules on one tree.
fn layout_problems(project: &Project, tree: &Value, stage: &Value) -> Vec<String> {
    let rules = &project.rules.layout;
    let mut out = vec![];
    let b = |x: &Value| -> Option<[f64; 4]> {
        let a = x["bounds"].as_array()?;
        Some([a.first()?.as_f64()?, a.get(1)?.as_f64()?, a.get(2)?.as_f64()?, a.get(3)?.as_f64()?])
    };
    let name =
        |x: &Value| format!("{}({})", x["kind"].as_str().unwrap_or("?"), x["label"].as_str().unwrap_or(""));
    fn inside(p: [f64; 4], c: [f64; 4]) -> bool {
        c[0] + 0.5 >= p[0]
            && c[1] + 0.5 >= p[1]
            && c[0] + c[2] <= p[0] + p[2] + 0.5
            && c[1] + c[3] <= p[1] + p[3] + 0.5
    }
    // `within`: the box the element must lie in, and its name (its parent's, or for an overlay
    // the stage's).
    #[allow(clippy::too_many_arguments)]
    fn check(
        x: &Value,
        within: ([f64; 4], String),
        stage: &([f64; 4], String),
        rules_inside: bool,
        out: &mut Vec<String>,
        b: &dyn Fn(&Value) -> Option<[f64; 4]>,
        name: &dyn Fn(&Value) -> String,
    ) {
        let Some(pb) = b(x) else { return };
        // A box of no size (a wrapper of an overlay) passes its own box down.
        let mine = if pb[2] > 0.0 && pb[3] > 0.0 { (pb, name(x)) } else { within };
        let Some(cs) = x["children"].as_array() else { return };
        let boxes: Vec<Option<[f64; 4]>> = cs.iter().map(b).collect();
        let overlaps = |a: [f64; 4], c: [f64; 4]| {
            (a[0] + a[2]).min(c[0] + c[2]) - a[0].max(c[0]) > 0.5
                && (a[1] + a[3]).min(c[1] + c[3]) - a[1].max(c[1]) > 0.5
        };
        for (i, c) in cs.iter().enumerate() {
            let Some(cb) = boxes[i] else { continue };
            // Children in the flow never overlap one another: one that does lies over the others
            // (an absolute overlay, a dropdown), and is checked against the stage.
            let overlay = x["kind"] != "list"
                && boxes.iter().enumerate().any(|(j, o)| j != i && o.is_some_and(|o| overlaps(cb, o)));
            let (bx, bname) = if overlay { stage.clone() } else { mine.clone() };
            // A list scrolls: its items may lie outside it.
            if rules_inside && x["kind"] != "list" && cb[2] > 0.0 && cb[3] > 0.0 && !inside(bx, cb) {
                let whose = if overlay { format!("the stage (it lies over {})", name(x)) } else { bname };
                out.push(format!("{} lies outside {whose}", name(c)));
            }
            let pass = if overlay { stage.clone() } else { mine.clone() };
            check(c, pass, stage, rules_inside, out, b, name);
        }
    }
    let stage_box = stage
        .as_array()
        .and_then(|a| Some([0.0, 0.0, a.first()?.as_f64()?, a.get(1)?.as_f64()?]))
        .or_else(|| b(tree));
    if let Some(sb) = stage_box {
        let stage = (sb, "the stage".to_string());
        check(tree, stage.clone(), &stage, rules.inside_parent, &mut out, &b, &name);
    }
    let mut all = vec![];
    walk(tree, &mut all);
    let buttons: Vec<(&Value, [f64; 4])> =
        all.iter().filter(|x| x["kind"] == "button").filter_map(|x| Some((*x, b(x)?))).collect();
    if let Some(min) = rules.min_button {
        for (x, bb) in &buttons {
            if bb[2] + 0.5 < min || bb[3] + 0.5 < min {
                out.push(format!("{} is {:.0}x{:.0}, under the {min} px minimum", name(x), bb[2], bb[3]));
            }
        }
    }
    if rules.no_overlap {
        for (i, (x, a)) in buttons.iter().enumerate() {
            for (y, c) in &buttons[i + 1..] {
                let ow = (a[0] + a[2]).min(c[0] + c[2]) - a[0].max(c[0]);
                let oh = (a[1] + a[3]).min(c[1] + c[3]) - a[1].max(c[1]);
                if ow > 0.5 && oh > 0.5 {
                    out.push(format!("{} overlaps {}", name(x), name(y)));
                }
            }
        }
    }
    out.truncate(5);
    out
}

fn result(n: &Node, check: &str, text: &str, ok: Result<(), String>, ms: f64) -> CheckResult {
    CheckResult {
        node: n.id.clone(),
        check: check.into(),
        text: text.into(),
        status: if ok.is_ok() { Status::Passed } else { Status::Failed },
        ms,
        message: ok.err(),
    }
}

/// A UI example's picture: named by its text, so moving the example in its contract keeps it.
fn picture_name(ex: &UiExample) -> String {
    let text = ex.to_string();
    format!(
        "{}.png",
        &blake3::hash(text.split_whitespace().collect::<Vec<_>>().join(" ").as_bytes()).to_hex()[..12]
    )
}

/// A component's folder of pictures, under `base`: its module path and name
/// (`parts/display`), so two components of the same name keep theirs apart.
pub fn picture_dir(base: &std::path::Path, n: &Node) -> PathBuf {
    let mut d = base.to_path_buf();
    for m in n.module.split("::").filter(|m| !m.is_empty()) {
        d = d.join(m);
    }
    d.join(&n.name)
}

fn picture_path(project: &Project, n: &Node, ex: &UiExample) -> PathBuf {
    let base = project.root.join(&project.rules.ui.pictures);
    let dir = picture_dir(&base, n);
    let p = dir.join(picture_name(ex));
    if !p.exists() {
        // Kept as nodewise kept them before: under the name alone, or under the example's line.
        let flat = base.join(&n.name);
        for old in [
            flat.join(picture_name(ex)),
            flat.join(format!("{}.png", ex.line)),
            dir.join(format!("{}.png", ex.line)),
        ] {
            if old.is_file() {
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::fs::rename(&old, &p);
                let _ = std::fs::remove_dir(&flat);
                break;
            }
        }
    }
    p
}

/// The value of a state field in the harness's JSON, as a check value.
fn json_value(v: &Value) -> V {
    match v {
        Value::Null => V::Variant("None".into(), vec![]),
        Value::Bool(b) => V::Bool(*b),
        Value::Number(n) => V::Num(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => V::Str(s.clone()),
        Value::Array(a) => V::List(a.iter().map(json_value).collect()),
        Value::Object(o) => {
            V::Struct(String::new(), o.iter().map(|(k, v)| (k.clone(), json_value(v))).collect())
        }
    }
}

/// The harness's generic stand-in for a component with no body: its declared size, the elements
/// its examples show, and buttons that send the events its examples expect.
fn standin_spec(c: &Contract, min_button: Option<f64>) -> Value {
    let dim = |d: Dim| match d {
        Dim::Fill => json!("fill"),
        Dim::Px { value } | Dim::Min { value } => json!(value),
        Dim::Range { lo, .. } => json!(lo),
    };
    let size = c.size.map(|s| json!([dim(s.width), dim(s.height)])).unwrap_or(json!(["fill", 100]));
    let mut elements: Vec<Value> = vec![];
    // One element per kind and text: a button that is shown and clicked is one button, which emits.
    let mut add = |e: Value| {
        let key = |v: &Value| (v["kind"].clone(), v["label"].clone(), v["items"].clone());
        match elements.iter_mut().find(|x| key(x) == key(&e)) {
            Some(x) => {
                if e.get("emits").is_some() {
                    x["emits"] = e["emits"].clone();
                }
            }
            None => elements.push(e),
        }
    };
    for ex in &c.ui {
        let emits = ex.outcomes.iter().find_map(|o| match o {
            Outcome::Emits { event, args } => {
                Some(json!({"event": event, "value": args.first().and_then(literal).map(|v| match v {
                    V::Str(s) => json!(s),
                    V::Num(n) => json!(n),
                    v => json!(v.to_string()),
                })}))
            }
            _ => None,
        });
        let last = ex.events.len().saturating_sub(1);
        for (i, ev) in ex.events.iter().enumerate() {
            let Some(t) = ev.target.as_ref() else { continue };
            if ev.kind == "click" {
                let mut e = elem_json(t);
                // What is emitted comes from the last click.
                if let (Some(em), true) = (&emits, i == last) {
                    e["emits"] = em.clone();
                }
                add(e);
            }
        }
        for o in &ex.outcomes {
            if let Outcome::Shows { elems } = o {
                for e in elems {
                    let mut j = elem_json(e);
                    if e.kind == "list"
                        && let Some(V::Num(n)) = e.arg.as_ref().and_then(literal)
                    {
                        j = json!({"kind": "list", "items": n});
                    }
                    add(j);
                }
            }
        }
    }
    // Items live in a list (the harness reads a list's children as items): all of them in one.
    let items: Vec<Value> = elements
        .iter()
        .filter(|e| e["kind"] == "item")
        .map(|e| {
            let mut i = json!({"label": e["label"].clone()});
            if let Some(em) = e.get("emits") {
                i["emits"] = em.clone();
            }
            i
        })
        .collect();
    elements.retain(|e| e["kind"] != "item");
    if !items.is_empty() {
        elements.push(json!({"kind": "list", "items": items}));
    }
    // Buttons as big as the project's layout rules ask.
    json!({"size": size, "elements": elements, "min_button": min_button})
}

/// Whether a picture shows the whole box rather than the component's measured size: when the
/// example names the box (`at W x H`), and for the app's root view (`[ui] app`), shown as the
/// window shows it.
fn whole(project: &Project, n: &Node, ex: &UiExample) -> bool {
    ex.stage.is_some() || project.rules.ui.app.as_deref().is_some_and(|a| a == n.id || a == n.name)
}

/// One UI example against the harness.
/// Renders `n` in the example's box and state, then plays its events: the harness's last answer
/// and the slowest step's time, or why it could not.
fn play(
    h: &mut Harness,
    project: &Project,
    n: &Node,
    c: &Contract,
    ex: &UiExample,
    stand_in: bool,
) -> Result<(Value, f64), String> {
    let mut req = render_req(project, n);
    if stand_in {
        req = json!({"op": "render", "standin": standin_spec(c, project.rules.layout.min_button)});
        if ex.outcomes.iter().any(|o| matches!(o, Outcome::Then { .. })) || ex.state.is_some() {
            return Err(
                "no body yet: a stand-in has no state, so `state` and `then` wait for the real component"
                    .into(),
            );
        }
    } else if let Some(s) = &ex.state {
        match state_calls(s) {
            Ok(calls) => req["state"] = Value::Array(calls),
            Err(e) => return Err(format!("cannot run: {e}")),
        }
    }
    if let Some((w, hh)) = ex.stage {
        req["width"] = json!(w);
        req["height"] = json!(hh);
    }
    let t0 = Instant::now();
    let mut ans = match h.ask(&req) {
        Ok(a) => a,
        Err(e) => return Err(format!("render failed: {}", panic_note(project, &e.to_string()))),
    };
    let mut ms = ans["ms"].as_f64().unwrap_or(t0.elapsed().as_secs_f64() * 1000.0);
    for ev in &ex.events {
        let mut r = json!({"op": "event", "event": ev.kind});
        match ev.kind.as_str() {
            "key" => {
                if let Some(V::Str(k)) = ev.value.as_ref().and_then(literal) {
                    r["key"] = json!(k);
                }
            }
            _ => {
                if let Some(t) = &ev.target {
                    r["target"] = elem_json(t);
                }
                if let Some(V::Str(s)) = ev.value.as_ref().and_then(literal) {
                    r["text"] = json!(s);
                }
            }
        }
        match h.ask(&r) {
            Ok(a) => {
                ms = ms.max(a["ms"].as_f64().unwrap_or(0.0));
                if let Some(p) = a["panicked"].as_str() {
                    return Err(format!(
                        "the {} event's handler panicked: {}",
                        ev.kind,
                        panic_note(project, p)
                    ));
                }
                ans = a;
            }
            Err(e) => return Err(format!("the event failed: {e}")),
        }
    }
    Ok((ans, ms))
}

fn run_example(
    h: &mut Harness,
    project: &Project,
    n: &Node,
    c: &Contract,
    ex: &UiExample,
    approve: bool,
) -> Vec<CheckResult> {
    let mut out = vec![];
    let check = format!("ui {}", ex.line);
    let text = format!("{} {ex}", if ex.recorded { "recorded" } else { "example" });
    let limit = project.rules.limits.render_ms as f64;
    let stand_in = std::fs::read_to_string(project.root.join(&n.file))
        .is_ok_and(|src| crate::standin::has_no_body(&src, n));
    let (ans, ms) = match play(h, project, n, c, ex, stand_in) {
        Ok(x) => x,
        Err(e) => {
            // Its picture is still a check, not taken, with the example's reason (one waiting for a body
            // waits too): the total does not move with a failure.
            out.push(result(
                n,
                &format!("picture {}", ex.line),
                "the picture of this state",
                Err(format!("not taken: the example did not play: {e}")),
                0.0,
            ));
            out.push(result(n, &check, &text, Err(e), 0.0));
            return out;
        }
    };
    let tree = &ans["tree"];
    let mut problems = vec![];
    for o in &ex.outcomes {
        match o {
            Outcome::Shows { elems } => {
                for e in elems {
                    if !shows(tree, e) {
                        problems.push(format!("does not show {e}"));
                    }
                }
            }
            Outcome::Hides { elems } => {
                for e in elems {
                    if shows(tree, e) {
                        problems.push(format!("still shows {e}"));
                    }
                }
            }
            Outcome::Emits { event, args } => {
                let emitted = ans["emitted"].as_array().cloned().unwrap_or_default();
                let want = args.first().and_then(literal);
                let ok = emitted.iter().any(|x| {
                    x["event"].as_str().is_some_and(|e| nodewise_contract::same_name(e, event))
                        && want.as_ref().is_none_or(|w| value::matches(w, &json_value(&x["value"]), false))
                });
                if !ok {
                    problems.push(format!("did not emit {event}; emitted: {}", Value::Array(emitted)));
                }
            }
            Outcome::Then { field, value } => {
                let mut got = &ans["state"];
                for part in field.split('.') {
                    got = &got[part];
                }
                match literal(value) {
                    Some(w) => {
                        let g = json_value(got);
                        if !value::matches(&w, &g, true) {
                            problems.push(format!("{field} is {g}, expected {w}"));
                        }
                    }
                    None => problems.push(format!("`{value}` is not a value")),
                }
            }
        }
    }
    let layout = layout_problems(project, tree, &ans["stage"]);
    if !layout.is_empty() {
        problems.push(format!("layout: {}", layout.join("; ")));
    }
    let mut r =
        result(n, &check, &text, if problems.is_empty() { Ok(()) } else { Err(problems.join("; ")) }, ms);
    if r.status == Status::Passed && ms > limit {
        r.status = Status::Slow;
        r.message = Some(format!("render {ms:.1} ms, the limit is {limit} ms"));
    }
    out.push(r);
    // The picture of this state: the first one is approved as it comes; later ones must match it.
    let approved = picture_path(project, n, ex);
    let fresh = picture_dir(&project.state_dir().join("pictures"), n).join(picture_name(ex));
    let _ = std::fs::create_dir_all(fresh.parent().unwrap());
    let pc = format!("picture {}", ex.line);
    let example_failed = out.last().is_some_and(|r| r.status == Status::Failed);
    match h.ask(&json!({"op": "picture", "path": fresh, "whole": whole(project, n, ex)})) {
        Ok(_) => {
            let new = std::fs::read(&fresh).unwrap_or_default();
            let old = std::fs::read(&approved).ok();
            let pr = |r: Result<(), String>, msg: Option<String>| {
                let mut x = result(n, &pc, "the picture of this state", r, 0.0);
                x.message = msg.or(x.message);
                x
            };
            match picture_verdict(example_failed, stand_in, !stand_in && nodewise_core::registry::blank(&new), approve, old.as_deref(), &new) {
                Kept::NotApproved => out.push(pr(
                    Err(format!("not approved: the example failed, so this is not the state it describes (the picture is at {}); it is approved once the example passes", fresh.display())),
                    None,
                )),
                Kept::Blank => {
                    // Nothing drawn: no picture to keep (an old blank one goes), and why.
                    if approved.is_file() {
                        let _ = std::fs::remove_file(&approved);
                    }
                    out.push(pr(Ok(()), Some("no picture: the stage is one color, the component draws nothing in this state (if it should, look at its size, its children and its colors)".into())));
                }
                Kept::Provisional => out.push(pr(Ok(()), Some(format!("provisional (a stand-in): {}", fresh.display())))),
                Kept::Approve => {
                    let _ = std::fs::create_dir_all(approved.parent().unwrap());
                    let _ = std::fs::write(&approved, &new);
                    out.push(pr(Ok(()), Some(format!("approved: {}", approved.strip_prefix(&project.root).unwrap_or(&approved).display()))));
                }
                Kept::Same => out.push(pr(Ok(()), None)),
                Kept::Changed if KEEP_CHANGED.load(std::sync::atomic::Ordering::Relaxed) => {
                    // A change's own verdict: the change redrew it, so the new picture is kept, and said.
                    let _ = std::fs::write(&approved, &new);
                    let rel = approved.strip_prefix(&project.root).unwrap_or(&approved).display().to_string();
                    out.push(pr(Ok(()), Some(format!("redrawn by this change and kept: {rel} (git has the old one)"))));
                }
                Kept::Changed => out.push(pr(
                    Err(format!(
                        "the picture changed: compare {} with {}; `nodewise check --approve {}` keeps the new one",
                        fresh.display(),
                        approved.display(),
                        n.name
                    )),
                    None,
                )),
            }
        }
        Err(e) => out.push(result(n, &pc, "the picture of this state", Err(format!("no picture: {e}")), 0.0)),
    }
    out
}

/// Set for the verdict of a change (`nodewise run`): a picture the change redrew is kept as the
/// approved one and named, not a failure, so a change asks for no approval. `nodewise check` and
/// `nodewise picture` still fail on a changed picture.
pub static KEEP_CHANGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What becomes of the picture of an example's state.
#[derive(Debug, PartialEq)]
enum Kept {
    /// Its example failed: the picture is not of the state the example describes.
    NotApproved,
    Blank,
    Provisional,
    Approve,
    Same,
    Changed,
}

fn picture_verdict(
    example_failed: bool,
    stand_in: bool,
    blank: bool,
    approve: bool,
    approved: Option<&[u8]>,
    new: &[u8],
) -> Kept {
    if example_failed {
        Kept::NotApproved
    } else if blank {
        Kept::Blank
    } else if stand_in {
        Kept::Provisional
    } else if approved == Some(new) {
        Kept::Same
    } else if approve || approved.is_none() {
        Kept::Approve
    } else {
        Kept::Changed
    }
}

/// The component's `size` line against its size in the default state.
/// A render of `n` as `[ui.stage]` lays it out: its box (its own size, else the app's window) and
/// whether its parent lays it out in a row.
fn render_req(project: &Project, n: &Node) -> Value {
    let st = &project.rules.ui.stage;
    let named = |key: &str| key == n.id || key == n.name;
    let size = st.sizes.iter().find(|(k, _)| named(k)).map(|(_, v)| *v).or(st.window);
    let mut req = json!({"op": "render", "component": n.name, "id": n.id});
    if let Some([w, h]) = size {
        req["width"] = json!(w);
        req["height"] = json!(h);
    }
    if st.row.iter().any(|k| named(k)) {
        req["row"] = json!(true);
    }
    req
}

fn size_check(h: &mut Harness, project: &Project, n: &Node, c: &Contract) -> Option<CheckResult> {
    let size = c.size?;
    let text = format!("size {} x {}", dim_text(size.width), dim_text(size.height));
    // The default state; a component that cannot render without one (a history row needs an
    // entry) is measured in the first state its UI examples name.
    let ans = match h.ask(&render_req(project, n)) {
        Ok(a) => a,
        Err(e) => {
            let Some(state) = c.ui.iter().find_map(|ex| ex.state.as_ref()) else {
                return Some(result(n, "size", &text, Err(format!("render failed: {e}")), 0.0));
            };
            let calls = match state_calls(state) {
                Ok(calls) => calls,
                Err(e2) => {
                    return Some(result(n, "size", &text, Err(format!("render failed: {e}; and {e2}")), 0.0));
                }
            };
            let mut req = render_req(project, n);
            req["state"] = Value::Array(calls);
            match h.ask(&req) {
                Ok(a) => a,
                Err(e2) => {
                    return Some(result(
                        n,
                        "size",
                        &text,
                        Err(format!("render failed: {e}; in the state `{state}`: {e2}")),
                        0.0,
                    ));
                }
            }
        }
    };
    let (w, hh) = (ans["size"][0].as_f64().unwrap_or(0.0), ans["size"][1].as_f64().unwrap_or(0.0));
    let mut problems = vec![];
    if !size.width.fits(w) {
        problems.push(format!("its width is {w:.0}"));
    }
    if !size.height.fits(hh) {
        problems.push(format!("its height is {hh:.0}"));
    }
    Some(result(
        n,
        "size",
        &text,
        if problems.is_empty() { Ok(()) } else { Err(problems.join(", ")) },
        ans["ms"].as_f64().unwrap_or(0.0),
    ))
}

fn dim_text(d: Dim) -> String {
    match d {
        Dim::Fill => "fill".into(),
        Dim::Px { value } => nodewise_contract::format_number(value),
        Dim::Min { value } => format!("min {}", nodewise_contract::format_number(value)),
        Dim::Range { lo, hi } => {
            format!("{}..{}", nodewise_contract::format_number(lo), nodewise_contract::format_number(hi))
        }
    }
}

/// The UI checks of `nodes` (those with UI examples or a size line). Starts the harness once.
pub fn run(project: &Project, db: &Db, nodes: &[String], approve: bool) -> Result<Vec<CheckResult>> {
    let mut todo: Vec<(&Node, Contract)> = vec![];
    for id in nodes {
        let Some(n) = db.node(id) else { continue };
        let Some(c) = n.contract.as_ref().and_then(|c| parse_contract(&c.text).ok()) else { continue };
        if !c.ui.is_empty() || c.size.is_some() {
            todo.push((n, c));
        }
    }
    if todo.is_empty() {
        return Ok(vec![]);
    }
    let skipped = nodewise_core::registry::write(project, db)?;
    // What the harness is made of besides the app's code: its own crate, build scripts and
    // manifests, and nodewise's list. A rebuild after a change there is not the warm rebuild
    // `rebuild_ms` is about.
    let own_key = harness_own_key(project, db);
    let own_marker = project.state_dir().join("built").join("harness-own");
    let own_changed = std::fs::read_to_string(&own_marker).ok().as_deref() != Some(own_key.as_str());
    let built = build(project)?;
    let _ = std::fs::create_dir_all(own_marker.parent().unwrap())
        .and_then(|_| std::fs::write(&own_marker, &own_key));
    let mut h = Harness::start(project)?;
    let mut out = vec![];
    if let Some((ms, deps)) = built {
        let mut r = crate::check::rebuild_result(project, &todo[0].0.id, "rebuild harness", ms, deps);
        if own_changed {
            let _ = std::fs::remove_file(project.state_dir().join("built").join("rebuild-harness.over"));
        }
        if own_changed && deps == 0 && ms > project.rules.limits.rebuild_ms as f64 {
            r.status = Status::Passed;
            r.message = Some(format!(
                "{:.1} s, after a change to the harness, a build file or nodewise's list of components and methods (not held to the limit)",
                ms / 1000.0
            ));
        }
        out.push(r);
    }
    let start_limit = project.rules.limits.harness_start_ms as f64;
    let first = todo[0].0;
    let mut start = result(first, "harness start", "the harness starts in time", Ok(()), h.start_ms);
    if h.start_ms > start_limit {
        start.status = Status::Slow;
        start.message = Some(format!("{:.0} ms, the limit is {start_limit} ms", h.start_ms));
    }
    out.push(start);
    for (n, c) in &todo {
        if n.kind != Kind::Component && n.kind != Kind::Function {
            continue;
        }
        let stand_in = std::fs::read_to_string(project.root.join(&n.file))
            .is_ok_and(|src| crate::standin::has_no_body(&src, n));
        if stand_in {
            // A stand-in takes its declared size by construction: nothing to measure.
        } else if let Some(r) = size_check(&mut h, project, n, c) {
            out.push(r);
        }
        for ex in &c.ui {
            out.extend(run_example(&mut h, project, n, c, ex, approve));
        }
        // Pictures no example names any more (an example changed or went): taken away.
        if !stand_in {
            let dir = picture_dir(&project.root.join(&project.rules.ui.pictures), n);
            let wanted: std::collections::BTreeSet<String> = c.ui.iter().map(picture_name).collect();
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    if name.ends_with(".png") && !wanted.contains(&name) {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
    }
    h.stop();
    // A component the list could not hold: why, on its failed renders.
    for r in out.iter_mut().filter(|r| r.status == Status::Failed) {
        if let (Some(why), Some(m)) = (skipped.get(&r.node), r.message.as_mut())
            && m.starts_with("render failed")
        {
            m.push_str(&format!(" (nodewise could not list it for the harness: {why})"));
        }
    }
    Ok(out)
}

/// One picture `nodewise picture` took: the line asked for, the picture (or why there is none), and
/// what the layout rules say about it.
pub struct Picture {
    pub line: String,
    pub path: Result<PathBuf, String>,
    pub notes: Vec<String>,
}

/// The component `nodewise picture` shows by default: `[ui] app`, else the one component that no other
/// component uses.
pub fn app_component<'a>(project: &Project, db: &'a Db) -> Result<&'a Node> {
    if let Some(a) = &project.rules.ui.app {
        return db.resolve(a);
    }
    let comps: Vec<&Node> = db.nodes.iter().filter(|n| n.kind == Kind::Component).collect();
    let roots: Vec<&Node> = comps
        .iter()
        .copied()
        .filter(|n| {
            !db.callers(&n.id).iter().any(|l| db.node(&l.from).is_some_and(|f| f.kind == Kind::Component))
        })
        .collect();
    match roots.as_slice() {
        [one] => Ok(one),
        [] => bail!("no component to show: the project has none"),
        many => bail!(
            "several components are used by no other: {}; name one (`nodewise picture --of <component>`) or set `[ui] app` in nodewise.toml",
            many.iter().map(|n| n.id.as_str()).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// Renders `n` (the real code, or its stand-in while its body is `todo!()`) once per line, each a UI
/// example's start without its outcomes (`at 400 x 300 state new() |> edit("2") on click(button("+"))`;
/// an empty line is the plain render), and keeps each picture under `.nodewise/pictures/app/`.
pub fn pictures(project: &Project, db: &Db, n: &Node, lines: &[String]) -> Result<Vec<Picture>> {
    nodewise_core::registry::write(project, db)?;
    build(project)?;
    let c = n.contract.as_ref().and_then(|c| parse_contract(&c.text).ok()).unwrap_or_default();
    let stand_in = std::fs::read_to_string(project.root.join(&n.file))
        .is_ok_and(|src| crate::standin::has_no_body(&src, n));
    let dir = project.state_dir().join("pictures").join("app");
    std::fs::create_dir_all(&dir)?;
    let mut h = Harness::start(project)?;
    let mut out = vec![];
    let lines: Vec<String> = if lines.is_empty() { vec![String::new()] } else { lines.to_vec() };
    for (i, line) in lines.iter().enumerate() {
        let text = format!(
            "contract picture\nexample {} hides text(\"nodewise: nothing\")",
            line.trim().trim_start_matches("example").trim()
        );
        let ex = match parse_contract(&text)
            .map_err(|e| e.to_string())
            .and_then(|c| c.ui.into_iter().next().ok_or_else(|| "not a UI example".to_string()))
        {
            Ok(ex) => ex,
            Err(e) => {
                out.push(Picture { line: line.clone(), path: Err(format!("`{line}` does not read as a UI example's start ({e}); write it as `[at W x H] [state <expr>] [on click(button(\"2\")), ...]`")), notes: vec![] });
                continue;
            }
        };
        let (ans, _) = match play(&mut h, project, n, &c, &ex, stand_in) {
            Ok(x) => x,
            Err(e) => {
                out.push(Picture { line: line.clone(), path: Err(e), notes: vec![] });
                continue;
            }
        };
        let notes = layout_problems(project, &ans["tree"], &ans["stage"]);
        let name = format!("{}-{}-{}", n.name, i + 1, &picture_name(&ex)[..8]);
        let path = dir.join(format!("{name}.png"));
        let got = h
            .ask(&json!({"op": "picture", "path": path, "whole": whole(project, n, &ex)}))
            .map_err(|e| format!("no picture: {e}"))
            .and_then(|_| {
                let bytes = std::fs::read(&path).unwrap_or_default();
                if nodewise_core::registry::blank(&bytes) {
                    Err("the picture is one color: nothing is drawn in this state".to_string())
                } else {
                    Ok(path.clone())
                }
            });
        out.push(Picture { line: line.clone(), path: got, notes });
    }
    h.stop();
    Ok(out)
}

#[cfg(test)]
mod picture_tests {
    use super::*;

    #[test]
    fn a_picture_of_a_failed_example_is_never_approved() {
        // The first picture of a state, and `--approve`, keep it only when its example passed.
        assert_eq!(picture_verdict(true, false, false, false, None, b"p"), Kept::NotApproved);
        assert_eq!(picture_verdict(true, false, false, true, Some(b"o"), b"p"), Kept::NotApproved);
        assert_eq!(
            picture_verdict(true, false, true, false, Some(b"o"), b"p"),
            Kept::NotApproved,
            "nor is an approved one removed"
        );
        assert_eq!(picture_verdict(false, false, false, false, None, b"p"), Kept::Approve);
        assert_eq!(picture_verdict(false, false, false, false, Some(b"p"), b"p"), Kept::Same);
        assert_eq!(picture_verdict(false, false, false, false, Some(b"o"), b"p"), Kept::Changed);
        assert_eq!(
            picture_verdict(false, false, false, true, Some(b"p"), b"p"),
            Kept::Same,
            "an approve run keeps an unchanged one as it is"
        );
        assert_eq!(picture_verdict(false, false, false, true, Some(b"o"), b"p"), Kept::Approve);
    }
}

#[cfg(test)]
mod owned_tests {
    use super::*;

    /// Whether a process is gone (a zombie waiting for its reaper counts as gone).
    fn gone(pid: &str) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map_or(true, |s| s.rsplit_once(')').is_some_and(|(_, r)| r.trim_start().starts_with('Z')))
    }

    #[test]
    fn what_a_harness_starts_ends_with_it() {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-fixtures/harness-group");
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = dir.join("pid");
        let _ = std::fs::remove_file(&pidfile);
        // A harness that starts a child of its own (as it starts Xvfb) and never stops by itself.
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!(
            "sleep 300 & echo $! > {}; echo '{{\"ready\": true}}'; exec sleep 300",
            pidfile.display()
        ));
        let h = Harness::spawn(cmd).unwrap();
        let child = std::fs::read_to_string(&pidfile).unwrap().trim().to_string();
        assert!(!gone(&child));
        h.stop();
        let begun = Instant::now();
        while !gone(&child) && begun.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(gone(&child), "the harness's child {child} outlived it");
    }
}
