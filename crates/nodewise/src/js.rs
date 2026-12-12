//! The JavaScript mode: `nodewise run <file.js>` and `nodewise run -e '<js>'` (QuickJS, built into the program).
//!
//! The script sees a global `nodewise` with one function per operation of `api::ops()`, plus `print` and
//! `console.log`. Arguments cross as JSON, results come back as JS values; a failed operation throws
//! an `Error` the script can catch. The script runs as a classic script (not a module), so the value
//! of its last expression statement is its result: printed as JSON unless it is undefined.
//! Every operation call writes one line to `.nodewise/log.jsonl`.

use std::rc::Rc;
use std::time::Instant;

use anyhow::bail;
use anyhow::{Result, anyhow};
use rquickjs::context::EvalOptions;
use rquickjs::{Context, Exception, Function, Runtime};

use crate::api::{self, Ctx};
use nodewise_core::config::Project;
use nodewise_core::log;

/// Builds `nodewise`, `print` and `console` from the two native functions, then hides them.
const PRELUDE: &str = r#"
(function (call, out, names, spec) {
  const show = v => typeof v === "string" ? v : (v === undefined ? "undefined" : JSON.stringify(v));
  const nodewise = {};
  // In a spec (`nodewise spec add`), a call that fails is noted with where it is, and the script
    // goes on: every problem is told at once, and the calls that worked stay.
    const problems = [];
    let calls = 0;
    for (const name of names) {
      nodewise[name] = (...args) => {
        calls += 1;
        try {
          const r = call(name, JSON.stringify(args));
          return r === undefined ? undefined : JSON.parse(r);
        } catch (e) {
          if (!spec) throw e;
          const at = (new Error().stack || "").split("\n").map(l => l.trim()).find(l => l && !l.includes("nodewise-prelude")) || "";
          const where = (at.match(/\(([^)]*)\)/) || [null, at])[1];
          const lines = String(e && e.message !== undefined ? e.message : e).split("\n").filter(l => l.trim());
          problems.push(where + "  nodewise." + name + ": " + lines.slice(0, 4).join("\n      "));
          return undefined;
        }
      };
    }
    globalThis.__nodewise_problems = () => problems.length ? problems.length + " of " + calls + " calls failed" + "\n" + problems.join("\n") : "";
  nodewise.copies_drop = () => { throw new Error("copies_drop is gone: a placement follows from use. The change that removes a mod's last use of a shared node takes its placement out by itself; nodewise.placements_from_use(node) (or \"all\") clears placements that were unused before."); };
  globalThis.nodewise = Object.freeze(nodewise);
  globalThis.print = (...vs) => out(vs.map(show).join(" "));
  globalThis.console = { log: globalThis.print, error: globalThis.print, warn: globalThis.print };
  globalThis.__nodewise_format = v => {
    if (v === undefined) return undefined;
    if (typeof v === "function") return String(v);
    const s = JSON.stringify(v, null, 2);
    return s === undefined ? String(v) : s;
  };
  globalThis.__nodewise_error = e => {
    if (e instanceof Error) return (e.name && e.name !== "Error" ? e.name + ": " : "") + e.message + "\n" +
      (e.stack || "").split("\n").filter(l => !l.includes("nodewise-prelude")).join("\n");
    return "uncaught " + show(e);
  };
})
"#;

/// What an old script that names `copies_drop` is told.
pub const COPIES_DROP_GONE: &str = "copies_drop is gone: a placement follows from use. The change that removes a mod's last use of a shared node takes its placement out by itself; `placements_from_use <node>` (or `all`) clears placements that were unused before.";

