//! Reads one Rust file with tree-sitter: its nodes (functions, methods, types, components,
//! constants), each one's shape and body fingerprint, its contract block, and the names its body
//! refers to (for the name resolver).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tree_sitter::{Node as TsNode, Parser, Tree};

use crate::config::Rules;
use crate::db::{ContractRef, Kind, Node, Param, Span, hash_hex};

/// A name a node's body or signature refers to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reference {
    pub from: String,
    pub what: RefKind,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RefKind {
    /// `f(..)`, or `f` passed as a value.
    Name(String),
    /// `a::b::c` (segments).
    Path(Vec<String>),
    /// `x.f(..)`.
    Method(String),
    /// A type name.
    Type(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRead {
    pub nodes: Vec<Node>,
    pub refs: Vec<Reference>,
    /// `use` lines: the name in scope → its path.
    pub imports: HashMap<String, Vec<String>>,
    /// Glob imports (`use super::*`).
    pub globs: Vec<Vec<String>>,
    /// Contract blocks that belong to no node: (the name in their header, their first line).
    pub orphans: Vec<(String, usize)>,
    /// Nodes the compiler itself uses, by an attribute on them (`#[global_allocator]`).
    #[serde(default)]
    pub roots: Vec<String>,
    /// `use` lines with a visibility.
    #[serde(default)]
    pub reexports: Vec<UseOut>,
    /// The `mod`s: (the module it is in, its name, whether it is `pub`).
    #[serde(default)]
    pub mods: Vec<(String, String, bool)>,
}

/// A name a `use` with a visibility gives its module.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UseOut {
    pub module: String,
    /// `pub`, not `pub(crate)` or the like.
    pub public: bool,
    /// `*` for a glob.
    pub name: String,
    pub path: Vec<String>,
}

pub fn parser() -> Parser {
    let mut p = Parser::new();
    p.set_language(&tree_sitter_rust::LANGUAGE.into()).expect("the Rust grammar loads");
    p
}

pub fn parse(src: &str) -> Tree {
    parser().parse(src, None).expect("tree-sitter parses")
}

fn text<'a>(n: TsNode, src: &'a str) -> &'a str {
    n.utf8_text(src.as_bytes()).unwrap_or("")
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").replace("( ", "(").replace(" )", ")")
}

/// Hash of the tokens under `n`, comments and spacing left out.
pub fn token_fingerprint(n: TsNode, src: &str) -> String {
    let mut out = String::new();
    let mut stack = vec![n];
    let mut leaves = vec![];
    while let Some(x) = stack.pop() {
        if x.kind() == "line_comment" || x.kind() == "block_comment" {
            continue;
        }
        if x.child_count() == 0 {
            leaves.push((x.start_byte(), text(x, src)));
        } else {
            for i in (0..x.child_count()).rev() {
                stack.push(x.child(i).unwrap());
            }
        }
    }
    for (_, t) in leaves {
        out.push_str(t);
        out.push(' ');
    }
    hash_hex(out.as_bytes())
}

/// A contract block found in a file.
#[derive(Debug, Clone)]
pub struct Block {
    pub name: String,
    pub text: String,
    pub span: Span,
}

/// Finds the contract blocks of a file: `// contract <name>` and the more indented comment lines
/// under it.
pub fn contract_blocks(src: &str) -> Vec<Block> {
    nodewise_contract::extract_blocks(src, "//")
        .into_iter()
        // `// contract lines are kept...` is prose: a block names one node.
        .filter(|b| b.name.chars().all(|c| c.is_alphanumeric() || "_.:<>".contains(c)))
        .map(|b| Block {
            name: b.name.clone(),
            text: b.text.clone(),
            span: Span {
                start_line: b.start_line,
                end_line: b.end_line,
                start_byte: b.byte_range.start,
                end_byte: b.byte_range.end,
            },
        })
        .collect()
}

