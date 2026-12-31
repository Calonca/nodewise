use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, anyhow, bail};
use tree_sitter::Node as Ts;

use nodewise_core::config::Project;
use nodewise_core::db::{Db, FileInfo, Kind, Link, LinkKind, Node, Param, Span};

/// Whether the project's code is JavaScript: a project of mods (`[ui] kind = "mods"`), or one
/// with a shared folder (`[js] shared`) in nodewise.toml.
pub fn is_js(project: &Project) -> bool {
    project.rules.ui.kind.as_deref() == Some("mods") || project.rules.js.shared.is_some()
}

/// Whether a path is a JavaScript module.
pub fn is_code_file(path: &std::path::Path) -> bool {
    path.extension().is_some_and(|e| e == "js" || e == "mjs")
}

/// One JavaScript file that holds nodes.
#[derive(Debug, Clone)]
pub struct JsFile {
    pub rel: String,
    /// The mod's folder name, or the shared folder's.
    pub krate: String,
    /// The path inside it, without `.js` (`main`, `parts::row`).
    pub module: String,
}

/// Where a project of mods keeps its code.
#[derive(Debug, Default, Clone)]
pub struct JsLayout {
    /// The shared folder (relative to the root).
    pub shared: Option<String>,
    /// Mod folders (relative to the root), by mod name.
    pub mods: BTreeMap<String, String>,
    /// The files that hold nodes: every file of the shared folder and of the mods (the same code in
    /// several of them is one node with several placements).
    pub files: Vec<JsFile>,
}

impl JsLayout {
    /// The mod a file (relative to the root) lies in.
    pub fn mod_of(&self, rel: &str) -> Option<&str> {
        self.mods.iter().find(|(_, d)| rel.starts_with(&format!("{d}/"))).map(|(n, _)| n.as_str())
    }

    /// The file of a module (`tally::main`, `shared::format`), if the project has it.
    pub fn file_of(&self, module: &str) -> Option<&JsFile> {
        self.files.iter().find(|f| format!("{}::{}", f.krate, f.module) == module)
    }

    /// The shared folder's own name (`shared`).
    pub fn shared_name(&self) -> Option<String> {
        self.shared.as_ref().map(|s| s.rsplit('/').next().unwrap_or(s).to_string())
    }

    /// Where a new module's file goes: `<mod folder>/<path>.js`, or in the shared folder.
    pub fn new_file(&self, module: &str) -> Option<JsFile> {
        let (krate, rest) = module.split_once("::")?;
        let dir = if self.shared_name().as_deref() == Some(krate) {
            self.shared.clone()?
        } else {
            self.mods.get(krate)?.clone()
        };
        Some(JsFile {
            rel: format!("{dir}/{}.js", rest.replace("::", "/")),
            krate: krate.to_string(),
            module: rest.to_string(),
        })
    }

    /// Where the copy of the shared file `shared_rel` goes in mod `m`: beside the mod's other
    /// copies, else in `<mod>/<shared folder name>/`.
    pub fn copy_path(&self, m: &str, shared_rel: &str) -> Option<String> {
        let shared = self.shared.as_ref()?;
        let inner = shared_rel.strip_prefix(&format!("{shared}/"))?;
        let dir = self.mods.get(m)?;
        Some(format!("{dir}/{}/{inner}", self.shared_name()?))
    }

    /// Whether a file (relative) is a shared one.
    pub fn is_shared(&self, rel: &str) -> bool {
        self.shared.as_ref().is_some_and(|s| rel.starts_with(&format!("{s}/")))
    }
}

fn skip_dir(name: &str) -> bool {
    name.starts_with('.') || name == "node_modules" || name == "target"
}

fn js_files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    walkdir::WalkDir::new(dir)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            e.depth() == 0 || !(e.file_type().is_dir() && skip_dir(&e.file_name().to_string_lossy()))
        })
        .flatten()
        .filter(|e| e.file_type().is_file() && is_code_file(e.path()))
        .map(|e| e.into_path())
        .collect()
}

fn rel_of(project: &Project, p: &std::path::Path) -> String {
    p.strip_prefix(&project.root).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

fn module_path(inner: &str) -> String {
    inner.trim_end_matches(".mjs").trim_end_matches(".js").replace('/', "::")
}

/// The project's mods (folders with a `mod.json`), its shared folder (`[js] shared`, else a
/// `shared` folder at the root), the files that hold code and the copies of shared files in mods
/// (a file at the shared file's path inside the mod, or inside `<mod>/<shared folder name>/`, or
/// with the same text).
pub fn layout(project: &Project) -> JsLayout {
    let mut l = JsLayout::default();
    let shared = project
        .rules
        .js
        .shared
        .clone()
        .or_else(|| project.root.join("shared").is_dir().then(|| "shared".to_string()));
    l.shared = shared.map(|s| s.trim_end_matches('/').to_string());
    let walker = walkdir::WalkDir::new(&project.root).sort_by_file_name().into_iter().filter_entry(|e| {
        let rel = e.path().strip_prefix(&project.root).unwrap_or(e.path());
        e.depth() == 0
            || !(e.file_type().is_dir()
                && (skip_dir(&e.file_name().to_string_lossy()) || project.is_excluded(rel)))
    });
    for e in walker.flatten() {
        if e.file_type().is_file()
            && e.file_name() == "mod.json"
            && let Some(d) = e.path().parent()
            && d != project.root
        {
            let name = d.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            l.mods.entry(name).or_insert_with(|| rel_of(project, d));
        }
    }
    if let Some(s) = l.shared.clone() {
        let name = l.shared_name().unwrap_or_default();
        for p in js_files_under(&project.root.join(&s)) {
            let rel = rel_of(project, &p);
            let inner = rel.strip_prefix(&format!("{s}/")).unwrap_or(&rel).to_string();
            l.files.push(JsFile { rel: rel.clone(), krate: name.clone(), module: module_path(&inner) });
        }
    }
    // Every mod file, copies too: a copy's items are placements of the shared nodes.
    for (m, dir) in l.mods.clone() {
        for p in js_files_under(&project.root.join(&dir)) {
            let rel = rel_of(project, &p);
            let inner = rel.strip_prefix(&format!("{dir}/")).unwrap_or(&rel).to_string();
            l.files.push(JsFile { rel, krate: m.clone(), module: module_path(&inner) });
        }
    }
    l
}

/// A JavaScript text's syntax tree.
pub fn parse(src: &str) -> Option<tree_sitter::Tree> {
    let mut p = tree_sitter::Parser::new();
    p.set_language(&tree_sitter_javascript::LANGUAGE.into()).ok()?;
    p.parse(src, None)
}

/// A whole JavaScript function or method given to `body_set` (`export function f(a) {...}`,
/// `f(a) {...}`, `const f = (a) => {...}`): its body block, when its name is the node's. None when
/// the text is a body already. A whole function with another header is refused, naming the
/// operation that changes a header.
pub fn whole_js_body(text: &str, n: &Node) -> Result<Option<String>> {
    let t = text.trim();
    if t.starts_with('{') || !t.ends_with('}') {
        return Ok(None);
    }
    let short = n.name.rsplit('.').next().unwrap_or(&n.name);
    const FNS: [&str; 6] = [
        "function_declaration",
        "generator_function_declaration",
        "function_expression",
        "function",
        "arrow_function",
        "method_definition",
    ];
    // As written; a method alone parses inside a class.
    for (pre, wrap) in [("", ""), ("class __Body {\n", "\n}")] {
        let code = format!("{pre}{t}{wrap}");
        let Some(tree) = parse(&code) else { continue };
        let root = tree.root_node();
        if root.has_error() {
            continue;
        }
        let mut stack = vec![root];
        while let Some(x) = stack.pop() {
            if FNS.contains(&x.kind()) {
                let Some(b) = x.child_by_field_name("body").filter(|b| b.kind() == "statement_block") else {
                    break;
                };
                // The function must be the whole text (its block ends it).
                if b.end_byte() != pre.len() + t.len() {
                    return Ok(None);
                }
                let head = code[pre.len()..b.start_byte()].split_whitespace().collect::<Vec<_>>().join(" ");
                let want = n.signature.split_whitespace().collect::<Vec<_>>().join(" ");
                let named = head.contains(&format!("{short}("))
                    || head.contains(&format!("{short} ("))
                    || head.contains(&format!("{short} ="));
                if !named {
                    bail!(
                        "this is a whole function `{head}`, not {}: `nodewise.body_set` takes its body (`{{ ... }}`)",
                        n.name
                    );
                }
                // `export` and `export default` are the statement's, not the header's.
                let bare = |s: &str| {
                    s.trim_end_matches('{')
                        .trim()
                        .trim_start_matches("export ")
                        .trim_start_matches("default ")
                        .trim()
                        .to_string()
                };
                if bare(&head) != bare(&want) {
                    bail!(
                        "this is a whole function, and its header `{head}` is not {}'s `{want}`. `nodewise.body_set` takes the body (`{{ ... }}`); `nodewise.replace_in(\"{}\", <old header>, <new header>)` changes the header",
                        n.name,
                        n.name
                    );
                }
                return Ok(Some(code[b.start_byte()..b.end_byte()].to_string()));
            }
            let mut c = x.walk();
            let kids: Vec<Ts> = x.named_children(&mut c).collect();
            stack.extend(kids.into_iter().rev());
        }
    }
    Ok(None)
}

/// What `body_set` replaces in a JavaScript class and with what, None when the node is not a
/// class: its braces (`{ ... }`), the class alone (`class X extends Y { ... }`: an `export` before it
/// stays) or its whole statement (`export default class X ...`). Another class's name is refused.
pub fn class_body_set(src: &str, n: &Node, text: &str) -> Result<Option<(usize, usize, String)>> {
    let Some(tree) = parse(src) else { return Ok(None) };
    let Some(class) =
        tree.root_node().descendant_for_byte_range(n.body.start_byte, n.body.end_byte).filter(|c| {
            matches!(c.kind(), "class_declaration" | "class")
                && c.byte_range() == (n.body.start_byte..n.body.end_byte)
        })
    else {
        return Ok(None);
    };
    let text = text.trim();
    if text.starts_with('{') {
        let Some(b) = class.child_by_field_name("body") else { return Ok(None) };
        return Ok(Some((b.start_byte(), b.end_byte(), text.to_string())));
    }
    let takes = "`nodewise.body_set` on a class takes its whole statement (`export class X { ... }`), the class alone (`class X { ... }`) or its body (`{ ... }`)";
    let given = parse(text).ok_or_else(|| anyhow!("{takes}"))?;
    let root = given.root_node();
    if let Some(e) = syntax_error(text) {
        bail!("{takes}; this does not parse ({e})");
    }
    let mut c = root.walk();
    let stmts: Vec<Ts> = root.named_children(&mut c).filter(|x| x.kind() != "comment").collect();
    let [stmt] = stmts[..] else { bail!("{takes}; this is {} statements", stmts.len()) };
    let (decl, exported) = if stmt.kind() == "export_statement" {
        let d = stmt.child_by_field_name("declaration").or_else(|| stmt.child_by_field_name("value"));
        (d, true)
    } else {
        (Some(stmt), false)
    };
    let Some(decl) = decl.filter(|d| matches!(d.kind(), "class_declaration" | "class")) else {
        bail!("{takes}; this is not a class");
    };
    let name = |x: Ts, s: &str| x.child_by_field_name("name").map(|m| s[m.byte_range()].to_string());
    let (had, has) = (name(class, src), name(decl, text));
    if had != has {
        bail!(
            "this is class `{}`, not {}: `nodewise.body_set` keeps the name; `nodewise.rename(\"{}\", <new name>)` changes it",
            has.as_deref().unwrap_or("(no name)"),
            n.name,
            n.name
        );
    }
    if exported {
        let whole = class.parent().filter(|p| p.kind() == "export_statement").unwrap_or(class);
        Ok(Some((whole.start_byte(), whole.end_byte(), text.to_string())))
    } else {
        // Comments before the class go before its statement's `export`.
        let at = text.len() - text[stmt.start_byte()..].len();
        let lead = &text[..at];
        let whole = class.parent().filter(|p| p.kind() == "export_statement").unwrap_or(class);
        if lead.trim().is_empty() {
            Ok(Some((class.start_byte(), class.end_byte(), text.to_string())))
        } else {
            let mut out = text.to_string();
            out.insert_str(at, &src[whole.start_byte()..class.start_byte()]);
            Ok(Some((whole.start_byte(), whole.end_byte(), out)))
        }
    }
}

/// The comments a JavaScript body begins with (`// ...` lines, `/* ... */`) and the rest of it.
pub fn leading_comments(body: &str) -> (&str, &str) {
    let mut at = 0;
    loop {
        let rest = &body[at..];
        let t = rest.trim_start();
        let skip = rest.len() - t.len();
        let len = if t.starts_with("//") {
            t.find('\n').unwrap_or(t.len())
        } else if t.starts_with("/*") {
            match t.find("*/") {
                Some(e) => e + 2,
                None => break,
            }
        } else {
            break;
        };
        at += skip + len;
    }
    (body[..at].trim_end(), body[at..].trim_start())
}

/// A block (`{ ... }`) with `comments` put first inside it, at the depth of its statements (`unit`
/// in when it has none).
pub fn comments_into_block(comments: &str, block: &str, unit: &str) -> String {
    let after = block[1..].trim_start_matches([' ', '\t']);
    let after = match after.strip_prefix('\n') {
        Some(a) => a.to_string(),
        // `{ return 1; }` on one line: its statements on their own line.
        None => {
            let inner = after.trim_end().strip_suffix('}').unwrap_or(after).trim_end();
            if inner.is_empty() { "}".to_string() } else { format!("{unit}{inner}\n}}") }
        }
    };
    let first = after.lines().next().unwrap_or("");
    let ind = if first.trim_start().starts_with('}') {
        unit.to_string()
    } else {
        first[..first.len() - first.trim_start().len()].to_string()
    };
    let lines: Vec<String> = comments.lines().map(|l| format!("{ind}{l}")).collect();
    format!("{{\n{}\n{after}", lines.join("\n"))
}

/// Where a JavaScript text first fails to parse (`line 4, column 7: ...`); None when it parses.
pub fn syntax_error(src: &str) -> Option<String> {
    let tree = parse(src)?;
    let root = tree.root_node();
    if !root.has_error() {
        return None;
    }
    let mut found: Option<Ts> = None;
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if n.is_error() || n.is_missing() {
            if found.is_none_or(|f| n.start_byte() < f.start_byte()) {
                found = Some(n);
            }
            continue;
        }
        if n.has_error() {
            let mut c = n.walk();
            stack.extend(n.children(&mut c));
        }
    }
    let n = found?;
    let p = n.start_position();
    let what = if n.is_missing() {
        format!("missing `{}`", n.kind())
    } else {
        let t: String = src[n.byte_range()].chars().take(40).collect();
        format!("cannot parse `{}`", t.lines().next().unwrap_or("").trim())
    };
    Some(format!("line {}, column {}: {what}", p.row + 1, p.column + 1))
}

fn text<'a>(n: Ts, src: &'a str) -> &'a str {
    &src[n.byte_range()]
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn hash(s: &str) -> String {
    blake3::hash(s.as_bytes()).to_hex()[..16].to_string()
}

/// The hash nodewise keeps of a file's text.
pub(crate) fn file_hash(s: &str) -> String {
    hash(s)
}

/// What to ask the TypeScript server, per file: each declaration's name (for its uses), and each
/// `x.name` on another receiver than `this` whose name is a method's (for its definition).
pub(crate) fn ask_points(srcs: &BTreeMap<String, String>) -> (Vec<(String, usize)>, Vec<(String, usize)>) {
    let mut decls = vec![];
    let mut methods: BTreeSet<String> = BTreeSet::new();
    let trees: Vec<(&String, &String, tree_sitter::Tree)> =
        srcs.iter().filter_map(|(r, s)| Some((r, s, parse(s)?))).collect();
    for (rel, src, t) in &trees {
        for it in items(t.root_node(), src) {
            if let Some(n) = it.name_node {
                decls.push(((*rel).clone(), n.start_byte()));
                if it.kind == Kind::Method {
                    methods.insert(text(n, src).to_string());
                }
            }
        }
    }
    let mut members = vec![];
    for (rel, src, t) in &trees {
        for p in member_sites(t.root_node(), src) {
            if methods.contains(text(p, src)) {
                members.push(((*rel).clone(), p.start_byte()));
            }
        }
    }
    (decls, members)
}

/// Asks the TypeScript server about the project's files and keeps its answer (`nodewise ts-links`, run
/// in the background): each declaration's uses, and the definition of each `x.name` that could be
/// a method.
pub fn ts_answer(project: &Project) -> Result<()> {
    let lay = layout(project);
    let mut srcs: BTreeMap<String, String> = BTreeMap::new();
    for f in &lay.files {
        if let Ok(s) = std::fs::read_to_string(project.root.join(&f.rel)) {
            srcs.insert(f.rel.clone(), s);
        }
    }
    let hashes = srcs.iter().map(|(r, s)| (r.clone(), hash(s))).collect();
    let (decls, names) = ask_points(&srcs);
    crate::lsp::answer(project, &crate::lsp::TYPESCRIPT, &srcs, hashes, &decls, &names)
}

/// The property names of `x.name` where `x` is not `this`.
fn member_sites<'t>(root: Ts<'t>, src: &str) -> Vec<Ts<'t>> {
    let _ = src;
    descendants(root, "member_expression")
        .into_iter()
        .filter_map(|me| {
            let (o, p) = (me.child_by_field_name("object")?, me.child_by_field_name("property")?);
            (o.kind() != "this" && p.kind() == "property_identifier").then_some(p)
        })
        .collect()
}

/// Whether the name at `b` is called (`f()`, `x.f()`, `new F()`).
fn called_at(root: Ts, b: usize) -> bool {
    let Some(x) = root.descendant_for_byte_range(b, b + 1) else { return false };
    match x.parent() {
        Some(p) if p.kind() == "member_expression" && p.child_by_field_name("property") == Some(x) => {
            is_callee(p)
        }
        _ => is_callee(x),
    }
}

/// One top-level item of a file, or a method of a class.
struct Item<'t> {
    /// `pad2`, `Tally.bump`.
    name: String,
    kind: Kind,
    /// The whole statement (with `export`), or the method.
    whole: Ts<'t>,
    /// Where its doc comment starts: byte and row.
    from: (usize, usize),
    doc: String,
    name_node: Option<Ts<'t>>,
    body: Ts<'t>,
    /// Where its signature ends.
    sig_end: usize,
    params: Vec<Param>,
    owner: Option<String>,
    public: bool,
    /// The default export of its file.
    default: bool,
    /// The parts whose names it uses (a class: its heritage and fields, not its methods).
    scan: Vec<Ts<'t>>,
    members: Vec<(String, String)>,
}

/// The comments right above `n` (no blank line between): where they start and their text.
fn doc_before(n: Ts, src: &str) -> ((usize, usize), String) {
    let mut from = (n.start_byte(), n.start_position().row);
    let mut lines = vec![];
    let mut cur = n;
    while let Some(p) = cur.prev_named_sibling() {
        if p.kind() != "comment" || p.end_position().row + 1 < cur.start_position().row {
            break;
        }
        from = (p.start_byte(), p.start_position().row);
        lines.insert(0, text(p, src).to_string());
        cur = p;
    }
    let doc = lines
        .iter()
        .flat_map(|c| c.lines().map(str::to_string).collect::<Vec<_>>())
        .map(|l| {
            let t = l.trim();
            let t = t.strip_prefix("/**").or_else(|| t.strip_prefix("/*")).unwrap_or(t);
            let t = t.strip_suffix("*/").unwrap_or(t);
            let t = t.strip_prefix("//").unwrap_or(t);
            let t = t.trim_start();
            let t = t.strip_prefix("* ").or_else(|| t.strip_prefix('*')).unwrap_or(t);
            t.trim().to_string()
        })
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    (from, doc)
}

fn params_of(fp: Option<Ts>, src: &str) -> Vec<Param> {
    let Some(fp) = fp else { return vec![] };
    if fp.kind() == "identifier" {
        return vec![Param { name: text(fp, src).to_string(), ty: String::new() }];
    }
    let mut c = fp.walk();
    fp.named_children(&mut c)
        .filter(|n| n.kind() != "comment")
        .map(|n| {
            let name = match n.kind() {
                "assignment_pattern" => {
                    n.child_by_field_name("left").map(|l| text(l, src)).unwrap_or(text(n, src))
                }
                _ => text(n, src),
            };
            Param { name: name.to_string(), ty: String::new() }
        })
        .collect()
}

/// Names a statement list exports by name (`export { a, b as c }`, `export default a;`): the local
/// names, and the default one.
fn listed_exports(root: Ts, src: &str) -> (BTreeSet<String>, Option<String>) {
    let mut listed = BTreeSet::new();
    let mut default = None;
    let mut c = root.walk();
    for s in root.named_children(&mut c).filter(|s| s.kind() == "export_statement") {
        if s.child_by_field_name("declaration").is_some() || s.child_by_field_name("source").is_some() {
            continue;
        }
        if let Some(v) = s.child_by_field_name("value") {
            if v.kind() == "identifier" {
                listed.insert(text(v, src).to_string());
                default = Some(text(v, src).to_string());
            }
            continue;
        }
        let mut c2 = s.walk();
        for clause in s.named_children(&mut c2).filter(|n| n.kind() == "export_clause") {
            let mut c3 = clause.walk();
            for spec in clause.named_children(&mut c3).filter(|n| n.kind() == "export_specifier") {
                if let Some(nm) = spec.child_by_field_name("name") {
                    listed.insert(text(nm, src).to_string());
                }
            }
        }
    }
    (listed, default)
}