/// The texts a script handed to its operations (bodies, code, old and new texts): a diff hunk made
/// only of their lines is the agent's own and is not printed back.
static GIVEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Runs a script file.
pub fn run_file(project: Project, path: &std::path::Path) -> Result<()> {
    // `-`: the change on standard input (`nodewise run - <<'EOF'`), with no file to write first.
    let src = if path == std::path::Path::new("-") {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
        s
    } else {
        std::fs::read_to_string(path).map_err(|e| anyhow!("reading {}: {e}", path.display()))?
    };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "change".into());
    crate::record::given(&src);
    // Plain text: each step is one line of the script it stands for, so an error's line is its step.
    let src = if is_plain(&src) { plain_script(&src)? } else { src };
    eval(project, &src, &name)
}

// contract plain_script
//   example plain_script("== body_set a::f\n{ 1 }\n") = "nodewise.body_set(\"a::f\", \"{ 1 }\");\n"
//   example plain_script("== body_replace f\nold\n== with\n  new\n") = "nodewise.body_replace(\"f\", \"old\", \"  new\");\n"
//   example plain_script("== body_replace f\nold\n== with\n") = "nodewise.body_replace(\"f\", \"old\", \"\");\n"
//   example plain_script("== node_add m after=f\nfn g() {}\n") = "nodewise.node_add(\"m\", \"fn g() {}\", {\"after\":\"f\"});\n"
//   example plain_script("== rules_set limits.render_ms 250\n== example_remove f 2 x=true\n") = "nodewise.rules_set(\"limits.render_ms\", 250);\nnodewise.example_remove(\"f\", 2, {\"x\":true});\n"
//   example plain_script("== doc_set f\n== body_set f\n{ 1 }\n") = "nodewise.doc_set(\"f\", \"\");\nnodewise.body_set(\"f\", \"{ 1 }\");\n"
/// A change written as plain text, as the script it stands for. A line `== <op> <words>` starts a
/// step: `nodewise.<op>(words..., texts..., {options})`, where a word `key=value` is an option (a
/// number or `true`/`false` as such) and each text is the lines under the step, kept as they are
/// (a line that must start with `== ` is written `\== `). `== with` adds one more text to the
/// step above (empty when deleting lines). Nothing to escape: code goes in as it is written.
pub fn plain_script(text: &str) -> Result<String> {
    struct Step {
        op: String,
        args: Vec<serde_json::Value>,
        opts: serde_json::Map<String, serde_json::Value>,
    }
    fn block(lines: &[String]) -> Option<String> {
        let start = lines.iter().position(|l| !l.trim().is_empty())?;
        let end = lines.iter().rposition(|l| !l.trim().is_empty())?;
        Some(lines[start..=end].join("\n"))
    }
    // A word as a value: `true`, `false` and numbers as such (`== rules_set limits.render_ms 250`),
    // anything else as text (a node's name is never a number).
    fn word(v: &str) -> serde_json::Value {
        match v {
            "true" => serde_json::Value::Bool(true),
            "false" => serde_json::Value::Bool(false),
            _ => match v.parse::<i64>() {
                Ok(n) => serde_json::Value::from(n),
                Err(_) => v
                    .parse::<f64>()
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                    .map(serde_json::Value::Number)
                    .unwrap_or_else(|| serde_json::Value::String(v.to_string())),
            },
        }
    }
    let mut steps: Vec<Step> = vec![];
    let mut cur: Option<(Vec<String>, bool)> = None;
    for (i, l) in text.lines().enumerate() {
        if let Some(head) = l.strip_prefix("== ") {
            if let (Some((lines, is_with)), Some(s)) = (cur.take(), steps.last_mut()) {
                if let Some(b) = block(&lines) {
                    s.args.push(serde_json::Value::String(b));
                } else if is_with || (s.op == "doc_set" && s.args.len() == 1) {
                    s.args.push(serde_json::Value::String(String::new()));
                }
            }
            let words: Vec<&str> = head.split_whitespace().collect();
            let Some(op) = words.first() else {
                bail!("line {}: `==` with no op (`nodewise api` lists them)", i + 1)
            };
            if *op == "with" {
                if steps.is_empty() {
                    bail!("line {}: `== with` with no step above it", i + 1);
                }
                cur = Some((vec![], true));
                continue;
            }
            let op_norm = op.replace('-', "_");
            if !op_norm.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                bail!("line {}: `{op}` is not an op (`nodewise api` lists them)", i + 1);
            }
            if op_norm == "copies_drop" {
                bail!("line {}: {}", i + 1, crate::js::COPIES_DROP_GONE);
            }
            if crate::api::find_op(&op_norm).is_none() && op_norm != "rules_set" {
                let mut near: Vec<(usize, &str)> = crate::api::ops()
                    .iter()
                    .map(|o| {
                        let n = o.def.name;
                        let d = if n.contains(&op_norm) || op_norm.contains(n) {
                            0
                        } else {
                            nodewise_core::db::edit_distance(&op_norm, n)
                        };
                        (d, n)
                    })
                    .filter(|(d, _)| *d <= 4)
                    .collect();
                near.sort_by_key(|(d, n)| (*d, *n));
                let hint: Vec<&str> = near.into_iter().take(4).map(|(_, n)| n).collect();
                if hint.is_empty() {
                    bail!("line {}: no op `{op}` (`nodewise api` lists them)", i + 1);
                }
                bail!("line {}: no op `{op}`. Did you mean: {}", i + 1, hint.join(", "));
            }
            let mut s = Step { op: op_norm, args: vec![], opts: Default::default() };
            let inline_text_op = matches!(
                s.op.as_str(),
                "use_add" | "use_remove" | "signature_set" | "example_add" | "doc_set"
            );
            if inline_text_op && words.len() > 2 {
                s.args.push(word(words[1]));
                // Preserve `use a::b;`, `pub fn f(x: i32)`, `f(1) = 2` written on the header line.
                let tail = head.trim_start_matches(*op).trim_start();
                let after_first = tail.strip_prefix(words[1]).map(str::trim_start).unwrap_or("");
                if !after_first.is_empty() {
                    s.args.push(serde_json::Value::String(after_first.to_string()));
                }
            } else {
                for w in &words[1..] {
                    match w.split_once('=') {
                        Some((k, v))
                            if !k.is_empty()
                                && !v.is_empty()
                                && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
                        {
                            s.opts.insert(k.to_string(), word(v));
                        }
                        _ => s.args.push(word(w)),
                    }
                }
            }
            steps.push(s);
            cur = Some((vec![], false));
        } else if let Some((lines, _)) = cur.as_mut() {
            lines.push(if l.starts_with("\\== ") { l[1..].to_string() } else { l.to_string() });
        } else if !l.trim().is_empty() {
            bail!("line {}: text before the first `== <op>` line", i + 1);
        }
    }
    if let (Some((lines, is_with)), Some(s)) = (cur.take(), steps.last_mut()) {
        if let Some(b) = block(&lines) {
            s.args.push(serde_json::Value::String(b));
        } else if is_with || (s.op == "doc_set" && s.args.len() == 1) {
            s.args.push(serde_json::Value::String(String::new()));
        }
    }
    let mut out = String::new();
    for s in steps {
        let mut parts: Vec<String> = s.args.iter().map(|a| a.to_string()).collect();
        if !s.opts.is_empty() {
            parts.push(serde_json::Value::Object(s.opts).to_string());
        }
        out.push_str(&format!("nodewise.{}({});\n", s.op, parts.join(", ")));
    }
    Ok(out)
}

