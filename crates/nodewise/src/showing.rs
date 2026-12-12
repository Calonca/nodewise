//! `nodewise show`: everything needed to understand a node without opening its file (its doc,
//! attributes, signature, its type's fields, contract, last checks, callers, callees with their
//! signatures, and its code), or a module's overview (its doc, `use` and `mod` lines, its nodes
//! in order).

use std::fmt::Write as _;

use anyhow::Result;
use serde_json::{Value, json};

use crate::check::{Status, load_records};
use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, LinkKind, Node};

/// The node's doc comment and attributes: the lines of its span before its signature.
fn head_lines(src: &str, n: &Node) -> (Vec<String>, Vec<String>) {
    let head = crate::work::head_start(src, n);
    let mut doc = vec![];
    let mut attrs = vec![];
    for line in src[n.span.start_byte..head].lines() {
        let t = line.trim();
        if let Some(d) = t.strip_prefix("///") {
            doc.push(d.strip_prefix(' ').unwrap_or(d).to_string());
        } else if !t.is_empty() && !t.starts_with("//") {
            attrs.push(t.to_string());
        }
    }
    (doc, attrs)
}

/// The node's code from its signature on, every line at the same indentation.
fn code(src: &str, n: &Node) -> String {
    let head = crate::work::head_start(src, n);
    let start = src[..head].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let text = &src[start..n.span.end_byte];
    let indent = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    text.lines()
        .map(|l| if l.len() >= indent { &l[indent..] } else { l.trim_start() })
        .collect::<Vec<_>>()
        .join("\n")
}

fn checks_of(project: &Project, n: &Node) -> Value {
    let records = load_records(project);
    let Some(r) = records.get(&n.id) else { return json!({"state": "never checked"}) };
    let current = r.fingerprint == n.fingerprint
        && r.contract == n.contract.as_ref().map(|c| c.fingerprint.clone()).unwrap_or_default();
    let passed = r.results.iter().filter(|c| c.status == Status::Passed).count();
    let not: Vec<Value> = r
        .results
        .iter()
        .filter(|c| c.status != Status::Passed)
        .map(|c| json!({"check": c.check, "text": c.text, "status": c.status, "message": c.message}))
        .collect();
    json!({
        "state": if current { "current" } else { "changed since" },
        "passed": passed, "total": r.results.len(), "not_passed": not,
    })
}