/// Whether the byte is inside a string literal of the tree.
pub fn in_string(root: tree_sitter::Node, byte: usize) -> bool {
    let mut n = root.descendant_for_byte_range(byte, byte);
    while let Some(x) = n {
        if matches!(x.kind(), "string_literal" | "raw_string_literal") {
            return true;
        }
        n = x.parent();
    }
    false
}

struct Ctx<'a> {
    src: &'a str,
    file: &'a str,
    krate: &'a str,
    module: String,
    rules: &'a Rules,
    blocks: Vec<Block>,
    out: FileRead,
    /// Inside a test module or file: its functions are tests.
    in_test: bool,
}

/// Whether a file belongs to a crate's integration tests: its `tests/` folder, the module `tests::<file>`
/// (a `src/tests/` is part of the crate).
pub fn is_integration_test(file: &str, module: &str) -> bool {
    module.starts_with("tests::")
        && !file.contains("src/tests/")
        && (file.starts_with("tests/") || file.contains("/tests/"))
}

pub fn read_file(src: &str, file: &str, krate: &str, module: &str, rules: &Rules) -> FileRead {
    let tree = parse(src);
    let mut cx = Ctx {
        src,
        file,
        krate,
        module: module.to_string(),
        rules,
        // Not the text of a string (a test's source, a template).
        blocks: contract_blocks(src)
            .into_iter()
            .filter(|b| !in_string(tree.root_node(), b.span.start_byte))
            .collect(),
        out: FileRead {
            nodes: vec![],
            refs: vec![],
            imports: HashMap::new(),
            globs: vec![],
            orphans: vec![],
            roots: vec![],
            reexports: vec![],
            mods: vec![],
        },
        // A file that is only for tests: an integration test's, or by its own `#![cfg(test)]`, read from the syntax tree (never
        // the text in a string).
        in_test: {
            let root = tree.root_node();
            let mut c = root.walk();
            let found = root.named_children(&mut c).any(|n| {
                n.kind() == "inner_attribute_item" && text(n, src).replace(' ', "") == "#![cfg(test)]"
            });
            found || is_integration_test(file, module)
        },
    };
    walk_items(&mut cx, tree.root_node(), None);
    // A block not right above its node (above an `impl`, or with a blank line after it): the node
    // its header names in this file, when that node has no contract of its own.
    let used: Vec<usize> =
        cx.out.nodes.iter().filter_map(|n| n.contract.as_ref().map(|c| c.span.start_byte)).collect();
    for b in cx.blocks.iter().filter(|b| !used.contains(&b.span.start_byte)) {
        let target =
            cx.out.nodes.iter_mut().find(|n| {
                n.contract.is_none() && (n.name == b.name || n.id.ends_with(&format!("::{}", b.name)))
            });
        match target {
            Some(n) => n.contract = Some(contract_ref(b)),
            None => cx.out.orphans.push((b.name.clone(), b.span.start_line)),
        }
    }
    cx.out
}

fn is_cfg_test(n: TsNode, src: &str) -> bool {
    let mut prev = n.prev_named_sibling();
    while let Some(p) = prev {
        match p.kind() {
            "attribute_item" => {
                let t = text(p, src);
                if t.contains("cfg(test)") || t == "#[test]" {
                    return true;
                }
            }
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        prev = p.prev_named_sibling();
    }
    false
}

/// The item with its attributes and doc comments; the contract block above them, if any.
fn item_extent<'a>(cx: &Ctx, n: TsNode<'a>) -> (Span, Option<Block>, Vec<String>, String) {
    let mut start = n;
    let mut attrs = vec![];
    let mut doc = vec![];
    let mut prev = n.prev_named_sibling();
    while let Some(p) = prev {
        let t = text(p, cx.src);
        let adjacent = p.end_position().row + 1 >= start.start_position().row;
        if !adjacent {
            break;
        }
        match p.kind() {
            "attribute_item" => {
                attrs.push(t.to_string());
                start = p;
            }
            "line_comment" if t.starts_with("///") => {
                doc.insert(0, t.trim_start_matches('/').trim().to_string());
                start = p;
            }
            _ => break,
        }
        prev = p.prev_named_sibling();
    }
    let span = Span {
        start_line: start.start_position().row + 1,
        end_line: n.end_position().row + 1,
        start_byte: start.start_byte(),
        end_byte: n.end_byte(),
    };
    // The block ends on the line just above the item (attributes and doc comments included).
    let block = cx.blocks.iter().find(|b| b.span.end_line + 1 == span.start_line).cloned();
    (span, block, attrs, doc.join(" "))
}

