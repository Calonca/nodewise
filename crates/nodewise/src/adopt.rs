//! `nodewise adopt`: an existing Rust project made a nodewise project in one call, with no agent work. It
//! writes nodewise.toml, the hooks and (for a Native Shell app) the shipped harness; turns the project's
//! plain tests into contract examples; records what the public pure functions return today for the
//! inputs the code itself uses, as `recorded` lines; records each component's picture; checks
//! everything once; and prints what still needs a mind.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use tree_sitter::Node as TsNode;

use crate::check::Status;
use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Node};

/// Where a contract line came from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Origin {
    Test,
    Recorded,
    Ui,
}

/// A line adopt adds to a node's contract.
#[derive(Clone, Debug)]
struct Line {
    origin: Origin,
    /// The example without its keyword: `evaluate("1 / 0") = error(division_by_zero)`.
    text: String,
    /// The test it comes from (`file::name`), for a test's line.
    test: Option<String>,
}

/// A `#[test]` function of the project.
struct TestFn {
    id: String,
    file: String,
    span: (usize, usize),
    asserts: usize,
}

/// `CamelCase` as contracts write a variant: `camel_case`.
fn snake(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn text<'a>(n: TsNode, src: &'a str) -> &'a str {
    &src[n.byte_range()]
}

fn named(n: TsNode) -> Vec<TsNode> {
    let mut c = n.walk();
    n.named_children(&mut c).filter(|x| !matches!(x.kind(), "line_comment" | "block_comment")).collect()
}

/// Rust code, parsed as the expression of `let _ = <code>;`, with its source.
fn parse_expr(code: &str) -> (tree_sitter::Tree, String) {
    let src = format!("fn __nodewise() {{ let _ = {code}; }}");
    (nodewise_core::rust::parse(&src), src)
}

fn find_expr(tree: &tree_sitter::Tree) -> Option<TsNode<'_>> {
    let mut stack = vec![tree.root_node()];
    while let Some(x) = stack.pop() {
        if x.kind() == "let_declaration" {
            return x.child_by_field_name("value");
        }
        for i in (0..x.child_count()).rev() {
            stack.push(x.child(i).unwrap());
        }
    }
    None
}

/// The translator from Rust values and calls to the contract language.
struct Tr<'a> {
    db: &'a Db,
    /// Calls of nodes allowed (an example's call side); values only otherwise.
    calls: bool,
}

impl Tr<'_> {
    /// The name a contract calls a function node by, when the call names one.
    fn node_call(&self, last: &str) -> Option<String> {
        let found: Vec<&Node> =
            self.db.nodes.iter().filter(|n| n.kind == Kind::Function && n.name == last).collect();
        (found.len() == 1).then(|| last.to_string())
    }

    fn args(&self, args: TsNode, src: &str) -> Option<Vec<String>> {
        named(args).into_iter().map(|a| self.tr(a, src)).collect()
    }

    fn tr(&self, n: TsNode, src: &str) -> Option<String> {
        let t = text(n, src);
        Some(match n.kind() {
            "integer_literal" | "float_literal" => {
                let t = t.replace('_', "");
                let t =
                    ["f64", "f32", "i64", "i32", "u64", "u32", "usize", "isize", "u8", "i8", "u16", "i16"]
                        .iter()
                        .find_map(|s| t.strip_suffix(s))
                        .map_or(t.clone(), str::to_string);
                let t = t.strip_suffix('.').map_or(t.clone(), |x| x.to_string());
                match t.strip_suffix(".0") {
                    Some(i) if !i.contains(['e', 'E']) => i.to_string(),
                    _ => t,
                }
            }
            "string_literal" => {
                if t.starts_with('r') || t.contains("\\u") || t.contains("\\x") {
                    return None;
                }
                t.to_string()
            }
            "char_literal" => {
                let inner = &t[1..t.len() - 1];
                if inner.starts_with('\\') && inner != "\\\\" && inner != "\\'" {
                    return None;
                }
                serde_json::to_string(&inner.replace("\\'", "'").replace("\\\\", "\\")).ok()?
            }
            "boolean_literal" => t.to_string(),
            "unit_expression" => "none".into(),
            "parenthesized_expression" => format!("({})", self.tr(*named(n).first()?, src)?),
            "reference_expression" => self.tr(n.child_by_field_name("value")?, src)?,
            "unary_expression" if t.starts_with('-') => format!("-{}", self.tr(*named(n).first()?, src)?),
            "binary_expression" => {
                let op = text(n.child_by_field_name("operator")?, src);
                if !["+", "-", "*", "/"].contains(&op) {
                    return None;
                }
                format!(
                    "{} {op} {}",
                    self.tr(n.child_by_field_name("left")?, src)?,
                    self.tr(n.child_by_field_name("right")?, src)?
                )
            }
            "tuple_expression" => format!(
                "({})",
                named(n).into_iter().map(|x| self.tr(x, src)).collect::<Option<Vec<_>>>()?.join(", ")
            ),
            "array_expression" => format!(
                "[{}]",
                named(n).into_iter().map(|x| self.tr(x, src)).collect::<Option<Vec<_>>>()?.join(", ")
            ),
            "macro_invocation" => {
                let name = text(n.child_by_field_name("macro")?, src);
                if name != "vec" {
                    return None;
                }
                let tt = named(n).into_iter().find(|x| x.kind() == "token_tree")?;
                let inner = text(tt, src);
                let (tree, s) = parse_expr(&format!("[{}]", &inner[1..inner.len() - 1]));
                let e = find_expr(&tree)?;
                Tr { db: self.db, calls: self.calls }.tr(e, &s)?
            }
            "identifier" => {
                if t.starts_with(char::is_uppercase) {
                    snake(t)
                } else {
                    return None;
                }
            }
            "scoped_identifier" => {
                let last = text(n.child_by_field_name("name")?, src);
                match t {
                    "f64::INFINITY" | "f32::INFINITY" => "inf".into(),
                    "f64::NEG_INFINITY" | "f32::NEG_INFINITY" => "-inf".into(),
                    "f64::NAN" | "f32::NAN" => "nan".into(),
                    "std::f64::consts::PI" | "f64::consts::PI" | "PI" => "3.141592653589793".into(),
                    _ if last.starts_with(char::is_uppercase)
                        && !last.chars().all(|c| c.is_uppercase() || c == '_') =>
                    {
                        snake(last)
                    }
                    _ => return None,
                }
            }
            "struct_expression" => {
                let name = text(n.child_by_field_name("name")?, src);
                let last = name.rsplit("::").next()?;
                let body = n.child_by_field_name("body")?;
                let mut fields = vec![];
                for f in named(body) {
                    match f.kind() {
                        "field_initializer" => fields.push((
                            text(f.child_by_field_name("field")?, src).to_string(),
                            self.tr(f.child_by_field_name("value")?, src)?,
                        )),
                        _ => return None,
                    }
                }
                // A variant with named fields is written with its values in order; a struct as a record.
                if name.contains("::") {
                    format!(
                        "{}({})",
                        snake(last),
                        fields.iter().map(|(_, v)| v.as_str()).collect::<Vec<_>>().join(", ")
                    )
                } else {
                    format!(
                        "{{{}}}",
                        fields.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join(", ")
                    )
                }
            }
            "call_expression" => {
                let f = n.child_by_field_name("function")?;
                let args = n.child_by_field_name("arguments")?;
                match f.kind() {
                    "field_expression" => {
                        // `"x".to_string()`, `"x".into()`, `x.to_owned()`: the value itself.
                        let m = text(f.child_by_field_name("field")?, src);
                        if ["to_string", "into", "to_owned"].contains(&m) && named(args).is_empty() {
                            return self.tr(f.child_by_field_name("value")?, src);
                        }
                        return None;
                    }
                    "identifier" | "scoped_identifier" => {}
                    _ => return None,
                }
                let path = text(f, src);
                let last = path.rsplit("::").next()?;
                let a = self.args(args, src)?;
                match last {
                    "Ok" | "Some" | "Box" if a.len() == 1 => a[0].clone(),
                    "new" if path.ends_with("Box::new") && a.len() == 1 => a[0].clone(),
                    "from" if path.ends_with("String::from") && a.len() == 1 => a[0].clone(),
                    "Err" if a.len() == 1 => format!("error({})", a[0]),
                    _ if last.starts_with(char::is_uppercase) => format!("{}({})", snake(last), a.join(", ")),
                    _ if self.calls => format!("{}({})", self.node_call(last)?, a.join(", ")),
                    _ => return None,
                }
            }
            _ => return None,
        })
    }
}