/// Structural outline of a large node (e.g. a 600-line `match` dispatcher or big function) with
/// exact 1-based file line ranges so an agent jumps straight to `nodewise show <node>:A-B`.
pub fn node_outline(src: &str, n: &Node) -> String {
    let text = src.get(n.span.start_byte..n.span.end_byte.min(src.len())).unwrap_or("");
    let total_lines = text.lines().count();
    let tree = nodewise_core::rust::parse(src);
    let mut entries: Vec<(usize, usize, String)> = vec![];

    fn head_label(src: &str, x: tree_sitter::Node) -> String {
        let raw = &src[x.start_byte()..x.end_byte().min(src.len())];
        let first = raw.lines().next().unwrap_or("").trim();
        let clean = first.trim_end_matches('{').trim();
        if clean.chars().count() > 80 {
            format!("{}...", clean.chars().take(77).collect::<String>())
        } else {
            clean.to_string()
        }
    }

    fn collect_outline(
        src: &str,
        node: tree_sitter::Node,
        depth: usize,
        out: &mut Vec<(usize, usize, String)>,
    ) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            let sline = child.start_position().row + 1;
            let eline = child.end_position().row + 1;
            let span = eline.saturating_sub(sline) + 1;
            match child.kind() {
                "function_item" => {
                    let sig = child
                        .child_by_field_name("name")
                        .map(|nm| format!("fn {}", &src[nm.byte_range()]))
                        .unwrap_or_else(|| head_label(src, child));
                    out.push((sline, eline, sig));
                }
                "match_expression" => {
                    if let Some(body) = child.child_by_field_name("body") {
                        let mut c2 = body.walk();
                        let arms: Vec<tree_sitter::Node> =
                            body.named_children(&mut c2).filter(|x| x.kind() == "match_arm").collect();
                        if arms.len() >= 4 || span >= 20 {
                            for arm in arms {
                                let a_s = arm.start_position().row + 1;
                                let a_e = arm.end_position().row + 1;
                                let pat = arm
                                    .child_by_field_name("pattern")
                                    .map(|p| {
                                        src[p.byte_range()].split_whitespace().collect::<Vec<_>>().join(" ")
                                    })
                                    .unwrap_or_else(|| head_label(src, arm));
                                let pat = if pat.chars().count() > 74 {
                                    format!("{}...", pat.chars().take(71).collect::<String>())
                                } else {
                                    pat
                                };
                                out.push((a_s, a_e, format!("{pat} =>")));
                            }
                            continue;
                        }
                    }
                    if span >= 8 && depth < 3 {
                        out.push((sline, eline, head_label(src, child)));
                    }
                }
                "if_expression" | "for_expression" | "while_expression" | "loop_expression" => {
                    if span >= 12 && depth < 3 {
                        out.push((sline, eline, head_label(src, child)));
                        if let Some(b) = child
                            .child_by_field_name("consequence")
                            .or_else(|| child.child_by_field_name("body"))
                        {
                            collect_outline(src, b, depth + 1, out);
                        }
                    }
                }
                "let_declaration" | "expression_statement" => {
                    // Descend into `let x = match ... { ... };` or `match ... { ... }` statements.
                    if span >= 12 && depth < 3 {
                        collect_outline(src, child, depth, out);
                    }
                }
                "enum_variant" | "field_declaration" => {
                    if let Some(nm) = child.child_by_field_name("name") {
                        out.push((sline, eline, src[nm.byte_range()].to_string()));
                    }
                }
                "block" | "declaration_list" | "field_declaration_list" | "enum_variant_list" => {
                    if depth < 3 {
                        collect_outline(src, child, depth + 1, out);
                    }
                }
                _ => {
                    if span >= 15 && depth < 2 {
                        collect_outline(src, child, depth + 1, out);
                    }
                }
            }
        }
    }

    if let Some(root_item) =
        tree.root_node().descendant_for_byte_range(n.body.start_byte, n.body.end_byte.min(src.len()))
    {
        collect_outline(src, root_item, 0, &mut entries);
    }

    let mut s = String::new();
    let _ = writeln!(
        s,
        "outline ({total_lines} lines; `nodewise show {}:A-B`, `--match <text>`, or `--body`):",
        n.id
    );
    if entries.is_empty() {
        // Fallback: print line chunks / top comments every ~30 lines.
        let lines: Vec<&str> = text.lines().collect();
        for (i, l) in lines.iter().enumerate() {
            if i == 0 || i % 25 == 0 || l.trim_start().starts_with("// ") {
                let t = l.trim();
                if !t.is_empty() {
                    let _ = writeln!(
                        s,
                        "  {:>4}  {}",
                        n.span.start_line + i,
                        t.chars().take(80).collect::<String>()
                    );
                }
            }
        }
        return s;
    }
    let cap = 45;
    for (a, b, label) in entries.iter().take(cap) {
        if a == b {
            let _ = writeln!(s, "  {:>4}        {label}", a);
        } else {
            let _ = writeln!(s, "  {:>4}-{:<4}  {label}", a, b);
        }
    }
    if entries.len() > cap {
        let _ = writeln!(
            s,
            "  ... +{} more entries (`nodewise show {} --body` or `--match <text>`)",
            entries.len() - cap,
            n.id
        );
    }
    s
}

/// Threshold (lines) above which default `nodewise show <node>` prints an outline instead of the body.
pub const OUTLINE_THRESHOLD: usize = 60;

/// The node, as JSON: what `nodewise show` prints.
pub fn node_view(project: &Project, db: &Db, n: &Node, with_code: bool) -> Result<Value> {
    let src = std::fs::read_to_string(project.root.join(&n.file))?;
    let (doc, attrs) = head_lines(&src, n);
    let owner = match (&n.owner, n.kind) {
        (Some(o), Kind::Method | Kind::Constant) => {
            db.nodes.iter().find(|t| t.kind == Kind::Type && &t.name == o && t.krate == n.krate)
        }
        _ => None,
    };
    let link = |id: &str, kind: LinkKind| {
        let other = db.node(id);
        json!({
            "id": id,
            "kind": if kind == LinkKind::Calls { "calls" } else { "uses" },
            "name": other.map(|o| o.name.clone()),
            "signature": other.map(|o| o.signature.clone()),
            "at": other.map(|o| format!("{}:{}", o.file, o.span.start_line)),
            "contract": other.map(|o| o.contract.is_some()),
        })
    };
    let head = crate::work::head_start(&src, n);
    let code_start_line = src[..head.min(src.len())].bytes().filter(|&b| b == b'\n').count() + 1;
    Ok(json!({
        "placements": db.placements.get(&n.id).map(|v| v.iter().map(|(f, s)| format!("{f}:{}", s.start_line)).collect::<Vec<_>>()).unwrap_or_default(),
        "node": n,
        "doc": doc,
        "attributes": attrs,
        "owner": owner.map(|o| json!({"name": o.name, "signature": o.signature, "members": o.members})),
        "checks": checks_of(project, n),
        "callers": db.callers(&n.id).iter().map(|l| link(&l.from, l.kind)).collect::<Vec<_>>(),
        "callees": db.callees(&n.id).iter().map(|l| link(&l.to, l.kind)).collect::<Vec<_>>(),
        "family": crate::query::family_lines(db, n, &src),
        "code_start_line": code_start_line,
        "source": if with_code { Some(code(&src, n)) } else { None },
    }))
}