/// Whether a change is written as plain text (its first line that is not blank starts with `== `).
pub fn is_plain(text: &str) -> bool {
    text.lines().find(|l| !l.trim().is_empty()).is_some_and(|l| l.starts_with("== "))
}

/// Runs a script's text; `file` is the name its errors carry.
pub fn eval(project: Project, src: &str, file: &str) -> Result<()> {
    // A script is one change: when it stops on an error, every file is put back as it was.
    crate::journal::begin();
    crate::record::begin(&project, src, file);
    let root = project.root.clone();
    let res = eval_inner(project, src, file).and_then(|_| crate::edit::deferred_check(&root));
    if res.is_err() {
        crate::remove::clear_deferred();
        crate::record::attempted(&crate::journal::pending());
        let n = crate::journal::rollback();
        if n > 0 {
            if let Ok(p) = Project::find(Some(&root)) {
                let _ = crate::index::open_after(&p, "a script undone");
            }
            return res.map_err(|e| {
                anyhow!("{e:#}\nnothing was written: the script's {n} file changes are undone")
            });
        }
    } else {
        crate::journal::commit();
    }
    res
}

fn eval_inner(project: Project, src: &str, file: &str) -> Result<()> {
    let cx = Rc::new(Ctx::new(project));
    let rt = Runtime::new()?;
    rt.set_memory_limit(512 << 20);
    rt.set_max_stack_size(4 << 20);
    let context = Context::full(&rt)?;
    context.with(|ctx| -> Result<()> {
        let call = {
            let cx = cx.clone();
            Function::new(
                ctx.clone(),
                move |ctx: rquickjs::Ctx<'_>,
                      name: String,
                      args: String|
                      -> rquickjs::Result<Option<String>> {
                    call_op(&cx, &name, &args).map_err(|e| Exception::throw_message(&ctx, &format!("{e:#}")))
                },
            )?
        };
        let out = Function::new(ctx.clone(), |line: String| println!("{line}"))?;
        let names: Vec<&str> = api::ops().iter().map(|o| o.def.name).collect();
        let mut popts = EvalOptions::default();
        popts.global = true;
        popts.filename = Some("nodewise-prelude".into());
        let setup: Function = ctx.eval_with_options(PRELUDE, popts)?;
        let spec = crate::edit::SPEC.load(std::sync::atomic::Ordering::Relaxed);
        setup.call::<_, ()>((call, out, names, spec))?;

        let mut opts = EvalOptions::default();
        opts.global = true;
        opts.filename = Some(file.to_string());
        let globals = ctx.globals();
        crate::ecma::script_begin();
        let result = ctx.eval_with_options::<rquickjs::Value, _>(src, opts);
        // Every change the script made, and one verdict for them (also when it stopped on an error).
        let changes = cx.changes.borrow().clone();
        let last = changes.last().and_then(|c| serde_json::to_value(c).ok());
        match result {
            Ok(v) => {
                let format: Function = globals.get("__nodewise_format")?;
                let shown = format.call::<_, Option<String>>((v,))?;
                // Its check would wait long for the background build: nothing is kept, and it says why.
                // Any change is checked (a design too: `nodewise spec add` is mostly node_add).
                if !changes.is_empty() {
                    if let Some(line) = crate::warm::too_long(&cx.project) {
                        return Err(anyhow!("{line}"));
                    }
                }
                // A file a step left broken must parse again by now, or the script is undone.
                crate::timing::part("script end", || crate::edit::deferred_check(&cx.project.root))?;
                crate::timing::part("script end", || crate::remove::deferred_remove_check(&cx.project))?;
                crate::timing::part("script end", || crate::remove::deferred_js_check(&cx.project))?;
                crate::timing::part("script end", || crate::edit::private_check(&cx.project, &changes))?;
                // Placements left unused: judged once, here, at the script's end.
                let unused = crate::ecma::unused_at_end(&cx.project)?;
                if !unused.is_empty() {
                    for u in &unused {
                        println!("placements: {u}");
                    }
                }
                crate::timing::part("rustfmt", || crate::format::written(&cx.project))?;
                // The files stay; the verdict is the script's, whatever it says.
                crate::journal::commit();
                let problems: String = globals.get::<_, Function>("__nodewise_problems")?.call(())?;
                if !problems.is_empty() {
                    eprintln!("{}", spec_report(&problems, None));
                }
                crate::after_script(&changes)?;
                if let Some(s) = shown {
                    // The last change is printed already.
                    if serde_json::from_str::<serde_json::Value>(&s).ok() != last || last.is_none() {
                        println!("{s}");
                    }
                }
                if let Some(n) = problems.split(' ').next().filter(|_| !problems.is_empty()) {
                    return Err(anyhow!("{n} calls of the spec failed (listed above)"));
                }
                Ok(())
            }
            Err(rquickjs::Error::Exception) => {
                let e = ctx.catch();
                let describe: Function = globals.get("__nodewise_error")?;
                let text: String = describe.call((e,)).unwrap_or_else(|_| "uncaught exception".into());
                // A spec keeps what worked before the script stopped, and says all it met.
                if spec {
                    let problems: String = globals.get::<_, Function>("__nodewise_problems")?.call(())?;
                    crate::format::written(&cx.project)?;
                    crate::journal::commit();
                    eprintln!("{}", spec_report(&problems, Some(text.trim_end())));
                    crate::after_script(&changes)?;
                    return Err(anyhow!("the spec stopped (above)"));
                }
                Err(anyhow!("{}", text.trim_end()))
            }
            Err(e) => Err(e.into()),
        }
    })
}