fn span_of(n: TsNode) -> Span {
    Span {
        start_line: n.start_position().row + 1,
        end_line: n.end_position().row + 1,
        start_byte: n.start_byte(),
        end_byte: n.end_byte(),
    }
}

fn walk_items(cx: &mut Ctx, parent: TsNode, impl_of: Option<(&str, Option<&str>)>) {
    let mut cursor = parent.walk();
    let children: Vec<TsNode> = parent.named_children(&mut cursor).collect();
    for n in children {
        // Tests (a `#[test]` function, a `#[cfg(test)]` module): functions become `Kind::Test`,
        // while types, constants, impls and macros inside test modules are indexed too so they can
        // be shown, searched and removed.
        let test = cx.in_test || is_cfg_test(n, cx.src);
        if test {
            match n.kind() {
                "function_item" => {
                    function(cx, n, impl_of);
                    if let Some(last) = cx.out.nodes.last_mut() {
                        last.kind = Kind::Test;
                    }
                }
                "struct_item" | "enum_item" | "type_item" | "union_item" => type_item(cx, n),
                // A trait, and its methods as nodes: required ones (no body) and default ones.
                "trait_item" => {
                    type_item(cx, n);
                    let name = n
                        .child_by_field_name("name")
                        .map(|x| text(x, cx.src).to_string())
                        .unwrap_or_default();
                    if let Some(body) = n.child_by_field_name("body") {
                        walk_items(cx, body, Some((&name, None)));
                    }
                }
                "function_signature_item" if impl_of.is_some() => function(cx, n, impl_of),
                "const_item" | "static_item" => constant(cx, n, impl_of.map(|i| i.0)),
                "macro_definition" => macro_def(cx, n),
                "impl_item" => {
                    let ty =
                        n.child_by_field_name("type").map(|t| base_type(text(t, cx.src))).unwrap_or_default();
                    let tr = n.child_by_field_name("trait").map(|t| text(t, cx.src).to_string());
                    if let Some(body) = n.child_by_field_name("body") {
                        let ty = ty.clone();
                        walk_items(cx, body, Some((&ty, tr.as_deref())));
                    }
                }
                "mod_item" => {
                    if let Some(body) = n.child_by_field_name("body") {
                        let name = n
                            .child_by_field_name("name")
                            .map(|x| text(x, cx.src).to_string())
                            .unwrap_or_default();
                        let saved = cx.module.clone();
                        let was = cx.in_test;
                        cx.module = if saved.is_empty() { name } else { format!("{saved}::{name}") };
                        cx.in_test = true;
                        walk_items(cx, body, None);
                        cx.in_test = was;
                        cx.module = saved;
                    }
                }
                "use_declaration" if cx.in_test => {
                    if let Some(arg) = n.child_by_field_name("argument") {
                        use_tree(cx, arg, vec![]);
                    }
                }
                _ => {}
            }
            continue;
        }
        match n.kind() {
            "function_item" => function(cx, n, impl_of),
            "struct_item" | "enum_item" | "type_item" | "union_item" => type_item(cx, n),
            // A trait, and its methods as nodes: required ones (no body) and default ones.
            "trait_item" => {
                type_item(cx, n);
                let name =
                    n.child_by_field_name("name").map(|x| text(x, cx.src).to_string()).unwrap_or_default();
                if let Some(body) = n.child_by_field_name("body") {
                    walk_items(cx, body, Some((&name, None)));
                }
            }
            "function_signature_item" if impl_of.is_some() => function(cx, n, impl_of),
            "const_item" | "static_item" if impl_of.is_none() => constant(cx, n, None),
            "const_item" => constant(cx, n, impl_of.map(|i| i.0)),
            "macro_definition" => macro_def(cx, n),
            "impl_item" => {
                let ty =
                    n.child_by_field_name("type").map(|t| base_type(text(t, cx.src))).unwrap_or_default();
                let tr = n.child_by_field_name("trait").map(|t| text(t, cx.src).to_string());
                if let Some(body) = n.child_by_field_name("body") {
                    let ty = ty.clone();
                    walk_items(cx, body, Some((&ty, tr.as_deref())));
                }
                if let Some(tr) = &tr {
                    cx.out.refs.push(Reference {
                        from: format!("{}::{}::{}", cx.krate, cx.module, ty).replace(":::", "::"),
                        what: RefKind::Type(base_type(tr)),
                        line: n.start_position().row + 1,
                    });
                }
            }
            "use_declaration" => {
                if let Some(arg) = n.child_by_field_name("argument") {
                    let mut c = n.walk();
                    let visible = n.named_children(&mut c).any(|ch| ch.kind() == "visibility_modifier");
                    let before = visible
                        .then(|| (std::mem::take(&mut cx.out.imports), std::mem::take(&mut cx.out.globs)));
                    use_tree(cx, arg, vec![]);
                    if let Some((imports, globs)) = before {
                        reexports(cx, is_public(n, cx.src));
                        cx.out.imports.extend(imports);
                        cx.out.globs.extend(globs);
                    }
                }
            }
            "mod_item" => {
                if let Some(name) = n.child_by_field_name("name") {
                    cx.out.mods.push((
                        cx.module.clone(),
                        text(name, cx.src).to_string(),
                        is_public(n, cx.src),
                    ));
                }
                // An inline module is its own module: `parent::name`.
                if let Some(body) = n.child_by_field_name("body") {
                    let name = n
                        .child_by_field_name("name")
                        .map(|x| text(x, cx.src).to_string())
                        .unwrap_or_default();
                    let saved = cx.module.clone();
                    cx.module = if saved.is_empty() { name } else { format!("{saved}::{name}") };
                    walk_items(cx, body, None);
                    cx.module = saved;
                }
            }
            _ => {}
        }
    }
}