/// The short view `nodewise show` prints: what is needed to use or change the node, one line per link.
pub fn node_brief(v: &Value) -> String {
    let mut s = String::new();
    let n = &v["node"];
    let st = |x: &Value| x.as_str().unwrap_or("").to_string();
    let start_line = n["span"]["start_line"].as_u64().unwrap_or(0);
    let end_line = n["span"]["end_line"].as_u64().unwrap_or(start_line);
    let line_count = end_line.saturating_sub(start_line) + 1;
    let _ = writeln!(
        s,
        "{}  ({}, {}:{}-{}, {} lines)",
        st(&n["id"]),
        st(&n["kind"]),
        st(&n["file"]),
        start_line,
        end_line,
        line_count
    );
    if let Some(d) = v["doc"].as_array().and_then(|d| d.first()) {
        let _ = writeln!(s, "  /// {}", st(d));
    }
    if let Some(ps) = v["placements"].as_array().filter(|p| p.len() > 1) {
        let list: Vec<String> = ps.iter().map(st).collect();
        let _ = writeln!(s, "  placements ({}, written together): {}", list.len(), list.join(", "));
    }
    let _ = writeln!(s, "  {}", st(&n["signature"]));
    if n["kind"] == "type" {
        if let Some(ms) = n["members"].as_array().filter(|m| !m.is_empty()) {
            let list: Vec<String> =
                ms.iter()
                    .map(|m| {
                        if st(&m[1]).is_empty() { st(&m[0]) } else { format!("{}: {}", st(&m[0]), st(&m[1])) }
                    })
                    .collect();
            let _ = writeln!(s, "  {{ {} }}", list.join(", "));
        }
    }
    if let Some(c) = n["contract"]["text"].as_str() {
        for l in c.lines() {
            let _ = writeln!(s, "  {l}");
        }
        let ch = &v["checks"];
        if let Some(state) = ch["state"].as_str().filter(|_| n["kind"] != "test") {
            let line = if state == "never checked" {
                "never run".to_string()
            } else {
                format!(
                    "{}/{} passed{}",
                    ch["passed"],
                    ch["total"],
                    if state == "current" { "" } else { ", stale" }
                )
            };
            let _ = writeln!(s, "checks: {line}");
            for c in ch["not_passed"].as_array().into_iter().flatten() {
                let _ = writeln!(
                    s,
                    "  {} {}: {}",
                    st(&c["status"]),
                    st(&c["check"]),
                    st(&c["message"]).lines().next().unwrap_or("")
                );
            }
        }
    }
    for l in v["family"].as_array().into_iter().flatten() {
        let _ = writeln!(s, "{}", st(l));
    }
    for (title, key) in [("callers", "callers"), ("callees", "callees")] {
        let arr = v[key].as_array().map(Vec::as_slice).unwrap_or(&[]);
        if !arr.is_empty() {
            let cap = 10;
            let short: Vec<String> = arr
                .iter()
                .take(cap)
                .map(|l| l["name"].as_str().map(String::from).unwrap_or(st(&l["id"])))
                .collect();
            let more = if arr.len() > cap { format!(", +{} more", arr.len() - cap) } else { String::new() };
            let _ = writeln!(s, "{title} ({}): {}{more}", arr.len(), short.join(", "));
        }
    }
    if let Some(src) = v["source"].as_str() {
        let start_line =
            v["code_start_line"].as_u64().or_else(|| n["span"]["start_line"].as_u64()).unwrap_or(1) as usize;
        let _ = writeln!(s, "code:");
        for (i, l) in src.lines().enumerate() {
            let _ = writeln!(s, "{:>4} | {l}", start_line + i);
        }
    }
    s
}