/// One operation call from the script: run the handler, log it, return its result as JSON text.
fn call_op(cx: &Ctx, name: &str, args: &str) -> Result<Option<String>> {
    let op = api::find_op(name).ok_or_else(|| anyhow!("no operation `{name}`"))?;
    let args: serde_json::Value = serde_json::from_str(args)?;
    fn texts(v: &serde_json::Value, out: &mut Vec<String>) {
        match v {
            serde_json::Value::String(s) => out.push(s.clone()),
            serde_json::Value::Array(a) => a.iter().for_each(|x| texts(x, out)),
            serde_json::Value::Object(o) => o.values().for_each(|x| texts(x, out)),
            _ => {}
        }
    }
    texts(&args, &mut GIVEN.lock().unwrap());
    // A change while the dependencies build for long: said before anything is done or queued.
    static ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !crate::record::is_read(name)
        && !ASKED.swap(true, std::sync::atomic::Ordering::Relaxed)
        && let Some(line) = crate::warm::too_long(&cx.project)
    {
        return Err(anyhow::anyhow!("{line}"));
    }
    // A change starts from rust-analyzer's links as the files are, or does not start.
    if !crate::record::is_read(name) {
        cx.exact_db()?;
    }
    let n0 = crate::record::before_op(cx, name);
    let t0 = Instant::now();
    // A JavaScript project has its own rename, removal, move and add; a node several mods hold is
    // written in each placement.
    let changes = [
        "body_set",
        "body_replace",
        "replace_in",
        "rename",
        "node_remove",
        "node_move",
        "node_add",
        "doc_set",
        "use_add",
        "use_remove",
        "file_set",
        "placements_from_use",
    ];
    let snap = (crate::ecma::is_js(&cx.project) && changes.contains(&op.def.name))
        .then(|| crate::timing::part("copies read", || crate::ecma::snapshot(&cx.project)));
    let res = crate::timing::part(op.def.name, || {
        crate::ecma::op(cx, op.def.name, &args).unwrap_or_else(|| (op.run)(cx, args.clone()))
    });
    if res.is_ok()
        && let Some(s) = &snap
    {
        let (files, notes) =
            crate::timing::part("copies write", || crate::ecma::spread(&cx.project, s, op.def.name))?;
        if !files.is_empty() || !notes.is_empty() {
            crate::api::changed(
                cx,
                crate::edit::Change {
                    op: "placements".into(),
                    node: String::new(),
                    files,
                    note: notes.join("; "),
                },
            )?;
        }
    }
    let ms = t0.elapsed().as_millis() as u64;
    let mut line = serde_json::json!({"via": "js", "args": args, "ms": ms, "ok": res.is_ok()});
    if let Err(e) = &res {
        line["error"] = format!("{e:#}").into();
    }
    log::record(&cx.project, name, line)?;
    crate::record::after_op(cx, name, &args, ms, res.as_ref().err().map(|e| format!("{e:#}")), n0);
    Ok(Some(serde_json::to_string(&res?)?))
}