fn is_default_export(s: Ts) -> bool {
    let mut c = s.walk();
    s.kind() == "export_statement" && s.children(&mut c).any(|k| k.kind() == "default")
}

fn items<'t>(root: Ts<'t>, src: &str) -> Vec<Item<'t>> {
    let (listed, listed_default) = listed_exports(root, src);
    let mut out = vec![];
    let mut c = root.walk();
    let tops: Vec<Ts> = root.named_children(&mut c).collect();
    for s in tops {
        let (decl, exported, default) = if s.kind() == "export_statement" {
            match s.child_by_field_name("declaration").or_else(|| s.child_by_field_name("value")) {
                Some(d) => (d, true, is_default_export(s)),
                None => continue,
            }
        } else {
            (s, false, false)
        };
        let (from, doc) = doc_before(s, src);
        match decl.kind() {
            "function_declaration"
            | "generator_function_declaration"
            | "function_expression"
            | "function" => {
                let Some(body) = decl.child_by_field_name("body") else { continue };
                let name_node = decl.child_by_field_name("name");
                let name = name_node.map(|n| text(n, src).to_string()).unwrap_or_else(|| "default".into());
                let public = exported || listed.contains(&name);
                out.push(Item {
                    default: default || listed_default.as_deref() == Some(name.as_str()),
                    name,
                    kind: Kind::Function,
                    whole: s,
                    from,
                    doc,
                    name_node,
                    body,
                    sig_end: body.start_byte(),
                    params: params_of(decl.child_by_field_name("parameters"), src),
                    owner: None,
                    public,
                    scan: vec![decl],
                    members: vec![],
                });
            }
            "class_declaration" | "class" => {
                let Some(body) = decl.child_by_field_name("body") else { continue };
                let name_node = decl.child_by_field_name("name");
                let cls = name_node.map(|n| text(n, src).to_string()).unwrap_or_else(|| "default".into());
                let mut c2 = decl.walk();
                let heritage: Vec<Ts> =
                    decl.named_children(&mut c2).filter(|n| n.kind() == "class_heritage").collect();
                let view = heritage.iter().any(|h| text(*h, src).contains("View"));
                let mut scan = heritage.clone();
                let mut members = vec![];
                let mut methods = vec![];
                let mut c3 = body.walk();
                for m in body.named_children(&mut c3) {
                    match m.kind() {
                        "field_definition" => {
                            scan.push(m);
                            if let Some(p) = m.child_by_field_name("property") {
                                members.push((text(p, src).to_string(), String::new()));
                            }
                        }
                        "method_definition" => {
                            let (Some(mn), Some(mb)) =
                                (m.child_by_field_name("name"), m.child_by_field_name("body"))
                            else {
                                continue;
                            };
                            let (mfrom, mdoc) = doc_before(m, src);
                            methods.push(Item {
                                name: format!("{cls}.{}", text(mn, src)),
                                kind: Kind::Method,
                                whole: m,
                                from: mfrom,
                                doc: mdoc,
                                name_node: Some(mn),
                                body: mb,
                                sig_end: mb.start_byte(),
                                params: params_of(m.child_by_field_name("parameters"), src),
                                owner: Some(cls.clone()),
                                public: true,
                                default: false,
                                scan: vec![m],
                                members: vec![],
                            });
                        }
                        _ => {}
                    }
                }
                let public = exported || listed.contains(&cls);
                out.push(Item {
                    default: default || listed_default.as_deref() == Some(cls.as_str()),
                    name: cls,
                    kind: if view { Kind::Component } else { Kind::Type },
                    whole: s,
                    from,
                    doc,
                    name_node,
                    body: decl,
                    sig_end: body.start_byte(),
                    params: vec![],
                    owner: Some("class".into()),
                    public,
                    scan,
                    members,
                });
                out.extend(methods);
            }
            "lexical_declaration" | "variable_declaration" => {
                let mut c2 = decl.walk();
                let decls: Vec<Ts> =
                    decl.named_children(&mut c2).filter(|n| n.kind() == "variable_declarator").collect();
                let single = decls.len() == 1;
                for d in decls {
                    let Some(nn) = d.child_by_field_name("name").filter(|n| n.kind() == "identifier") else {
                        continue;
                    };
                    let name = text(nn, src).to_string();
                    let value = d.child_by_field_name("value");
                    let func = value.filter(|v| {
                        matches!(
                            v.kind(),
                            "arrow_function" | "function_expression" | "function" | "generator_function"
                        )
                    });
                    let body = func.and_then(|f| f.child_by_field_name("body")).or(value).unwrap_or(d);
                    let whole = if single { s } else { d };
                    let sig_end = match func {
                        Some(_) => body.start_byte(),
                        None => {
                            let start = whole.start_byte();
                            src[start..whole.end_byte()].find('\n').map_or(whole.end_byte(), |i| start + i)
                        }
                    };
                    let params = func
                        .map(|f| {
                            params_of(
                                f.child_by_field_name("parameters")
                                    .or_else(|| f.child_by_field_name("parameter")),
                                src,
                            )
                        })
                        .unwrap_or_default();
                    let public = exported || listed.contains(&name);
                    out.push(Item {
                        default: listed_default.as_deref() == Some(name.as_str()),
                        name,
                        kind: if func.is_some() { Kind::Function } else { Kind::Constant },
                        whole,
                        from: if single { from } else { (d.start_byte(), d.start_position().row) },
                        doc: if single { doc.clone() } else { String::new() },
                        name_node: Some(nn),
                        body,
                        sig_end,
                        params,
                        owner: None,
                        public,
                        scan: vec![d],
                        members: vec![],
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// What an imported name stands for.
#[derive(Debug, Clone)]
enum Target {
    /// A node of the project.
    Node(String),
    /// A namespace import (`* as ns`) of a project file.
    Ns(String),
    /// A package (`gpui-kit`) or a file the project does not have: the source as written
    /// and the name imported (`*` for a namespace, `default`).
    Ext,
}

/// The file an import's source names, relative to the root: copies of shared files stand for
/// the shared file. None for packages and files the project does not have.
fn resolve_source(lay: &JsLayout, from_rel: &str, source: &str) -> Option<String> {
    if !source.starts_with('.') {
        return None;
    }
    let dir = from_rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let mut parts: Vec<&str> = if dir.is_empty() { vec![] } else { dir.split('/').collect() };
    for seg in source.split('/') {
        match seg {
            "." | "" => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    let mut rel = parts.join("/");
    if !rel.ends_with(".js") && !rel.ends_with(".mjs") {
        rel.push_str(".js");
    }
    lay.files.iter().any(|f| f.rel == rel).then_some(rel)
}

fn string_value(n: Ts, src: &str) -> String {
    text(n, src).trim_matches(|c| c == '"' || c == '\'' || c == '`').to_string()
}

/// One import statement: its source as written, the file it names, and its bindings (local
/// name, imported name: `default`, `*`, or the name).
struct Import<'t> {
    stmt: Ts<'t>,
    source: String,
    file: Option<String>,
    names: Vec<(String, String)>,
}

fn imports_of<'t>(root: Ts<'t>, src: &str, lay: &JsLayout, rel: &str) -> Vec<Import<'t>> {
    let mut out = vec![];
    let mut c = root.walk();
    for s in root.named_children(&mut c).filter(|s| s.kind() == "import_statement") {
        let Some(sn) = s.child_by_field_name("source") else { continue };
        let source = string_value(sn, src);
        let mut names = vec![];
        let mut c2 = s.walk();
        for clause in s.named_children(&mut c2).filter(|n| n.kind() == "import_clause") {
            let mut c3 = clause.walk();
            for part in clause.named_children(&mut c3) {
                match part.kind() {
                    "identifier" => names.push((text(part, src).to_string(), "default".to_string())),
                    "namespace_import" => {
                        let mut c4 = part.walk();
                        if let Some(id) = part.named_children(&mut c4).find(|n| n.kind() == "identifier") {
                            names.push((text(id, src).to_string(), "*".to_string()));
                        }
                    }
                    "named_imports" => {
                        let mut c4 = part.walk();
                        for spec in part.named_children(&mut c4).filter(|n| n.kind() == "import_specifier") {
                            let Some(nm) = spec.child_by_field_name("name") else { continue };
                            let local = spec.child_by_field_name("alias").unwrap_or(nm);
                            names.push((text(local, src).to_string(), text(nm, src).to_string()));
                        }
                    }
                    _ => {}
                }
            }
        }
        out.push(Import { stmt: s, file: resolve_source(lay, rel, &source), source, names });
    }
    out
}

/// Whether a file's extension is one nodewise keeps: Rust, or JavaScript (kept in a JavaScript project).
pub fn kept_ext(path: &std::path::Path) -> bool {
    path.extension().is_some_and(|e| e == "rs") || is_code_file(path)
}

/// Whether a project keeps a file of a kept extension: JavaScript only in a JavaScript project.
pub fn keeps(project: &Project, path: &std::path::Path) -> bool {
    !is_code_file(path) || (is_js(project) && in_mods(project, path))
}

/// Whether a JavaScript file is one nodewise keeps: in a mod (a folder with `mod.json` above it) or in
/// the shared folder. Scripts and tools elsewhere in the project are outside nodewise.
pub fn in_mods(project: &Project, path: &std::path::Path) -> bool {
    let Ok(rel) = path.strip_prefix(&project.root) else { return false };
    let shared = project.rules.js.shared.clone().unwrap_or_else(|| "shared".to_string());
    if rel.starts_with(shared.trim_end_matches('/')) {
        return true;
    }
    let mut d = path.parent();
    while let Some(x) = d {
        if x == project.root {
            break;
        }
        if x.join("mod.json").is_file() {
            return true;
        }
        d = x.parent();
    }
    false
}

fn node_of(f: &JsFile, src: &str, it: &Item) -> Node {
    let start = it.whole.start_byte();
    let mut signature = if it.sig_end > start { one_line(&src[start..it.sig_end]) } else { String::new() };
    if signature.chars().count() > 160 {
        signature = signature.chars().take(160).collect::<String>() + "…";
    }
    let at = |n: Ts| (n.start_position().row + 1, n.start_position().column);
    Node {
        id: format!("{}::{}::{}", f.krate, f.module, it.name),
        name: it.name.clone(),
        kind: it.kind.clone(),
        krate: f.krate.clone(),
        module: f.module.clone(),
        file: f.rel.clone(),
        span: Span {
            start_line: it.from.1 + 1,
            end_line: it.whole.end_position().row + 1,
            start_byte: it.from.0,
            end_byte: it.whole.end_byte(),
        },
        body: Span {
            start_line: it.body.start_position().row + 1,
            end_line: it.body.end_position().row + 1,
            start_byte: it.body.start_byte(),
            end_byte: it.body.end_byte(),
        },
        name_at: it.name_node.map(at).unwrap_or_else(|| at(it.whole)),
        shape_fingerprint: hash(&signature),
        signature,
        params: it.params.clone(),
        returns: None,
        owner: it.owner.clone(),
        // A class: the class it extends (for a method, the trait slot stays empty).
        trait_impl: if it.kind != Kind::Method && !it.name.contains('.') {
            extends_of(it.whole, src)
        } else {
            None
        },
        public: it.public,
        fingerprint: hash(&one_line(text(it.body, src))),
        contract: None,
        members: it.members.clone(),
        doc: it.doc.clone(),
    }
}

/// The class a class statement extends (`class Cat extends Animal` → `Animal`), by its last name.
fn extends_of(whole: Ts, src: &str) -> Option<String> {
    let decl = if matches!(whole.kind(), "class_declaration" | "class") {
        whole
    } else {
        let mut c = whole.walk();
        let d = whole.named_children(&mut c).find(|n| matches!(n.kind(), "class_declaration" | "class"))?;
        d
    };
    let mut c = decl.walk();
    let h = decl.named_children(&mut c).find(|n| n.kind() == "class_heritage")?;
    let t = text(h, src).trim().trim_start_matches("extends").trim();
    let t = t.split(|c: char| c == '(' || c == '<' || c.is_whitespace()).next().unwrap_or(t);
    let base = t.rsplit('.').next().unwrap_or(t).trim();
    (!base.is_empty()).then(|| base.to_string())
}

/// The names a binding pattern binds (`a`, `{ b, c: d }`, `[e = 1, ...f]`).
fn pattern_names(p: Ts, src: &str, out: &mut BTreeSet<String>) {
    match p.kind() {
        "identifier" | "shorthand_property_identifier_pattern" => {
            out.insert(text(p, src).to_string());
        }
        "assignment_pattern" => {
            if let Some(l) = p.child_by_field_name("left") {
                pattern_names(l, src, out);
            }
        }
        "pair_pattern" => {
            if let Some(v) = p.child_by_field_name("value") {
                pattern_names(v, src, out);
            }
        }
        _ => {
            let mut c = p.walk();
            for ch in p.named_children(&mut c) {
                pattern_names(ch, src, out);
            }
        }
    }
}

/// The names code binds itself, anywhere inside `n` (parameters, variables, inner functions and
/// classes, catch and loop variables): a use of such a name there is no use of a top-level item.
fn bound_in(n: Ts, src: &str, out: &mut BTreeSet<String>) {
    let mut stack = vec![n];
    while let Some(x) = stack.pop() {
        let pattern = match x.kind() {
            "variable_declarator" => x.child_by_field_name("name"),
            "formal_parameters" => Some(x),
            "arrow_function" => x.child_by_field_name("parameter"),
            "catch_clause" => x.child_by_field_name("parameter"),
            "for_in_statement" => x.child_by_field_name("left"),
            "function_declaration" | "generator_function_declaration" | "class_declaration" => {
                x.child_by_field_name("name")
            }
            _ => None,
        };
        if let Some(p) = pattern {
            pattern_names(p, src, out);
        }
        let mut c = x.walk();
        stack.extend(x.named_children(&mut c));
    }
}

fn is_callee(x: Ts) -> bool {
    x.parent().is_some_and(|p| {
        (p.kind() == "call_expression" && p.child_by_field_name("function") == Some(x))
            || p.kind() == "new_expression"
    })
}

fn in_spec(x: Ts) -> bool {
    x.parent().is_some_and(|p| {
        matches!(p.kind(), "import_specifier" | "export_specifier" | "namespace_import" | "import_clause")
    })
}

/// What one file gives the others: its top-level names, its classes' methods, its default export.
#[derive(Default)]
struct FileNodes {
    top: BTreeMap<String, String>,
    methods: BTreeMap<String, BTreeMap<String, String>>,
    default: Option<String>,
}

fn links_of(
    it: &Item,
    src: &str,
    from: &str,
    top: &BTreeMap<String, String>,
    imports: &BTreeMap<String, Target>,
    files: &BTreeMap<String, FileNodes>,
    methods: Option<&BTreeMap<String, String>>,
) -> BTreeSet<Link> {
    let mut bound = BTreeSet::new();
    for s in &it.scan {
        bound_in(*s, src, &mut bound);
    }
    if let Some(n) = it.name_node {
        bound.remove(text(n, src));
    }
    let mut out = BTreeSet::new();
    let mut add = |to: &str, call: bool| {
        if to != from {
            out.insert(Link {
                from: from.to_string(),
                to: to.to_string(),
                kind: if call { LinkKind::Calls } else { LinkKind::Uses },
            });
        }
    };
    for s in &it.scan {
        let mut stack = vec![*s];
        while let Some(x) = stack.pop() {
            match x.kind() {
                "identifier" | "shorthand_property_identifier" => {
                    let name = text(x, src);
                    if !bound.contains(name) && !in_spec(x) && Some(x) != it.name_node {
                        if let Some(id) = top.get(name) {
                            add(id, is_callee(x));
                        } else if let Some(Target::Node(id)) = imports.get(name) {
                            add(id, is_callee(x));
                        }
                    }
                }
                "member_expression" => {
                    if let (Some(o), Some(p)) =
                        (x.child_by_field_name("object"), x.child_by_field_name("property"))
                    {
                        let prop = text(p, src);
                        if o.kind() == "this"
                            && let Some(id) = methods.and_then(|m| m.get(prop))
                        {
                            add(id, is_callee(x));
                        }
                        if o.kind() == "identifier"
                            && !bound.contains(text(o, src))
                            && let Some(Target::Ns(f)) = imports.get(text(o, src))
                            && let Some(id) = files.get(f).and_then(|fnodes| fnodes.top.get(prop))
                        {
                            add(id, is_callee(x));
                        }
                    }
                }
                _ => {}
            }
            let mut c = x.walk();
            stack.extend(x.named_children(&mut c));
        }
    }
    out
}

fn import_targets(
    lay: &JsLayout,
    root: Ts,
    src: &str,
    rel: &str,
    files: &BTreeMap<String, FileNodes>,
) -> BTreeMap<String, Target> {
    let mut out = BTreeMap::new();
    for im in imports_of(root, src, lay, rel) {
        for (local, name) in &im.names {
            let t = match &im.file {
                Some(f) if name == "*" => Target::Ns(f.clone()),
                Some(f) => {
                    let fnodes = files.get(f);
                    let id = if name == "default" {
                        fnodes.and_then(|x| x.default.clone())
                    } else {
                        fnodes.and_then(|x| x.top.get(name).cloned())
                    };
                    match id {
                        Some(id) => Target::Node(id),
                        None => Target::Ext,
                    }
                }
                None => Target::Ext,
            };
            out.insert(local.clone(), t);
        }
    }
    out
}

/// The database of a JavaScript project, read from its files: its nodes (functions, classes and
/// their methods, top-level constants) and their links (calls and uses, through imports too). A
/// copy of a shared module is no file of its own: imports of it lead to the shared file.
pub fn build(project: &Project) -> Result<Db> {
    let lay = layout(project);
    struct Parsed {
        f: JsFile,
        src: String,
        tree: tree_sitter::Tree,
    }
    let parsed: Vec<Parsed> = lay
        .files
        .iter()
        .filter_map(|f| {
            let src = std::fs::read_to_string(project.root.join(&f.rel)).ok()?;
            let tree = parse(&src)?;
            Some(Parsed { f: f.clone(), src, tree })
        })
        .collect();
    let mut db = Db { version: nodewise_core::db::DB_VERSION, ..Db::default() };
    let mut files: BTreeMap<String, FileNodes> = BTreeMap::new();
    for p in &parsed {
        let mut fnodes = FileNodes::default();
        for it in items(p.tree.root_node(), &p.src) {
            let n = node_of(&p.f, &p.src, &it);
            match &it.owner {
                Some(c) if it.kind == Kind::Method => {
                    let m = it.name.split_once('.').map(|x| x.1).unwrap_or(&it.name).to_string();
                    fnodes.methods.entry(c.clone()).or_default().insert(m, n.id.clone());
                }
                _ => {
                    fnodes.top.insert(it.name.clone(), n.id.clone());
                    if it.default {
                        fnodes.default = Some(n.id.clone());
                    }
                }
            }
            std::sync::Arc::make_mut(&mut db.nodes).push(n);
        }
        db.files.push(FileInfo {
            path: p.f.rel.clone(),
            krate: p.f.krate.clone(),
            module: p.f.module.clone(),
            hash: hash(&p.src),
            gives: String::new(),
        });
        files.insert(p.f.rel.clone(), fnodes);
    }
    // Copies: the same code in several files is one node, with its placements (its own file
    // first); callers in every mod link to it.
    let placed: Vec<Placed> = parsed.iter().flat_map(|p| placed_in(&p.f.rel, &p.src, &p.tree)).collect();
    let groups = shared_groups(project, &lay, &placed);
    let jsf: BTreeMap<&str, &JsFile> = parsed.iter().map(|p| (p.f.rel.as_str(), &p.f)).collect();
    let mut remap: BTreeMap<String, String> = BTreeMap::new();
    let mut primary: BTreeMap<String, String> = BTreeMap::new();
    for (id, g) in &groups {
        let first = &placed[g[0]];
        primary.insert(id.clone(), first.file.clone());
        for &i in g {
            if let Some(f) = jsf.get(placed[i].file.as_str()) {
                remap.insert(format!("{}::{}::{}", f.krate, f.module, placed[i].name), id.clone());
            }
        }
    }
    if !remap.is_empty() {
        let mut keep = vec![];
        let mut places: BTreeMap<String, Vec<(String, Span)>> = BTreeMap::new();
        for mut n in std::sync::Arc::unwrap_or_clone(std::mem::take(&mut db.nodes)) {
            let new = shared_id(&remap, &n.id);
            // A shared folder named `shared`: its node's own id is the shared id, still a placement.
            if new == n.id && !primary.contains_key(new.split('.').next().unwrap_or(&new)) {
                keep.push(n);
                continue;
            }
            let base = new.split('.').next().unwrap_or(&new).to_string();
            places.entry(new.clone()).or_default().push((n.file.clone(), n.span));
            if primary.get(&base) == Some(&n.file) {
                n.id = new;
                n.krate = "shared".into();
                keep.push(n);
            }
        }
        for (id, v) in places.iter_mut() {
            let base = id.split('.').next().unwrap_or(id).to_string();
            let own = primary.get(&base).cloned().unwrap_or_default();
            v.sort_by_key(|(f, _)| (*f != own, f.clone()));
        }
        db.nodes = std::sync::Arc::new(keep);
        db.placements = places;
        for fnodes in files.values_mut() {
            for v in fnodes.top.values_mut() {
                *v = shared_id(&remap, v);
            }
            for m in fnodes.methods.values_mut() {
                for v in m.values_mut() {
                    *v = shared_id(&remap, v);
                }
            }
            if let Some(d) = fnodes.default.as_mut() {
                *d = shared_id(&remap, d);
            }
        }
    }
    // A copy that no longer matches: said once, when it appears (then in `nodewise copies`).
    let old = load_record(project);
    let mut rec = old.clone();
    // A file the running change script wrote differs only until its other copies are written.
    let written: Vec<std::path::PathBuf> = crate::journal::written_now();
    for (key, msg) in differing(project, &lay, &placed, &groups) {
        let file = key.split('|').next().unwrap_or("");
        if written.iter().any(|w| w.ends_with(file)) {
            continue;
        }
        if rec.said.insert(key) {
            eprintln!("nodewise: {msg}");
        }
    }
    save_record(project, &old, &rec);
    let mut links = BTreeSet::new();
    for p in &parsed {
        let root = p.tree.root_node();
        let fnodes = &files[&p.f.rel];
        let imports = import_targets(&lay, root, &p.src, &p.f.rel, &files);
        for it in items(root, &p.src) {
            let from = format!("{}::{}::{}", p.f.krate, p.f.module, it.name);
            let methods =
                it.owner.as_ref().filter(|_| it.kind == Kind::Method).and_then(|c| fnodes.methods.get(c));
            links.extend(links_of(&it, &p.src, &from, &fnodes.top, &imports, &files, methods));
        }
    }
    // The TypeScript server's last answer (never waited for): exact links where it read the files
    // as they are now. A member call nothing resolved is an unknown link to every method of its name.
    let now_hashes: BTreeMap<String, String> =
        db.files.iter().map(|f| (f.path.clone(), f.hash.clone())).collect();
    let ans = crate::lsp::load(project, &crate::lsp::TYPESCRIPT);
    crate::lsp::refresh_later(project, &crate::lsp::TYPESCRIPT, ans.as_ref(), &now_hashes);
    let fresh = |rel: &str| {
        ans.as_ref().is_some_and(|a| a.hashes.get(rel).is_some() && a.hashes.get(rel) == now_hashes.get(rel))
    };
    let mut spans: BTreeMap<&str, Vec<(usize, usize, String, Option<usize>)>> = BTreeMap::new();
    let mut trees: BTreeMap<&str, &Parsed> = BTreeMap::new();
    let mut method_ids: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for p in &parsed {
        trees.insert(p.f.rel.as_str(), p);
        for it in items(p.tree.root_node(), &p.src) {
            let id = format!("{}::{}::{}", p.f.krate, p.f.module, it.name);
            if it.kind == Kind::Method {
                method_ids
                    .entry(it.name.rsplit('.').next().unwrap_or(&it.name).to_string())
                    .or_default()
                    .push(id.clone());
            }
            spans.entry(p.f.rel.as_str()).or_default().push((
                it.whole.start_byte(),
                it.whole.end_byte(),
                id,
                it.name_node.map(|n| n.start_byte()),
            ));
        }
    }
    let enclosing = |rel: &str, b: usize| -> Option<String> {
        spans.get(rel)?.iter().filter(|s| s.0 <= b && b < s.1).min_by_key(|s| s.1 - s.0).map(|s| s.2.clone())
    };
    let mut covered: BTreeSet<(String, usize)> = BTreeSet::new();
    let (mut exact_n, mut stale_files) = (0usize, BTreeSet::new());
    // Uses the server resolved into a file that changed since it answered: (use file, byte) → the
    // file it pointed into. They are linked below to that file's methods of the name.
    let mut lost: BTreeMap<(String, usize), String> = BTreeMap::new();
    if let Some(a) = &ans {
        for ((df, dbyte), uses) in &a.refs {
            if !fresh(df) {
                for (uf, ub) in uses {
                    lost.insert((uf.clone(), *ub), df.clone());
                }
                continue;
            }
            let Some(to) = spans
                .get(df.as_str())
                .and_then(|v| v.iter().find(|s| s.3 == Some(*dbyte)))
                .map(|s| s.2.clone())
            else {
                continue;
            };
            for (uf, ub) in uses {
                if !fresh(uf) {
                    continue;
                }
                covered.insert((uf.clone(), *ub));
                if let (Some(from), Some(p)) = (enclosing(uf, *ub), trees.get(uf.as_str())) {
                    let kind =
                        if called_at(p.tree.root_node(), *ub) { LinkKind::Calls } else { LinkKind::Uses };
                    if from != to && links.insert(Link { from, to: to.clone(), kind }) {
                        exact_n += 1;
                    }
                }
            }
        }
    }
    let mut unknown: BTreeSet<Link> = BTreeSet::new();
    for p in &parsed {
        let rel = p.f.rel.as_str();
        if !fresh(rel) {
            stale_files.insert(rel.to_string());
        }
        let imports = import_targets(&lay, p.tree.root_node(), &p.src, rel, &files);
        for prop in member_sites(p.tree.root_node(), &p.src) {
            let name = text(prop, &p.src);
            let Some(ids) = method_ids.get(name) else { continue };
            let b = prop.start_byte();
            let obj = prop.parent().and_then(|m| m.child_by_field_name("object"));
            let ns = obj.is_some_and(|o| {
                o.kind() == "identifier" && matches!(imports.get(text(o, &p.src)), Some(Target::Ns(_)))
            });
            let into = lost.get(&(rel.to_string(), b));
            let resolved = fresh(rel)
                && into.is_none()
                && ans.as_ref().is_some_and(|a| a.resolved.contains(&(rel.to_string(), b)));
            if ns || resolved || covered.contains(&(rel.to_string(), b)) {
                continue;
            }
            let Some(from) = enclosing(rel, b) else { continue };
            let kind = if called_at(p.tree.root_node(), b) { LinkKind::Calls } else { LinkKind::Uses };
            // Resolved into a file that changed since: that file's methods of the name, when it has one.
            let in_file: Vec<&String> = into
                .map(|f| {
                    ids.iter()
                        .filter(|id| spans.get(f.as_str()).is_some_and(|v| v.iter().any(|s| &s.2 == *id)))
                        .collect()
                })
                .unwrap_or_default();
            let targets: Vec<&String> = if in_file.is_empty() { ids.iter().collect() } else { in_file };
            for to in targets {
                if *to != from {
                    unknown.insert(Link { from: from.clone(), to: to.clone(), kind: kind.clone() });
                }
            }
        }
    }
    db.js = true;
    db.links_note = match &ans {
        None if !(crate::lsp::TYPESCRIPT.present)() => "links by scope and imports; the TypeScript server is being installed (in the background)".to_string(),
        None => "links by scope and imports; the TypeScript server has not answered yet (it runs in the background)".to_string(),
        Some(a) => {
            let age = a.age();
            let age = if age < 120 { format!("{age} s") } else if age < 7200 { format!("{} min", age / 60) } else { format!("{} h", age / 3600) };
            let mut s = format!("links: the TypeScript server ({}), its answer {age} old", a.server);
            if !stale_files.is_empty() {
                s.push_str(&format!("; {} file(s) changed since, their links by scope and imports until it answers again", stale_files.len()));
            }
            let _ = exact_n;
            s
        }
    };
    // Each mod's entry: its default-exported class with `init` and `render`, which the host calls.
    for (m, dir) in &lay.mods {
        let entry = std::fs::read_to_string(project.root.join(dir).join("mod.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|j| j["main"].as_str().map(str::to_string))
            .unwrap_or_else(|| "main.js".to_string());
        let _ = m;
        let Some(f) = files.get(&format!("{dir}/{entry}")) else { continue };
        if let Some(d) = &f.default {
            db.roots.push(d.clone());
            let cls = d.rsplit("::").next().unwrap_or(d);
            for k in ["init", "render"] {
                if let Some(id) = f.methods.get(cls).and_then(|ms| ms.get(k)) {
                    db.roots.push(id.clone());
                }
            }
        }
    }
    db.roots = db.roots.iter().map(|r| shared_id(&remap, r)).collect();
    let exact_pairs: BTreeSet<(String, String)> =
        links.iter().map(|l| (shared_id(&remap, &l.from), shared_id(&remap, &l.to))).collect();
    db.unknown_links = unknown
        .into_iter()
        .map(|mut l| {
            l.from = shared_id(&remap, &l.from);
            l.to = shared_id(&remap, &l.to);
            l
        })
        .filter(|l| l.from != l.to && !exact_pairs.contains(&(l.from.clone(), l.to.clone())))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let links: BTreeSet<Link> = links
        .into_iter()
        .map(|mut l: Link| {
            l.from = shared_id(&remap, &l.from);
            l.to = shared_id(&remap, &l.to);
            l
        })
        .filter(|l| l.from != l.to)
        .collect();
    db.name_links = std::sync::Arc::new(links.into_iter().collect());
    db.links = db.name_links.clone();
    Ok(db)
}

/// What the stored index depends on: each file's size and time, the mods' `mod.json`, the server's
/// answer, the record of shared nodes, and nodewise itself.
fn index_key(project: &Project, lay: &JsLayout) -> String {
    let stamp = |p: &std::path::Path| -> String {
        std::fs::metadata(p)
            .map(|m| format!("{}:{:?}", m.len(), m.modified().ok()))
            .unwrap_or_else(|_| "-".into())
    };
    let mut s = String::new();
    for f in &lay.files {
        s.push_str(&format!("{}={};", f.rel, stamp(&project.root.join(&f.rel))));
    }
    for d in lay.mods.values() {
        s.push_str(&format!("{d}={};", stamp(&project.root.join(d).join("mod.json"))));
    }
    let st = project.state_dir();
    s.push_str(&format!("ts={};rec={};", stamp(&st.join("ts-links.json")), stamp(&st.join("shared.json"))));
    if let Ok(me) = std::env::current_exe() {
        s.push_str(&format!("nodewise={}", stamp(&me)));
    }
    hash(&s)
}

/// The database of a JavaScript project: the stored one while nothing it was built from changed
/// (`.nodewise/js-index.json`), else built and stored.
pub fn build_stored(project: &Project) -> Result<Db> {
    let lay = layout(project);
    let path = project.state_dir().join("js-index.json");
    let key = index_key(project, &lay);
    if let Ok(t) = std::fs::read_to_string(&path)
        && let Some((k, body)) = t.split_once('\n')
        && k == key
        && let Ok(mut db) = serde_json::from_str::<Db>(body)
    {
        db.links_note = links_note_now(project, &db.links_note);
        // An answer older than the files: the server runs again (when it is not running already).
        if db.links_note.contains("changed since") || db.links_note.contains("not answered") {
            let now: BTreeMap<String, String> =
                db.files.iter().map(|f| (f.path.clone(), f.hash.clone())).collect();
            crate::lsp::refresh_later(
                project,
                &crate::lsp::TYPESCRIPT,
                crate::lsp::load(project, &crate::lsp::TYPESCRIPT).as_ref(),
                &now,
            );
        }
        return Ok(db);
    }
    let db = build(project)?;
    // Built from what is there now (building may write the record of shared nodes).
    let key = index_key(project, &layout(project));
    if !nodewise_core::db::read_only()
        && let Ok(body) = serde_json::to_string(&db)
    {
        let _ = std::fs::create_dir_all(project.state_dir());
        let _ = std::fs::write(&path, format!("{key}\n{body}"));
    }
    Ok(db)
}

/// The links note with the server answer's age as of now.
fn links_note_now(project: &Project, note: &str) -> String {
    let Some(a) = crate::lsp::load(project, &crate::lsp::TYPESCRIPT) else { return note.to_string() };
    let Some(i) = note.find("its answer ") else { return note.to_string() };
    let rest = &note[i + "its answer ".len()..];
    let Some(j) = rest.find(" old") else { return note.to_string() };
    let age = a.age();
    let age = if age < 120 {
        format!("{age} s")
    } else if age < 7200 {
        format!("{} min", age / 60)
    } else {
        format!("{} h", age / 3600)
    };
    format!("{}its answer {age}{}", &note[..i], &rest[j..])
}

/// A node's id once copies are one node: its own, its group's, or (a method) its class's group's.
fn shared_id(remap: &BTreeMap<String, String>, id: &str) -> String {
    if let Some(n) = remap.get(id) {
        return n.clone();
    }
    if let Some((head, last)) = id.rsplit_once("::")
        && let Some((cls, m)) = last.split_once('.')
        && let Some(n) = remap.get(&format!("{head}::{cls}"))
    {
        return format!("{n}.{m}");
    }
    id.to_string()
}

/// One top-level item as written in a file: what makes copies one node, and where to write.
#[derive(Clone, Debug)]
pub struct Placed {
    pub name: String,
    pub kind: Kind,
    pub file: String,
    /// The whole statement (with `export` and its doc comment).
    pub stmt: (usize, usize),
    /// The declaration itself, without `export`.
    pub code: (usize, usize),
    /// Its doc comment (empty: at the statement's start).
    pub doc: (usize, usize),
    pub code_text: String,
    pub doc_text: String,
    /// The code with its runs of white space made one.
    pub norm: String,
}

/// What nodewise keeps of the shared nodes between commands (`.nodewise/shared.json`, never committed): each
/// id with its name, the hash of its code as nodewise last wrote it, and the files that held it; and the
/// differences already said.
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, PartialEq)]
pub struct SharedRecord {
    pub ids: BTreeMap<String, SharedRec>,
    /// `file|name|hash` of each difference said.
    pub said: BTreeSet<String>,
}

/// One shared id in [`SharedRecord`].
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, PartialEq)]
pub struct SharedRec {
    pub name: String,
    pub kind: String,
    /// The hash of its code (white space made one) as nodewise last wrote it.
    pub hash: String,
    /// The files that held it, its own first.
    pub files: Vec<String>,
}

pub fn load_record(project: &Project) -> SharedRecord {
    std::fs::read_to_string(project.state_dir().join("shared.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_record(project: &Project, old: &SharedRecord, new: &SharedRecord) {
    if old != new && !nodewise_core::db::read_only() {
        let _ = std::fs::create_dir_all(project.state_dir());
        if let Ok(t) = serde_json::to_string(new) {
            let _ = std::fs::write(project.state_dir().join("shared.json"), t);
        }
    }
}

/// The tokens of code: words, single signs, and each string literal as one; `name` left out.
fn tokens<'a>(code: &'a str, name: &str) -> Vec<&'a str> {
    let b = code.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'"' || c == b'\'' || c == b'`' {
            let s = i;
            i += 1;
            while i < b.len() && b[i] != c {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            out.push(&code[s..i]);
        } else if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80 {
            let s = i;
            while i < b.len()
                && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$' || b[i] >= 0x80)
            {
                i += 1;
            }
            if &code[s..i] != name {
                out.push(&code[s..i]);
            }
        } else {
            out.push(&code[i..i + 1]);
            i += 1;
        }
    }
    out
}

/// Whether two items of the same name are copies that drifted apart. By their code (the name left
/// out), never by the name alone: each is at least 12 tokens and they share 75% of their tokens
/// in order (60% when they sit at the same path in their mods). One string constant with another
/// value is not a copy.
fn near_copy(a: &Placed, b: &Placed, same_path: bool) -> bool {
    let (ta, tb) = (tokens(&a.norm, &a.name), tokens(&b.norm, &b.name));
    if ta.len() < 12 || tb.len() < 12 {
        return false;
    }
    let mut row = vec![0u32; tb.len() + 1];
    for x in &ta {
        let mut prev = 0;
        for (j, y) in tb.iter().enumerate() {
            let keep = row[j + 1];
            row[j + 1] = if x == y { prev + 1 } else { row[j + 1].max(row[j]) };
            prev = keep;
        }
    }
    let ratio = 2.0 * row[tb.len()] as f64 / (ta.len() + tb.len()) as f64;
    ratio >= if same_path { 0.6 } else { 0.75 }
}

/// A file's path inside its mod (`lib/text.js`).
fn inner_path(lay: &JsLayout, rel: &str) -> String {
    match lay.mod_of(rel).and_then(|m| lay.mods.get(m)) {
        Some(d) => rel.strip_prefix(&format!("{d}/")).unwrap_or(rel).to_string(),
        None => rel.rsplit('/').next().unwrap_or(rel).to_string(),
    }
}

/// Items with the same name and the same code in several files, the shared folder's first.
fn identical_groups(lay: &JsLayout, placed: &[Placed]) -> Vec<Vec<usize>> {
    let mut by: BTreeMap<(String, String, String), Vec<usize>> = BTreeMap::new();
    for (i, p) in placed.iter().enumerate() {
        // Constants at any size (one identical in several mods is one node); code from 24 characters.
        if p.norm.len() >= 24 || (p.kind == Kind::Constant && !p.norm.is_empty()) {
            by.entry((p.name.clone(), format!("{:?}", p.kind), p.norm.clone())).or_default().push(i);
        }
    }
    let mut out = vec![];
    for (_, mut g) in by {
        let files: BTreeSet<&str> = g.iter().map(|&i| placed[i].file.as_str()).collect();
        if files.len() < 2 {
            continue;
        }
        g.sort_by_key(|&i| (!lay.is_shared(&placed[i].file), placed[i].file.clone()));
        out.push(g);
    }
    out
}

fn placed_in(rel: &str, src: &str, tree: &tree_sitter::Tree) -> Vec<Placed> {
    items(tree.root_node(), src)
        .into_iter()
        // Functions, constants and whole classes (a class identical in several files is one node).
        .filter(|it| it.owner.is_none() || it.owner.as_deref() == Some("class"))
        .map(|it| {
            let decl = if it.whole.kind() == "export_statement" {
                it.whole
                    .child_by_field_name("declaration")
                    .or_else(|| it.whole.child_by_field_name("value"))
                    .unwrap_or(it.whole)
            } else {
                it.whole
            };
            let doc = if it.from.0 < it.whole.start_byte() {
                (it.from.0, it.whole.start_byte())
            } else {
                (it.whole.start_byte(), it.whole.start_byte())
            };
            let code_text = src[decl.start_byte()..decl.end_byte()].to_string();
            Placed {
                name: it.name.clone(),
                kind: it.kind.clone(),
                file: rel.to_string(),
                stmt: (doc.0, it.whole.end_byte()),
                code: (decl.start_byte(), decl.end_byte()),
                doc,
                norm: code_text.split_whitespace().collect::<Vec<_>>().join(" "),
                doc_text: src[doc.0..doc.1].to_string(),
                code_text,
            }
        })
        .collect()
}

/// Every placed item of the project's files.
fn placed_all(project: &Project, lay: &JsLayout) -> Vec<Placed> {
    // Each file parsed once per content in a process: a change reads the copies before and after,
    // and only the files it wrote differ.
    static SEEN: std::sync::Mutex<BTreeMap<String, (String, Vec<Placed>)>> =
        std::sync::Mutex::new(BTreeMap::new());
    let mut out = vec![];
    for f in &lay.files {
        let Ok(src) = std::fs::read_to_string(project.root.join(&f.rel)) else { continue };
        let key = project.root.join(&f.rel).to_string_lossy().to_string();
        let h = hash(&src);
        if let Some((k, p)) = SEEN.lock().ok().and_then(|s| s.get(&key).cloned())
            && k == h
        {
            out.extend(p);
            continue;
        }
        let Some(tree) = parse(&src) else { continue };
        let p = placed_in(&f.rel, &src, &tree);
        if let Ok(mut s) = SEEN.lock() {
            s.insert(key, (h, p.clone()));
        }
        out.extend(p);
    }
    out
}

/// The shared nodes, each with its id and its placements (its own first). An id nodewise gave before
/// stays with the placements that still hold the code as nodewise last wrote it, even when a hand edit
/// leaves only one; the others are named apart. New groups of identical copies get new ids.
fn shared_groups(project: &Project, lay: &JsLayout, placed: &[Placed]) -> Vec<(String, Vec<usize>)> {
    let ident = identical_groups(lay, placed);
    let old = load_record(project);
    let mut rec = old.clone();
    let kind = |p: &Placed| format!("{:?}", p.kind);
    let order =
        |g: &mut Vec<usize>| g.sort_by_key(|&i| (!lay.is_shared(&placed[i].file), placed[i].file.clone()));
    let mut out: Vec<(String, Vec<usize>)> = vec![];
    let mut taken: BTreeSet<usize> = BTreeSet::new();
    for (id, r) in &old.ids {
        let held: Vec<usize> = (0..placed.len())
            .filter(|&i| {
                !taken.contains(&i)
                    && placed[i].name == r.name
                    && kind(&placed[i]) == r.kind
                    && r.files.contains(&placed[i].file)
            })
            .collect();
        if held.is_empty() {
            rec.ids.remove(id);
            continue;
        }
        let mut chosen: Vec<usize> =
            held.iter().copied().filter(|&i| hash(&placed[i].norm) == r.hash).collect();
        if chosen.is_empty() {
            // None holds it as nodewise last wrote it: the code most of them hold, else the first file's.
            let mut by: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
            for &i in &held {
                by.entry(placed[i].norm.as_str()).or_default().push(i);
            }
            let first_at = |v: &Vec<usize>| {
                v.iter()
                    .map(|&i| r.files.iter().position(|f| *f == placed[i].file).unwrap_or(usize::MAX))
                    .min()
                    .unwrap_or(usize::MAX)
            };
            chosen = by
                .into_values()
                .max_by_key(|v| (v.len(), std::cmp::Reverse(first_at(v))))
                .unwrap_or_default();
        }
        if let Some(g) = ident.iter().find(|g| g.contains(&chosen[0])) {
            for &i in g {
                if !chosen.contains(&i) && !taken.contains(&i) {
                    chosen.push(i);
                }
            }
        }
        order(&mut chosen);
        taken.extend(chosen.iter().copied());
        out.push((id.clone(), chosen));
    }
    for g in ident {
        if g.iter().any(|i| taken.contains(i)) {
            continue;
        }
        let first = &placed[g[0]];
        let module =
            lay.files.iter().find(|f| f.rel == first.file).map(|f| f.module.clone()).unwrap_or_default();
        let mut id = format!("shared::{module}::{}", first.name);
        let mut k = 2;
        while out.iter().any(|(x, _)| *x == id) {
            id = format!("shared::{module}::{}~{k}", first.name);
            k += 1;
        }
        taken.extend(g.iter().copied());
        out.push((id, g));
    }
    for (id, g) in &out {
        let p = &placed[g[0]];
        let e = rec.ids.entry(id.clone()).or_insert_with(|| SharedRec {
            name: p.name.clone(),
            kind: kind(p),
            hash: hash(&p.norm),
            files: vec![],
        });
        if g.len() >= 2 {
            e.hash = hash(&p.norm);
        }
        for &i in g {
            if !e.files.contains(&placed[i].file) {
                e.files.push(placed[i].file.clone());
            }
        }
        let name = e.name.clone();
        e.files.retain(|f| placed.iter().any(|q| q.file == *f && q.name == name));
    }
    save_record(project, &old, &rec);
    out
}

/// Items that were placements of a shared node, or are near copies of it, but no longer hold its
/// code: (`file|name|hash`, what to say).
fn differing(
    project: &Project,
    lay: &JsLayout,
    placed: &[Placed],
    groups: &[(String, Vec<usize>)],
) -> Vec<(String, String)> {
    let rec = load_record(project);
    let mut out = vec![];
    for (id, g) in groups {
        let first = &placed[g[0]];
        let files: BTreeSet<&str> = g.iter().map(|&i| placed[i].file.as_str()).collect();
        let was = |f: &str| rec.ids.get(id).is_some_and(|r| r.files.iter().any(|x| x == f));
        for p in placed
            .iter()
            .filter(|p| p.name == first.name && p.kind == first.kind && !files.contains(p.file.as_str()))
        {
            if was(&p.file) || near_copy(first, p, inner_path(lay, &first.file) == inner_path(lay, &p.file)) {
                out.push((
                    format!("{}|{}|{}", p.file, p.name, hash(&p.norm)),
                    format!(
                        "{}: `{}` differs from {id} ({}); `nodewise copies {}` shows the diff, nodewise.copies_join(\"{}\", \"<the file whose code wins>\") makes them one, a rename keeps two",
                        p.file,
                        p.name,
                        files.iter().take(3).cloned().collect::<Vec<_>>().join(", "),
                        p.name,
                        p.name
                    ),
                ));
            }
        }
    }
    out
}

/// The shared nodes before a change: what `spread` compares with after it.
pub struct Snap {
    groups: Vec<(String, Vec<Placed>)>,
    /// Placements nothing in their mod used before the change.
    unused: BTreeSet<(String, String)>,
}

pub fn snapshot(project: &Project) -> Snap {
    let lay = layout(project);
    let placed = crate::timing::part("copies parse", || placed_all(project, &lay));
    let groups = crate::timing::part("copies group", || shared_groups(project, &lay, &placed))
        .into_iter()
        .map(|(id, g)| (id, g.into_iter().map(|i| placed[i].clone()).collect()))
        .collect();
    // The placements used in their mod when the script began: judged against the end of the
    // script, once (one added by the script, or unused before, is never taken out).
    if SCRIPT_UNUSED.lock().is_ok_and(|u| u.is_none()) {
        let unused = crate::timing::part("copies unused", || unused_placements(project, &lay, &placed));
        let snap_groups: &Vec<(String, Vec<Placed>)> = &groups;
        let used: BTreeSet<(String, String)> = snap_groups
            .iter()
            .flat_map(|(_, g)| g.iter())
            .filter(|p| lay.mod_of(&p.file).is_some())
            .map(|p| (p.file.clone(), p.name.clone()))
            .filter(|u| !unused.contains(u))
            .collect();
        if let Ok(mut u) = SCRIPT_UNUSED.lock() {
            *u = Some(used);
        }
    }
    Snap { groups, unused: BTreeSet::new() }
}

/// The placements their mod used when the script began (set by its first change).
static SCRIPT_UNUSED: std::sync::Mutex<Option<BTreeSet<(String, String)>>> = std::sync::Mutex::new(None);

/// At the end of a script: the placements it left unused in their mods (said, taken out only when
/// asked), judged once against its start, never between its operations.
pub fn unused_at_end(project: &Project) -> Result<Vec<String>> {
    let Some(used_before) = SCRIPT_UNUSED.lock().ok().and_then(|mut u| u.take()) else { return Ok(vec![]) };
    let lay = layout(project);
    let after = placed_all(project, &lay);
    let now = crate::timing::part("copies unused", || unused_placements(project, &lay, &after));
    let wanted: BTreeSet<(String, String)> = now.intersection(&used_before).cloned().collect();
    if wanted.is_empty() {
        return Ok(vec![]);
    }
    // The change removed a mod's last use: the placement goes in the same change (and what only
    // it used there); one that was unused before the script stays.
    let (mut lines, names) = crate::timing::part("copies unused", || {
        take_out_unused(project, wanted, &|u| used_before.contains(u), "its last use there went")
    })?;
    lines.extend(used_nowhere(project, &names));
    Ok(lines)
}

/// A script begins: nothing judged yet (a long-lived server runs many scripts).
pub fn script_begin() {
    if let Ok(mut u) = SCRIPT_UNUSED.lock() {
        *u = None;
    }
}

/// After a change: a shared node the change wrote in some of its placements is written the same in
/// the others that still hold the old code (a removal takes them all). A placement that already
/// differed is never written. Then a mod that imports a shared node from a file without it gets it
/// written there. Returns the files written and what was done.
pub fn spread(project: &Project, snap: &Snap, op: &str) -> Result<(Vec<String>, Vec<String>)> {
    let lay = layout(project);
    let now = placed_all(project, &lay);
    let at: BTreeMap<(&str, &str), &Placed> =
        now.iter().map(|p| ((p.file.as_str(), p.name.as_str()), p)).collect();
    let mut ed = Edits::default();
    let mut notes = vec![];
    let mut written: Vec<(String, String)> = vec![];
    for (id, g) in &snap.groups {
        let state: Vec<Option<&Placed>> =
            g.iter().map(|p| at.get(&(p.file.as_str(), p.name.as_str())).copied()).collect();
        let same =
            |i: usize| state[i].is_some_and(|n| n.code_text == g[i].code_text && n.doc_text == g[i].doc_text);
        let changed: Vec<usize> = (0..g.len()).filter(|&i| !same(i)).collect();
        let kept: Vec<usize> = (0..g.len()).filter(|&i| same(i)).collect();
        // What nodewise wrote is the node's code from now on (a hand edit later is told from it).
        if let Some(n) = changed.first().and_then(|&i| state[i])
            && changed.iter().all(|&i| state[i].is_some_and(|m| m.norm == n.norm))
        {
            written.push((id.clone(), hash(&n.norm)));
        }
        if changed.is_empty() || kept.is_empty() {
            continue;
        }
        let name = &g[0].name;
        if changed.iter().all(|&i| state[i].is_none()) {
            if op == "node_remove" {
                for &i in &kept {
                    let n = state[i].unwrap();
                    let src = read(project, &n.file)?;
                    let (s, e) = whole_lines(&src, n.stmt.0, n.stmt.1);
                    ed.put(&n.file, s, e, "");
                }
                notes.push(format!("`{name}` taken out of its {} other placements too", kept.len()));
            }
            continue;
        }
        if changed.iter().any(|&i| state[i].is_none()) {
            notes.push(format!(
                "`{name}`: some placements were changed and some taken out; the others are left as they were"
            ));
            continue;
        }
        let first = state[changed[0]].unwrap();
        if changed.iter().any(|&i| {
            state[i].is_some_and(|n| n.code_text != first.code_text || n.doc_text != first.doc_text)
        }) {
            notes.push(format!(
                "`{name}`: its placements were changed in different ways; nothing was copied between them"
            ));
            continue;
        }
        for &i in &kept {
            let n = state[i].unwrap();
            if n.code_text != first.code_text {
                ed.put(&n.file, n.code.0, n.code.1, first.code_text.clone());
            }
            if n.doc_text != first.doc_text {
                ed.put(&n.file, n.doc.0, n.doc.1, first.doc_text.clone());
            }
        }
        notes.push(format!("`{name}` written the same in its {} other placements", kept.len()));
    }
    let mut files = ed.apply(project, "the copies")?;
    if !written.is_empty() {
        let old = load_record(project);
        let mut rec = old.clone();
        for (id, h) in written {
            if let Some(r) = rec.ids.get_mut(&id) {
                r.hash = h;
            }
        }
        save_record(project, &old, &rec);
    }
    let (more, said) = crate::timing::part("copies bring", || bring_shared(project, &lay))?;
    for f in more {
        if !files.contains(&f) {
            files.push(f);
        }
    }
    notes.extend(said);
    let _ = &snap.unused;
    Ok((files, notes))
}

/// A file a relative import names, from the importing file (whether it is there or not).
fn joined(from_rel: &str, source: &str) -> String {
    let dir = from_rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let mut parts: Vec<&str> = if dir.is_empty() { vec![] } else { dir.split('/').collect() };
    for seg in source.split('/') {
        match seg {
            "." | "" => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    let rel = parts.join("/");
    if rel.ends_with(".js") || rel.ends_with(".mjs") { rel } else { format!("{rel}.js") }
}

/// A mod file that imports a shared node from a file of its mod that lacks it: the node is written
/// there (made if needed), with the items of its own file it uses.
fn bring_shared(project: &Project, lay: &JsLayout) -> Result<(Vec<String>, Vec<String>)> {
    let placed = placed_all(project, lay);
    let groups = shared_groups(project, lay, &placed);
    let shared: BTreeMap<&str, &Placed> =
        groups.iter().map(|(_, g)| (placed[g[0]].name.as_str(), &placed[g[0]])).collect();
    let mut add: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut notes = vec![];
    for f in lay.files.iter().filter(|f| lay.mod_of(&f.rel).is_some()) {
        let Ok(src) = read(project, &f.rel) else { continue };
        let Some(tree) = parse(&src) else { continue };
        for im in imports_of(tree.root_node(), &src, lay, &f.rel) {
            if !im.source.starts_with('.') {
                continue;
            }
            let target = joined(&f.rel, &im.source);
            let has: BTreeSet<String> =
                placed.iter().filter(|p| p.file == target).map(|p| p.name.clone()).collect();
            for (_, imported) in &im.names {
                let Some(s) = shared.get(imported.as_str()) else { continue };
                if has.contains(imported) || add.get(&target).is_some_and(|v| v.contains(imported)) {
                    continue;
                }
                // The node, then the items of its file it uses that the target lacks.
                let mut want = vec![imported.clone()];
                let mut i = 0;
                while i < want.len() {
                    if let Some(p) = placed.iter().find(|p| p.file == s.file && p.name == want[i]) {
                        for w in idents_in(&p.code_text) {
                            if w != p.name
                                && !want.contains(&w)
                                && !has.contains(&w)
                                && placed.iter().any(|q| q.file == s.file && q.name == w)
                            {
                                want.push(w);
                            }
                        }
                    }
                    i += 1;
                }
                notes.push(format!(
                    "{target}: `{}` written in (the shared node, as {} holds it){}",
                    want[0],
                    s.file,
                    if want.len() > 1 { format!(", with {}", want[1..].join(", ")) } else { String::new() }
                ));
                add.entry(target.clone()).or_default().extend(want);
            }
        }
    }
    let mut files = vec![];
    for (target, names) in add {
        let src_file = shared.get(names[0].as_str()).map(|p| p.file.clone()).unwrap_or_default();
        let ssrc = read(project, &src_file)?;
        let mut text = String::new();
        for (k, n) in names.iter().enumerate() {
            if let Some(p) = placed.iter().find(|p| p.file == src_file && &p.name == n) {
                // What the mod imports is exported there, even when its source keeps it private.
                let head = &ssrc[p.stmt.0..p.code.0];
                text.push_str(head);
                if k == 0 && !head.contains("export") {
                    text.push_str("export ");
                }
                text.push_str(&ssrc[p.code.0..p.stmt.1]);
                text.push_str("\n\n");
            }
        }
        let old = std::fs::read_to_string(project.root.join(&target)).unwrap_or_default();
        let new = if old.trim().is_empty() {
            text.trim_end().to_string() + "\n"
        } else {
            format!("{}\n\n{}", old.trim_end(), text.trim_end()) + "\n"
        };
        write_file(project, &target, &new, "the shared node")?;
        files.push(target);
    }
    Ok((files, notes))
}

/// The variants of a name several files hold, each with its files and, against the code as nodewise last
/// wrote it (else the most held), a line diff (`nodewise copies <name>`). With no name: every copy that
/// differs from its shared node.
pub fn copies_text(project: &Project, name: Option<&str>) -> Result<String> {
    let lay = layout(project);
    let placed = placed_all(project, &lay);
    let Some(name) = name else {
        let groups = shared_groups(project, &lay, &placed);
        let notes = differing(project, &lay, &placed, &groups);
        if notes.is_empty() {
            return Ok("every copy holds its shared node's code\n".into());
        }
        return Ok(notes.into_iter().map(|(_, m)| m + "\n").collect());
    };
    let rec = load_record(project);
    let written: BTreeSet<&str> =
        rec.ids.values().filter(|r| r.name == name).map(|r| r.hash.as_str()).collect();
    let mut variants: Vec<(String, Vec<&Placed>)> = vec![];
    for p in placed.iter().filter(|p| p.name == name) {
        match variants.iter_mut().find(|(n, _)| *n == p.norm) {
            Some((_, v)) => v.push(p),
            None => variants.push((p.norm.clone(), vec![p])),
        }
    }
    if variants.is_empty() {
        bail!("no file holds a top-level `{name}`");
    }
    variants.sort_by_key(|(n, v)| (!written.contains(hash(n).as_str()), std::cmp::Reverse(v.len())));
    let mut out = String::new();
    let first = variants[0].1[0];
    // Only copies of it: other code of the same name is no copy, and is named apart.
    let (variants, others): (Vec<_>, Vec<_>) = variants.into_iter().enumerate().partition(|(i, (_, v))| {
        *i == 0 || near_copy(first, v[0], inner_path(&lay, &first.file) == inner_path(&lay, &v[0].file))
    });
    let variants: Vec<(String, Vec<&Placed>)> = variants.into_iter().map(|(_, v)| v).collect();
    let others: Vec<&str> = others.iter().flat_map(|(_, (_, v))| v.iter().map(|p| p.file.as_str())).collect();
    let head = if written.contains(hash(&variants[0].0).as_str()) {
        "as nodewise last wrote it:"
    } else {
        "the most held:"
    };
    for (i, (_, v)) in variants.iter().enumerate() {
        let files: Vec<&str> = v.iter().map(|p| p.file.as_str()).collect();
        out.push_str(&format!(
            "{} `{name}` in {} file{}: {}\n",
            if i == 0 { head } else { "differs:" },
            files.len(),
            if files.len() == 1 { "" } else { "s" },
            files.join(", ")
        ));
        if i > 0 {
            for l in crate::view::diff(
                &format!("{}{}", first.doc_text, first.code_text),
                &format!("{}{}", v[0].doc_text, v[0].code_text),
            ) {
                if l.mark != " " {
                    out.push_str(&format!("  {} {}\n", l.mark, l.text));
                }
            }
        }
    }
    if variants.len() > 1 {
        out.push_str(&format!("make them one: nodewise.copies_join(\"{name}\", \"<the file whose code wins>\"); keep them apart: rename one\n"));
    }
    if !others.is_empty() {
        out.push_str(&format!("not copies (other code of the same name): {}\n", others.join(", ")));
    }
    Ok(out)
}

/// Makes the copies of `name` one again: the code and doc of `winner`'s copy written into every other
/// file holding a top-level `name` of the same kind (in a file of the same path inside its mod, or
/// with mostly the same code).
fn copies_join(project: &Project, name: &str, winner: &str) -> Result<crate::edit::Change> {
    let lay = layout(project);
    let placed = placed_all(project, &lay);
    let w = placed
        .iter()
        .find(|p| p.name == name && p.file == winner)
        .ok_or_else(|| anyhow!("{winner} holds no top-level `{name}`"))?;
    let rec = load_record(project);
    let was = |f: &str| {
        rec.ids
            .values()
            .any(|r| r.name == name && r.files.iter().any(|x| x == f) && r.files.iter().any(|x| *x == w.file))
    };
    let mut ed = Edits::default();
    let mut n = 0;
    for p in placed.iter().filter(|p| {
        p.name == name
            && p.kind == w.kind
            && p.file != w.file
            && (p.norm != w.norm || p.doc_text != w.doc_text)
    }) {
        if !(was(&p.file)
            || p.norm == w.norm
            || near_copy(w, p, inner_path(&lay, &p.file) == inner_path(&lay, &w.file)))
        {
            continue;
        }
        ed.put(&p.file, p.code.0, p.code.1, w.code_text.clone());
        if p.doc_text != w.doc_text {
            ed.put(&p.file, p.doc.0, p.doc.1, w.doc_text.clone());
        }
        n += 1;
    }
    if n == 0 {
        bail!("every copy of `{name}` is already the same as {winner}'s");
    }
    let files = ed.apply(project, "the copies")?;
    Ok(crate::edit::Change {
        op: "copies_join".into(),
        node: name.to_string(),
        files,
        note: format!("`{name}`: {n} copies made the same as {winner}'s; they are one node again"),
    })
}

/// Takes several placements out of one file in one write (from its end, so offsets hold), then the
/// imports only they named.
fn take_out_placements(project: &Project, lay: &JsLayout, file: &str, ps: &[&Placed]) -> Result<Vec<String>> {
    let mut src = read(project, file)?;
    let gone: BTreeSet<String> = ps.iter().map(|p| p.name.clone()).collect();
    let mut ps: Vec<&&Placed> = ps.iter().collect();
    ps.sort_by(|a, b| b.stmt.0.cmp(&a.stmt.0));
    let mut names: BTreeSet<String> = BTreeSet::new();
    for p in ps {
        let (mut s, e) = whole_lines(&src, p.stmt.0, p.stmt.1);
        if src[e..].trim().is_empty() {
            while s > 0 && src[..s].ends_with("\n\n") {
                s -= 1;
            }
        }
        src.replace_range(s..e, "");
        names.extend(idents_in(&p.code_text));
    }
    // Export lists named them too.
    let src = drop_from_exports(&src, &gone);
    let len = read(project, file)?.len();
    let mut ed = Edits::default();
    ed.put(file, 0, len, &src);
    let files = ed.apply(project, "the placements")?;
    drop_unused_imports(project, lay, file, &names)?;
    Ok(files)
}

/// A file's `export { ... }` lists without the names in `gone` (a list left empty goes).
fn drop_from_exports(src: &str, gone: &BTreeSet<String>) -> String {
    let Some(tree) = parse(src) else { return src.to_string() };
    let root = tree.root_node();
    let mut cuts: Vec<(usize, usize, String)> = vec![];
    let mut c = root.walk();
    for s in root
        .named_children(&mut c)
        .filter(|s| s.kind() == "export_statement" && s.child_by_field_name("declaration").is_none())
    {
        let specs = descendants(s, "export_specifier");
        if specs.is_empty() || s.child_by_field_name("source").is_some() {
            continue;
        }
        let keep: Vec<&str> = specs
            .iter()
            .filter(|sp| !sp.child_by_field_name("name").is_some_and(|nm| gone.contains(text(nm, src))))
            .map(|sp| text(*sp, src))
            .collect();
        if keep.len() < specs.len() {
            if keep.is_empty() {
                let (a, b) = whole_lines(src, s.start_byte(), s.end_byte());
                cuts.push((a, b, String::new()));
            } else {
                cuts.push((s.start_byte(), s.end_byte(), format!("export {{ {} }};", keep.join(", "))));
            }
        }
    }
    let mut out = src.to_string();
    cuts.sort_by(|a, b| b.0.cmp(&a.0));
    for (a, b, t) in cuts {
        out.replace_range(a..b, &t);
    }
    out
}

/// Takes out the placements in `wanted` (file, name), one at a time (offsets move), then any that
/// were left unused by those (what only they used), as long as `more` says so. Says each in a line.
fn take_out_unused(
    project: &Project,
    mut wanted: BTreeSet<(String, String)>,
    more: &dyn Fn(&(String, String)) -> bool,
    why: &str,
) -> Result<(Vec<String>, BTreeSet<String>)> {
    let lay = layout(project);
    let mut lines = vec![];
    let mut names = BTreeSet::new();
    let mut done: BTreeSet<(String, String)> = BTreeSet::new();
    // In rounds: every placement wanted, file by file in one write each; then what those left
    // unused (what only they used), judged once per round.
    for _ in 0..20 {
        if wanted.is_empty() {
            break;
        }
        let placed = placed_all(project, &lay);
        let mut by_file: BTreeMap<String, Vec<&Placed>> = BTreeMap::new();
        for w in &wanted {
            if let Some(p) = placed.iter().find(|p| p.file == w.0 && p.name == w.1) {
                by_file.entry(p.file.clone()).or_default().push(p);
            }
        }
        for (file, ps) in &by_file {
            take_out_placements(project, &lay, file, ps)?;
            let m = lay.mod_of(file).unwrap_or("?").to_string();
            for p in ps {
                lines.push(format!("`{}` no longer placed in mod {m}: {why} ({file})", p.name));
                names.insert(p.name.clone());
            }
        }
        done.extend(std::mem::take(&mut wanted));
        let after = placed_all(project, &lay);
        wanted = unused_placements(project, &lay, &after)
            .into_iter()
            .filter(|u| !done.contains(u) && more(u))
            .collect();
    }
    Ok((lines, names))
}

/// A node none of whose placements lies in a mod any more (only in the shared folder): nobody uses
/// it anywhere; said with the operation that removes it.
fn used_nowhere(project: &Project, names: &BTreeSet<String>) -> Vec<String> {
    let lay = layout(project);
    let placed = placed_all(project, &lay);
    let groups = shared_groups(project, &lay, &placed);
    names
        .iter()
        .filter(|n| !placed.iter().any(|p| &p.name == *n && lay.mod_of(&p.file).is_some()))
        .filter_map(|n| {
            let i = placed.iter().position(|p| &p.name == n)?;
            let id =
                groups.iter().find(|(_, g)| g.contains(&i)).map(|(id, _)| id.clone()).unwrap_or_else(|| {
                    let module = lay
                        .files
                        .iter()
                        .find(|f| f.rel == placed[i].file)
                        .map(|f| f.module.clone())
                        .unwrap_or_default();
                    format!("{module}::{n}")
                });
            Some(format!("`{n}` is used nowhere now: `== node_remove {id}` removes it as a node"))
        })
        .collect()
}

/// `placements_from_use <node|all>`: sets a shared node's placements from its uses: each mod that
/// holds it without using it loses it (with what only it used there). The way to clear placements
/// that were unused before any change.
fn placements_from_use(project: &Project, target: &str) -> Result<crate::edit::Change> {
    let lay = layout(project);
    let placed = placed_all(project, &lay);
    let bare = target.rsplit("::").next().unwrap_or(target).to_string();
    let all = target == "all";
    let unused = unused_placements(project, &lay, &placed);
    let wanted: BTreeSet<(String, String)> =
        unused.iter().filter(|(_, n)| all || *n == bare).cloned().collect();
    if !all && !placed.iter().any(|p| p.name == bare) {
        bail!("no shared node `{target}` (`nodewise copies` lists the shared nodes)");
    }
    if wanted.is_empty() {
        let note = if all {
            "every placement is used in its mod: nothing to take out".to_string()
        } else {
            format!("`{bare}` is used in every mod that holds it: nothing to take out")
        };
        return Ok(crate::edit::Change {
            op: "placements_from_use".into(),
            node: target.to_string(),
            files: vec![],
            note,
        });
    }
    let (lines, names) = take_out_unused(
        project,
        wanted,
        &|u| all || u.1 == bare || !unused.contains(u),
        "nothing there used it",
    )?;
    let mut note = lines.join("\n");
    for l in used_nowhere(project, &names) {
        note.push('\n');
        note.push_str(&l);
    }
    let files: Vec<String> = lines
        .iter()
        .filter_map(|l| l.rsplit_once('(').map(|(_, f)| f.trim_end_matches(')').to_string()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(crate::edit::Change { op: "placements_from_use".into(), node: target.to_string(), files, note })
}

/// For `nodewise unused`: placements in a mod that nothing there uses.
pub fn unused_placements_text(project: &Project) -> String {
    let lay = layout(project);
    let placed = placed_all(project, &lay);
    let u = unused_placements(project, &lay, &placed);
    if u.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "placements not used in their mod ({}; `== placements_from_use <node>` or `all` takes them out):\n",
        u.len()
    );
    for (f, n) in &u {
        out.push_str(&format!("  `{n}` placed in {}, not used there ({f})\n", lay.mod_of(f).unwrap_or("?")));
    }
    out
}

/// Placements of shared nodes that nothing in their mod uses: no other file of the mod imports the
/// name from that file, and no other item of the file names it.
fn unused_placements(project: &Project, lay: &JsLayout, placed: &[Placed]) -> BTreeSet<(String, String)> {
    let groups = shared_groups(project, lay, placed);
    let mut imported: BTreeSet<(String, String)> = BTreeSet::new();
    // A mod's entry (its default export) is used by the app that loads it.
    let mut entries: BTreeSet<(String, String)> = BTreeSet::new();
    for f in &lay.files {
        let Ok(src) = read(project, &f.rel) else { continue };
        for p in placed.iter().filter(|p| p.file == f.rel) {
            if src.get(p.stmt.0..p.stmt.1).is_some_and(|s| s.contains("export default")) {
                entries.insert((p.file.clone(), p.name.clone()));
            }
        }
        let Some(tree) = parse(&src) else { continue };
        for im in imports_of(tree.root_node(), &src, lay, &f.rel) {
            if let Some(t) = &im.file {
                for (_, name) in &im.names {
                    imported.insert((t.clone(), name.clone()));
                }
            }
        }
    }
    // The names each file's items use, worked out once (not once per placement).
    let mut uses: BTreeMap<&str, Vec<(&str, BTreeSet<String>)>> = BTreeMap::new();
    for q in placed {
        uses.entry(q.file.as_str())
            .or_default()
            .push((q.name.as_str(), idents_in(&q.code_text).into_iter().collect()));
    }
    let mut out = BTreeSet::new();
    for (_, g) in &groups {
        for &i in g {
            let p = &placed[i];
            if lay.mod_of(&p.file).is_none()
                || entries.contains(&(p.file.clone(), p.name.clone()))
                || imported.contains(&(p.file.clone(), p.name.clone()))
                || imported.contains(&(p.file.clone(), "*".to_string()))
            {
                continue;
            }
            let inside = uses
                .get(p.file.as_str())
                .is_some_and(|v| v.iter().any(|(n, ids)| *n != p.name && ids.contains(&p.name)));
            if !inside {
                out.insert((p.file.clone(), p.name.clone()));
            }
        }
    }
    out
}

/// Edits of files: byte ranges replaced, applied from the end of each file, each file checked
/// to parse and written through the script's journal.
#[derive(Default)]
struct Edits(BTreeMap<String, Vec<(usize, usize, String)>>);

impl Edits {
    fn put(&mut self, rel: &str, s: usize, e: usize, t: impl Into<String>) {
        self.0.entry(rel.to_string()).or_default().push((s, e, t.into()));
    }

    fn apply(self, project: &Project, what: &str) -> Result<Vec<String>> {
        let mut files = vec![];
        for (rel, mut es) in self.0 {
            let mut out = std::fs::read_to_string(project.root.join(&rel)).unwrap_or_default();
            es.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
            es.dedup();
            let mut last = usize::MAX;
            for (s, e, t) in es {
                if e > last {
                    bail!("{what}: two changes overlap in {rel}");
                }
                out.replace_range(s..e, &t);
                last = s;
            }
            write_file(project, &rel, &out, what)?;
            files.push(rel);
        }
        Ok(files)
    }
}

fn write_file(project: &Project, rel: &str, text: &str, what: &str) -> Result<()> {
    if let Some(dir) = project.root.join(rel).parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::edit::write_checked(project, rel, text, what, 0)
}

/// The file of a JavaScript module named `<mod>::<file>` or `<shared folder>::<file>`, in a
/// JavaScript project (a module made earlier in the same script too).
pub fn module_file(project: &Project, name: &str) -> Option<String> {
    if !is_js(project) {
        return None;
    }
    layout(project).file_of(name.trim()).map(|f| f.rel.clone())
}

/// `doc_set` for JavaScript: a module's header comment (the `//` lines it starts with), or the
/// `//` lines right above a node; an empty text takes them out.
fn doc_set(project: &Project, db: &Db, target: &str, doc: &str) -> Result<crate::edit::Change> {
    // Text given as a comment already (`// …`) is taken without its marks.
    let bare = |l: &str| -> String {
        let t = l.trim_start();
        match t.strip_prefix("//") {
            Some(r) => r.strip_prefix(' ').unwrap_or(r).trim_end().to_string(),
            None => l.trim_end().to_string(),
        }
    };
    let lines: Vec<String> = doc
        .trim()
        .lines()
        .map(bare)
        .map(|l| if l.trim().is_empty() { "//".to_string() } else { format!("// {l}") })
        .collect();
    let block = if lines.is_empty() { String::new() } else { format!("{}\n", lines.join("\n")) };
    let comment_run = |src: &str, from: usize| -> usize {
        // The end of the `//` lines starting at `from`.
        let mut at = from;
        while at < src.len() {
            let end = src[at..].find('\n').map_or(src.len(), |i| at + i + 1);
            if !src[at..end].trim_start().starts_with("//") {
                break;
            }
            at = end;
        }
        at
    };
    if let Some(rel) = module_file(project, target) {
        let src = read(project, &rel)?;
        let end = comment_run(&src, 0);
        let rest = &src[end..];
        let text = match (end > 0, block.is_empty()) {
            (_, true) => rest.trim_start_matches('\n').to_string(),
            (true, false) => format!("{block}{rest}"),
            (false, false) => format!("{block}\n{rest}"),
        };
        write_file(project, &rel, &text, "doc_set")?;
        return Ok(crate::edit::Change {
            op: "doc_set".into(),
            node: target.to_string(),
            files: vec![rel.clone()],
            note: format!("the header comment of {rel}"),
        });
    }
    let n = db.resolve(target)?;
    let src = read(project, &n.file)?;
    let mut line0 = src[..n.span.start_byte].rfind('\n').map_or(0, |i| i + 1);
    // A node whose span holds its comment: the comment is the one to replace.
    while line0 < src.len() {
        let end = src[line0..].find('\n').map_or(src.len(), |i| line0 + i + 1);
        if !src[line0..end].trim_start().starts_with("//") || end >= src.len() {
            break;
        }
        line0 = end;
    }
    // The `//` lines right above it.
    let mut start = line0;
    while start > 0 {
        let prev = src[..start - 1].rfind('\n').map_or(0, |i| i + 1);
        if !src[prev..start].trim_start().starts_with("//") {
            break;
        }
        start = prev;
    }
    let indent: String =
        src[line0..].chars().take_while(|c| *c == 0x20 as char || *c == 0x09 as char).collect();
    let block: String = block.lines().map(|l| format!("{indent}{l}\n")).collect();
    let text = format!("{}{block}{}", &src[..start], &src[line0..]);
    write_file(project, &n.file, &text, "doc_set")?;
    Ok(crate::edit::Change {
        op: "doc_set".into(),
        node: n.id.clone(),
        files: vec![n.file.clone()],
        note: format!("the comment above {}", n.name),
    })
}

fn read(project: &Project, rel: &str) -> Result<String> {
    std::fs::read_to_string(project.root.join(rel)).map_err(|e| anyhow!("reading {rel}: {e}"))
}

/// The bytes to take out for an item at `s..e`: its whole lines when nothing else is on them, and
/// one blank line after it when one is before it too.
fn whole_lines(src: &str, s: usize, e: usize) -> (usize, usize) {
    let s0 = src[..s].rfind('\n').map_or(0, |i| i + 1);
    let s = if src[s0..s].trim().is_empty() { s0 } else { s };
    let mut e2 = src[e..].find('\n').map_or(src.len(), |i| e + i + 1);
    if !src[e..e2].trim().is_empty() {
        e2 = e;
    }
    if (s == 0 || src[..s].ends_with("\n\n"))
        && let Some(i) = src[e2..].find('\n')
        && src[e2..e2 + i].trim().is_empty()
    {
        e2 += i + 1;
    }
    (s, e2)
}

/// Where a file names its top-level binding `name` (identifiers and `{ name }` shorthands),
/// outside import and export specifiers and outside functions that bind the name themselves.
fn top_refs<'t>(root: Ts<'t>, src: &str, name: &str) -> Vec<Ts<'t>> {
    let mut out = vec![];
    let mut stack = vec![(root, false)];
    while let Some((x, shadowed)) = stack.pop() {
        let mut sh = shadowed;
        if !sh
            && matches!(
                x.kind(),
                "function_declaration"
                    | "function_expression"
                    | "function"
                    | "arrow_function"
                    | "method_definition"
                    | "generator_function_declaration"
                    | "generator_function"
            )
        {
            let mut b = BTreeSet::new();
            if let Some(p) =
                x.child_by_field_name("parameters").or_else(|| x.child_by_field_name("parameter"))
            {
                pattern_names(p, src, &mut b);
            }
            if let Some(body) = x.child_by_field_name("body") {
                bound_in(body, src, &mut b);
            }
            sh = b.contains(name);
        }
        if !sh
            && matches!(x.kind(), "identifier" | "shorthand_property_identifier")
            && text(x, src) == name
            && !in_spec(x)
        {
            out.push(x);
        }
        let mut c = x.walk();
        for ch in x.named_children(&mut c) {
            stack.push((ch, sh));
        }
    }
    out
}

fn put_ref(ed: &mut Edits, rel: &str, x: Ts, old: &str, new: &str) {
    let t =
        if x.kind() == "shorthand_property_identifier" { format!("{old}: {new}") } else { new.to_string() };
    ed.put(rel, x.start_byte(), x.end_byte(), t);
}

fn descendants<'t>(n: Ts<'t>, kind: &str) -> Vec<Ts<'t>> {
    let mut out = vec![];
    let mut stack = vec![n];
    while let Some(x) = stack.pop() {
        if x.kind() == kind {
            out.push(x);
        }
        let mut c = x.walk();
        stack.extend(x.named_children(&mut c));
    }
    out.sort_by_key(|x| x.start_byte());
    out
}

fn line_of(src: &str, byte: usize) -> usize {
    src[..byte].matches('\n').count() + 1
}

/// Renames a JavaScript node where it is defined and wherever it is named: in its file, in the
/// imports of every file that imports it (copies of a shared module lead to it) and their uses, in
/// `ns.name` of namespace imports and in export lists. A method: its definition and `this.name` in
/// its class; other `.name` uses are listed (by syntax, the object's class is unknown).
fn rename(project: &Project, db: &Db, node: &str, new: &str) -> Result<crate::edit::Change> {
    let n = db.resolve(node)?.clone();
    // A method with a family (what it overrides, what overrides it): one name for all of them.
    if n.kind == Kind::Method {
        let top = db.family_base(&n);
        let mut family: Vec<Node> = vec![top.clone()];
        family.extend(db.overrides_of(top).into_iter().cloned());
        if family.len() > 1 {
            return rename_family(project, db, &family, new);
        }
    }
    // A node several mods hold: renamed in each placement (with the callers and imports of each).
    let base = n.id.split('.').next().unwrap_or(&n.id).to_string();
    let homes: Vec<String> = db
        .placements
        .get(&n.id)
        .or_else(|| db.placements.get(&base))
        .map(|v| v.iter().map(|(f, _)| f.clone()).collect())
        .unwrap_or_default();
    if homes.len() < 2 {
        return rename_at(project, db, n, new);
    }
    let mut all: Option<crate::edit::Change> = None;
    let mut places = 0usize;
    let count = homes.len();
    for f in homes {
        let mut m = n.clone();
        m.file = f;
        let ch = rename_at(project, db, m, new)?;
        places += ch
            .note
            .split(": ")
            .nth(1)
            .and_then(|t| t.split(' ').next())
            .and_then(|x| x.parse::<usize>().ok())
            .unwrap_or(0);
        match all.as_mut() {
            None => all = Some(ch),
            Some(a) => {
                for x in ch.files {
                    if !a.files.contains(&x) {
                        a.files.push(x);
                    }
                }
            }
        }
    }
    let mut ch = all.ok_or_else(|| anyhow!("no placement of {node}"))?;
    let old = n.name.rsplit('.').next().unwrap_or(&n.name);
    let rest: Vec<String> = ch.note.lines().skip(1).map(str::to_string).collect();
    ch.note = format!(
        "renamed {old} to {new}: {places} places in {} files (its {count} placements, their callers and imports)",
        ch.files.len()
    );
    for l in rest {
        ch.note.push('\n');
        ch.note.push_str(&l);
    }
    Ok(ch)
}

/// A method's family renamed together (`Shape.describe` with `Circle.describe`): each class's
/// method and its `this.`/`super.` uses, every use the TypeScript server resolves to any member,
/// and (when every method of that name in the project is in the family) the calls on a receiver
/// nothing resolved, which can only reach one of them.
fn rename_family(project: &Project, db: &Db, family: &[Node], new: &str) -> Result<crate::edit::Change> {
    let lay = layout(project);
    if new.is_empty()
        || new.starts_with(|c: char| c.is_ascii_digit())
        || !new.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$')
    {
        bail!("`{new}` is no JavaScript name");
    }
    let first = &family[0];
    let old = first.name.rsplit('.').next().unwrap_or(&first.name).to_string();
    for m in family {
        let clash = format!("{}.{new}", m.owner.clone().unwrap_or_default());
        if db.nodes.iter().any(|x| x.file == m.file && x.name == clash) {
            bail!("{} already has `{new}`; nothing was renamed", m.owner.clone().unwrap_or_default());
        }
    }
    let mut ed = Edits::default();
    let mut places = 0usize;
    let mut done: BTreeSet<(String, usize)> = BTreeSet::new();
    let mut decls: BTreeSet<(String, usize)> = BTreeSet::new();
    for m in family {
        let src = read(project, &m.file)?;
        let tree = parse(&src).ok_or_else(|| anyhow!("{} does not parse", m.file))?;
        let cls = m.owner.clone().unwrap_or_default();
        let Some(class) = descendants(tree.root_node(), "class_declaration")
            .into_iter()
            .chain(descendants(tree.root_node(), "class"))
            .find(|c| c.child_by_field_name("name").is_some_and(|x| text(x, &src) == cls))
        else {
            continue;
        };
        let Some(body) = class.child_by_field_name("body") else { continue };
        let mut c = body.walk();
        for md in body.named_children(&mut c).filter(|x| x.kind() == "method_definition") {
            if let Some(mn) = md.child_by_field_name("name").filter(|x| text(*x, &src) == old)
                && done.insert((m.file.clone(), mn.start_byte()))
            {
                ed.put(&m.file, mn.start_byte(), mn.end_byte(), new);
                decls.insert((m.file.clone(), mn.start_byte()));
                places += 1;
            }
        }
        for me in descendants(class, "member_expression") {
            if let (Some(o), Some(p)) = (me.child_by_field_name("object"), me.child_by_field_name("property"))
                && matches!(o.kind(), "this" | "super")
                && text(p, &src) == old
                && done.insert((m.file.clone(), p.start_byte()))
            {
                ed.put(&m.file, p.start_byte(), p.end_byte(), new);
                places += 1;
            }
        }
    }
    // The uses the TypeScript server resolved to any member, where it read the files as they are.
    let ans = crate::lsp::load(project, &crate::lsp::TYPESCRIPT);
    let fresh = |rel: &str| -> bool {
        ans.as_ref().is_some_and(|a| {
            a.hashes
                .get(rel)
                .is_some_and(|h| read(project, rel).ok().map(|s| file_hash(&s)).as_ref() == Some(h))
        })
    };
    if let Some(a) = &ans {
        for (_, uses) in a.refs.iter().filter(|(x, _)| decls.contains(x)) {
            for (f, b) in uses {
                if !fresh(f) || done.contains(&(f.clone(), *b)) {
                    continue;
                }
                let Ok(fs) = read(project, f) else { continue };
                if fs.get(*b..).is_some_and(|t| t.starts_with(&old)) {
                    ed.put(f, *b, b + old.len(), new);
                    done.insert((f.clone(), *b));
                    places += 1;
                }
            }
        }
    }
    // Calls on a receiver nothing resolved: renamed when the family holds every method of the name.
    let ids: BTreeSet<&str> = family.iter().map(|m| m.id.as_str()).collect();
    let all_ours = db
        .nodes
        .iter()
        .filter(|x| x.kind == Kind::Method && x.name.rsplit('.').next() == Some(old.as_str()))
        .all(|x| ids.contains(x.id.as_str()));
    let mut by_name = vec![];
    for f in &lay.files {
        let Ok(fs) = read(project, &f.rel) else { continue };
        let Some(t) = parse(&fs) else { continue };
        for me in descendants(t.root_node(), "member_expression") {
            if let (Some(o), Some(p)) = (me.child_by_field_name("object"), me.child_by_field_name("property"))
                && !matches!(o.kind(), "this" | "super")
                && text(p, &fs) == old
            {
                let at = (f.rel.clone(), p.start_byte());
                if done.contains(&at)
                    || (fresh(&f.rel) && ans.as_ref().is_some_and(|a| a.resolved.contains(&at)))
                {
                    continue;
                }
                let line = format!("{}:{}", f.rel, line_of(&fs, p.start_byte()));
                if all_ours {
                    ed.put(&f.rel, p.start_byte(), p.end_byte(), new);
                    done.insert(at);
                    places += 1;
                }
                by_name.push(line);
            }
        }
    }
    let files = ed.apply(project, "rename")?;
    let names: Vec<&str> = family.iter().map(|m| m.name.as_str()).collect();
    let mut note = format!(
        "renamed {old} to {new} in its family ({}): {places} places in {} file{}",
        names.join(", "),
        files.len(),
        if files.len() == 1 { "" } else { "s" }
    );
    if !by_name.is_empty() {
        if all_ours {
            note.push_str(&format!("\n`.{old}` on a receiver nothing resolved, renamed too (every method named {old} is in this family): {}", by_name.join(", ")));
        } else {
            note.push_str(&format!("\n`.{old}` on a receiver nothing resolved, left as they are (another method is named {old} too); check them: {}", by_name.join(", ")));
        }
    }
    let docs = crate::query::word_in_docs(project, &old);
    if !docs.is_empty() {
        note.push_str(&format!(
            "\n\"{old}\" is still in docs or other text files (not changed): {}",
            docs.join(", ")
        ));
    }
    let new_id = format!(
        "{}::{}::{}",
        first.krate,
        first.module,
        first.name.rsplit_once('.').map_or(new.to_string(), |(c, _)| format!("{c}.{new}"))
    );
    Ok(crate::edit::Change { op: "rename".into(), node: new_id, files, note })
}

fn rename_at(project: &Project, db: &Db, n: Node, new: &str) -> Result<crate::edit::Change> {
    let lay = layout(project);
    if new.is_empty()
        || new.starts_with(|c: char| c.is_ascii_digit())
        || !new.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$')
    {
        bail!("`{new}` is no JavaScript name");
    }
    let old = n.name.rsplit('.').next().unwrap_or(&n.name).to_string();
    let mut ed = Edits::default();
    let mut places = 0usize;
    let mut by_name = vec![];
    let mut both: Vec<String> = vec![];
    let src = read(project, &n.file)?;
    let tree = parse(&src).ok_or_else(|| anyhow!("{} does not parse", n.file))?;
    let root = tree.root_node();
    if n.kind == Kind::Method {
        let cls = n.owner.clone().unwrap_or_default();
        let class = descendants(root, "class_declaration")
            .into_iter()
            .chain(descendants(root, "class"))
            .find(|c| c.child_by_field_name("name").is_some_and(|x| text(x, &src) == cls))
            .ok_or_else(|| anyhow!("no class {cls} in {}", n.file))?;
        let body = class.child_by_field_name("body").ok_or_else(|| anyhow!("class {cls} has no body"))?;
        let mut c = body.walk();
        let mut decl = None;
        let mut done: BTreeSet<(String, usize)> = BTreeSet::new();
        for m in body.named_children(&mut c).filter(|m| m.kind() == "method_definition") {
            if let Some(mn) = m.child_by_field_name("name").filter(|x| text(*x, &src) == old) {
                ed.put(&n.file, mn.start_byte(), mn.end_byte(), new);
                places += 1;
                decl = Some(mn.start_byte());
            }
        }
        for me in descendants(class, "member_expression") {
            if let (Some(o), Some(p)) = (me.child_by_field_name("object"), me.child_by_field_name("property"))
                && o.kind() == "this"
                && text(p, &src) == old
            {
                ed.put(&n.file, p.start_byte(), p.end_byte(), new);
                done.insert((n.file.clone(), p.start_byte()));
                places += 1;
            }
        }
        // The uses the TypeScript server resolved to this method, where it read the files as they are.
        let ans = crate::lsp::load(project, &crate::lsp::TYPESCRIPT);
        let fresh = |rel: &str| -> bool {
            ans.as_ref().is_some_and(|a| {
                a.hashes
                    .get(rel)
                    .is_some_and(|h| read(project, rel).ok().map(|s| file_hash(&s)).as_ref() == Some(h))
            })
        };
        if let (Some(a), Some(d)) = (&ans, decl)
            && fresh(&n.file)
            && let Some((_, uses)) = a.refs.iter().find(|(x, _)| x.0 == n.file && x.1 == d)
        {
            // A use the server also resolves to another method (a receiver of either type) stays.
            let others: BTreeSet<&(String, usize)> = a
                .refs
                .iter()
                .filter(|(x, _)| !(x.0 == n.file && x.1 == d))
                .flat_map(|(_, u)| u.iter())
                .collect();
            for (f, b) in uses {
                if !fresh(f) || done.contains(&(f.clone(), *b)) {
                    continue;
                }
                if others.contains(&(f.clone(), *b)) {
                    if let Ok(fs) = read(project, f) {
                        both.push(format!("{f}:{}", line_of(&fs, *b)));
                    }
                    done.insert((f.clone(), *b));
                    continue;
                }
                let Ok(fs) = read(project, f) else { continue };
                if fs.get(*b..).is_some_and(|t| t.starts_with(&old)) {
                    ed.put(f, *b, b + old.len(), new);
                    done.insert((f.clone(), *b));
                    places += 1;
                }
            }
        }
        for f in &lay.files {
            let Ok(fs) = read(project, &f.rel) else { continue };
            let Some(t) = parse(&fs) else { continue };
            for me in descendants(t.root_node(), "member_expression") {
                if let (Some(o), Some(p)) =
                    (me.child_by_field_name("object"), me.child_by_field_name("property"))
                    && o.kind() != "this"
                    && text(p, &fs) == old
                {
                    let at = (f.rel.clone(), p.start_byte());
                    // Resolved to this method (renamed above) or to another: not unknown.
                    if done.contains(&at)
                        || (fresh(&f.rel) && ans.as_ref().is_some_and(|a| a.resolved.contains(&at)))
                    {
                        continue;
                    }
                    by_name.push(format!("{}:{}", f.rel, line_of(&fs, p.start_byte())));
                }
            }
        }
    } else {
        if db.nodes.iter().any(|m| m.file == n.file && m.kind != Kind::Method && m.name == new) {
            bail!("{} already has a `{new}`; nothing was renamed", n.file);
        }
        for r in top_refs(root, &src, &old) {
            put_ref(&mut ed, &n.file, r, &old, new);
            places += 1;
        }
        for spec in descendants(root, "export_specifier") {
            if let Some(nm) = spec.child_by_field_name("name").filter(|x| text(*x, &src) == old) {
                ed.put(&n.file, nm.start_byte(), nm.end_byte(), new);
                places += 1;
            }
        }
        for f in lay.files.iter().filter(|f| f.rel != n.file) {
            let fs = read(project, &f.rel)?;
            let Some(t) = parse(&fs) else { continue };
            let froot = t.root_node();
            for im in imports_of(froot, &fs, &lay, &f.rel)
                .into_iter()
                .filter(|im| im.file.as_deref() == Some(n.file.as_str()))
            {
                for spec in descendants(im.stmt, "import_specifier") {
                    let Some(nm) = spec.child_by_field_name("name").filter(|x| text(*x, &fs) == old) else {
                        continue;
                    };
                    ed.put(&f.rel, nm.start_byte(), nm.end_byte(), new);
                    places += 1;
                    if spec.child_by_field_name("alias").is_none() {
                        if db.nodes.iter().any(|m| m.file == f.rel && m.kind != Kind::Method && m.name == new)
                        {
                            bail!("{} already has a `{new}`; nothing was renamed", f.rel);
                        }
                        for r in top_refs(froot, &fs, &old) {
                            put_ref(&mut ed, &f.rel, r, &old, new);
                            places += 1;
                        }
                    }
                }
                for (local, imported) in &im.names {
                    if imported != "*" {
                        continue;
                    }
                    for me in descendants(froot, "member_expression") {
                        if let (Some(o), Some(p)) =
                            (me.child_by_field_name("object"), me.child_by_field_name("property"))
                            && text(o, &fs) == local
                            && text(p, &fs) == old
                        {
                            ed.put(&f.rel, p.start_byte(), p.end_byte(), new);
                            places += 1;
                        }
                    }
                }
            }
        }
    }
    let files = ed.apply(project, "rename")?;
    let new_id = format!(
        "{}::{}::{}",
        n.krate,
        n.module,
        n.name.rsplit_once('.').map_or(new.to_string(), |(c, _)| format!("{c}.{new}"))
    );
    let mut note = format!(
        "renamed {old} to {new}: {places} places in {} file{}",
        files.len(),
        if files.len() == 1 { "" } else { "s" }
    );
    if !by_name.is_empty() {
        note.push_str(&format!("\n`.{old}` on a receiver nothing resolved (unknown), left as they are; check whether they are this method: {}", by_name.join(", ")));
    }
    if !both.is_empty() {
        note.push_str(&format!("\n`.{old}` that also reaches another method of the same name (the receiver may be either), left as it is; rename those methods together: {}", both.join(", ")));
    }
    let docs = crate::query::word_in_docs(project, &old);
    if !docs.is_empty() {
        note.push_str(&format!(
            "\n\"{old}\" is still in docs or other text files (not changed): {}",
            docs.join(", ")
        ));
    }
    Ok(crate::edit::Change { op: "rename".into(), node: new_id, files, note })
}

/// An import statement without some of its local names: its new text, or None when none is left.
fn import_without(stmt: Ts, src: &str, drop: &BTreeSet<String>) -> Option<String> {
    let source = text(stmt.child_by_field_name("source")?, src);
    let mut parts = vec![];
    let mut named = vec![];
    let mut c = stmt.walk();
    for clause in stmt.named_children(&mut c).filter(|n| n.kind() == "import_clause") {
        let mut c2 = clause.walk();
        for part in clause.named_children(&mut c2) {
            match part.kind() {
                "identifier" if !drop.contains(text(part, src)) => parts.push(text(part, src).to_string()),
                "namespace_import" => {
                    let local = descendants(part, "identifier")
                        .first()
                        .map(|i| text(*i, src).to_string())
                        .unwrap_or_default();
                    if !drop.contains(&local) {
                        parts.push(text(part, src).to_string());
                    }
                }
                "named_imports" => {
                    for spec in descendants(part, "import_specifier") {
                        let local = spec
                            .child_by_field_name("alias")
                            .or_else(|| spec.child_by_field_name("name"))
                            .map(|x| text(x, src))
                            .unwrap_or("");
                        if !drop.contains(local) {
                            named.push(text(spec, src).to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if !named.is_empty() {
        parts.push(format!("{{ {} }}", named.join(", ")));
    }
    if parts.is_empty() {
        return None;
    }
    let semi = if text(stmt, src).trim_end().ends_with(';') { ";" } else { "" };
    Some(format!("import {} from {source}{semi}", parts.join(", ")))
}

fn replace_import(ed: &mut Edits, rel: &str, src: &str, stmt: Ts, drop: &BTreeSet<String>) {
    match import_without(stmt, src, drop) {
        Some(t) => ed.put(rel, stmt.start_byte(), stmt.end_byte(), t),
        None => {
            let (s, e) = whole_lines(src, stmt.start_byte(), stmt.end_byte());
            ed.put(rel, s, e, "");
        }
    }
}

/// Edits that make a file import `names` (local, imported: a name, `default` or `*`) from
/// `source`: joined to an import of that source when there is one, else on a new line after the
/// last import.
fn merge_import(ed: &mut Edits, rel: &str, src: &str, source: &str, names: &BTreeSet<(String, String)>) {
    let Some(tree) = parse(src) else { return };
    let root = tree.root_node();
    let mut c = root.walk();
    let stmts: Vec<Ts> = root.named_children(&mut c).filter(|s| s.kind() == "import_statement").collect();
    let same: Vec<Ts> = stmts
        .iter()
        .copied()
        .filter(|s| s.child_by_field_name("source").is_some_and(|x| string_value(x, src) == source))
        .collect();
    let mut have = BTreeSet::new();
    for s in &same {
        for id in descendants(*s, "identifier") {
            have.insert(text(id, src).to_string());
        }
    }
    let missing: Vec<&(String, String)> = names.iter().filter(|(l, _)| !have.contains(l)).collect();
    if missing.is_empty() {
        return;
    }
    let spec = |(l, i): &(String, String)| if l == i { l.clone() } else { format!("{i} as {l}") };
    let named: Vec<String> =
        missing.iter().filter(|(_, i)| i != "default" && i != "*").map(|x| spec(x)).collect();
    let mut lines = vec![];
    let quote = stmts
        .first()
        .and_then(|s| s.child_by_field_name("source"))
        .map(|x| if text(x, src).starts_with('\'') { '\'' } else { '"' })
        .unwrap_or('"');
    let joined = same.iter().find_map(|s| descendants(*s, "named_imports").into_iter().next());
    if !named.is_empty() {
        match joined {
            Some(ni) => {
                let specs = descendants(ni, "import_specifier");
                match specs.last() {
                    Some(last) => {
                        ed.put(rel, last.end_byte(), last.end_byte(), format!(", {}", named.join(", ")))
                    }
                    None => ed.put(
                        rel,
                        ni.start_byte() + 1,
                        ni.start_byte() + 1,
                        format!(" {} ", named.join(", ")),
                    ),
                }
            }
            None => lines.push(format!("import {{ {} }} from {quote}{source}{quote};", named.join(", "))),
        }
    }
    for (l, i) in missing.iter().map(|x| (&x.0, &x.1)) {
        if i == "default" {
            lines.push(format!("import {l} from {quote}{source}{quote};"));
        } else if i == "*" {
            lines.push(format!("import * as {l} from {quote}{source}{quote};"));
        }
    }
    if lines.is_empty() {
        return;
    }
    let text_lines = lines.join("\n");
    match stmts.last() {
        Some(last) => {
            let at = src[last.end_byte()..].find('\n').map_or(src.len(), |i| last.end_byte() + i + 1);
            let lead = if at == src.len() && !src.ends_with('\n') { "\n" } else { "" };
            ed.put(rel, at, at, format!("{lead}{text_lines}\n"));
        }
        None => {
            let mut c = root.walk();
            let kids: Vec<Ts> = root.named_children(&mut c).collect();
            let fi = kids.iter().position(|n| n.kind() != "comment");
            // Above the comments that belong to the first item (no blank line between them), below a
            // file's header comment.
            let mut k = fi.unwrap_or(kids.len());
            while k > 0 && fi.is_some() {
                let prev = kids[k - 1];
                let next_start = kids[k].start_byte();
                if prev.kind() != "comment" || src[prev.end_byte()..next_start].matches('\n').count() > 1 {
                    break;
                }
                k -= 1;
            }
            let first = kids.get(k).copied().filter(|_| fi.is_some());
            let at = first.map_or(src.len(), |f| src[..f.start_byte()].rfind('\n').map_or(0, |i| i + 1));
            // A blank line before the code; none when the file is new (more imports may follow).
            let gap = if src.trim().is_empty() { "" } else { "\n" };
            ed.put(rel, at, at, format!("{text_lines}\n{gap}"));
        }
    }
}

/// The import path from file `from` to file `to` (both relative to the root): a shared module is
/// imported through its copy in the importing mod.
fn import_path(lay: &JsLayout, from: &str, to: &str) -> String {
    let to = match (lay.is_shared(to), lay.mod_of(from)) {
        (true, Some(m)) => lay.copy_path(m, to).unwrap_or_else(|| to.to_string()),
        _ => to.to_string(),
    };
    let from_dir: Vec<&str> = from.rsplit_once('/').map(|(d, _)| d.split('/').collect()).unwrap_or_default();
    let to_parts: Vec<&str> = to.split('/').collect();
    let common = from_dir.iter().zip(&to_parts).take_while(|(a, b)| a == b).count();
    let ups = from_dir.len() - common;
    let rest = to_parts[common..].join("/");
    if ups == 0 { format!("./{rest}") } else { format!("{}{rest}", "../".repeat(ups)) }
}

/// The identifiers a piece of code names.
fn idents_in(code: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if let Some(t) = parse(code) {
        for k in ["identifier", "shorthand_property_identifier"] {
            for x in descendants(t.root_node(), k) {
                out.insert(text(x, code).to_string());
            }
        }
    }
    out
}

/// Takes out the import bindings of a file that no code of it names any more, among `candidates`
/// (the names of code just taken out of it).
fn drop_unused_imports(
    project: &Project,
    lay: &JsLayout,
    rel: &str,
    candidates: &BTreeSet<String>,
) -> Result<bool> {
    let src = read(project, rel)?;
    let Some(tree) = parse(&src) else { return Ok(false) };
    let root = tree.root_node();
    let mut ed = Edits::default();
    let mut any = false;
    for im in imports_of(root, &src, lay, rel) {
        let unused: BTreeSet<String> = im
            .names
            .iter()
            .map(|(l, _)| l.clone())
            .filter(|l| candidates.contains(l) && top_refs(root, &src, l).is_empty())
            .collect();
        if !unused.is_empty() {
            replace_import(&mut ed, rel, &src, im.stmt, &unused);
            any = true;
        }
    }
    ed.apply(project, "taking out unused imports")?;
    Ok(any)
}

fn short(id: &str) -> &str {
    id.rsplit("::").next().unwrap_or(id)
}

/// Removes JavaScript nodes (a class with its methods), the imports and export-list entries that
/// name them, and the imports only their code used. Refused while code outside them uses them,
/// unless `with_callers`; `with_used` also takes what only they used.
fn remove(
    project: &Project,
    db: &Db,
    nodes: &[String],
    with_callers: bool,
    with_used: bool,
) -> Result<crate::edit::Change> {
    let family = crate::query::family_on_remove(db, nodes)?;
    let lay = layout(project);
    let by_id: BTreeMap<&str, &Node> = db.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut ids: BTreeSet<String> =
        nodes.iter().map(|q| db.resolve(q).map(|n| n.id.clone())).collect::<Result<_>>()?;
    let class_of = |n: &Node| {
        n.owner.as_ref().filter(|_| n.kind == Kind::Method).map(|o| format!("{}::{}::{o}", n.krate, n.module))
    };
    let with_methods = |ids: &mut BTreeSet<String>| {
        for n in db.nodes.iter() {
            if let Some(c) = class_of(n)
                && ids.contains(&c)
            {
                ids.insert(n.id.clone());
            }
        }
    };
    with_methods(&mut ids);
    let asked = ids.clone();
    if with_callers {
        loop {
            let more: Vec<String> = db
                .links
                .iter()
                .filter(|l| ids.contains(&l.to) && !ids.contains(&l.from))
                .map(|l| l.from.clone())
                .collect();
            if more.is_empty() {
                break;
            }
            ids.extend(more);
            with_methods(&mut ids);
        }
    }
    let mut users: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for l in db.links.iter().filter(|l| ids.contains(&l.to) && !ids.contains(&l.from)) {
        users.entry(l.to.clone()).or_default().insert(short(&l.from).to_string());
    }
    // In a script, judged at its end: a later step may change the users.
    if !users.is_empty() && crate::journal::is_open() {
        for (t, _) in &users {
            let froms: BTreeSet<String> = db
                .links
                .iter()
                .filter(|l| &l.to == t && !ids.contains(&l.from))
                .map(|l| l.from.clone())
                .collect();
            let is_method = by_id.get(t.as_str()).is_some_and(|n| n.kind == Kind::Method);
            crate::remove::defer_js(t, short(t).rsplit('.').next().unwrap_or(t), is_method, froms);
        }
        users.clear();
    }
    if !users.is_empty() {
        let who: Vec<String> = users
            .iter()
            .map(|(t, f)| {
                format!("{} is used by {}", short(t), f.iter().cloned().collect::<Vec<_>>().join(", "))
            })
            .collect();
        bail!(
            "{}. Remove them in the same call, change them first, or pass {{ with_callers: true }}; nothing was removed",
            who.join("; ")
        );
    }
    if with_used {
        loop {
            let more: Vec<String> = db
                .nodes
                .iter()
                .filter(|c| !ids.contains(&c.id) && c.kind != Kind::Method && c.kind != Kind::Component)
                .filter(|c| {
                    let into: Vec<&Link> = db.links.iter().filter(|l| l.to == c.id).collect();
                    !into.is_empty() && into.iter().all(|l| ids.contains(&l.from))
                })
                .map(|c| c.id.clone())
                .collect();
            if more.is_empty() {
                break;
            }
            ids.extend(more);
            with_methods(&mut ids);
        }
    }
    let mut ed = Edits::default();
    let mut texts: BTreeMap<String, String> = BTreeMap::new();
    let mut gone_names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for id in &ids {
        let n = by_id.get(id.as_str()).ok_or_else(|| anyhow!("no node {id}"))?;
        if class_of(n).is_some_and(|c| ids.contains(&c)) {
            continue;
        }
        // Each placement of a node several mods hold.
        let homes = db.placements.get(id).cloned().unwrap_or_else(|| vec![(n.file.clone(), n.span)]);
        for (file, span) in homes {
            if !texts.contains_key(&file) {
                texts.insert(file.clone(), read(project, &file)?);
            }
            let src = &texts[&file];
            let (s, e) = whole_lines(src, span.start_byte, span.end_byte);
            ed.put(&file, s, e, "");
            gone_names
                .entry(file.clone())
                .or_default()
                .extend(idents_in(&src[span.start_byte..span.end_byte]));
        }
    }
    // Imports of them and export lists that name them.
    let removed_names = |file: &str, imported: &str| -> bool {
        db.nodes.iter().any(|m| {
            (m.file == file || db.placements.get(&m.id).is_some_and(|v| v.iter().any(|(f, _)| f == file)))
                && ids.contains(&m.id)
                && (m.name == imported || (imported == "default" && m.kind == Kind::Component))
        })
    };
    for f in &lay.files {
        let src = match texts.get(&f.rel) {
            Some(s) => s.clone(),
            None => read(project, &f.rel)?,
        };
        let Some(tree) = parse(&src) else { continue };
        let root = tree.root_node();
        for im in imports_of(root, &src, &lay, &f.rel) {
            let Some(file) = &im.file else { continue };
            let drop: BTreeSet<String> = im
                .names
                .iter()
                .filter(|(_, i)| i != "*" && removed_names(file, i))
                .map(|(l, _)| l.clone())
                .collect();
            if !drop.is_empty() {
                replace_import(&mut ed, &f.rel, &src, im.stmt, &drop);
            }
        }
        if gone_names.contains_key(&f.rel) {
            let mut c = root.walk();
            for s in root
                .named_children(&mut c)
                .filter(|s| s.kind() == "export_statement" && s.child_by_field_name("declaration").is_none())
            {
                let specs = descendants(s, "export_specifier");
                if specs.is_empty() {
                    continue;
                }
                let keep: Vec<&str> = specs
                    .iter()
                    .filter(|sp| {
                        !sp.child_by_field_name("name")
                            .is_some_and(|nm| removed_names(&f.rel, text(nm, &src)))
                    })
                    .map(|sp| text(*sp, &src))
                    .collect();
                if keep.len() < specs.len() {
                    if keep.is_empty() {
                        let (a, b) = whole_lines(&src, s.start_byte(), s.end_byte());
                        ed.put(&f.rel, a, b, "");
                    } else {
                        ed.put(
                            &f.rel,
                            s.start_byte(),
                            s.end_byte(),
                            format!("export {{ {} }};", keep.join(", ")),
                        );
                    }
                }
            }
        }
    }
    let mut files = ed.apply(project, "node_remove")?;
    for (rel, names) in &gone_names {
        if drop_unused_imports(project, &lay, rel, names)? && !files.contains(rel) {
            files.push(rel.clone());
        }
    }
    let shown: Vec<&str> = ids
        .iter()
        .filter(|i| !by_id.get(i.as_str()).is_some_and(|n| class_of(n).is_some_and(|c| ids.contains(&c))))
        .map(|i| short(i))
        .collect();
    let mut note = format!("removed: {}", shown.join(", "));
    let also: Vec<&str> = ids.iter().filter(|i| !asked.contains(*i)).map(|i| short(i)).collect();
    if !also.is_empty() {
        note.push_str(&format!(" (also, used only by them: {})", also.join(", ")));
    }
    let mut left = vec![];
    for id in &ids {
        let name = short(id).rsplit('.').next().unwrap_or(id);
        let at = crate::query::word_in_docs(project, name);
        if !at.is_empty() {
            left.push(format!("\"{name}\": {}", at.iter().take(8).cloned().collect::<Vec<_>>().join(", ")));
        }
    }
    if !left.is_empty() {
        note.push_str(&format!(
            "\nstill named in docs or other text files (not changed): {}",
            left.join("; ")
        ));
    }
    let maybe: BTreeSet<String> = db
        .unknown_links
        .iter()
        .filter(|l| ids.contains(&l.to) && !ids.contains(&l.from))
        .map(|l| l.from.clone())
        .collect();
    if !maybe.is_empty() {
        note.push_str(&format!(
            "\nmay have been reached from (unknown receiver, check them): {}",
            maybe.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    for l in family {
        note.push('\n');
        note.push_str(&l);
    }
    Ok(crate::edit::Change { op: "node_remove".into(), node: String::new(), files, note })
}

/// `text` (an item with its doc comments) with `export ` before its statement.
fn exported(text_: &str) -> String {
    let Some(t) = parse(text_) else { return text_.to_string() };
    let root = t.root_node();
    let mut c = root.walk();
    match root.named_children(&mut c).find(|n| n.kind() != "comment") {
        Some(s) if s.kind() != "export_statement" => {
            format!("{}export {}", &text_[..s.start_byte()], &text_[s.start_byte()..])
        }
        _ => text_.to_string(),
    }
}

/// Moves top-level JavaScript nodes to another module (a mod's file, or a shared one): their
/// text, the imports their code needs, imports of them everywhere (from the new module now, a
/// shared one through each mod's copy, made where a mod had none), `export` where code outside the
/// new module uses them, and the imports their old file no longer needs.
fn node_move(project: &Project, db: &Db, nodes: &[String], module: &str) -> Result<crate::edit::Change> {
    let lay = layout(project);
    if lay.file_of(module).is_none()
        && let Some(n) = db.nodes.iter().find(|n| n.id == module)
    {
        bail!(
            "`{module}` is a {} in {}, not a module: the last name of node_move is the module the nodes go to (`<mod>::<file>` or `<shared folder>::<file>`)",
            n.kind.as_str(),
            n.file
        );
    }
    // A new module under an existing one's name (`tabs::main::x` beside `tabs/main.js`) is a slip.
    if lay.file_of(module).is_none() {
        let parts: Vec<&str> = module.split("::").collect();
        for k in 2..parts.len() {
            let head = parts[..k].join("::");
            if let Some(f) = lay.file_of(&head) {
                bail!(
                    "`{head}` is the module {}: a new module `{module}` would be a folder beside it. Give an existing module or a new `<mod>::<file>`",
                    f.rel
                );
            }
        }
    }
    let target = lay.file_of(module).cloned().or_else(|| lay.new_file(module)).ok_or_else(|| {
        anyhow!(
            "no module `{module}`: give `<mod>::<file>` (`{}`) or `<shared folder>::<file>`",
            lay.files.first().map(|f| format!("{}::{}", f.krate, f.module)).unwrap_or_default()
        )
    })?;
    let tgt_shared = lay.is_shared(&target.rel);
    let mut moving: Vec<Node> = vec![];
    for q in nodes {
        let n = db.resolve(q)?.clone();
        if n.kind == Kind::Method {
            bail!("{} is a method: move its class", n.id);
        }
        if n.file == target.rel {
            bail!("{} is in {module} already", n.id);
        }
        moving.push(n);
    }
    moving.sort_by_key(|n| (n.file.clone(), n.span.start_byte));
    let ids: BTreeSet<String> = moving.iter().map(|n| n.id.clone()).collect();
    let in_moving =
        |id: &str| ids.contains(id) || moving.iter().any(|m| id.starts_with(&format!("{}.", m.id)));
    let by_id: BTreeMap<&str, &Node> = db.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut texts: BTreeMap<String, String> = BTreeMap::new();
    for f in moving.iter().map(|n| n.file.clone()).chain([target.rel.clone()]) {
        if !texts.contains_key(&f) {
            texts.insert(f.clone(), std::fs::read_to_string(project.root.join(&f)).unwrap_or_default());
        }
    }
    // What the moved code needs: project nodes from their files, and the packages it imports.
    let mut need: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    let mut need_ext: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    for n in &moving {
        for l in db
            .links
            .iter()
            .filter(|l| in_moving(&l.from) && (l.from == n.id || l.from.starts_with(&format!("{}.", n.id))))
        {
            if in_moving(&l.to) {
                continue;
            }
            let Some(c) = by_id.get(l.to.as_str()) else { continue };
            if c.file == target.rel {
                continue;
            }
            if tgt_shared && !lay.is_shared(&c.file) {
                bail!(
                    "{} uses {}, which stays in mod {}: a shared module cannot import from a mod; move {} too",
                    n.name,
                    c.name,
                    c.krate,
                    c.name
                );
            }
            let top = c.owner.clone().filter(|_| c.kind == Kind::Method).unwrap_or_else(|| c.name.clone());
            need.entry(c.file.clone()).or_default().insert((top.clone(), top));
        }
        let src = &texts[&n.file];
        let used = idents_in(&src[n.span.start_byte..n.span.end_byte]);
        if let Some(t) = parse(src) {
            for im in imports_of(t.root_node(), src, &lay, &n.file) {
                if im.file.is_some() {
                    continue;
                }
                for (local, imported) in &im.names {
                    if used.contains(local) {
                        need_ext
                            .entry(im.source.clone())
                            .or_default()
                            .insert((local.clone(), imported.clone()));
                    }
                }
            }
        }
    }
    // Who uses them from outside the new module: they import them from it now.
    let mut users: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for l in db.links.iter().filter(|l| in_moving(&l.to) && !in_moving(&l.from)) {
        let (Some(u), Some(m)) = (by_id.get(l.from.as_str()), by_id.get(l.to.as_str())) else { continue };
        if u.file != target.rel {
            let top = m.owner.clone().filter(|_| m.kind == Kind::Method).unwrap_or_else(|| m.name.clone());
            users.entry(u.file.clone()).or_default().insert(top);
        }
    }
    let mut ed = Edits::default();
    let mut moved = String::new();
    let mut gone: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // Nodes that sat together (nothing but white space between) move together, with the same
    // spacing, and leave one cut; each gets `export` only when code outside the new module uses it.
    let mut prev: Option<(String, usize)> = None;
    let mut runs: Vec<(String, usize, usize)> = vec![];
    for n in &moving {
        let src = &texts[&n.file];
        let t = &src[n.span.start_byte..n.span.end_byte];
        let outside = users.values().any(|s| s.contains(&n.name));
        let t = if outside && !n.public { exported(t) } else { t.to_string() };
        let joined = prev
            .as_ref()
            .filter(|(f, e)| {
                *f == n.file && *e <= n.span.start_byte && src[*e..n.span.start_byte].trim().is_empty()
            })
            .map(|(_, e)| *e);
        match joined {
            Some(e) => {
                moved.push_str(&src[e..n.span.start_byte]);
                if let Some(r) = runs.last_mut() {
                    r.2 = n.span.end_byte;
                }
            }
            None => {
                if prev.is_some() {
                    moved.push('\n');
                }
                moved.push('\n');
                runs.push((n.file.clone(), n.span.start_byte, n.span.end_byte));
            }
        }
        moved.push_str(&t);
        prev = Some((n.file.clone(), n.span.end_byte));
        gone.entry(n.file.clone()).or_default().extend(idents_in(t.as_str()));
    }
    if !moving.is_empty() {
        moved.push('\n');
    }
    for (f, s, e) in &runs {
        let (a, b) = whole_lines(&texts[f], *s, *e);
        ed.put(f, a, b, "");
    }
    let tsrc = texts[&target.rel].clone();
    let lead = if tsrc.is_empty() {
        ""
    } else if tsrc.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let body = if tsrc.is_empty() { moved.clone() } else { moved.clone() };
    ed.put(&target.rel, tsrc.len(), tsrc.len(), format!("{lead}{body}"));
    for (file, names) in &need {
        merge_import(&mut ed, &target.rel, &tsrc, &import_path(&lay, &target.rel, file), names);
    }
    for (source, names) in &need_ext {
        merge_import(&mut ed, &target.rel, &tsrc, source, names);
    }
    // Imports of the moved nodes: from the new module now.
    let moved_files: BTreeSet<&str> = moving.iter().map(|n| n.file.as_str()).collect();
    let mut new_copies = BTreeSet::new();
    for (file, names) in &users {
        let src = match texts.get(file) {
            Some(s) => s.clone(),
            None => read(project, file)?,
        };
        let new_path = import_path(&lay, file, &target.rel);
        let mut repointed = false;
        let mut covered: BTreeSet<String> = BTreeSet::new();
        if let Some(t) = parse(&src) {
            let imports = imports_of(t.root_node(), &src, &lay, file);
            let from_target = imports.iter().any(|im| im.file.as_deref() == Some(target.rel.as_str()));
            for im in &imports {
                let Some(f) = &im.file else { continue };
                if !moved_files.contains(f.as_str()) {
                    continue;
                }
                let all_move = !im.names.is_empty() && im.names.iter().all(|(_, i)| names.contains(i));
                // An import of only moved names: the same line, from the new module (its order kept).
                if all_move
                    && !from_target
                    && !repointed
                    && let Some(srcnode) = im.stmt.child_by_field_name("source")
                {
                    let q = if text(srcnode, &src).starts_with('\'') { '\'' } else { '"' };
                    ed.put(file, srcnode.start_byte(), srcnode.end_byte(), format!("{q}{new_path}{q}"));
                    repointed = true;
                    covered.extend(im.names.iter().map(|(_, i)| i.clone()));
                    continue;
                }
                let drop: BTreeSet<String> =
                    im.names.iter().filter(|(_, i)| names.contains(i)).map(|(l, _)| l.clone()).collect();
                if !drop.is_empty() {
                    replace_import(&mut ed, file, &src, im.stmt, &drop);
                }
            }
        }
        let pairs: BTreeSet<(String, String)> =
            names.iter().filter(|n| !covered.contains(*n)).map(|n| (n.clone(), n.clone())).collect();
        if !pairs.is_empty() {
            merge_import(&mut ed, file, &src, &new_path, &pairs);
        }
        if tgt_shared
            && let Some(m) = lay.mod_of(file)
            && let Some(c) = lay.copy_path(m, &target.rel)
            && !project.root.join(&c).exists()
        {
            new_copies.insert(c);
        }
    }
    let mut files = ed.apply(project, "node_move")?;
    for c in &new_copies {
        write_file(project, c, &read(project, &target.rel)?, "node_move")?;
        files.push(c.clone());
    }
    let lay = layout(project);
    for (rel, names) in &gone {
        if drop_unused_imports(project, &lay, rel, names)? && !files.contains(rel) {
            files.push(rel.clone());
        }
    }
    let mut note = format!(
        "moved {} to {module}",
        moving.iter().map(|n| n.name.as_str()).collect::<Vec<_>>().join(", ")
    );
    if !users.is_empty() {
        note.push_str(&format!(
            "; imports changed in {}",
            users.keys().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    if !new_copies.is_empty() {
        note.push_str(&format!(
            "; copies of the shared module made: {}",
            new_copies.iter().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(crate::edit::Change {
        op: "node_move".into(),
        node: format!("{}::{}", target.krate, target.module),
        files,
        note,
    })
}

/// Adds JavaScript items to a module (`<mod>::<file>`, a new file too), or methods to a class
/// (`<mod>::<file>::<Class>`); import lines in the code join the module's. A name the module (or
/// the class) has already is refused, and no file changes: replacing is for body_set.
fn node_add(
    project: &Project,
    db: &Db,
    module: &str,
    code: &str,
    after: Option<&str>,
) -> Result<crate::edit::Change> {
    let lay = layout(project);
    if lay.file_of(module).is_none()
        && let Some((m, cls)) = module.rsplit_once("::")
        && let Some(f) = lay.file_of(m).cloned()
    {
        return add_methods(project, &f, cls, code);
    }
    let file =
        lay.file_of(module).cloned().or_else(|| lay.new_file(module)).ok_or_else(|| {
            anyhow!("no module `{module}`: give `<mod>::<file>` or `<mod>::<file>::<Class>`")
        })?;
    if let Some(e) = syntax_error(code) {
        bail!("the code does not parse: {e}");
    }
    let src = std::fs::read_to_string(project.root.join(&file.rel)).unwrap_or_default();
    let ctree = parse(code).ok_or_else(|| anyhow!("the code does not parse"))?;
    let croot = ctree.root_node();
    let mut ed = Edits::default();
    for im in imports_of(croot, code, &lay, &file.rel) {
        let names: BTreeSet<(String, String)> = im.names.iter().cloned().collect();
        merge_import(&mut ed, &file.rel, &src, &im.source, &names);
    }
    let ftree = parse(&src).ok_or_else(|| anyhow!("{} does not parse", file.rel))?;
    let fitems = items(ftree.root_node(), &src);
    let new_items: Vec<Item> = items(croot, code).into_iter().filter(|i| i.kind != Kind::Method).collect();
    let found: Vec<String> = new_items
        .iter()
        .filter_map(|it| fitems.iter().find(|x| x.kind != Kind::Method && x.name == it.name))
        .map(|old| described(old, &src, &file.rel))
        .collect();
    refuse_duplicates(module, &found)?;
    let mut added = vec![];
    let mut appended = String::new();
    for it in &new_items {
        appended.push('\n');
        appended.push_str(&code[it.from.0..it.whole.end_byte()]);
        appended.push('\n');
        added.push(it.name.clone());
    }
    if added.is_empty() {
        bail!("the code has no function, class or constant to add");
    }
    if src.trim().is_empty() {
        // A new file is the code as given: its header comment, its imports in their order at
        // the top, then its nodes.
        ed = Edits::default();
        ed.put(&file.rel, 0, src.len(), format!("{}\n", code.trim()));
    } else if !appended.is_empty() {
        let at = match after {
            Some(a) => {
                let n = db.resolve(a)?;
                if n.file != file.rel {
                    bail!("{a} is not in {module}");
                }
                whole_lines(&src, n.span.start_byte, n.span.end_byte).1
            }
            None => src.len(),
        };
        let lead = if at > 0 && !src[..at].ends_with('\n') { "\n" } else { "" };
        let body = if src.is_empty() { appended.trim_start().to_string() } else { appended };
        ed.put(&file.rel, at, at, format!("{lead}{body}"));
    }
    let files = ed.apply(project, "node_add")?;
    let first = added.first().cloned().unwrap_or_default();
    Ok(crate::edit::Change {
        op: "node_add".into(),
        node: format!("{}::{}::{first}", file.krate, file.module),
        files,
        note: format!("added: {}", added.join(", ")),
    })
}

/// A node with its kind and place, for messages: `const LIMIT (app/util.js:7)`, `Tally.bump
/// (app/util.js:12)`.
fn described(it: &Item, src: &str, rel: &str) -> String {
    let at = it.name_node.unwrap_or(it.whole);
    let line = at.start_position().row + 1;
    if it.kind == Kind::Method {
        return format!("{} ({rel}:{line})", it.name);
    }
    // The keyword before the name: `export async function`, `export default class`, `let`.
    let head = &src[it.whole.start_byte()..at.start_byte()];
    let word = head
        .split(|c: char| !c.is_alphanumeric())
        .rfind(|w| matches!(*w, "function" | "class" | "const" | "let" | "var"))
        .unwrap_or("node");
    format!("{word} {} ({rel}:{line})", it.name)
}

/// The refusal of a `node_add` of names the module (or class) has already.
fn refuse_duplicates(place: &str, found: &[String]) -> Result<()> {
    if found.is_empty() {
        return Ok(());
    }
    bail!(
        "{place} has {} already: {}. node_add adds only new nodes, and changed no file; change an existing one with body_set (a function's body, or a class's or constant's whole statement), body_replace or rename, or take it away first with node_remove",
        if found.len() == 1 { "it" } else { "them" },
        found.join(", ")
    )
}

fn add_methods(project: &Project, f: &JsFile, cls: &str, code: &str) -> Result<crate::edit::Change> {
    let wrapped = format!("class __Nodewise {{\n{code}\n}}\n");
    if let Some(e) = syntax_error(&wrapped) {
        bail!("the methods do not parse: {e}");
    }
    let wtree = parse(&wrapped).ok_or_else(|| anyhow!("the methods do not parse"))?;
    let src = read(project, &f.rel)?;
    let tree = parse(&src).ok_or_else(|| anyhow!("{} does not parse", f.rel))?;
    let fitems = items(tree.root_node(), &src);
    let class = fitems
        .iter()
        .find(|i| i.name == cls && i.owner.as_deref() == Some("class"))
        .ok_or_else(|| anyhow!("no class {cls} in {}", f.rel))?;
    let cbody = class.body.child_by_field_name("body").ok_or_else(|| anyhow!("class {cls} has no body"))?;
    let indent = {
        let mut c = cbody.walk();
        cbody
            .named_children(&mut c)
            .next()
            .map(|m| {
                let ls = src[..m.start_byte()].rfind('\n').map_or(0, |i| i + 1);
                src[ls..m.start_byte()].to_string()
            })
            .filter(|s| s.trim().is_empty())
            .unwrap_or_else(|| "  ".into())
    };
    let new_methods: Vec<Item> =
        items(wtree.root_node(), &wrapped).into_iter().filter(|i| i.kind == Kind::Method).collect();
    let found: Vec<String> = new_methods
        .iter()
        .filter_map(|it| {
            let mname = it.name.split_once('.').map(|x| x.1).unwrap_or(&it.name);
            fitems.iter().find(|x| x.kind == Kind::Method && x.name == format!("{cls}.{mname}"))
        })
        .map(|old| described(old, &src, &f.rel))
        .collect();
    refuse_duplicates(cls, &found)?;
    let mut ed = Edits::default();
    let mut added = vec![];
    let mut appended = String::new();
    for it in &new_methods {
        let raw = &wrapped[it.from.0..it.whole.end_byte()];
        let min = raw
            .lines()
            .skip(1)
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.len() - l.trim_start().len())
            .min()
            .unwrap_or(0);
        let first_ind = wrapped[..it.from.0].rsplit('\n').next().map_or(0, |l| l.len());
        let strip = min.min(first_ind.max(min));
        let lines: Vec<String> = raw
            .lines()
            .enumerate()
            .map(|(i, l)| {
                if l.trim().is_empty() {
                    String::new()
                } else if i == 0 {
                    format!("{indent}{}", l.trim_start())
                } else {
                    format!("{indent}{}", &l[strip.min(l.len() - l.trim_start().len())..])
                }
            })
            .collect();
        let t = lines.join("\n");
        let mname = it.name.split_once('.').map(|x| x.1).unwrap_or(&it.name).to_string();
        appended.push('\n');
        appended.push_str(&t);
        appended.push('\n');
        added.push(mname);
    }
    if added.is_empty() {
        bail!("the code has no method to add to {cls}");
    }
    if !appended.is_empty() {
        let close = cbody.end_byte() - 1;
        let ls = src[..close].rfind('\n').map_or(0, |i| i + 1);
        let at = if src[ls..close].trim().is_empty() { ls } else { close };
        let lead = if at == ls { "\n" } else { "\n\n" };
        ed.put(&f.rel, at, at, format!("{lead}{}", appended.trim_start_matches('\n')));
    }
    let files = ed.apply(project, "node_add")?;
    let note = format!("added to {cls}: {}", added.join(", "));
    let first = added.first().cloned().unwrap_or_default();
    Ok(crate::edit::Change {
        op: "node_add".into(),
        node: format!("{}::{}::{cls}.{first}", f.krate, f.module),
        files,
        note,
    })
}

/// Adds import lines to a module, joined to its imports of the same source.
fn use_add(project: &Project, module: &str, line: &str) -> Result<crate::edit::Change> {
    let lay = layout(project);
    let file = lay.file_of(module).cloned().ok_or_else(|| anyhow!("no module `{module}`"))?;
    let t = parse(line).ok_or_else(|| anyhow!("`{line}` does not parse"))?;
    let src = read(project, &file.rel)?;
    let mut ed = Edits::default();
    let ims = imports_of(t.root_node(), line, &lay, &file.rel);
    if ims.is_empty() {
        bail!("`{line}` is no import line");
    }
    for im in ims {
        merge_import(&mut ed, &file.rel, &src, &im.source, &im.names.iter().cloned().collect());
    }
    let files = ed.apply(project, "use_add")?;
    Ok(crate::edit::Change {
        op: "use_add".into(),
        node: module.to_string(),
        files,
        note: format!("{module} imports {}", line.trim()),
    })
}

/// A JavaScript project's own version of a change operation; None for those that are the same
/// as for Rust (the reads, `body_replace`, `body_set`, `replace_in`, `file_set`).
pub fn op(cx: &crate::api::Ctx, name: &str, args: &serde_json::Value) -> Option<Result<serde_json::Value>> {
    if !is_js(&cx.project) {
        return None;
    }
    let s = |i: usize, key: &str| crate::api::str_arg(args, i, key);
    let list = |i: usize, key: &str| -> Result<Vec<String>> {
        match crate::api::arg(args, i, key) {
            Some(serde_json::Value::Array(a)) => {
                Ok(a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            }
            Some(serde_json::Value::String(t)) => Ok(vec![t.clone()]),
            _ => bail!("`{key}` is missing"),
        }
    };
    let opts = |i: usize| crate::api::arg(args, i, "options").cloned().unwrap_or(serde_json::Value::Null);
    // Every name given, as a list or one by one (the plain `== node_move a b <module>` passes each
    // as its own argument), in order.
    let names = || -> Vec<String> {
        let mut out = vec![];
        for v in args.as_array().into_iter().flatten() {
            match v {
                serde_json::Value::Array(a) => {
                    out.extend(a.iter().filter_map(|x| x.as_str().map(str::to_string)))
                }
                serde_json::Value::String(t) => out.push(t.clone()),
                _ => {}
            }
        }
        out
    };
    let last_opts = || {
        args.as_array()
            .and_then(|a| a.iter().rev().find(|v| v.is_object()).cloned())
            .unwrap_or(serde_json::Value::Null)
    };
    let run = || -> Result<crate::edit::Change> {
        let db = cx.db()?;
        match name {
            "rename" => rename(&cx.project, &db, &s(0, "node")?, &s(1, "new_name")?),
            "node_remove" => {
                let o = if args.is_array() { last_opts() } else { opts(1) };
                let nodes = if args.is_array() { names() } else { list(0, "nodes")? };
                remove(
                    &cx.project,
                    &db,
                    &nodes,
                    o["with_callers"].as_bool().unwrap_or(false),
                    o["with_used"].as_bool().unwrap_or(false),
                )
            }
            "node_move" => {
                let (nodes, module) = if args.is_array() {
                    let mut all = names();
                    let m = all.pop().ok_or_else(|| anyhow!("node_move takes node names and a module"))?;
                    (all, m)
                } else {
                    (list(0, "nodes")?, s(1, "module")?)
                };
                if nodes.is_empty() {
                    bail!("node_move takes node names and a module (the last word)");
                }
                node_move(&cx.project, &db, &nodes, &module)
            }
            "node_add" => {
                // No place given: beside its first caller, and said.
                let (module, code, placed) = crate::api::place_args(cx, &db, args)?;
                let after = opts(2)["after"]
                    .as_str()
                    .map(String::from)
                    .or_else(|| placed.as_ref().and_then(|p| p.0.clone()));
                let mut ch = node_add(&cx.project, &db, &module, &code, after.as_deref())?;
                if let Some((_, line)) = placed {
                    ch.note = format!("{}; {line}", ch.note);
                }
                Ok(ch)
            }
            "use_add" => use_add(&cx.project, &s(0, "module")?, &s(1, "path")?),
            "doc_set" => doc_set(&cx.project, &db, &s(0, "target")?, &s(1, "text")?),
            "copies_join" => copies_join(&cx.project, &s(0, "name")?, &s(1, "file")?),
            "placements_from_use" => placements_from_use(&cx.project, &s(0, "node")?),
            other => bail!(
                "`{other}` is for Rust code; JavaScript is changed with body_replace, body_set, node_add, node_remove, node_move, rename, use_add, doc_set and replace_in"
            ),
        }
    };
    match name {
        "rename"
        | "node_remove"
        | "node_move"
        | "node_add"
        | "use_add"
        | "contract_set"
        | "example_add"
        | "example_set"
        | "example_remove"
        | "contract_trim"
        | "signature_set"
        | "visibility_set"
        | "crate_add"
        | "crate_dep"
        | "crate_dep_remove"
        | "doc_set"
        | "use_remove"
        | "rewrite"
        | "debug"
        | "time"
        | "isolate"
        | "copies_join"
        | "placements_from_use" => Some(run().and_then(|ch| crate::api::changed(cx, ch))),
        _ => None,
    }
}

/// The verdict of a change in a project of mods: every changed JavaScript file parses and every
/// changed JSON file (mod.json, a layout) reads. Exits 2 when one fails.
pub fn verdict(project: &Project, files: &[String]) -> Result<()> {
    let changed: BTreeSet<&String> = files.iter().collect();
    let mut problems = vec![];
    crate::timing::part("parse", || {
        for rel in &changed {
            let path = project.root.join(rel);
            let Ok(src) = std::fs::read_to_string(&path) else { continue };
            if is_code_file(&path) {
                if let Some(e) = syntax_error(&src) {
                    problems.push(format!("FAIL {rel}: {e}"));
                }
            } else if rel.ends_with(".json")
                && let Err(e) = serde_json::from_str::<serde_json::Value>(&src)
            {
                problems.push(format!("FAIL {rel}: {e}"));
            }
        }
    });
    if problems.is_empty() {
        crate::record::say(crate::record::verdict_line(
            "passed",
            &format!("check: {} file(s) parse", changed.len()),
        ));
        Ok(())
    } else {
        let line = format!("check: {} file problem(s)", problems.len());
        let mut text = problems;
        text.push(line.clone());
        crate::record::say(nodewise_view::record::Verdict {
            status: "failed".into(),
            line,
            message: Some(text.join("\n")),
            nodes: changed.iter().map(|f| f.to_string()).collect(),
            ..Default::default()
        });
        crate::timing::exit(2);
    }
}

/// `nodewise check` in a project of mods: the verdict over every file of every mod.
pub fn check_all(project: &Project) -> Result<()> {
    let lay = layout(project);
    let mut files: Vec<String> = lay.files.iter().map(|f| f.rel.clone()).collect();
    files.extend(lay.mods.values().map(|d| format!("{d}/mod.json")));
    verdict(project, &files)
}

/// `nodewise setup --ui mods`: nodewise.toml for a folder of mods (kept when there is one), with a
/// shared folder when the project has one.
pub fn setup(root: &std::path::Path) -> Result<Vec<String>> {
    let toml = root.join("nodewise.toml");
    let mut out = vec![];
    let guess = if root.join("shared").is_dir() { Some("shared".to_string()) } else { guess_shared(root) };
    if toml.exists() {
        // The one `nodewise setup` writes first, or the project's own: `[ui] kind` and `[js]` set in it.
        let text = std::fs::read_to_string(&toml)?;
        let mut doc: toml_edit::DocumentMut =
            text.parse().map_err(|e| anyhow!("nodewise.toml does not read: {e}"))?;
        match doc.get("ui").and_then(|u| u.get("kind")).and_then(|k| k.as_str()) {
            Some("mods") => out.push("nodewise.toml: kept as it is".to_string()),
            Some(other) => {
                bail!("nodewise.toml has `[ui] kind = \"{other}\"`: a project of mods has `kind = \"mods\"`")
            }
            None => {
                if doc.get("ui").is_none() {
                    doc["ui"] = toml_edit::table();
                }
                doc["ui"]["kind"] = toml_edit::value("mods");
                if let Some(g) = &guess
                    && doc.get("js").is_none()
                {
                    doc["js"] = toml_edit::table();
                    doc["js"]["shared"] = toml_edit::value(g.as_str());
                }
                std::fs::write(&toml, doc.to_string())?;
                out.push("nodewise.toml: `[ui] kind = \"mods\"` set".to_string());
            }
        }
    } else {
        let shared = match &guess {
            Some(g) => format!("shared = \"{g}\"\n"),
            None => "# shared = \"shared\"   (a folder of modules copied into the mods that import them)\n"
                .to_string(),
        };
        std::fs::write(
            &toml,
            format!(
                "# Rules for nodewise: a project of JavaScript mods. nodewise reads and changes its JavaScript, keeps\n# the copies of shared modules in the mods, and checks that each changed file parses.\nexclude = [\".nodewise\", \"node_modules\", \"target\"]\n\n[ui]\nkind = \"mods\"\n\n[js]\n{shared}"
            ),
        )?;
        out.push("nodewise.toml: written (`[ui] kind = \"mods\"`)".to_string());
    }
    let p = Project::open(root)?;
    let lay = layout(&p);
    if let (Some(s), Some(g)) = (&lay.shared, &guess)
        && s == g
    {
        out.push(format!("shared folder: `{s}`, set as `[js] shared` (its items are one more placement of the nodes the mods share)"));
    }
    let db = build(&p)?;
    let copies: usize = db.placements.values().filter(|v| v.len() > 1).map(|v| v.len()).sum();
    out.push(format!(
        "mods: {} ({}); shared nodes: {} (the same code in several files: one node each, {} placements); no shared folder is needed for them",
        lay.mods.len(),
        lay.mods.keys().cloned().collect::<Vec<_>>().join(", "),
        db.placements.keys().filter(|k| !k.contains('.')).count(),
        copies
    ));
    Ok(out)
}

/// The folder whose modules the mods hold copies of (`lib/`, `shared/`): outside every mod, the one
/// with the most `.js` files that a mod holds byte for byte.
fn guess_shared(root: &std::path::Path) -> Option<String> {
    use std::path::{Path, PathBuf};
    let skip = |n: &str| {
        n == "target"
            || n == ".git"
            || n == ".nodewise"
            || n == "node_modules"
            || n.starts_with('.') && n.len() > 1
    };
    let walk = || {
        walkdir::WalkDir::new(root).max_depth(4).into_iter().filter_entry(move |e| {
            e.depth() == 0 || !(e.file_type().is_dir() && skip(&e.file_name().to_string_lossy()))
        })
    };
    let mods: Vec<PathBuf> = walk()
        .flatten()
        .filter(|e| e.file_name() == "mod.json")
        .filter_map(|e| e.path().parent().map(Path::to_path_buf))
        .collect();
    let is_js = |p: &Path| p.extension().is_some_and(|x| x == "js" || x == "mjs");
    let mut in_mods: std::collections::HashSet<Vec<u8>> = Default::default();
    for e in walk().flatten().filter(|e| {
        e.file_type().is_file() && is_js(e.path()) && mods.iter().any(|m| e.path().starts_with(m))
    }) {
        if let Ok(b) = std::fs::read(e.path())
            && b.len() > 40
        {
            in_mods.insert(b);
        }
    }
    let mut counts: BTreeMap<PathBuf, usize> = Default::default();
    for e in walk().flatten().filter(|e| {
        e.file_type().is_file() && is_js(e.path()) && !mods.iter().any(|m| e.path().starts_with(m))
    }) {
        if std::fs::read(e.path()).is_ok_and(|b| in_mods.contains(&b))
            && let Some(d) = e.path().parent()
            && d != root
        {
            *counts.entry(d.to_path_buf()).or_default() += 1;
        }
    }
    let (dir, _) = counts.into_iter().max_by_key(|(d, n)| (*n, std::cmp::Reverse(d.components().count())))?;
    Some(dir.strip_prefix(root).ok()?.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An add of a name the module has already (a function, a constant, a `let`, a class, another
    /// kind with the name, a method of the class) is refused with where the node is, and changes
    /// no file; a new method goes into the class.
    #[test]
    fn a_node_added_with_a_name_the_module_has_is_refused_and_changes_nothing() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-fixtures/js-node-add-duplicate");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("nodewise.toml"), "exclude = [\".nodewise\"]\n\n[ui]\nkind = \"mods\"\n")
            .unwrap();
        std::fs::write(root.join("app/mod.json"), "{}\n").unwrap();
        let util = "// A module.\n\nexport function pad(s) {\n  return s;\n}\n\nexport const LIMIT = 3;\n\nlet count = 0;\n\nexport class Tally {\n  bump() {\n    count += 1;\n  }\n}\n";
        std::fs::write(root.join("app/util.js"), util).unwrap();
        let p = Project::open(&root).unwrap();
        assert!(is_js(&p));
        let read = || std::fs::read_to_string(root.join("app/util.js")).unwrap();
        for (module, code, names) in [
            ("app::util", "export function pad(s) {\n  return s + 1;\n}\n", "function pad (app/util.js:3)"),
            ("app::util", "export const LIMIT = 4;\n", "const LIMIT (app/util.js:7)"),
            ("app::util", "let count = 5;\n", "let count (app/util.js:9)"),
            ("app::util", "export class Tally {\n  other() {}\n}\n", "class Tally (app/util.js:11)"),
            ("app::util", "function Tally() {}\n", "class Tally (app/util.js:11)"),
            // With a new node beside it: nothing is added.
            (
                "app::util",
                "export function fresh() {}\n\nexport const LIMIT = 4;\n",
                "const LIMIT (app/util.js:7)",
            ),
            ("app::util::Tally", "bump() {\n  count += 2;\n}\n", "Tally.bump (app/util.js:12)"),
        ] {
            let db = crate::index::open(&p).unwrap();
            let err = format!("{:#}", node_add(&p, &db, module, code, None).unwrap_err());
            assert!(err.contains(names) && err.contains("changed no file"), "{code}: {err}");
            assert_eq!(read(), util, "{code}");
        }
        let db = crate::index::open(&p).unwrap();
        node_add(&p, &db, "app::util::Tally", "reset() {\n  count = 0;\n}\n", None).unwrap();
        assert!(read().contains("count += 1;\n  }\n\n  reset() {"), "{}", read());
    }

    /// A JavaScript project of one mod with `app/main.js` holding `src`, in a fresh folder.
    fn js_fixture(name: &str, src: &str) -> (std::path::PathBuf, Project) {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-fixtures").join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("nodewise.toml"), "exclude = [\".nodewise\"]\n\n[ui]\nkind = \"mods\"\n")
            .unwrap();
        std::fs::write(root.join("app/mod.json"), "{}\n").unwrap();
        std::fs::write(root.join("app/view.js"), "export class View {}\n").unwrap();
        std::fs::write(root.join("app/main.js"), src).unwrap();
        let p = Project::open(&root).unwrap();
        (root, p)
    }

    const CLASSES: &str = "import { View } from \"./view.js\";\n\n// The spaces.\nexport default class Spaces extends View {\n  render() {\n    return 1;\n  }\n}\n\nexport class Plain {\n  go() {\n    return 2;\n  }\n}\n\nclass Bare {\n  run() {\n    return 3;\n  }\n}\n";

    /// `node_add` that makes a new file writes it as given: the header comment first, then the
    /// imports in their order, then the nodes.
    #[test]
    fn node_add_of_a_new_file_keeps_its_header_and_imports_at_the_top() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (root, p) = js_fixture("js-node-add-new-file", CLASSES);
        std::fs::write(root.join("app/util.js"), "export function pad(s) {\n  return s;\n}\n").unwrap();
        let code = "// Dragging spaces.\n\nimport { View } from \"./view.js\";\nimport { pad } from \"./util.js\";\n\nexport function drag(x) {\n  return pad(x);\n}\n\nexport class Handle extends View {}\n";
        let db = crate::index::open(&p).unwrap();
        node_add(&p, &db, "app::drag", code, None).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("app/drag.js")).unwrap(), code);
    }

    /// `body_set` on a class (`export default class`, `export class`, `class`) takes the whole
    /// statement, the class alone (its `export` stays) or its braces.
    #[test]
    fn body_set_replaces_a_javascript_class() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (root, p) = js_fixture("js-body-set-class", CLASSES);
        let read = || std::fs::read_to_string(root.join("app/main.js")).unwrap();
        let cases = [
            (
                "app::main::Spaces",
                "export default class Spaces extends View {\n  render() {\n    return 10;\n  }\n}",
                "// The spaces.\nexport default class Spaces extends View {\n  render() {\n    return 10;\n  }\n}\n",
            ),
            (
                "app::main::Spaces",
                "class Spaces extends View {\n  render() {\n    return 11;\n  }\n}",
                "// The spaces.\nexport default class Spaces extends View {\n  render() {\n    return 11;\n  }\n}\n",
            ),
            (
                "app::main::Spaces",
                "{\n  render() {\n    return 12;\n  }\n\n  other() {}\n}",
                "// The spaces.\nexport default class Spaces extends View {\n  render() {\n    return 12;\n  }\n\n  other() {}\n}\n",
            ),
            (
                "app::main::Plain",
                "export class Plain {\n  go() {\n    return 20;\n  }\n}",
                "\nexport class Plain {\n  go() {\n    return 20;\n  }\n}\n",
            ),
            (
                "app::main::Plain",
                "class Plain {\n  go() {\n    return 21;\n  }\n}",
                "\nexport class Plain {\n  go() {\n    return 21;\n  }\n}\n",
            ),
            (
                "app::main::Plain",
                "{\n  go() {\n    return 22;\n  }\n}",
                "\nexport class Plain {\n  go() {\n    return 22;\n  }\n}\n",
            ),
            (
                "app::main::Bare",
                "class Bare {\n  run() {\n    return 30;\n  }\n}",
                "\nclass Bare {\n  run() {\n    return 30;\n  }\n}\n",
            ),
            (
                "app::main::Bare",
                "{\n  run() {\n    return 31;\n  }\n}",
                "\nclass Bare {\n  run() {\n    return 31;\n  }\n}\n",
            ),
        ];
        for (node, code, want) in cases {
            std::fs::write(root.join("app/main.js"), CLASSES).unwrap();
            let db = crate::index::open(&p).unwrap();
            crate::edit::body_set(&p, &db, node, code).unwrap_or_else(|e| panic!("{node} `{code}`: {e:#}"));
            assert!(read().contains(want), "{node} `{code}`:\n{}", read());
        }
        // Another class's name is refused, and nothing changes.
        std::fs::write(root.join("app/main.js"), CLASSES).unwrap();
        let db = crate::index::open(&p).unwrap();
        let err = format!(
            "{:#}",
            crate::edit::body_set(&p, &db, "app::main::Plain", "class Other {}").unwrap_err()
        );
        assert!(err.contains("rename"), "{err}");
        assert_eq!(read(), CLASSES);
    }

    /// A body given with a comment before its braces, or before the whole method, keeps the
    /// comment at the start of the body.
    #[test]
    fn body_set_keeps_a_comment_that_starts_a_javascript_body() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (root, p) = js_fixture("js-body-set-comment", CLASSES);
        let read = || std::fs::read_to_string(root.join("app/main.js")).unwrap();
        let want = "  go() {\n    // Keep.\n    return 9;\n  }\n";
        for code in [
            "// Keep.\n{\n  return 9;\n}",
            "// Keep.\ngo() {\n  return 9;\n}",
            "// Keep.\nreturn 9;",
            "{\n  // Keep.\n  return 9;\n}",
            "go() {\n  // Keep.\n  return 9;\n}",
            "// Keep.\n{ return 9; }",
        ] {
            std::fs::write(root.join("app/main.js"), CLASSES).unwrap();
            let db = crate::index::open(&p).unwrap();
            crate::edit::body_set(&p, &db, "app::main::Plain.go", code)
                .unwrap_or_else(|e| panic!("`{code}`: {e:#}"));
            assert!(read().contains(want), "`{code}`:\n{}", read());
        }
        std::fs::write(root.join("app/main.js"), CLASSES).unwrap();
        let db = crate::index::open(&p).unwrap();
        crate::edit::body_set(&p, &db, "app::main::Spaces.render", "/* Two\n   lines. */\n{\n  return 9;\n}")
            .unwrap();
        assert!(
            read().contains("  render() {\n    /* Two\n       lines. */\n    return 9;\n  }\n"),
            "{}",
            read()
        );
    }
}
