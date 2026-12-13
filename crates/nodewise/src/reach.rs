//! A file taken apart into units (its items, and what it holds outside them) with a hash of each, to
//! tell what a change touched: the tests a change reaches are then asked of rust-analyzer from those
//! units up (`own_tests.rs`).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

use nodewise_core::db::{Kind, Node, hash_hex};
use nodewise_core::rust::parse;

/// An item (by its node's id), or what a file holds outside its items (`@<file>`).
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Unit {
    pub file: String,
    pub hash: String,
    /// What of it others' names depend on: a function's signature, all of anything else.
    shape: String,
    /// The units its names are defined in.
    to: BTreeSet<String>,
    /// It has names rust-analyzer cannot resolve.
    pub unknown: bool,
    /// To be asked about.
    pending: bool,
}

/// The header of an `impl` block.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Impl {
    hash: String,
    is_trait: bool,
    members: BTreeSet<String>,
    /// What the header names, and of that what the type it is for does.
    to: BTreeSet<String>,
    on: BTreeSet<String>,
    pending: bool,
    /// Not in the graph before: it may change what others' names mean.
    fresh: bool,
}

/// A name in a file: its byte, and whether not resolving it matters.
type Name = (usize, bool);

/// A file's source, taken apart.
pub struct Scan {
    pub units: BTreeMap<String, Unit>,
    names: HashMap<String, Vec<Name>>,
    impls: Vec<(Impl, Vec<Name>, Vec<Name>)>,
    pub uses: String,
    pub loose: String,
    /// The file's `#![...]`.
    inner: String,
    /// The names its `pub use` lines re-export.
    exports: Vec<Name>,
}

impl Scan {
    pub fn headers(&self) -> Vec<&str> {
        self.impls.iter().map(|(i, _, _)| i.hash.as_str()).collect()
    }
}

pub fn loose_id(file: &str) -> String {
    format!("@{file}")
}

/// The unit a place is in: the innermost item around it, or the file's rest.
pub fn unit_at(nodes: &[&Node], file: &str, byte: usize) -> String {
    nodes
        .iter()
        .filter(|n| n.span.start_byte <= byte && byte < n.span.end_byte)
        .min_by_key(|n| n.span.end_byte - n.span.start_byte)
        .map_or_else(|| loose_id(file), |n| n.id.clone())
}