/// `matches!`'s pattern as a value: `Err(Error::Domain(_))` is `error(domain)`, any payload.
fn pattern(p: &str) -> Option<String> {
    let p = p.trim();
    let inner = p.strip_prefix("Err(")?.strip_suffix(')')?.trim();
    if inner.contains('|') {
        return None;
    }
    let head: String = inner.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == ':').collect();
    let last = head.rsplit("::").next()?;
    last.starts_with(char::is_uppercase).then(|| format!("error({})", snake(last)))
}

/// A macro's arguments split at its top-level commas.
fn macro_args(tt: &str) -> Vec<String> {
    let inner = &tt[1..tt.len().saturating_sub(1)];
    let mut out = vec![];
    let mut depth = 0i32;
    let mut cur = String::new();
    let mut in_str = false;
    let mut prev = ' ';
    for c in inner.chars() {
        match c {
            '"' if prev != '\\' => in_str = !in_str,
            '(' | '[' | '{' if !in_str => depth += 1,
            ')' | ']' | '}' if !in_str => depth -= 1,
            ',' if depth == 0 && !in_str => {
                out.push(std::mem::take(&mut cur));
                prev = c;
                continue;
            }
            _ => {}
        }
        cur.push(c);
        prev = c;
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out.into_iter().map(|s| s.trim().to_string()).collect()
}

/// One code text translated: (the node's name if it is a call of a node, the contract text).
fn translate(db: &Db, code: &str, calls: bool) -> Option<(Option<String>, String)> {
    let (tree, src) = parse_expr(code);
    let e = find_expr(&tree)?;
    if e.has_error() {
        return None;
    }
    let called = (e.kind() == "call_expression")
        .then(|| e.child_by_field_name("function"))
        .flatten()
        .filter(|f| matches!(f.kind(), "identifier" | "scoped_identifier"))
        .map(|f| text(f, &src).rsplit("::").next().unwrap_or("").to_string())
        .filter(|l| l.starts_with(char::is_lowercase));
    let t = Tr { db, calls }.tr(e, &src)?;
    Some((called, t))
}

/// The test functions of a file, and the examples their asserts give.
fn tests_of(
    db: &Db,
    file: &str,
    src: &str,
    tests: &mut Vec<TestFn>,
    lines: &mut BTreeMap<String, Vec<Line>>,
) {
    let tree = nodewise_core::rust::parse(src);
    let mut stack = vec![tree.root_node()];
    while let Some(x) = stack.pop() {
        for i in 0..x.child_count() {
            stack.push(x.child(i).unwrap());
        }
        if x.kind() != "function_item" {
            continue;
        }
        let mut prev = x.prev_named_sibling();
        let mut is_test = false;
        while let Some(p) = prev.filter(|p| matches!(p.kind(), "attribute_item" | "line_comment")) {
            if text(p, src).trim() == "#[test]" {
                is_test = true;
            }
            prev = p.prev_named_sibling();
        }
        let Some(name) = x.child_by_field_name("name").map(|n| text(n, src).to_string()) else { continue };
        if !is_test {
            continue;
        }
        let id = format!("{file}::{name}");
        let mut asserts = 0;
        let mut inner = vec![x];
        while let Some(y) = inner.pop() {
            for i in 0..y.child_count() {
                inner.push(y.child(i).unwrap());
            }
            if y.kind() != "macro_invocation" {
                continue;
            }
            let Some(m) = y.child_by_field_name("macro").map(|m| text(m, src)) else { continue };
            let Some(tt) = named(y).into_iter().find(|z| z.kind() == "token_tree").map(|z| text(z, src))
            else {
                continue;
            };
            if m != "assert_eq" && m != "assert" {
                continue;
            }
            asserts += 1;
            let args = macro_args(tt);
            let found = if m == "assert_eq" && args.len() >= 2 {
                match (translate(db, &args[0], true), translate(db, &args[1], true)) {
                    (Some((Some(f), call)), Some((None, value)))
                    | (Some((None, value)), Some((Some(f), call))) => Some((f, format!("{call} = {value}"))),
                    _ => None,
                }
            } else if m == "assert" && args.first().is_some_and(|a| a.starts_with("matches!(")) {
                let a = &args[0];
                let margs = macro_args(&a["matches!".len()..]);
                match (
                    margs.first().and_then(|c| translate(db, c, true)),
                    margs.get(1).and_then(|p| pattern(p)),
                ) {
                    (Some((Some(f), call)), Some(value)) => Some((f, format!("{call} = {value}"))),
                    _ => None,
                }
            } else {
                None
            };
            if let Some((f, line)) = found {
                if let Some(n) = db.nodes.iter().find(|n| n.kind == Kind::Function && n.name == f) {
                    lines.entry(n.id.clone()).or_default().push(Line {
                        origin: Origin::Test,
                        text: line,
                        test: Some(id.clone()),
                    });
                }
            }
        }
        tests.push(TestFn { id, file: file.to_string(), span: (x.start_byte(), x.end_byte()), asserts });
    }
}

/// Types a recorded call can take as written values.
fn simple(ty: &str) -> bool {
    let t = ty.trim().trim_start_matches('&').trim_start_matches("mut ").trim();
    [
        "f64",
        "f32",
        "i64",
        "i32",
        "i16",
        "i8",
        "u64",
        "u32",
        "u16",
        "u8",
        "usize",
        "isize",
        "bool",
        "char",
        "str",
        "String",
        "'static str",
    ]
    .contains(&t)
        || t.starts_with("'") && t.ends_with(" str")
}

/// Whether a body reaches outside the program (files, network, processes, the clock, printing).
fn touches_io(body: &str) -> bool {
    [
        "std::fs",
        "fs::",
        "std::io",
        "io::",
        "std::net",
        "net::",
        "Command",
        "std::env",
        "env::",
        "println!",
        "print!",
        "eprintln!",
        "eprint!",
        "thread::",
        "Instant",
        "SystemTime",
        "rand",
        "process::",
        ".lock()",
    ]
    .iter()
    .any(|w| body.contains(w))
}

/// Whether the node's body, or what it calls (three steps down), touches the outside world.
fn reaches_io(project: &Project, db: &Db, n: &nodewise_core::db::Node) -> bool {
    let mut seen = BTreeSet::new();
    let mut todo = vec![(n.id.clone(), 0)];
    while let Some((id, depth)) = todo.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        let Some(m) = db.node(&id) else { continue };
        let src = std::fs::read_to_string(project.root.join(&m.file)).unwrap_or_default();
        if src.get(m.body.start_byte..m.body.end_byte).is_some_and(touches_io) {
            return true;
        }
        if depth < 3 {
            todo.extend(db.callees(&id).into_iter().map(|l| (l.to.clone(), depth + 1)));
        }
    }
    false
}