pub fn node_text(v: &Value) -> String {
    let mut s = String::new();
    let n = &v["node"];
    let st = |x: &Value| x.as_str().unwrap_or("").to_string();
    let _ = writeln!(
        s,
        "{}  ({}, {}:{}-{})",
        st(&n["id"]),
        st(&n["kind"]),
        st(&n["file"]),
        n["span"]["start_line"],
        n["span"]["end_line"]
    );
    for d in v["doc"].as_array().into_iter().flatten() {
        let _ = writeln!(s, "  /// {}", st(d));
    }
    for a in v["attributes"].as_array().into_iter().flatten() {
        let _ = writeln!(s, "  {}", st(a));
    }
    let _ = writeln!(s, "  {}", st(&n["signature"]));
    if let Some(t) = n["trait_impl"].as_str() {
        let _ = writeln!(s, "  (implements {t})");
    }
    let members = |s: &mut String, ms: &Value| {
        for m in ms.as_array().into_iter().flatten() {
            let (name, ty) = (st(&m[0]), st(&m[1]));
            let _ =
                writeln!(s, "    {name}{}", if ty.is_empty() { String::new() } else { format!(": {ty}") });
        }
    };
    if n["kind"] == "type" && n["members"].as_array().is_some_and(|m| !m.is_empty()) {
        let _ = writeln!(s, "members:");
        members(&mut s, &n["members"]);
    }
    if v["owner"].is_object() {
        let _ = writeln!(s, "of {} ({}):", st(&v["owner"]["name"]), st(&v["owner"]["signature"]));
        members(&mut s, &v["owner"]["members"]);
    }
    match n["contract"]["text"].as_str() {
        Some(c) => {
            let _ = writeln!(s, "contract:");
            for l in c.lines() {
                let _ = writeln!(s, "  {l}");
            }
        }
        None => {
            let _ = writeln!(s, "contract: none");
        }
    }
    let ch = &v["checks"];
    match ch["state"].as_str() {
        Some("never checked") => {
            let _ = writeln!(s, "checks: never run (`nodewise check {}`)", st(&n["name"]));
        }
        Some(state) => {
            let _ = writeln!(
                s,
                "checks: {}/{} passed{}",
                ch["passed"],
                ch["total"],
                if state == "current" { "" } else { " at the last run; the node changed since" }
            );
            for c in ch["not_passed"].as_array().into_iter().flatten() {
                let _ = writeln!(
                    s,
                    "  {} {}: {}",
                    st(&c["status"]),
                    st(&c["check"]),
                    st(&c["message"]).lines().next().unwrap_or("")
                );
            }
        }
        None => {}
    }
    for (title, key) in [("callers", "callers"), ("callees", "callees")] {
        let list = v[key].as_array().cloned().unwrap_or_default();
        let _ = writeln!(s, "{title} ({}):", list.len());
        for l in list {
            let _ = writeln!(
                s,
                "  {:<5} {:<26} {}  {}{}",
                st(&l["kind"]),
                l["name"].as_str().unwrap_or(&st(&l["id"])),
                st(&l["signature"]),
                st(&l["at"]),
                if l["contract"] == false { "  (no contract)" } else { "" }
            );
        }
    }
    if let Some(src) = v["source"].as_str() {
        let start_line =
            v["code_start_line"].as_u64().or_else(|| n["span"]["start_line"].as_u64()).unwrap_or(1) as usize;
        let _ = writeln!(s, "code:");
        for (i, l) in src.lines().enumerate() {
            let _ = writeln!(s, "{:>4} | {l}", start_line + i);
        }
    }
    s
}