/// `Vec<Foo>` → `Vec`, `&'a mut Foo` → `Foo`, `crate::x::Foo` → `Foo`.
pub fn base_type(t: &str) -> String {
    let t = t.trim().trim_start_matches('&').trim_start_matches("'_ ").trim_start_matches("mut ").trim();
    let t = t.split('<').next().unwrap_or(t);
    t.rsplit("::").next().unwrap_or(t).trim().to_string()
}

fn node_id(cx: &Ctx, name: &str) -> String {
    if cx.module.is_empty() {
        format!("{}::{}", cx.krate, name)
    } else {
        format!("{}::{}::{}", cx.krate, cx.module, name)
    }
}

fn is_public(n: TsNode, src: &str) -> bool {
    let mut c = n.walk();
    let public =
        n.named_children(&mut c).any(|ch| ch.kind() == "visibility_modifier" && text(ch, src) == "pub");
    public
}

fn function(cx: &mut Ctx, n: TsNode, impl_of: Option<(&str, Option<&str>)>) {
    let Some(name_n) = n.child_by_field_name("name") else { return };
    let fname = text(name_n, cx.src).to_string();
    let (span, block, attrs, doc) = item_extent(cx, n);
    let body = n.child_by_field_name("body");
    let sig_end = body.map(|b| b.start_byte()).unwrap_or(n.end_byte());
    let signature = one_line(&cx.src[n.start_byte()..sig_end]);
    let mut params = vec![];
    if let Some(ps) = n.child_by_field_name("parameters") {
        let mut c = ps.walk();
        for p in ps.named_children(&mut c) {
            match p.kind() {
                "self_parameter" => params.push(Param { name: "self".into(), ty: one_line(text(p, cx.src)) }),
                "parameter" => {
                    let pat = p.child_by_field_name("pattern").map(|x| text(x, cx.src)).unwrap_or("_");
                    let ty =
                        p.child_by_field_name("type").map(|x| one_line(text(x, cx.src))).unwrap_or_default();
                    params.push(Param { name: pat.trim_start_matches("mut ").to_string(), ty });
                }
                _ => {}
            }
        }
    }
    let returns = n.child_by_field_name("return_type").map(|r| one_line(text(r, cx.src)));
    let is_component = impl_of.is_none()
        && (returns.as_deref().is_some_and(|r| cx.rules.ui.component_returns.iter().any(|c| c == r))
            || attrs
                .iter()
                .any(|a| cx.rules.ui.component_attributes.iter().any(|c| a == &format!("#[{c}]"))));
    let (kind, name, owner, trait_impl) = match impl_of {
        Some((ty, tr)) => {
            (Kind::Method, format!("{ty}.{fname}"), Some(ty.to_string()), tr.map(str::to_string))
        }
        None if is_component => (Kind::Component, fname.clone(), None, None),
        None => (Kind::Function, fname.clone(), None, None),
    };
    let id = node_id(cx, &name);
    let fingerprint = body.map(|b| token_fingerprint(b, cx.src)).unwrap_or_else(|| hash_hex(b""));
    // Types named in the signature.
    for field in ["parameters", "return_type"] {
        if let Some(x) = n.child_by_field_name(field) {
            collect_types(cx, x, &id);
        }
    }
    if let Some(b) = body {
        collect_refs(cx, b, &id);
    }
    let contract = block.map(|b| contract_ref(&b));
    cx.out.nodes.push(Node {
        id,
        name,
        kind,
        krate: cx.krate.to_string(),
        module: cx.module.to_string(),
        file: cx.file.to_string(),
        span,
        body: body.map(span_of).unwrap_or_default(),
        name_at: (name_n.start_position().row + 1, name_n.start_position().column),
        shape_fingerprint: hash_hex(signature.as_bytes()),
        signature,
        params,
        returns,
        owner,
        trait_impl,
        public: is_public(n, cx.src) || impl_of.is_some_and(|i| i.1.is_some()),
        fingerprint,
        contract,
        members: vec![],
        doc,
    });
}