/// The literal argument lists of calls of `name` with `arity` arguments, in `src` (code or docs).
fn literal_calls(db: &Db, src: &str, name: &str, arity: usize, out: &mut BTreeSet<String>) {
    let tree = nodewise_core::rust::parse(src);
    let mut stack = vec![tree.root_node()];
    let tr = Tr { db, calls: false };
    while let Some(x) = stack.pop() {
        for i in 0..x.child_count() {
            stack.push(x.child(i).unwrap());
        }
        if x.kind() == "macro_invocation" {
            // Calls inside `assert_eq!(...)` and other macros are tokens: parsed again as code.
            if let Some(tt) = named(x).into_iter().find(|z| z.kind() == "token_tree") {
                for a in macro_args(text(tt, src)) {
                    if a.contains(&format!("{name}(")) {
                        literal_calls(db, &format!("fn __m() {{ let _ = {a}; }}"), name, arity, out);
                    }
                }
            }
            continue;
        }
        if x.kind() != "call_expression" {
            continue;
        }
        let Some(f) = x.child_by_field_name("function") else { continue };
        if !matches!(f.kind(), "identifier" | "scoped_identifier")
            || text(f, src).rsplit("::").next() != Some(name)
        {
            continue;
        }
        let Some(args) = x.child_by_field_name("arguments") else { continue };
        let a = named(args);
        if a.len() != arity {
            continue;
        }
        if let Some(vals) = a.into_iter().map(|v| tr.tr(v, src)).collect::<Option<Vec<_>>>() {
            out.insert(vals.join(", "));
        }
    }
}

/// The doc comments of a file as code: what their examples call.
fn doc_code(src: &str) -> String {
    let body: String = src
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("///").or_else(|| l.trim_start().strip_prefix("//!")))
        .map(|l| format!("{l}\n"))
        .collect();
    // Prose between the code is not Rust; each line on its own is parsed as well as it can be.
    body.lines().map(|l| format!("fn __d() {{ {} }}\n", l.replace('`', " "))).collect()
}

