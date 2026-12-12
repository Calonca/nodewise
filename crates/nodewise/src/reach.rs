//! What reaches what, as rust-analyzer resolves it: the definition of every name written in every
//! item, asked of the resident server and kept in `.nodewise/reach.json`. A change asks again only for the
//! items it touches and those whose names it may have made mean something else. Nothing is matched by
//! name: an item with a name rust-analyzer cannot resolve (in a `macro_rules!` body) is marked so.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Node, hash_hex};
use nodewise_core::rust::parse;

/// The form of `reach.json`: another is read anew.
const VERSION: u32 = 2;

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

#[derive(Clone, Default, Serialize, Deserialize)]
struct File {
    hash: String,
    /// Its private `use` and `mod` lines: they reach its module and those below.
    uses: String,
    /// What else is outside its items: `pub use`, macros' calls, `#![…]`.
    pub loose: String,
    impls: Vec<Impl>,
    #[serde(default)]
    inner: String,
    /// What its `pub use` lines re-export: their users read it through this file.
    #[serde(default)]
    exports: BTreeSet<String>,
    #[serde(default)]
    exports_pending: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Graph {
    #[serde(default)]
    version: u32,
    pub units: BTreeMap<String, Unit>,
    files: BTreeMap<String, File>,
    /// Units whose users' names may mean something else now.
    moved: BTreeSet<String>,
    #[serde(skip)]
    links: HashMap<String, BTreeSet<String>>,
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
        let text = src.get(n.span.start_byte..n.span.end_byte).unwrap_or("");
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

/// What a file's new text makes rust-analyzer read again, besides the items that changed.
#[derive(Debug, Default, PartialEq)]
struct Reread {
    /// Its module and those below it (a private `use` or `mod` line).
    module: bool,
    /// All of its crate (`#![...]`).
    krate: bool,
    /// What uses what it defines or re-exports outside its items (`pub use`, a macro's call).
    users: bool,
}

fn reread(old: &File, new: &Scan) -> Reread {
    Reread { module: old.uses != new.uses, krate: old.inner != new.inner, users: old.loose != new.loose }
}

impl Graph {
    /// The graph of the files as they are, or why rust-analyzer could not give it.
    pub fn now(project: &Project, db: &Db) -> Result<Graph, String> {
        let path = project.state_dir().join("reach.json");
        let mut g = Graph::load(&std::fs::read(&path).unwrap_or_default());
        let r = g.update(project, db);
        let _ = std::fs::write(&path, serde_json::to_vec(&g).unwrap_or_default());
        r?;
        g.link(db);
        Ok(g)
    }

    /// The graph kept in `reach.json`. What the project's code names in it is the project's: a change of
    /// its build files (`Cargo.lock`) or of the compiler keeps it (the tests' keys hold those).
    fn load(bytes: &[u8]) -> Graph {
        let g: Graph = serde_json::from_slice(bytes).unwrap_or_default();
        if g.version != VERSION { Graph { version: VERSION, ..Graph::default() } } else { g }
    }

    fn update(&mut self, project: &Project, db: &Db) -> Result<(), String> {
        let mut by_file: HashMap<&str, Vec<&Node>> = HashMap::new();
        for n in &db.nodes {
            by_file.entry(n.file.as_str()).or_default().push(n);
        }
        let none = vec![];
        let read = |f: &str| std::fs::read_to_string(project.root.join(f)).unwrap_or_default();
        let mut scans: HashMap<String, Scan> = HashMap::new();
        let known: BTreeSet<&str> = db.files.iter().map(|f| f.path.as_str()).collect();
        let first = self.files.is_empty();
        // The modules whose names may mean something else: (crate, module); and crates.
        let mut modules: Vec<(&str, &str)> = vec![];
        let mut crates: BTreeSet<&str> = BTreeSet::new();
        let gone: Vec<String> = self.files.keys().filter(|f| !known.contains(f.as_str())).cloned().collect();
        for f in &gone {
            // What used it is read again.
            if let Some(old) = self.files.remove(f) {
                self.moved.extend(old.exports);
            }
            self.moved.extend(self.units.iter().filter(|(_, u)| &u.file == f).map(|(id, _)| id.clone()));
            self.units.retain(|_, u| &u.file != f);
        }
        for f in &db.files {
            if self.files.get(&f.path).is_some_and(|x| x.hash == f.hash) {
                continue;
            }
            let src = read(&f.path);
            let s = scan(&src, &f.path, by_file.get(f.path.as_str()).unwrap_or(&none));
            let old = self.files.remove(&f.path);
            let mut impls = vec![];
            for (i, _, _) in &s.impls {
                let was = old.iter().flat_map(|o| &o.impls).find(|o| o.hash == i.hash);
                impls.push(was.cloned().unwrap_or_else(|| i.clone()));
            }
            if let Some(old) = &old {
                for o in old.impls.iter().filter(|o| !impls.iter().any(|i| i.hash == o.hash)) {
                    self.moved.extend(o.to.iter().cloned());
                }
                let r = reread(old, &s);
                if r.module {
                    modules.push((&f.krate, &f.module));
                }
                if r.krate {
                    crates.insert(&f.krate);
                }
                if r.users {
                    self.moved.insert(loose_id(&f.path));
                    self.moved.extend(old.exports.iter().cloned());
                }
            }
            let (exports, exports_pending) = match &old {
                Some(o) if o.loose == s.loose && !o.exports_pending => (o.exports.clone(), false),
                _ => (BTreeSet::new(), true),
            };
            let before: Vec<(String, Unit)> = self
                .units
                .iter()
                .filter(|(_, u)| u.file == f.path)
                .map(|(k, u)| (k.clone(), u.clone()))
                .collect();
            for (id, u) in &before {
                if s.units.get(id).is_none_or(|n| n.shape != u.shape) {
                    self.moved.insert(id.clone());
                }
                self.units.remove(id);
            }
            let before: BTreeMap<String, Unit> = before.into_iter().collect();
            for (id, u) in &s.units {
                let mut u = u.clone();
                if let Some(o) = before.get(id).filter(|o| o.hash == u.hash) {
                    u.to = o.to.clone();
                    u.unknown = o.unknown;
                    u.pending = o.pending;
                }
                self.units.insert(id.clone(), u);
            }
            self.files.insert(
                f.path.clone(),
                File {
                    hash: f.hash.clone(),
                    uses: s.uses.clone(),
                    loose: s.loose.clone(),
                    impls,
                    inner: s.inner.clone(),
                    exports,
                    exports_pending,
                },
            );
            scans.insert(f.path.clone(), s);
        }
        if !first {
            for f in &db.files {
                let below = modules.iter().any(|(k, m)| {
                    *k == f.krate
                        && (m.is_empty() || f.module == *m || f.module.starts_with(&format!("{m}::")))
                });
                if below || crates.contains(f.krate.as_str()) {
                    self.pend(|u| u.file == f.path);
                    for i in &mut self.files.get_mut(&f.path).into_iter().flat_map(|x| &mut x.impls) {
                        i.pending = true;
                    }
                }
            }
        }
        loop {
            self.ask(project, db, &by_file, &mut scans)?;
            // What the new `impl`s are for: it has other methods now.
            for i in self.files.values_mut().flat_map(|f| &mut f.impls).filter(|i| i.fresh) {
                i.fresh = false;
                if !first {
                    self.moved.extend(i.to.iter().cloned());
                }
            }
            if self.moved.is_empty() {
                return Ok(());
            }
            self.link(db);
            let mut users: HashMap<&str, Vec<&str>> = HashMap::new();
            for (from, tos) in &self.links {
                for to in tos {
                    users.entry(to).or_default().push(from);
                }
            }
            let mut seen: BTreeSet<String> = BTreeSet::new();
            let mut todo: Vec<&str> = self.moved.iter().map(String::as_str).collect();
            while let Some(at) = todo.pop() {
                if seen.insert(at.to_string()) {
                    todo.extend(users.get(at).into_iter().flatten());
                }
            }
            self.moved.clear();
            for (id, u) in &mut self.units {
                u.pending |= seen.contains(id);
            }
        }
    }

    fn pend(&mut self, which: impl Fn(&Unit) -> bool) {
        for u in self.units.values_mut().filter(|u| which(u)) {
            u.pending = true;
        }
    }

    /// Asks rust-analyzer about the pending units and headers.
    fn ask(
        &mut self,
        project: &Project,
        db: &Db,
        by_file: &HashMap<&str, Vec<&Node>>,
        scans: &mut HashMap<String, Scan>,
    ) -> Result<(), String> {
        let none = vec![];
        let files: BTreeSet<String> = self
            .units
            .values()
            .filter(|u| u.pending)
            .map(|u| u.file.clone())
            .chain(
                self.files
                    .iter()
                    .filter(|(_, f)| f.exports_pending || f.impls.iter().any(|i| i.pending))
                    .map(|(p, _)| p.clone()),
            )
            .collect();
        let total = files.len();
        let mut batch: Vec<(String, usize)> = vec![];
        let mut in_batch: Vec<String> = vec![];
        for (k, f) in files.iter().enumerate() {
            let s = scans.entry(f.clone()).or_insert_with(|| {
                scan(
                    &std::fs::read_to_string(project.root.join(f)).unwrap_or_default(),
                    f,
                    by_file.get(f.as_str()).unwrap_or(&none),
                )
            });
            for (id, names) in &s.names {
                if self.units.get(id).is_some_and(|u| u.pending) {
                    batch.extend(names.iter().map(|n| (f.clone(), n.0)));
                }
            }
            for (i, (_, all, _)) in s.impls.iter().enumerate() {
                if self.files[f].impls.get(i).is_some_and(|x| x.pending) {
                    batch.extend(all.iter().map(|n| (f.clone(), n.0)));
                }
            }
            if self.files[f].exports_pending {
                batch.extend(s.exports.iter().map(|n| (f.clone(), n.0)));
            }
            in_batch.push(f.clone());
            if batch.len() < 4000 && k + 1 < total {
                continue;
            }
            let queries = std::mem::take(&mut batch);
            let answers = if queries.is_empty() {
                vec![]
            } else {
                crate::lsp::definitions(project, queries.clone())
                    .map_err(|e| format!("{:#}", crate::lsp::refused(&format!("{e:#}"))))?
            };
            if answers.len() != queries.len() {
                return Err(format!("{:#}", crate::lsp::refused("it gave fewer answers than it was asked")));
            }
            let known: BTreeSet<&str> = db.files.iter().map(|f| f.path.as_str()).collect();
            let said: HashMap<(String, usize), Vec<(String, usize)>> =
                queries.into_iter().zip(answers).collect();
            // The units a name is defined in; None: it has no definition rust-analyzer knows, or one in
            // code nodewise does not.
            let resolve = |f: &str, n: &Name| -> Option<Vec<String>> {
                let places = said.get(&(f.to_string(), n.0)).filter(|p| !p.is_empty())?;
                let mut out = vec![];
                for (file, byte) in places {
                    if file.is_empty() {
                        continue;
                    }
                    if !known.contains(file.as_str()) {
                        return None;
                    }
                    // A module's name is at its file's start.
                    if *byte > 0 {
                        out.push(unit_at(by_file.get(file.as_str()).unwrap_or(&none), file, *byte));
                    }
                }
                Some(out)
            };
            for f in std::mem::take(&mut in_batch) {
                let s = &scans[&f];
                for (id, u) in self.units.iter_mut().filter(|(_, u)| u.file == f && u.pending) {
                    u.to.clear();
                    (u.unknown, u.pending) = (false, false);
                    for n in s.names.get(id).into_iter().flatten() {
                        match resolve(&f, n) {
                            Some(tos) => u.to.extend(tos.into_iter().filter(|t| t != id)),
                            None if n.1 => {
                                if std::env::var_os("NODEWISE_REACH_LOG").is_some() {
                                    let src =
                                        std::fs::read_to_string(project.root.join(&f)).unwrap_or_default();
                                    eprintln!(
                                        "not resolved: {f}:{} {:?} in {id}",
                                        src[..n.0].matches('\n').count() + 1,
                                        src[n.0..].chars().take(16).collect::<String>()
                                    );
                                }
                                u.unknown = true;
                            }
                            None => {}
                        }
                    }
                }
                let Some(file) = self.files.get_mut(&f) else { continue };
                if file.exports_pending {
                    file.exports_pending = false;
                    file.exports = s.exports.iter().filter_map(|n| resolve(&f, n)).flatten().collect();
                    // What uses them now may have used others before (those are in `moved` already).
                    self.moved.extend(file.exports.iter().cloned());
                }
                for ((_, all, on), i) in s.impls.iter().zip(&mut file.impls).filter(|(_, i)| i.pending) {
                    i.pending = false;
                    i.to = all.iter().filter_map(|n| resolve(&f, n)).flatten().collect();
                    i.on = on.iter().filter_map(|n| resolve(&f, n)).flatten().collect();
                }
            }
        }
        Ok(())
    }

    /// Every link: the names', and those no name shows.
    fn link(&mut self, db: &Db) {
        let mut links: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (id, u) in &self.units {
            links.entry(id.clone()).or_default().extend(u.to.iter().cloned());
        }
        for i in self.files.values().flat_map(|f| &f.impls) {
            for m in &i.members {
                links.entry(m.clone()).or_default().extend(i.on.iter().cloned());
            }
            // What reaches a type or a trait may call any of its impls' methods (`dyn`, an operator, `Drop`).
            if i.is_trait {
                for t in &i.to {
                    links.entry(t.clone()).or_default().extend(i.members.iter().cloned());
                }
            }
        }
        // A trait's method reaches the trait: which impl's it is, no name tells.
        for t in db.nodes.iter().filter(|t| t.owner.as_deref() == Some("trait")) {
            for n in db.nodes.iter().filter(|n| {
                n.file == t.file
                    && t.span.start_byte < n.span.start_byte
                    && n.span.end_byte <= t.span.end_byte
            }) {
                links.entry(n.id.clone()).or_default().insert(t.id.clone());
            }
        }
        self.links = links;
    }

    /// A unit and all it reaches.
    pub fn from<'a>(&'a self, id: &'a str) -> BTreeSet<&'a str> {
        let mut seen = BTreeSet::new();
        let mut todo = vec![id];
        while let Some(at) = todo.pop() {
            if seen.insert(at) {
                todo.extend(self.links.get(at).into_iter().flatten().map(String::as_str));
            }
        }
        seen
    }

    /// A file's text outside its items, as a hash: all of it, and without its private `use` and `mod` lines.
    pub fn around(&self, file: &str) -> (String, String) {
        self.files.get(file).map_or_else(Default::default, |f| {
            let impls: Vec<&str> = f.impls.iter().map(|i| i.hash.as_str()).collect();
            let loose = hash_hex(format!("{}{impls:?}", f.loose).as_bytes());
            (hash_hex(format!("{loose}{}", f.uses).as_bytes()), loose)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scanned(src: &str) -> (File, Scan) {
        let read = nodewise_core::rust::read_file(
            src,
            "src/lib.rs",
            "a",
            "",
            &nodewise_core::config::Rules::default(),
        );
        let s = scan(src, "src/lib.rs", &read.nodes.iter().collect::<Vec<_>>());
        let f =
            File { uses: s.uses.clone(), loose: s.loose.clone(), inner: s.inner.clone(), ..File::default() };
        (f, s)
    }

    const LIB: &str = "#![allow(dead_code)]\nuse std::fmt;\npub mod util;\npub use util::zero;\nthread_local! { static SEEN: u8 = 0; }\n\npub fn one() -> u8 {\n    1\n}\n";

    fn reread_after(from: &str, to: &str) -> Reread {
        let (old, _) = scanned(LIB);
        let (_, new) = scanned(&LIB.replace(from, to));
        reread(&old, &new)
    }

    #[test]
    fn a_re_export_rereads_its_users_not_the_project() {
        assert_eq!(
            reread_after("pub use util::zero;", "pub use util::{zero, two};"),
            Reread { users: true, ..Reread::default() }
        );
        assert_eq!(
            reread_after("static SEEN: u8 = 0;", "static SEEN: u8 = 1;"),
            Reread { users: true, ..Reread::default() }
        );
    }

    #[test]
    fn a_crate_attribute_rereads_its_crate_and_a_use_line_its_module() {
        assert_eq!(
            reread_after("#![allow(dead_code)]", "#![allow(unused)]"),
            Reread { krate: true, users: true, ..Reread::default() }
        );
        assert_eq!(
            reread_after("use std::fmt;", "use std::fmt::Write;"),
            Reread { module: true, ..Reread::default() }
        );
        assert_eq!(reread_after("    1\n", "    2\n"), Reread::default());
    }

    #[test]
    fn the_graph_outlives_a_change_of_the_build_files() {
        let g = Graph {
            version: VERSION,
            units: [("a::one".to_string(), Unit::default())].into(),
            ..Graph::default()
        };
        let kept = Graph::load(&serde_json::to_vec(&g).unwrap());
        assert!(kept.units.contains_key("a::one"));
    }
}