pub fn contract_ref(b: &Block) -> ContractRef {
    let error = nodewise_contract::parse_contract(&b.text).err().map(|e| e.to_string());
    ContractRef { text: b.text.clone(), span: b.span, error, fingerprint: hash_hex(b.text.as_bytes()) }
}

fn type_item(cx: &mut Ctx, n: TsNode) {
    let Some(name_n) = n.child_by_field_name("name") else { return };
    let name = text(name_n, cx.src).to_string();
    let (span, block, _attrs, doc) = item_extent(cx, n);
    let what = match n.kind() {
        "struct_item" => "struct",
        "enum_item" => "enum",
        "type_item" => "alias",
        "trait_item" => "trait",
        _ => "union",
    };
    let id = node_id(cx, &name);
    let mut members = vec![];
    if let Some(body) = n.child_by_field_name("body") {
        let mut c = body.walk();
        for m in body.named_children(&mut c) {
            match m.kind() {
                "enum_variant" => {
                    let vname = m.child_by_field_name("name").map(|x| text(x, cx.src)).unwrap_or("");
                    let payload =
                        m.child_by_field_name("body").map(|x| one_line(text(x, cx.src))).unwrap_or_default();
                    members.push((vname.to_string(), payload));
                }
                "field_declaration" => {
                    let fname = m.child_by_field_name("name").map(|x| text(x, cx.src)).unwrap_or("");
                    let ty =
                        m.child_by_field_name("type").map(|x| one_line(text(x, cx.src))).unwrap_or_default();
                    members.push((fname.to_string(), ty));
                }
                "ordered_field_declaration_list" => {}
                _ => {}
            }
        }
        if body.kind() == "ordered_field_declaration_list" {
            let mut c = body.walk();
            for (i, m) in
                body.named_children(&mut c).filter(|m| m.kind() != "visibility_modifier").enumerate()
            {
                members.push((i.to_string(), one_line(text(m, cx.src))));
            }
        }
        collect_types(cx, body, &id);
    }
    if let Some(t) = n.child_by_field_name("type") {
        collect_types(cx, t, &id);
        members.push(("=".into(), one_line(text(t, cx.src))));
    }
    let header_end = n.child_by_field_name("body").map(|b| b.start_byte()).unwrap_or(n.end_byte());
    let signature = one_line(&cx.src[n.start_byte()..header_end]);
    let contract = block.map(|b| contract_ref(&b));
    cx.out.nodes.push(Node {
        id,
        name,
        kind: Kind::Type,
        krate: cx.krate.to_string(),
        module: cx.module.to_string(),
        file: cx.file.to_string(),
        span,
        body: span_of(n),
        name_at: (name_n.start_position().row + 1, name_n.start_position().column),
        shape_fingerprint: hash_hex(signature.as_bytes()),
        signature,
        params: vec![],
        returns: None,
        owner: Some(what.to_string()),
        trait_impl: None,
        public: is_public(n, cx.src),
        fingerprint: token_fingerprint(n, cx.src),
        contract,
        members,
        doc,
    });
}