/// The workspace's profile nodewise should build with: a custom one (an incremental release, say).
fn custom_profile(root: &Path) -> Option<String> {
    let ws: toml_edit::DocumentMut = std::fs::read_to_string(root.join("Cargo.toml")).ok()?.parse().ok()?;
    let profiles = ws.get("profile")?.as_table()?;
    profiles
        .iter()
        .map(|(k, _)| k.to_string())
        .find(|k| !["dev", "release", "test", "bench"].contains(&k.as_str()))
}

/// For a Native Shell app: its crate, and its state type (the first argument most of its components take).
fn nsh_app(root: &Path) -> Option<(String, String)> {
    let project = Project::open(root).ok()?;
    for (code, c) in crate::modules::crates(&project) {
        let manifest =
            std::fs::read_to_string(project.root.join(&c.dir).join("Cargo.toml")).unwrap_or_default();
        if c.bin || !manifest.contains("nsh-core") {
            continue;
        }
        let db = crate::index::open(&project).ok()?;
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for n in db.nodes.iter().filter(|n| n.krate == code && n.kind == Kind::Component) {
            if let Some(p) = n.params.first() {
                *counts.entry(p.ty.trim_start_matches('&').to_string()).or_default() += 1;
            }
        }
        if let Some((state, _)) = counts.into_iter().max_by_key(|(_, k)| *k) {
            return Some((code, state));
        }
    }
    None
}

/// What one round of checks said about the lines adopt wrote.
fn line_of(check: &str) -> Option<usize> {
    let (kind, n) = check.split_once(' ')?;
    matches!(kind, "example" | "ui" | "recorded").then(|| n.trim().parse().ok()).flatten()
}

/// Writes each node's contract: its own lines kept, adopt's after them. Returns, per node, the block
/// line number of each of adopt's lines.
fn write_contracts(
    project: &Project,
    own_lines: &BTreeMap<String, Vec<String>>,
    lines: &BTreeMap<String, Vec<Line>>,
) -> Result<BTreeMap<String, Vec<usize>>> {
    let mut at = BTreeMap::new();
    // One reading of the code per file: a file's contracts are written from its end up, so the
    // places of those above stay as read.
    let first = crate::index::open(project)?;
    let mut order: Vec<(String, usize, &String, &Vec<Line>)> = lines
        .iter()
        .filter_map(|(id, ls)| first.node(id).map(|n| (n.file.clone(), n.span.start_byte, id, ls)))
        .collect();
    order.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut db = first;
    let mut file = String::new();
    for (f, _, id, ls) in order {
        if f != file && !file.is_empty() {
            db = crate::index::open(project)?;
        }
        file = f;
        let Some(n) = db.node(id) else { continue };
        let own = own_lines.get(id).cloned().unwrap_or_default();
        // Nothing left to say: no block (one an earlier round wrote goes).
        if own.is_empty() && ls.is_empty() {
            crate::edit::contract_remove(project, &db, id)?;
            continue;
        }
        let mut text = format!("contract {}\n", n.name);
        let mut nums = vec![];
        for l in &own {
            text.push_str(&format!("  {l}\n"));
        }
        let mut line = own.len() + 2;
        for l in ls {
            let kw = if l.origin == Origin::Test { "example" } else { "recorded" };
            text.push_str(&format!("  {kw} {}\n", l.text));
            nums.push(line);
            line += 1;
        }
        crate::edit::contract_set(project, &db, id, &text)
            .with_context(|| format!("the contract of {}", n.name))?;
        at.insert(id.clone(), nums);
    }
    Ok(at)
}

pub struct Options<'a> {
    pub settings_dir: Option<&'a Path>,
    pub drop_tests: bool,
}