// contract spec_report
//   example spec_report("1 of 3 calls failed\nd.js:4:5  nodewise.body_set: no node named `f`", none) = "nodewise spec add: 1 of 3 calls failed; the others are written, and their nodes can be named:\n  d.js:4:5  nodewise.body_set: no node named `f`\nA script of just these calls, put right, finishes the design: `nodewise spec add fix.js`."
//   example spec_report("", "boom") = "nodewise spec add: the script stopped: boom\nWhat it did before is written, and its nodes can be named.\nA script of the rest, put right, finishes the design: `nodewise spec add fix.js`."
/// What a spec that did not all work says: every failed call with where it is, that the rest
/// is written, and how to finish; `stopped`: the error the script stopped on.
pub fn spec_report(problems: &str, stopped: Option<&str>) -> String {
    let mut lines = problems.lines();
    let head = lines.next().unwrap_or("");
    let listed: Vec<String> = lines.map(|l| format!("  {l}")).collect();
    let mut out = String::new();
    if !head.is_empty() {
        out.push_str(&format!(
            "nodewise spec add: {head}; the others are written, and their nodes can be named:\n{}\n",
            listed.join("\n")
        ));
    }
    match stopped {
        Some(e) => {
            if out.is_empty() {
                out.push_str(&format!("nodewise spec add: the script stopped: {e}\nWhat it did before is written, and its nodes can be named.\n"));
            } else {
                out.push_str(&format!("Then the script stopped: {e}\n"));
            }
            out.push_str("A script of the rest, put right, finishes the design: `nodewise spec add fix.js`.");
        }
        None => out.push_str(
            "A script of just these calls, put right, finishes the design: `nodewise spec add fix.js`.",
        ),
    }
    out
}