pub fn scan(src: &str, file: &str, nodes: &[&Node]) -> Scan {
    let nodes: Vec<&Node> =
        nodes.iter().copied().filter(|n| !matches!(n.kind, Kind::Manifest | Kind::BuildScript)).collect();
    let mut out = Scan {
        units: BTreeMap::new(),
        names: HashMap::new(),
        impls: vec![],
        uses: String::new(),
        loose: String::new(),
        inner: String::new(),
        exports: vec![],
    };
    let mut texts: BTreeMap<&str, (String, String)> = BTreeMap::new();
    for n in &nodes {
        // Without the nodes inside it (a trait's methods): those are units of their own, and a change in
        // one is no change of the node around it.
        let (a, b) = (n.span.start_byte, n.span.end_byte);
        let mut inner: Vec<(usize, usize, &str)> = nodes
            .iter()
            .filter(|m| {
                a <= m.span.start_byte
                    && m.span.end_byte <= b
                    && (m.span.start_byte, m.span.end_byte) != (a, b)
            })
            .map(|m| (m.span.start_byte, m.span.end_byte, m.id.as_str()))
            .collect();
        inner.sort();
        let mut own = String::new();
        let mut at = a;
        for (s, e, id) in inner {
            if s < at {
                continue;
            }
            own.push_str(src.get(at..s).unwrap_or(""));
            own.push_str(id);
            at = e;
        }
        own.push_str(src.get(at..b).unwrap_or(""));
        let text = own.as_str();
        let (all, shape) = texts.entry(&n.id).or_default();
        all.push_str(text);
        // (What `impl Trait` hides is the body's.)
        let function =
            n.signature.contains("fn ") && !n.returns.as_deref().is_some_and(|r| r.contains("impl "));
        shape.push_str(if function { &n.shape_fingerprint } else { text });
    }
    for (id, (all, shape)) in texts {
        out.units.insert(
            id.to_string(),
            Unit {
                file: file.into(),
                hash: hash_hex(all.as_bytes()),
                shape: hash_hex(shape.as_bytes()),
                pending: true,
                ..Unit::default()
            },
        );
    }
    let tree = parse(src);
    let mut todo = vec![(tree.root_node(), Around::default())];
    while let Some((x, mut around)) = todo.pop() {
        let kind = x.kind();
        if kind.ends_with("_comment") {
            continue;
        }
        let owner = unit_at(&nodes, file, x.start_byte());
        let outside = owner.starts_with('@');
        match kind {
            "lifetime" | "label" | "fragment_specifier" | "metavariable" => continue,
            "attribute_item" | "inner_attribute_item" => {
                if kind == "inner_attribute_item" && outside {
                    out.inner.push_str(&src[x.byte_range()]);
                }
                around.soft = true;
                around.uses |= kind == "attribute_item";
            }
            "macro_invocation" => {
                around.soft |= x.child_by_field_name("macro").is_some_and(|m| &src[m.byte_range()] == "cfg")
            }
            "use_declaration" | "extern_crate_declaration" if outside => {
                let public = x.child(0).is_some_and(|c| c.kind() == "visibility_modifier");
                let text = if public { &mut out.loose } else { &mut out.uses };
                text.push_str(&src[x.byte_range()]);
                if public {
                    names_in(x, src, usize::MAX, &mut out.exports);
                }
                continue;
            }
            "mod_item" if outside => {
                let body = x.child_by_field_name("body");
                out.uses.push_str(&src[x.start_byte()..body.map_or(x.end_byte(), |b| b.start_byte())]);
                if let Some(b) = body {
                    todo.push((b, around));
                }
                continue;
            }
            "impl_item" if outside => {
                let Some(body) = x.child_by_field_name("body") else { continue };
                let members: BTreeSet<String> = nodes
                    .iter()
                    .filter(|n| body.start_byte() <= n.span.start_byte && n.span.end_byte <= body.end_byte())
                    .map(|n| n.id.clone())
                    .collect();
                let header = &src[x.start_byte()..body.start_byte()];
                let mut all = vec![];
                let mut on = vec![];
                names_in(x, src, body.start_byte(), &mut all);
                if let Some(t) = x.child_by_field_name("type") {
                    names_in(t, src, usize::MAX, &mut on);
                }
                let hash = hash_hex(format!("{header}{members:?}").as_bytes());
                let is_trait = x.child_by_field_name("trait").is_some();
                // What it holds that is no item (an associated constant) is in the file's rest.
                let mut members = members;
                if is_trait {
                    members.insert(loose_id(file));
                }
                out.impls.push((
                    Impl { hash, is_trait, members, pending: true, fresh: true, ..Impl::default() },
                    all,
                    on,
                ));
                todo.push((body, around));
                continue;
            }
            _ => {}
        }
        if x.child_count() == 0 || kind == "string_literal" || kind == "raw_string_literal" {
            let text = &src[x.byte_range()];
            if outside && !matches!(text, "{" | "}" | ";" | ",") {
                let to = if around.uses { &mut out.uses } else { &mut out.loose };
                to.push_str(text);
                to.push(' ');
            }
            let names = out.names.entry(owner).or_default();
            if kind.contains("string") {
                names
                    .extend(string_names(text, around.soft).into_iter().map(|b| (x.start_byte() + b, false)));
            } else if let Some(hard) = is_name(kind, text) {
                names.push((x.start_byte(), hard && !around.soft));
            }
            continue;
        }
        let mut c = x.walk();
        let children: Vec<_> = x.children(&mut c).collect();
        // Pushed back to front: read in order.
        todo.extend(children.into_iter().rev().map(|k| (k, around)));
    }
    out.units.entry(loose_id(file)).or_insert_with(|| Unit {
        file: file.into(),
        hash: hash_hex(out.loose.as_bytes()),
        shape: hash_hex(out.loose.as_bytes()),
        pending: true,
        ..Unit::default()
    });
    out
}

#[derive(Clone, Copy, Default)]
struct Around {
    /// In an attribute: its names are its macro's own as often as not.
    soft: bool,
    uses: bool,
}