/// A module's overview (from its file): its doc, its `use`/`mod` lines and its nodes in order.
pub fn file_view(project: &Project, db: &Db, file: &str) -> Result<Value> {
    let src = std::fs::read_to_string(project.root.join(file))?;
    let mut doc = vec![];
    let mut items = vec![];
    for (i, line) in src.lines().enumerate() {
        let t = line.trim();
        if let Some(d) = t.strip_prefix("//!") {
            doc.push(d.strip_prefix(' ').unwrap_or(d).to_string());
        }
        let bare = t.trim_start_matches("pub(crate) ").trim_start_matches("pub ");
        let top = line.len() - line.trim_start().len() <= 4;
        let decl = bare.starts_with("use ")
            || bare.starts_with("mod ")
            || bare.starts_with("extern crate ")
            || (file.ends_with(".js") && t.starts_with("import "));
        let block = (t.starts_with("impl") || bare.starts_with("mod ") || bare.starts_with("trait "))
            && t.ends_with('{');
        if top && (decl || block) {
            items.push(json!({"line": i + 1, "text": t}));
        }
    }
    let mut nodes: Vec<&Node> = db.nodes.iter().filter(|n| n.file == file).collect();
    nodes.sort_by_key(|n| n.span.start_line);
    Ok(json!({
        "file": file,
        "doc": doc,
        "declarations": items,
        "nodes": nodes.iter().map(|n| json!({
            "line": n.span.start_line, "kind": n.kind.as_str(), "name": n.name, "signature": n.signature,
            "contract": n.contract.is_some(), "doc": n.doc,
        })).collect::<Vec<_>>(),
    }))
}

pub fn file_text(v: &Value) -> String {
    let mut s = String::new();
    let st = |x: &Value| x.as_str().unwrap_or("").to_string();
    let _ = writeln!(s, "module {}  ({})", st(&v["module"]), st(&v["file"]));
    if let Some(d) = v["doc"].as_array().and_then(|a| a.first()) {
        let _ = writeln!(s, "  //! {}", st(d));
    }
    let decl = v["declarations"].as_array().cloned().unwrap_or_default();
    if !decl.is_empty() {
        let _ = writeln!(s, "declarations ({}):", decl.len());
        for d in decl.iter().take(12) {
            let _ = writeln!(s, "  {:>4}  {}", d["line"], st(&d["text"]));
        }
        if decl.len() > 12 {
            let _ = writeln!(s, "  ... +{} more (`nodewise show {}:1-80`)", decl.len() - 12, st(&v["file"]));
        }
    }
    let nodes = v["nodes"].as_array().cloned().unwrap_or_default();
    let _ = writeln!(s, "nodes ({}):", nodes.len());
    for n in nodes {
        let sig = st(&n["signature"]);
        let sig_short: String = if sig.chars().count() > 80 {
            format!("{}...", sig.chars().take(77).collect::<String>())
        } else {
            sig
        };
        let mark = if n["contract"] == true { "c" } else { "-" };
        let _ =
            writeln!(s, "  {:>4} {mark} {:<8} {:<22} {sig_short}", n["line"], st(&n["kind"]), st(&n["name"]));
    }
    s
}

/// Parses `10-30`, `10:30`, or a single line `42` (expanded to +/-10 context lines).
pub fn parse_lines_range(spec: &str) -> Option<(usize, usize)> {
    let t = spec.trim();
    if let Some((a, b)) = t.split_once('-').or_else(|| t.split_once(':')) {
        let lo = a.trim().parse::<usize>().ok()?.max(1);
        let hi = b.trim().parse::<usize>().ok()?.max(lo);
        return Some((lo, hi));
    }
    let line = t.parse::<usize>().ok()?.max(1);
    Some((line.saturating_sub(10).max(1), line + 10))
}

/// Splits `target:10-30`, `target:42`, or rustc's `file.rs:42:15` into `(target, Some((lo, hi)))`.
pub fn split_node_range(spec: &str) -> (&str, Option<(usize, usize)>) {
    if let Some((head, tail)) = spec.rsplit_once(':')
        && !head.ends_with(':')
    {
        // `file.rs:42:15` (line + column from rustc): peel column then line.
        if tail.chars().all(|c| c.is_ascii_digit())
            && !tail.is_empty()
            && let Some((head2, line_s)) = head.rsplit_once(':')
            && !head2.ends_with(':')
            && line_s.chars().all(|c| c.is_ascii_digit())
            && let Ok(line) = line_s.parse::<usize>()
        {
            let line = line.max(1);
            return (head2, Some((line.saturating_sub(10).max(1), line + 10)));
        }
        if let Some(r) = parse_lines_range(tail) {
            return (head, Some(r));
        }
    }
    (spec, None)
}