/// `nodewise adopt`: returns the report.
pub fn adopt(root: &Path, opts: &Options) -> Result<String> {
    let t0 = Instant::now();
    let mut out = vec![];
    // The rules, the hooks, and for a Native Shell app the shipped harness.
    let rules = root.join(nodewise_core::config::RULES_FILE);
    let had_rules = rules.is_file();
    out.extend(crate::hook::setup(root, opts.settings_dir, false)?);
    if !had_rules {
        let mut doc: toml_edit::DocumentMut = std::fs::read_to_string(&rules)?.parse()?;
        if let Some(p) = custom_profile(root) {
            doc["build"]["profile"] = toml_edit::value(p.as_str());
            out.push(format!("builds with the workspace's profile `{p}`"));
        }
        std::fs::write(&rules, doc.to_string())?;
    }
    let mut app = None;
    if let Some((krate, state)) = nsh_app(root) {
        out.extend(crate::nshharness::setup(root, &krate, &state, None, None)?);
        app = Some(state);
    }
    let project = Project::open(root)?;
    // The dependencies build in the background while the code is read and translated.
    if let Some(l) = crate::warm::start(&project)? {
        out.push(l);
    }
    let db = crate::index::open(&project)?;

    // The project's tests as examples.
    let mut lines: BTreeMap<String, Vec<Line>> = BTreeMap::new();
    let mut tests = vec![];
    for f in &db.files {
        let src = std::fs::read_to_string(project.root.join(&f.path)).unwrap_or_default();
        tests_of(&db, &f.path, &src, &mut tests, &mut lines);
    }
    for ls in lines.values_mut() {
        let mut seen = BTreeSet::new();
        ls.retain(|l| seen.insert(l.text.clone()));
    }

    // Texts the tests pass to their helpers (`close("50%", 0.5)`): inputs for functions of a text.
    let mut test_texts: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for t in &tests {
        let src = std::fs::read_to_string(project.root.join(&t.file)).unwrap_or_default();
        let krate = db.files.iter().find(|f| f.path == t.file).map(|f| f.krate.clone()).unwrap_or_default();
        let tree = nodewise_core::rust::parse(&src[t.span.0..t.span.1]);
        let code = &src[t.span.0..t.span.1];
        let mut stack = vec![tree.root_node()];
        while let Some(x) = stack.pop() {
            for i in 0..x.child_count() {
                stack.push(x.child(i).unwrap());
            }
            if x.kind() == "call_expression" {
                // By the function the test hands the text to: its name, as the code writes it.
                let callee = x
                    .child_by_field_name("function")
                    .map(|f| text(f, code).rsplit(['.', ':']).next().unwrap_or("").to_string())
                    .unwrap_or_default();
                if let Some(first) =
                    x.child_by_field_name("arguments").and_then(|a| named(a).into_iter().next())
                {
                    if first.kind() == "string_literal" {
                        if let Some(v) = (Tr { db: &db, calls: false }).tr(first, code) {
                            test_texts.entry(format!("{krate}\u{1f}{callee}")).or_default().insert(v);
                        }
                    }
                }
            }
        }
    }
    let mut text_inputs: BTreeSet<String> = BTreeSet::new();

    // Recorded behaviour: public pure functions on the inputs the code itself uses.
    let mut skipped: Vec<String> = vec![];
    let all_src: Vec<String> = db
        .files
        .iter()
        .map(|f| std::fs::read_to_string(project.root.join(&f.path)).unwrap_or_default())
        .collect();
    for n in db.nodes.iter().filter(|n| {
        n.kind == Kind::Function && n.public && n.returns.as_deref().is_some_and(|r| r.trim() != "()")
    }) {
        if !n.params.iter().all(|p| simple(&p.ty)) || n.name == "main" {
            continue;
        }
        if n.returns.as_deref().is_some_and(|r| r.trim() == "!") || reaches_io(&project, &db, n) {
            skipped.push(format!("{} (it touches files, the clock or output)", n.name));
            continue;
        }
        let mut inputs = BTreeSet::new();
        if n.params.is_empty() {
            inputs.insert(String::new());
        }
        for s in &all_src {
            literal_calls(&db, s, &n.name, n.params.len(), &mut inputs);
            literal_calls(&db, &doc_code(s), &n.name, n.params.len(), &mut inputs);
        }
        let one_text = n.params.len() == 1 && ["&str", "String", "&String"].contains(&n.params[0].ty.trim());
        if one_text {
            // The texts tests hand to it, or to what calls it (two steps up): what it is meant for.
            let mut names: BTreeSet<String> =
                BTreeSet::from([n.name.rsplit('.').next().unwrap_or(&n.name).to_string()]);
            for l in db.callers(&n.id) {
                if let Some(c) = db.node(&l.from) {
                    names.insert(c.name.rsplit('.').next().unwrap_or(&c.name).to_string());
                    for l2 in db.callers(&c.id) {
                        if let Some(c2) = db.node(&l2.from) {
                            names.insert(c2.name.rsplit('.').next().unwrap_or(&c2.name).to_string());
                        }
                    }
                }
            }
            for name in &names {
                inputs
                    .extend(test_texts.get(&format!("{}\u{1f}{name}", n.krate)).cloned().unwrap_or_default());
            }
            text_inputs.extend(inputs.iter().cloned());
        }
        let have: BTreeSet<String> = lines
            .get(&n.id)
            .map(|ls| ls.iter().map(|l| l.text.split(" = ").next().unwrap_or("").to_string()).collect())
            .unwrap_or_default();
        for i in inputs.into_iter().take(48) {
            let call = format!("{}({i})", n.name);
            if !have.contains(&call) {
                lines.entry(n.id.clone()).or_default().push(Line {
                    origin: Origin::Recorded,
                    text: format!("{call} = none"),
                    test: None,
                });
            }
        }
    }

    // The app's state: what its public fields hold after short runs of its methods.
    if let Some(state) = &app {
        record_state(&project, &db, state, &text_inputs, &mut lines);
    }

    // Each component's picture in the state the app starts with. A component the crate root cannot
    // reach (private in its module) is opened to the crate, so the harness's list can call it; the
    // program's window is shot as the real program (`nodewise picture --window`), not on a stage.
    let mut opened = vec![];
    if app.is_some() {
        let private: Vec<String> = db
            .nodes
            .iter()
            .filter(|n| {
                n.kind == Kind::Component
                    && !nodewise_core::registry::reachable(&project, n)
                    && !nodewise_core::registry::is_window(&project, n)
            })
            .map(|n| n.id.clone())
            .collect();
        for id in private {
            let fresh = crate::index::open(&project)?;
            if crate::edit::visibility_set(&project, &fresh, &id, "crate").is_ok() {
                opened.push(id);
            }
        }
    }
    let db = if opened.is_empty() { db } else { crate::index::open(&project)? };
    if let Some(state) = &app {
        let short = state.rsplit("::").next().unwrap_or(state);
        let has_new = db.nodes.iter().any(|m| m.name == format!("{short}.new") && m.params.is_empty());
        let start = if has_new { "new()" } else { "default()" };
        for n in db
            .nodes
            .iter()
            .filter(|n| n.kind == Kind::Component && !nodewise_core::registry::is_window(&project, n))
        {
            let has_ui = n
                .contract
                .as_ref()
                .and_then(|c| nodewise_contract::parse_contract(&c.text).ok())
                .is_some_and(|c| !c.ui.is_empty());
            if !has_ui {
                lines.entry(n.id.clone()).or_default().push(Line {
                    origin: Origin::Ui,
                    text: format!("state {start}"),
                    test: None,
                });
            }
        }
    }

    // One check: what the tests' lines and the recordings say, kept or taken out. Each node's own
    // contract lines are kept as they were, before adopt's.
    let own_lines: BTreeMap<String, Vec<String>> = db
        .nodes
        .iter()
        .filter_map(|n| {
            n.contract.as_ref().map(|c| {
                (
                    n.id.clone(),
                    c.text.lines().skip(1).map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(),
                )
            })
        })
        .collect();
    // A line the contract language cannot say (a byte string, a closure) is not written: its test
    // stays a test.
    let mut unsaid = 0;
    for ls in lines.values_mut() {
        ls.retain(|l| {
            let kw = if l.origin == Origin::Test { "example" } else { "recorded" };
            let ok = nodewise_contract::parse_contract(&format!("contract x\n  {kw} {}\n", l.text)).is_ok();
            unsaid += usize::from(!ok);
            ok
        });
    }
    if unsaid > 0 {
        out.push(format!("{unsaid} lines from tests could not be said in the contract language (byte strings, closures...): their tests stay tests"));
    }
    let mut at = write_contracts(&project, &own_lines, &lines)?;
    let db = crate::index::open(&project)?;
    let (_, results) = crate::checking::check_scoped_with(&project, &db, &[], true, false, true)?;
    let mut changed = false;
    for (id, ls) in lines.iter_mut() {
        let nums = at.get(id).cloned().unwrap_or_default();
        let mut keep = vec![];
        for (l, num) in ls.drain(..).zip(nums) {
            let res: Vec<_> =
                results.iter().filter(|r| &r.node == id && line_of(&r.check) == Some(num)).collect();
            let failed = res.iter().find(|r| r.status == Status::Failed);
            match (l.origin, failed) {
                (_, None) if !res.is_empty() => keep.push(l),
                (Origin::Recorded, Some(r)) => {
                    let msg = r.message.clone().unwrap_or_default();
                    let got = msg
                        .strip_prefix("got ")
                        .and_then(|m| m.strip_suffix(", expected none"))
                        .map(unnamed_records);
                    match got.as_deref() {
                        Some(v)
                            if !v.contains('\n')
                                && !v.contains("__Opaque")
                                && nodewise_contract::parse_contract(&format!(
                                    "contract x\n  recorded {} = {v}\n",
                                    l.text.trim_end_matches(" = none")
                                ))
                                .is_ok() =>
                        {
                            let call = l.text.trim_end_matches(" = none");
                            keep.push(Line { text: format!("{call} = {v}"), ..l });
                            changed = true;
                        }
                        _ => {
                            skipped.push(format!(
                                "{} ({})",
                                l.text.trim_end_matches(" = none"),
                                msg.lines().next().unwrap_or("it failed")
                            ));
                            changed = true;
                        }
                    }
                }
                (Origin::Ui, Some(r)) => {
                    skipped.push(format!(
                        "the picture of {} ({})",
                        db.node(id).map_or(id.as_str(), |n| n.name.as_str()),
                        r.message.as_deref().unwrap_or("it failed").lines().next().unwrap_or("")
                    ));
                    changed = true;
                }
                _ => changed = true,
            }
        }
        *ls = keep;
    }
    if changed {
        at = write_contracts(&project, &own_lines, &lines)?;
    }
    let mut db = crate::index::open(&project)?;
    let (_, mut results) = crate::checking::check_scoped_with(&project, &db, &[], true, false, false)?;
    // A value written back that does not read back the same: the line goes (once more at most).
    for _ in 0..2 {
        let mut dropped = false;
        for (id, ls) in lines.iter_mut() {
            let nums = at.get(id).cloned().unwrap_or_default();
            let before = ls.len();
            let mut i = 0;
            ls.retain(|l| {
                let num = nums.get(i).copied();
                i += 1;
                let bad = results
                    .iter()
                    .any(|r| &r.node == id && line_of(&r.check) == num && r.status == Status::Failed);
                if bad {
                    skipped.push(format!("{} (its value does not read back)", l.text));
                }
                !bad
            });
            dropped |= ls.len() != before;
        }
        if !dropped {
            break;
        }
        at = write_contracts(&project, &own_lines, &lines)?;
        db = crate::index::open(&project)?;
        results = crate::checking::check_scoped_with(&project, &db, &[], true, false, false)?.1;
    }

    // Tests every assert of which is now an example (that passes) are redundant.
    let translated: BTreeMap<String, usize> =
        lines.values().flatten().filter_map(|l| l.test.clone()).fold(BTreeMap::new(), |mut m, t| {
            *m.entry(t).or_default() += 1;
            m
        });
    let redundant: Vec<&TestFn> = tests
        .iter()
        .filter(|t| t.asserts > 0 && translated.get(&t.id).copied().unwrap_or(0) >= t.asserts)
        .collect();
    if opts.drop_tests {
        let mut by_file: BTreeMap<&str, Vec<(usize, usize)>> = BTreeMap::new();
        for t in &redundant {
            by_file.entry(t.file.as_str()).or_default().push(t.span);
        }
        for (file, mut spans) in by_file {
            let path = project.root.join(file);
            let mut src = std::fs::read_to_string(&path)?;
            spans.sort();
            for (s, e) in spans.into_iter().rev() {
                // Its `#[test]` line and the blank line after it go too.
                let s = crate::edit::with_head(&src, s);
                let mut e = src[e..].find('\n').map_or(src.len(), |i| e + i + 1);
                if src[e..].starts_with('\n') {
                    e += 1;
                }
                src.replace_range(s..e, "");
            }
            std::fs::write(&path, src)?;
        }
    }

    // The report.
    let count = |o: Origin| lines.values().flatten().filter(|l| l.origin == o).count();
    let nodes_with = |o: Origin| lines.values().filter(|ls| ls.iter().any(|l| l.origin == o)).count();
    let passed = results.iter().filter(|r| r.status == Status::Passed).count();
    let failed = results.iter().filter(|r| r.status == Status::Failed).count();
    let with_examples: BTreeSet<&str> = db
        .nodes
        .iter()
        .filter(|n| {
            n.contract
                .as_ref()
                .and_then(|c| nodewise_contract::parse_contract(&c.text).ok())
                .is_some_and(|c| !c.examples.is_empty() || !c.ui.is_empty() || !c.rules.is_empty())
        })
        .map(|n| n.id.as_str())
        .collect();
    let state_short = app.as_deref().map(|s| s.rsplit("::").next().unwrap_or(s).to_string());
    let gaps: Vec<String> = db
        .nodes
        .iter()
        .filter(|n| !with_examples.contains(n.id.as_str()))
        .filter(|n| {
            (n.kind == Kind::Function && n.public && n.name != "main")
                || n.kind == Kind::Component
                || (n.kind == Kind::Method && state_short.is_some() && n.owner == state_short && n.public)
        })
        .map(|n| format!("{} ({})", n.name, n.kind.as_str()))
        .collect();
    let suspicious: Vec<String> = lines
        .values()
        .flatten()
        .filter(|l| l.origin == Origin::Recorded && !l.text.starts_with('('))
        .filter(|l| {
            let v = l.text.rsplit(" = ").next().unwrap_or("");
            v.starts_with("error(") || v == "nan" || v == "\"\"" || v == "[]"
        })
        .map(|l| l.text.clone())
        .collect();
    let mut r = String::new();
    r.push_str(&format!(
        "nodewise adopt: {} in {:.1} s\n",
        project.root.display(),
        t0.elapsed().as_secs_f64()
    ));
    for l in &out {
        r.push_str(&format!("  {l}\n"));
    }
    let shape_only = db.nodes.iter().filter(|n| !with_examples.contains(n.id.as_str())).count();
    r.push_str(&format!(
        "nodes: {} (every one has its shape, derived from its signature; {} have that only)\n",
        db.nodes.len(),
        shape_only
    ));
    if !opened.is_empty() {
        r.push_str(&format!(
            "opened to the crate (pub(crate)) so their pictures are recorded: {}\n",
            opened.join(", ")
        ));
    }
    if let Some(w) =
        db.nodes.iter().find(|n| n.kind == Kind::Component && nodewise_core::registry::is_window(&project, n))
    {
        r.push_str(&format!("{} is the program's window: `nodewise picture --window` shoots the real program; the view in it is pictured as a component\n", w.name));
    }
    r.push_str(&format!("contracts by origin: from tests {} examples on {} nodes; recorded {} on {} nodes; pictures recorded {} on {} components\n", count(Origin::Test), nodes_with(Origin::Test), count(Origin::Recorded), nodes_with(Origin::Recorded), count(Origin::Ui), nodes_with(Origin::Ui)));
    r.push_str(&format!("checks: {passed} passed, {failed} failed\n"));
    r.push_str(&format!(
        "tests: {} found; {} wholly examples now{}; the others stay and run with cargo test as before\n",
        tests.len(),
        redundant.len(),
        if opts.drop_tests {
            " (removed)"
        } else {
            " (redundant: `nodewise adopt --drop-tests` removes them)"
        }
    ));
    for t in &redundant {
        r.push_str(&format!("  redundant: {}\n", t.id));
    }
    r.push_str(&format!("needs a mind ({}):\n", gaps.len() + suspicious.len()));
    for g in &gaps {
        r.push_str(&format!("  no example: {g}\n"));
    }
    for s in &suspicious {
        r.push_str(&format!("  recorded, looks wrong (an error, NaN or empty): {s}\n"));
    }
    if !skipped.is_empty() {
        r.push_str(&format!("not recorded ({}):\n", skipped.len()));
        for s in &skipped {
            r.push_str(&format!("  {s}\n"));
        }
    }
    r.push_str("`recorded` lines say what the code does today, not what it should: read them, make the right ones `example`, fix the code where one is wrong.\n");
    let _ = std::fs::write(project.state_dir().join("adopt.txt"), &r);
    Ok(r)
}