/// Whether a syntax leaf is a name to ask about, and whether not resolving it matters.
fn is_name(kind: &str, text: &str) -> Option<bool> {
    match kind {
        "identifier" | "type_identifier" | "field_identifier" | "shorthand_field_identifier" => {}
        _ => return None,
    }
    match text {
        // Its type is the header's (`Impl::on`).
        "Self" | "_" => None,
        // The language's own words (in a macro's call the grammar takes them for names), and `json!`'s.
        "as" | "async" | "await" | "box" | "break" | "const" | "continue" | "dyn" | "else" | "enum"
        | "extern" | "fn" | "for" | "if" | "impl" | "in" | "let" | "loop" | "match" | "mod" | "move"
        | "mut" | "pub" | "ref" | "return" | "self" | "super" | "crate" | "static" | "struct" | "trait"
        | "type" | "unsafe" | "use" | "where" | "while" | "yield" | "true" | "false" | "null" => None,
        "bool" | "char" | "str" | "u8" | "u16" | "u32" | "u64" | "u128" | "usize" | "i8" | "i16" | "i32"
        | "i64" | "i128" | "isize" | "f32" | "f64" => Some(false),
        _ => Some(true),
    }
}

fn names_in(x: tree_sitter::Node, src: &str, until: usize, out: &mut Vec<Name>) {
    if x.start_byte() >= until
        || x.kind().ends_with("_comment")
        || matches!(x.kind(), "lifetime" | "attribute_item")
    {
        return;
    }
    if x.child_count() == 0 {
        if is_name(x.kind(), &src[x.byte_range()]).is_some() {
            out.push((x.start_byte(), false));
        }
        return;
    }
    let mut c = x.walk();
    for k in x.children(&mut c) {
        names_in(k, src, until, out);
    }
}

// contract string_names
//   example string_names("\"a {LIMIT} {{no}} {x:>3} {}\"", false) = [4, 19]
//   example string_names("\"util::zero\"", true) = [1, 7]
//   example string_names("\"not a path\"", true) = []
/// The places in a string that may name code: what a format string captures, and in an attribute
/// a path (`#[serde(default = "zero")]`).
fn string_names(text: &str, attribute: bool) -> Vec<usize> {
    let mut out = vec![];
    let part = |c: char| c.is_alphanumeric() || c == '_';
    if attribute {
        let inside = text.trim_start_matches(['r', '#']).trim_matches(['"', '#']);
        let at = text.find(inside).unwrap_or(0);
        if !inside.is_empty()
            && inside
                .split("::")
                .all(|p| p.starts_with(|c: char| c.is_alphabetic() || c == '_') && p.chars().all(part))
        {
            let mut b = at;
            for p in inside.split("::") {
                out.push(b);
                b += p.len() + 2;
            }
        }
        return out;
    }
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'{' {
            if b.get(i + 1) == Some(&b'{') {
                i += 2;
                continue;
            }
            let rest = &text[i + 1..];
            let word = rest.find(|c| !part(c)).unwrap_or(rest.len());
            if word > 0
                && !rest.starts_with(|c: char| c.is_ascii_digit())
                && rest[word..].starts_with(['}', ':'])
            {
                out.push(i + 1);
            }
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(src: &str) -> BTreeMap<String, String> {
        let read = nodewise_core::rust::read_file(src, "src/lib.rs", "k", "", &Default::default());
        let nodes: Vec<&Node> = read.nodes.iter().collect();
        scan(src, "src/lib.rs", &nodes).units.into_iter().map(|(id, u)| (id, u.hash)).collect()
    }

    #[test]
    fn a_change_inside_a_default_method_is_no_change_of_its_trait() {
        let before = units("pub trait T {\n    fn m(&self) -> i32 {\n        1\n    }\n}\n");
        let after = units("pub trait T {\n    fn m(&self) -> i32 {\n        2\n    }\n}\n");
        assert_eq!(before.keys().collect::<Vec<_>>(), ["@src/lib.rs", "k::T", "k::T.m"]);
        assert_eq!(before["k::T"], after["k::T"], "the trait did not change");
        assert_ne!(before["k::T.m"], after["k::T.m"], "its method did");
        let renamed = units("pub trait U {\n    fn m(&self) -> i32 {\n        1\n    }\n}\n");
        assert!(!renamed.contains_key("k::T"));
    }
}