/// Resolves any `.rs` file inside `project.root` (indexed modules as well as non-indexed files
/// like `tests/*.rs`, `examples/*.rs`, `build.rs`) by relative path or unique suffix.
pub fn resolve_rs_file(project: &Project, db: &Db, query: &str) -> Option<String> {
    let want = query.trim().trim_start_matches("./").replace('\\', "/");
    if !want.ends_with(".rs") {
        return None;
    }
    if project.root.join(&want).is_file() {
        return Some(want);
    }
    if let Some(f) = db.files.iter().find(|f| f.path == want || f.path.ends_with(&format!("/{want}"))) {
        return Some(f.path.clone());
    }
    let suffix = format!("/{want}");
    let mut hits = vec![];
    let walker = walkdir::WalkDir::new(&project.root).into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !(e.file_type().is_dir() && (n == "target" || n == ".nodewise" || n == ".git" || n == "node_modules"))
    });
    for e in walker
        .flatten()
        .filter(|e| e.file_type().is_file() && e.path().extension().is_some_and(|x| x == "rs"))
    {
        let rel =
            e.path().strip_prefix(&project.root).unwrap_or(e.path()).to_string_lossy().replace('\\', "/");
        if rel == want || rel.ends_with(&suffix) {
            hits.push(rel);
        }
    }
    (hits.len() == 1).then(|| hits.remove(0))
}

/// Numbered lines of a Rust file (for `nodewise show file.rs:A-B`, `file.rs:LINE`, `file.rs --match`,
/// or `module:A-B`), annotated with the enclosing node(s) so edits can follow directly.
pub fn file_slice(
    project: &Project,
    db: &Db,
    rel: &str,
    lines_range: Option<(usize, usize)>,
    match_text: Option<&str>,
) -> Result<String> {
    let abs = project.root.join(rel);
    let src = std::fs::read_to_string(&abs)?;
    let lines: Vec<&str> = src.lines().collect();
    let mut s = String::new();
    let _ = writeln!(s, "{rel}  ({} lines)", lines.len());
    if let Some(pat) = match_text {
        let pl = pat.to_lowercase();
        let mut keep = vec![false; lines.len()];
        for (i, l) in lines.iter().enumerate() {
            if l.to_lowercase().contains(&pl) {
                for k in i.saturating_sub(2)..(i + 3).min(lines.len()) {
                    keep[k] = true;
                }
            }
        }
        let mut gap = false;
        let mut any = false;
        let mut shown_lines = vec![];
        for (i, l) in lines.iter().enumerate() {
            if keep[i] {
                let ln = i + 1;
                shown_lines.push(ln);
                let _ = writeln!(s, "{:>4} | {l}", ln);
                gap = false;
                any = true;
            } else if any && !gap {
                let _ = writeln!(s, "     | ...");
                gap = true;
            }
        }
        if !any {
            let _ = writeln!(s, "  (no line in {rel} holds `{pat}`)");
        } else {
            let nodes: Vec<String> = db
                .nodes
                .iter()
                .filter(|n| {
                    n.file == rel
                        && shown_lines.iter().any(|&ln| n.span.start_line <= ln && ln <= n.span.end_line)
                })
                .map(|n| format!("{} ({}-{})", n.id, n.span.start_line, n.span.end_line))
                .take(8)
                .collect();
            if !nodes.is_empty() {
                let _ = writeln!(s, "nodes: {}", nodes.join(", "));
            }
        }
        return Ok(s);
    }
    let (mut lo, mut hi) = match lines_range {
        Some((a, b)) => (a.max(1), b.min(lines.len().max(1))),
        None => (1, lines.len().min(120)),
    };
    // In a node too long to read whole: one line gives the block around it, and a slice that ends
    // inside a block goes on to its end (at most 15 lines more), so it needs no second slice.
    let mut grown = false;
    if lines_range.is_some()
        && let Some((a, b, _)) = crate::query::block_around(&project.root, db, rel, hi)
    {
        if lo == hi {
            (lo, hi, grown) = (a, b, true);
        } else if b > hi && b - hi <= 15 {
            (hi, grown) = (b, true);
        }
    }
    for (i, l) in lines.iter().enumerate().take(hi).skip(lo.saturating_sub(1)) {
        let _ = writeln!(s, "{:>4} | {l}", i + 1);
    }
    if grown {
        let _ = writeln!(s, "  (to the end of the block: {lo}-{hi})");
    }
    if lines_range.is_none() && lines.len() > 120 {
        let _ = writeln!(
            s,
            "  ... +{} more lines (`nodewise show {rel}:121-{}` or `--match <text>`)",
            lines.len() - 120,
            lines.len()
        );
    }
    let nodes: Vec<String> = db
        .nodes
        .iter()
        .filter(|n| n.file == rel && n.span.start_line <= hi && n.span.end_line >= lo)
        .map(|n| format!("{} ({}-{})", n.id, n.span.start_line, n.span.end_line))
        .take(8)
        .collect();
    if !nodes.is_empty() {
        let _ = writeln!(s, "nodes: {}", nodes.join(", "));
    }
    Ok(s)
}