fn constant(cx: &mut Ctx, n: TsNode, owner: Option<&str>) {
    let Some(name_n) = n.child_by_field_name("name") else { return };
    let cname = text(name_n, cx.src).to_string();
    let name = match owner {
        Some(o) => format!("{o}.{cname}"),
        None => cname,
    };
    let (span, block, attrs, doc) = item_extent(cx, n);
    let id = node_id(cx, &name);
    if attrs.iter().any(|a| a.contains("global_allocator")) {
        cx.out.roots.push(id.clone());
    }
    if let Some(v) = n.child_by_field_name("value") {
        collect_refs(cx, v, &id);
    }
    if let Some(t) = n.child_by_field_name("type") {
        collect_types(cx, t, &id);
    }
    let ty = n.child_by_field_name("type").map(|t| one_line(text(t, cx.src)));
    let signature = one_line(
        &cx.src
            [n.start_byte()..n.child_by_field_name("value").map(|v| v.start_byte()).unwrap_or(n.end_byte())],
    );
    let contract = block.map(|b| contract_ref(&b));
    cx.out.nodes.push(Node {
        id,
        name,
        kind: Kind::Constant,
        krate: cx.krate.to_string(),
        module: cx.module.to_string(),
        file: cx.file.to_string(),
        span,
        body: span_of(n),
        name_at: (name_n.start_position().row + 1, name_n.start_position().column),
        shape_fingerprint: hash_hex(signature.as_bytes()),
        signature: signature.trim_end_matches('=').trim().to_string(),
        params: vec![],
        returns: ty,
        owner: owner.map(str::to_string),
        trait_impl: None,
        public: is_public(n, cx.src),
        fingerprint: token_fingerprint(n, cx.src),
        contract,
        members: vec![],
        doc,
    });
}

fn macro_def(cx: &mut Ctx, n: TsNode) {
    let Some(name_n) = n.child_by_field_name("name") else { return };
    let name = text(name_n, cx.src).to_string();
    let (span, block, attrs, doc) = item_extent(cx, n);
    let id = node_id(cx, &name);
    let signature = format!("macro_rules! {name}");
    let public = attrs.iter().any(|a| a.contains("macro_export"));
    let contract = block.map(|b| contract_ref(&b));
    cx.out.nodes.push(Node {
        id,
        name,
        kind: Kind::Macro,
        krate: cx.krate.to_string(),
        module: cx.module.to_string(),
        file: cx.file.to_string(),
        span,
        body: span_of(n),
        name_at: (name_n.start_position().row + 1, name_n.start_position().column),
        shape_fingerprint: hash_hex(signature.as_bytes()),
        signature,
        params: vec![],
        returns: None,
        owner: None,
        trait_impl: None,
        public,
        fingerprint: token_fingerprint(n, cx.src),
        contract,
        members: vec![],
        doc,
    });
}