// contract line_diff
//   example line_diff("a\nb\nc\n", "a\nx\nc\n") = [(2, ["b"], ["x"])]
//   example line_diff("a\nb\n", "a\nb\n") = []
//   example line_diff("a\nc\n", "a\nb\nc\nd\n") = [(2, [], ["b"]), (4, [], ["d"])]
/// Where `new` differs from `old`, line by line: each hunk as (its first line in `new`, 1-based;
/// the lines taken out; the lines put in).
pub fn line_diff(old: &str, new: &str) -> Vec<(usize, Vec<String>, Vec<String>)> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
        suf += 1;
    }
    let (x, y) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    // The longest common lines of the middle (a whole replacement when it is too big to compare).
    let mut ops: Vec<(char, &str)> = vec![];
    if x.len() * y.len() > 4_000_000 {
        ops.extend(x.iter().map(|l| ('-', *l)));
        ops.extend(y.iter().map(|l| ('+', *l)));
    } else {
        let mut t = vec![vec![0u32; y.len() + 1]; x.len() + 1];
        for i in (0..x.len()).rev() {
            for j in (0..y.len()).rev() {
                t[i][j] = if x[i] == y[j] { t[i + 1][j + 1] + 1 } else { t[i + 1][j].max(t[i][j + 1]) };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < x.len() || j < y.len() {
            if i < x.len() && j < y.len() && x[i] == y[j] {
                ops.push(('=', x[i]));
                i += 1;
                j += 1;
            } else if j < y.len() && (i == x.len() || t[i][j + 1] >= t[i + 1][j]) {
                ops.push(('+', y[j]));
                j += 1;
            } else {
                ops.push(('-', x[i]));
                i += 1;
            }
        }
    }
    let mut out: Vec<(usize, Vec<String>, Vec<String>)> = vec![];
    let mut line = pre + 1;
    let mut open = false;
    for (op, l) in ops {
        match op {
            '=' => {
                open = false;
                line += 1;
            }
            _ => {
                if !open {
                    out.push((line, vec![], vec![]));
                    open = true;
                }
                let h = out.last_mut().unwrap();
                if op == '-' {
                    h.1.push(l.to_string());
                } else {
                    h.2.push(l.to_string());
                    line += 1;
                }
            }
        }
    }
    out
}

/// What the script changed, file by file, as short diffs: what nodewise wrote beyond the texts the
/// script gave (paths, `use` lines, `mod` lines, callers) is shown; a hunk of only given lines is
/// counted. At most 12 lines a file and 80 in all.
pub(crate) fn diff_text(
    root: &std::path::Path,
    before: &std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
) -> String {
    let given: std::collections::HashSet<String> = GIVEN
        .lock()
        .unwrap()
        .iter()
        .flat_map(|t| t.lines().map(|l| l.trim().to_string()).collect::<Vec<_>>())
        .collect();
    let mine = |l: &String| l.trim().is_empty() || given.contains(l.trim());
    let mut out = String::new();
    let mut total = 0;
    for (path, old) in before {
        if path.is_dir() || old.as_ref().is_some_and(|o| o.is_empty() && path.is_dir()) {
            continue;
        }
        let rel = path.strip_prefix(root).map(|p| p.display().to_string()).unwrap_or_else(|_| {
            // A file beside the project (docs, skill): from the folder above it.
            root.parent()
                .and_then(|r| path.strip_prefix(r).ok())
                .map(|p| format!("../{}", p.display()))
                .unwrap_or_else(|| path.display().to_string())
        });
        if rel.starts_with(".nodewise/") || rel.contains("/.nodewise/") {
            continue;
        }
        let now = std::fs::read(path).ok();
        let (old_s, new_s) =
            (old.as_deref().map(String::from_utf8_lossy), now.as_deref().map(String::from_utf8_lossy));
        match (&old_s, &new_s) {
            (None, None) => continue,
            (None, Some(n)) => {
                out.push_str(&format!("  {rel}: new, {} lines\n", n.lines().count()));
                continue;
            }
            (Some(_), None) => {
                out.push_str(&format!("  {rel}: removed\n"));
                continue;
            }
            _ => {}
        }
        let hunks = line_diff(old_s.as_deref().unwrap_or(""), new_s.as_deref().unwrap_or(""));
        if hunks.is_empty() {
            continue;
        }
        let (plus, minus): (usize, usize) =
            hunks.iter().fold((0, 0), |(p, m), h| (p + h.2.len(), m + h.1.len()));
        let mut lines = vec![];
        let mut as_given = 0;
        for (at, gone, put) in &hunks {
            // Lines it put in that the script gave: the script's own (what they replaced is its choice).
            if put.iter().all(mine) && (!put.is_empty() || gone.iter().all(mine)) {
                as_given += gone.len() + put.len();
                continue;
            }
            // A block taken out whole (a removed node, an arm): one line, not its code again.
            if put.is_empty() && gone.len() > 3 {
                lines.push(format!(
                    "    {at:>5} - {} lines taken out, from `{}`",
                    gone.len(),
                    gone.iter().find(|g| !g.trim().is_empty()).map(|g| g.trim()).unwrap_or("")
                ));
                continue;
            }
            for g in gone {
                lines.push(format!("    {at:>5} - {}", g.trim()));
            }
            for (i, p) in put.iter().enumerate() {
                lines.push(format!("    {:>5} + {}", at + i, p.trim()));
            }
        }
        if lines.is_empty() {
            continue;
        }
        let mut head = format!("  {rel} (+{plus} -{minus})");
        if as_given > 0 {
            head.push_str(&format!(", {as_given} lines as given"));
        }
        out.push_str(&head);
        out.push('\n');
        let room = 6.min(24usize.saturating_sub(total));
        for l in lines.iter().take(room) {
            out.push_str(l);
            out.push('\n');
        }
        if lines.len() > room {
            out.push_str(&format!("    ... +{} more lines (`nodewise view --full`)\n", lines.len() - room));
        }
        total += lines.len().min(room);
    }
    if out.is_empty() { out } else { format!("changed:\n{out}") }
}