/// Targeted slice of a node's code: signature + either a line range (`--lines A-B`, file lines or
/// 1-based node lines) or lines matching `match_text` with +/-3 context lines.
pub fn node_slice(
    project: &Project,
    n: &Node,
    lines_range: Option<(usize, usize)>,
    match_text: Option<&str>,
) -> Result<String> {
    let src = std::fs::read_to_string(project.root.join(&n.file))?;
    let text = src.get(n.span.start_byte..n.span.end_byte.min(src.len())).unwrap_or("");
    let lines: Vec<&str> = text.lines().collect();
    let mut s = String::new();
    let _ =
        writeln!(s, "{}  ({}, {}:{}-{})", n.id, n.kind.as_str(), n.file, n.span.start_line, n.span.end_line);
    let _ = writeln!(s, "  {}", n.signature);
    if let Some(pat) = match_text {
        let pl = pat.to_lowercase();
        let mut keep = vec![false; lines.len()];
        for (i, l) in lines.iter().enumerate() {
            if l.to_lowercase().contains(&pl) {
                for k in i.saturating_sub(3)..(i + 4).min(lines.len()) {
                    keep[k] = true;
                }
            }
        }
        let mut gap = false;
        let mut any = false;
        for (i, l) in lines.iter().enumerate() {
            if keep[i] {
                let _ = writeln!(s, "{:>4} | {l}", n.span.start_line + i);
                gap = false;
                any = true;
            } else if any && !gap {
                let _ = writeln!(s, "     | ...");
                gap = true;
            }
        }
        if !any {
            let _ = writeln!(s, "  (no line in {} holds `{pat}`)", n.name);
        }
        return Ok(s);
    }
    if let Some((lo, hi)) = lines_range {
        let (a, b) = if lo >= n.span.start_line && lo <= n.span.end_line {
            (lo - n.span.start_line, (hi.saturating_sub(n.span.start_line) + 1).min(lines.len()))
        } else {
            (lo.saturating_sub(1), hi.min(lines.len()))
        };
        for (i, l) in lines.iter().enumerate().take(b).skip(a) {
            let _ = writeln!(s, "{:>4} | {l}", n.span.start_line + i);
        }
        return Ok(s);
    }
    Ok(s)
}

/// Resolves `Type.field`, `mod::Type.field`, or `Enum::Variant` to `(type_node, member_name, type_text)`.
pub fn resolve_member<'a>(db: &'a Db, query: &str) -> Option<(&'a Node, String, String)> {
    let split = query.rsplit_once('.').or_else(|| query.rsplit_once("::"));
    let (t, m) = split?;
    let tn = db.resolve(t).ok()?;
    if tn.kind != Kind::Type {
        return None;
    }
    let (name, ty) = tn.members.iter().find(|(x, _)| x == m)?;
    Some((tn, name.clone(), ty.clone()))
}

/// Usages of a struct field or enum variant: `(node_id_or_file, file, line_1based, trimmed_line)`, as
/// rust-analyzer finds them (the error when it does not answer).
pub fn member_usages(
    project: &Project,
    db: &Db,
    ty: &Node,
    member: &str,
) -> anyhow::Result<Vec<(String, String, usize, String)>> {
    let Ok(src) = std::fs::read_to_string(project.root.join(&ty.file)) else { return Ok(vec![]) };
    let Some((s, e, line, col)) = crate::remove::member_range(&src, ty, member) else { return Ok(vec![]) };
    let mut out = vec![];
    let occ =
        crate::index::symbol_occurrences_at(project, &ty.file, line, col, &format!("{}.{member}", ty.name))?;
    let mut file_cache: std::collections::HashMap<String, String> = Default::default();
    for (file, at, _) in occ {
        if file == ty.file && at >= s && at < e {
            continue;
        }
        let fsrc = file_cache
            .entry(file.clone())
            .or_insert_with(|| std::fs::read_to_string(project.root.join(&file)).unwrap_or_default());
        let line_no = fsrc[..at.min(fsrc.len())].bytes().filter(|&b| b == b'\n').count() + 1;
        let text = fsrc.lines().nth(line_no.saturating_sub(1)).unwrap_or("").trim().to_string();
        let holder = db
            .nodes
            .iter()
            .filter(|n| n.file == file && n.span.start_byte <= at && at < n.span.end_byte)
            .min_by_key(|n| n.span.end_byte - n.span.start_byte)
            .map(|n| n.id.clone())
            .unwrap_or_else(|| file.clone());
        out.push((holder, file, line_no, text));
    }
    Ok(out)
}