fn collect_types(cx: &mut Ctx, n: TsNode, from: &str) {
    let mut stack = vec![n];
    while let Some(x) = stack.pop() {
        if x.kind() == "type_identifier" {
            cx.out.refs.push(Reference {
                from: from.to_string(),
                what: RefKind::Type(text(x, cx.src).to_string()),
                line: x.start_position().row + 1,
            });
        }
        let mut c = x.walk();
        stack.extend(x.named_children(&mut c));
    }
}

fn path_segments(n: TsNode, src: &str) -> Vec<String> {
    text(n, src).split("::").map(|s| s.trim().split('<').next().unwrap_or("").trim().to_string()).collect()
}

/// The names a node binds itself: `let` and `for` patterns, parameters, closure parameters, match
/// arms and `if let`. A use of one is a local, not a link to a node of that name.
pub fn bound_names(n: TsNode, src: &str) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let mut stack = vec![n];
    while let Some(x) = stack.pop() {
        let pattern = match x.kind() {
            "let_declaration" | "for_expression" | "parameter" | "let_condition" | "match_pattern" => {
                x.child_by_field_name("pattern").or_else(|| (x.kind() == "match_pattern").then_some(x))
            }
            "closure_parameters" => Some(x),
            _ => None,
        };
        if let Some(p) = pattern {
            let mut ps = vec![p];
            while let Some(y) = ps.pop() {
                // `Err(e)`, `Point { x, .. }`: the type's name is no binding.
                let is_type = y.parent().is_some_and(|q| {
                    matches!(q.kind(), "tuple_struct_pattern" | "struct_pattern")
                        && q.child_by_field_name("type") == Some(y)
                });
                if y.kind() == "identifier" && !is_type {
                    out.insert(text(y, src).to_string());
                }
                if y.kind() == "scoped_identifier" || is_type {
                    continue;
                }
                let mut c = y.walk();
                ps.extend(y.named_children(&mut c));
            }
        }
        let mut c = x.walk();
        stack.extend(x.named_children(&mut c));
    }
    out
}

fn collect_refs(cx: &mut Ctx, n: TsNode, from: &str) {
    let bound = bound_names(n, cx.src);
    let mut stack = vec![n];
    while let Some(x) = stack.pop() {
        let line = x.start_position().row + 1;
        let mut push = |what| cx.out.refs.push(Reference { from: from.to_string(), what, line });
        match x.kind() {
            "type_identifier" => push(RefKind::Type(text(x, cx.src).to_string())),
            "identifier" => {
                let parent = x.parent().map(|p| p.kind()).unwrap_or("");
                // Not a field name, a binding or part of a path (paths are read whole).
                let called = parent == "call_expression"
                    && x.parent().and_then(|p| p.child_by_field_name("function")) == Some(x);
                let local = bound.contains(text(x, cx.src)) && !called;
                if !local
                    && !matches!(
                        parent,
                        "scoped_identifier"
                            | "field_expression"
                            | "let_declaration"
                            | "parameter"
                            | "closure_parameters"
                            | "shorthand_field_initializer"
                            | "field_initializer"
                            | "macro_invocation"
                    )
                {
                    push(RefKind::Name(text(x, cx.src).to_string()))
                }
            }
            "scoped_identifier" => {
                if x.parent().map(|p| p.kind()) != Some("scoped_identifier") {
                    push(RefKind::Path(path_segments(x, cx.src)))
                }
            }
            "field_expression" => {
                if x.parent().map(|p| p.kind()) == Some("call_expression")
                    && x.parent().and_then(|p| p.child_by_field_name("function")) == Some(x)
                {
                    if let Some(f) = x.child_by_field_name("field") {
                        push(RefKind::Method(text(f, cx.src).to_string()))
                    }
                }
            }
            "macro_invocation" => {
                // Arguments of `format!`, `vec!` and the like are token trees: read the names in them.
                let mut c = x.walk();
                for ch in x.named_children(&mut c) {
                    if ch.kind() == "token_tree" {
                        token_tree_refs(cx, ch, from);
                    }
                }
            }
            _ => {}
        }
        let mut c = x.walk();
        stack.extend(x.named_children(&mut c));
    }
}