/// Recorded runs of the state's public methods from a new state: each method on the inputs the code
/// uses (texts the functions of a text were recorded on, the enum values the code writes), and after
/// a text is entered, each method that takes nothing or a value of an enum; then the same entered
/// twice with a step between (the order of what piles up). The public fields after each run.
fn record_state(
    project: &Project,
    db: &Db,
    state: &str,
    texts: &BTreeSet<String>,
    lines: &mut BTreeMap<String, Vec<Line>>,
) {
    let short = state.rsplit("::").next().unwrap_or(state).to_string();
    let Some(ty) = db.nodes.iter().find(|n| n.kind == Kind::Type && n.name == short) else { return };
    let src = std::fs::read_to_string(project.root.join(&ty.file)).unwrap_or_default();
    let decl = &src[ty.span.start_byte..ty.span.end_byte];
    let fields: Vec<String> =
        ty.members.iter().map(|(m, _)| m.clone()).filter(|m| decl.contains(&format!("pub {m}:"))).collect();
    if fields.is_empty() {
        return;
    }
    let start = if db.nodes.iter().any(|m| m.name == format!("{short}.new") && m.params.is_empty()) {
        "new()"
    } else {
        "default()"
    };
    let methods: Vec<&Node> = db
        .nodes
        .iter()
        .filter(|m| {
            m.kind == Kind::Method
                && m.owner.as_deref() == Some(short.as_str())
                && m.public
                && m.params.first().is_some_and(|p| p.name == "self")
        })
        .filter(|m| m.returns.as_deref().is_none_or(|r| r.trim() == "()"))
        .collect();
    // Short texts first, a few of them.
    let mut ts: Vec<&String> = texts.iter().filter(|t| t.len() > 2).collect();
    ts.sort_by_key(|t| (t.len(), (*t).clone()));
    // Spread over the lengths: a short one, a long one and those between.
    let ts: Vec<String> = if ts.len() <= 5 {
        ts.into_iter().cloned().collect()
    } else {
        (0..5).map(|i| ts[i * (ts.len() - 1) / 4].clone()).collect()
    };
    // Values of each enum the code writes, by enum name.
    let all_src: String = db
        .files
        .iter()
        .filter(|f| f.krate == ty.krate)
        .map(|f| std::fs::read_to_string(project.root.join(&f.path)).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    let enum_values = |name: &str| -> Vec<String> {
        let tree = nodewise_core::rust::parse(&all_src);
        let mut out = BTreeSet::new();
        let mut stack = vec![tree.root_node()];
        while let Some(x) = stack.pop() {
            for i in 0..x.child_count() {
                stack.push(x.child(i).unwrap());
            }
            let t = &all_src[x.byte_range()];
            let hit = match x.kind() {
                "scoped_identifier" => {
                    t.starts_with(&format!("{name}::"))
                        && x.parent().is_none_or(|p| {
                            !p.kind().contains("pattern")
                                && p.kind() != "call_expression"
                                && p.kind() != "match_arm"
                        })
                }
                "call_expression" => x
                    .child_by_field_name("function")
                    .is_some_and(|f| all_src[f.byte_range()].starts_with(&format!("{name}::"))),
                _ => false,
            };
            if hit {
                if let Some(v) = (Tr { db, calls: false }).tr(x, &all_src) {
                    out.insert(v);
                }
            }
        }
        out.into_iter().take(10).collect()
    };
    let args_of = |m: &Node| -> Option<Vec<String>> {
        let ps = &m.params[1..];
        match ps {
            [] => Some(vec![String::new()]),
            [p] if p.ty.contains("str") || p.ty.contains("String") => {
                Some(ts.iter().map(|t| t.to_string()).collect())
            }
            [p] => {
                let name = p.ty.trim_start_matches('&').trim();
                db.nodes
                    .iter()
                    .any(|n| n.kind == Kind::Type && n.name == name)
                    .then(|| enum_values(name))
                    .filter(|v| !v.is_empty())
            }
            _ => None,
        }
    };
    let mut runs: Vec<(String, String)> = vec![]; // (the method's node id, the run)
    let entered: Vec<(&Node, String)> = methods
        .iter()
        .filter(|m| {
            m.params.len() == 2 && (m.params[1].ty.contains("str") || m.params[1].ty.contains("String"))
        })
        .flat_map(|m| {
            ts.iter().map(move |t| (*m, format!("{start} |> {}({t})", m.name.rsplit('.').next().unwrap())))
        })
        .collect();
    for m in &methods {
        let short_m = m.name.rsplit('.').next().unwrap();
        let Some(args) = args_of(m) else { continue };
        for a in &args {
            runs.push((m.id.clone(), format!("{start} |> {short_m}({a})")));
        }
        if m.params.len() == 2 && (m.params[1].ty.contains("str") || m.params[1].ty.contains("String")) {
            continue;
        }
        for (_, e) in entered.iter() {
            for a in args.iter().take(6) {
                runs.push((m.id.clone(), format!("{e} |> {short_m}({a})")));
            }
        }
        // Twice, with a step between: the order of what piles up (the longer texts, which are
        // more often whole expressions).
        if m.params.len() == 1 {
            let n = entered.len();
            for (a, b) in [(n.wrapping_sub(1), n.wrapping_sub(2)), (n.wrapping_sub(2), n.wrapping_sub(3))] {
                if let (Some((_, e1)), Some((_, e2))) = (entered.get(a), entered.get(b)) {
                    let step2 = e2.trim_start_matches(&format!("{start} |> ")).to_string();
                    runs.push((m.id.clone(), format!("{e1} |> {short_m} |> {step2} |> {short_m}")));
                }
            }
        }
    }
    let mut seen = BTreeSet::new();
    for (id, run) in runs.into_iter().take(80) {
        let run = run.replace("()()", "()").replace("(())", "()");
        let run = run.replace(&format!("|> {}()", ""), "|> ");
        for f in &fields {
            let text = format!("({run}).{f} = none");
            if seen.insert(text.clone()) {
                lines.entry(id.clone()).or_default().push(Line {
                    origin: Origin::Recorded,
                    text,
                    test: None,
                });
            }
        }
    }
}

// contract unnamed_records
//   example unnamed_records("\"“)” is out of place\"") = "\"“)” is out of place\""
/// A value as checks print it, with each record's type name taken off (`entry {id: 0}` is `{id: 0}`).
pub(crate) fn unnamed_records(v: &str) -> String {
    let b = v.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    let mut in_str = false;
    while i < b.len() {
        let c = b[i];
        if c == b'"' && (i == 0 || b[i - 1] != b'\\') {
            in_str = !in_str;
        }
        if !in_str
            && (c.is_ascii_alphabetic() || c == b'_')
            && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
        {
            let mut j = i;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            if v[j..].starts_with(" {") {
                i = j + 1;
                continue;
            }
            out.push_str(&v[i..j]);
            i = j;
            continue;
        }
        // A whole character (a text may hold any).
        let ch = v[i..].chars().next().unwrap_or('?');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_and_calls_read_as_contracts_write_them() {
        assert_eq!(
            unnamed_records(r#"[entry {id: 0, expression: "a {b", result: "5"}]"#),
            r#"[{id: 0, expression: "a {b", result: "5"}]"#
        );
        assert_eq!(unnamed_records("\"“)” is out of place\""), "\"“)” is out of place\"");
        assert_eq!(pattern("Err(Error::Domain(_))").as_deref(), Some("error(domain)"));
        assert_eq!(
            macro_args(r#"(f("a, b"), Ok(1.0), "msg {}")"#),
            vec![r#"f("a, b")"#, "Ok(1.0)", r#""msg {}""#]
        );
        let db = Db::default();
        let t = |c: &str| translate(&db, c, false).map(|(_, x)| x);
        assert_eq!(
            t(r#"Err(Error::Unexpected { token: ")".into(), at: 5 })"#).as_deref(),
            Some(r#"error(unexpected(")", 5))"#)
        );
        assert_eq!(
            t("vec![Number(0.5), Ident(\"pi\".into()), Plus]").as_deref(),
            Some(r#"[number(0.5), ident("pi"), plus]"#)
        );
        assert_eq!(t("Ok(14.0)").as_deref(), Some("14"));
        assert_eq!(t("-2.5f64").as_deref(), Some("-2.5"));
        assert_eq!(t("Some(x)"), None, "a variable is not a value");
    }
}