/// Text view for `nodewise show Type.field` / `nodewise show Enum.Variant`.
pub fn member_text(
    project: &Project,
    db: &Db,
    ty: &Node,
    member: &str,
    ty_text: &str,
) -> anyhow::Result<String> {
    let mut s = String::new();
    let what = if ty.owner.as_deref() == Some("enum") { "variant" } else { "field" };
    let src = std::fs::read_to_string(project.root.join(&ty.file)).unwrap_or_default();
    let range = crate::remove::member_range(&src, ty, member);
    let line = range.map(|r| r.2).unwrap_or(ty.span.start_line);
    let _ = writeln!(s, "{}.{member}  ({what} of {}, {}:{line})", ty.id, ty.signature, ty.file);
    if !ty_text.is_empty() {
        let _ = writeln!(s, "  {member}: {ty_text}");
    }
    if let Some((a, b, _, _)) = range
        && let Some(decl) = src.get(a..b)
    {
        let _ = writeln!(s, "declaration:");
        for l in decl.lines() {
            let _ = writeln!(s, "  {}", l.trim_end());
        }
    }
    let usages = member_usages(project, db, ty, member)?;
    let _ = writeln!(s, "usages ({}):", usages.len());
    let mut blocks = 0;
    for (holder, file, ln, text) in usages.iter().take(30) {
        let _ = writeln!(s, "  {file}:{ln}  {holder}  {text}");
        // In a node too long to read whole: the arm or block around it (the first three).
        if blocks < 3
            && let Some((_, _, body)) = crate::query::block_around(&project.root, db, file, *ln)
        {
            for l in body.lines() {
                let _ = writeln!(s, "      {l}");
            }
            blocks += 1;
        }
    }
    if usages.len() > 30 {
        let _ = writeln!(s, "  ... {} more (`nodewise callers {}.{member}`)", usages.len() - 30, ty.name);
    }
    Ok(s)
}

/// Text view for `nodewise show <doc-or-non-code-file>`.
pub fn doc_file_text(
    rel: &str,
    abs: &std::path::Path,
    lines_range: Option<(usize, usize)>,
    match_text: Option<&str>,
) -> Result<String> {
    let src = std::fs::read_to_string(abs)?;
    let lines: Vec<&str> = src.lines().collect();
    let mut s = String::new();
    let _ = writeln!(s, "{rel}  (file, {} lines)", lines.len());
    if let Some(pat) = match_text {
        let pl = pat.to_lowercase();
        let mut keep = vec![false; lines.len()];
        for (i, l) in lines.iter().enumerate() {
            if l.to_lowercase().contains(&pl) {
                for k in i.saturating_sub(2)..(i + 3).min(lines.len()) {
                    keep[k] = true;
                }
            }
        }
        let mut gap = false;
        let mut any = false;
        for (i, l) in lines.iter().enumerate() {
            if keep[i] {
                let _ = writeln!(s, "{:>4} | {l}", i + 1);
                gap = false;
                any = true;
            } else if any && !gap {
                let _ = writeln!(s, "     | ...");
                gap = true;
            }
        }
        if !any {
            let _ = writeln!(s, "  (no line holds `{pat}`)");
        }
        return Ok(s);
    }
    let (a, b) = match lines_range {
        Some((lo, hi)) => (lo.saturating_sub(1), hi.min(lines.len())),
        None => (0, lines.len().min(120)),
    };
    for (i, l) in lines.iter().enumerate().take(b).skip(a) {
        let _ = writeln!(s, "{:>4} | {l}", i + 1);
    }
    if lines_range.is_none() && lines.len() > 120 {
        let _ = writeln!(
            s,
            "  ... ({} more lines; use `--lines 121-{}` or `--match <text>`)",
            lines.len() - 120,
            lines.len()
        );
    }
    Ok(s)
}