fn token_tree_refs(cx: &mut Ctx, n: TsNode, from: &str) {
    let mut c = n.walk();
    let kids: Vec<TsNode> = n.children(&mut c).collect();
    for (i, k) in kids.iter().enumerate() {
        if k.kind() == "identifier" {
            let next = kids.get(i + 1).map(|x| x.kind());
            let prev = if i > 0 { kids.get(i - 1).map(|x| x.kind()) } else { None };
            if next == Some("token_tree") && prev != Some(".") {
                cx.out.refs.push(Reference {
                    from: from.to_string(),
                    what: RefKind::Name(text(*k, cx.src).to_string()),
                    line: k.start_position().row + 1,
                });
            } else if next == Some("token_tree") && prev == Some(".") {
                cx.out.refs.push(Reference {
                    from: from.to_string(),
                    what: RefKind::Method(text(*k, cx.src).to_string()),
                    line: k.start_position().row + 1,
                });
            }
        } else if k.kind() == "token_tree" {
            token_tree_refs(cx, *k, from);
        }
    }
}

/// Takes down the names just read from one `use` with a visibility.
fn reexports(cx: &mut Ctx, public: bool) {
    let module = cx.module.clone();
    for (name, path) in &cx.out.imports {
        let (mut name, mut path) = (name.clone(), path.clone());
        // `inner::{self}`: the module itself.
        if path.len() > 1 && path.last().is_some_and(|s| s == "self") {
            path.pop();
            if name == "self" {
                name = path.last().cloned().unwrap_or_default();
            }
        }
        cx.out.reexports.push(UseOut { module: module.clone(), public, name, path });
    }
    for path in &cx.out.globs {
        cx.out.reexports.push(UseOut {
            module: module.clone(),
            public,
            name: "*".into(),
            path: path.clone(),
        });
    }
}

fn use_tree(cx: &mut Ctx, n: TsNode, prefix: Vec<String>) {
    match n.kind() {
        "identifier" | "crate" | "self" | "super" => {
            let name = text(n, cx.src).to_string();
            let mut p = prefix;
            p.push(name.clone());
            cx.out.imports.insert(name, p);
        }
        "scoped_identifier" => {
            let mut p = prefix;
            p.extend(path_segments(n, cx.src));
            let last = p.last().cloned().unwrap_or_default();
            cx.out.imports.insert(last, p);
        }
        "use_as_clause" => {
            let path = n.child_by_field_name("path").map(|x| path_segments(x, cx.src)).unwrap_or_default();
            let alias =
                n.child_by_field_name("alias").map(|x| text(x, cx.src).to_string()).unwrap_or_default();
            let mut p = prefix;
            p.extend(path);
            cx.out.imports.insert(alias, p);
        }
        "use_wildcard" => {
            let mut p = prefix;
            let t = text(n, cx.src).trim_end_matches("::*").trim_end_matches('*').to_string();
            p.extend(t.split("::").filter(|s| !s.is_empty()).map(str::to_string));
            cx.out.globs.push(p);
        }
        "scoped_use_list" => {
            let mut p = prefix;
            if let Some(path) = n.child_by_field_name("path") {
                p.extend(path_segments(path, cx.src));
            }
            if let Some(list) = n.child_by_field_name("list") {
                use_tree(cx, list, p);
            }
        }
        "use_list" => {
            let mut c = n.walk();
            let kids: Vec<TsNode> = n.named_children(&mut c).collect();
            for k in kids {
                use_tree(cx, k, prefix.clone());
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_global_allocator_is_used_by_its_attribute() {
        let src = "#[global_allocator]\nstatic ALLOC: System = System;\n\nstatic OTHER: u8 = 1;\n";
        assert_eq!(read_file(src, "src/main.rs", "app", "", &Rules::default()).roots, ["app::ALLOC"]);
    }
}
