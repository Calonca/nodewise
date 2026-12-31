//! The database: nodes and links, held in memory, saved to `.nodewise/db.bin`, and always rebuildable
//! from the committed files.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

pub const DB_VERSION: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Function,
    Method,
    Type,
    Component,
    Constant,
    /// A Cargo.toml, the workspace's or a crate's, whole.
    Manifest,
    /// A crate's build script (`build.rs`), whole.
    BuildScript,
    /// A test function (`#[test]`, or any function of a test module or file): shown and changed
    /// through nodewise, never checked.
    Test,
    /// A `macro_rules!` definition.
    Macro,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Function => "function",
            Kind::Method => "method",
            Kind::Type => "type",
            Kind::Component => "component",
            Kind::Constant => "constant",
            Kind::Manifest => "manifest",
            Kind::BuildScript => "build script",
            Kind::Test => "test",
            Kind::Macro => "macro",
        }
    }
    /// Kinds that must carry a contract when a crate is converted.
    pub fn needs_contract(self) -> bool {
        !matches!(self, Kind::Constant | Kind::Manifest | Kind::BuildScript | Kind::Test | Kind::Macro)
    }
}

/// A place in a file: lines are 1-based, bytes 0-based and end-exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Span {
    pub start_line: usize,
    pub end_line: usize,
    pub start_byte: usize,
    pub end_byte: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Param {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContractRef {
    /// The block's text, comment marks stripped.
    pub text: String,
    /// The block in the file (from `// contract` to its last line).
    pub span: Span,
    /// Why the block does not parse, if it does not.
    pub error: Option<String>,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    /// `crate::module::name`, unique in the project. Methods: `crate::module::Type.method`.
    pub id: String,
    /// `parse`, or `Expr.eval` for a method.
    pub name: String,
    pub kind: Kind,
    #[serde(rename = "crate")]
    pub krate: String,
    pub module: String,
    pub file: String,
    /// The whole item, attributes and doc comments included (not the contract block).
    pub span: Span,
    /// The body in braces, for a function; the whole item for a type.
    pub body: Span,
    /// The name's position (line 1-based, column 0-based), where the language server defines it.
    pub name_at: (usize, usize),
    /// The signature as written, on one line.
    pub signature: String,
    pub params: Vec<Param>,
    pub returns: Option<String>,
    /// For a method: its type. For a type: what it is (struct, enum, alias, trait).
    pub owner: Option<String>,
    /// For a method: the trait it implements, if any.
    #[serde(default)]
    pub trait_impl: Option<String>,
    pub public: bool,
    /// Hash of the body's tokens (comments and spacing ignored).
    pub fingerprint: String,
    /// Hash of the signature.
    pub shape_fingerprint: String,
    pub contract: Option<ContractRef>,
    /// Enum variants or struct fields, for a type: (name, type text).
    #[serde(default)]
    pub members: Vec<(String, String)>,
    #[serde(default)]
    pub doc: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    Calls,
    Uses,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Link {
    pub from: String,
    pub to: String,
    pub kind: LinkKind,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: String,
    #[serde(rename = "crate")]
    pub krate: String,
    pub module: String,
    pub hash: String,
    /// Hash of what the file gives the rest of the project besides its nodes: its modules, its re-exports,
    /// the nodes the compiler uses.
    #[serde(default)]
    pub gives: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Db {
    pub version: u32,
    /// The project's folder, set when the database is opened (not saved).
    #[serde(skip)]
    pub root: String,
    pub files: Vec<FileInfo>,
    /// (Shared: a copy of the database costs nothing until its nodes or links change.)
    pub nodes: Arc<Vec<Node>>,
    /// The links in use: from SCIP where it has run on the current files, else from names.
    pub links: Arc<Vec<Link>>,
    /// Links as SCIP found them, at its last run.
    pub scip_links: Arc<Vec<Link>>,
    /// Links as the name resolver finds them.
    pub name_links: Arc<Vec<Link>>,
    /// Files changed since SCIP last ran: their nodes' links come from names until `nodewise index`.
    pub scip_stale: BTreeSet<String>,
    pub scip_ran: bool,
    /// Contract blocks that belong to no node: (name, file, line).
    #[serde(default)]
    pub orphans: Vec<(String, String, usize)>,
    /// The background run of the language server whose links are in (`.nodewise/scip.json`'s stamp).
    #[serde(default)]
    pub scip_stamp: String,
    /// The file hashes when `scip_links` was built: reverting a file clears it from `scip_stale`.
    #[serde(default)]
    pub scip_hashes: BTreeMap<String, String>,
    /// JavaScript: a node several mods hold (the same code in several files) and where each copy
    /// is, the node's own file first.
    #[serde(default)]
    pub placements: BTreeMap<String, Vec<(String, Span)>>,
    /// JavaScript: links are exact (the TypeScript server, scope, imports) or unknown, never by name.
    #[serde(default)]
    pub js: bool,
    /// JavaScript: a member call whose receiver nothing resolved (`x.render()`), as a link to
    /// every method of that name: it may reach them.
    #[serde(default)]
    pub unknown_links: Vec<Link>,
    /// JavaScript: where the links come from and how old the server's answer is.
    #[serde(default)]
    pub links_note: String,
    /// What is used from outside the project's code. JavaScript: what the host calls (each mod's
    /// default-exported class, its `init`, its `render`). Rust: a `#[global_allocator]`, and a
    /// library's public interface.
    #[serde(default)]
    pub roots: Vec<String>,
    /// Rust: the re-exports (`pub use`, `pub(crate) use`).
    #[serde(default)]
    pub reexports: Vec<Reexport>,
}

/// A name a `use` with a visibility gives its module.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Reexport {
    pub file: String,
    /// `*` for a glob.
    pub name: String,
    /// Reachable from a library's root: part of its public interface.
    pub public: bool,
    /// The nodes it names; none when it names a module, another project's item or a glob.
    pub to: Vec<String>,
}

impl Node {
    /// Whether the node needs a contract with more than its shape: a public function or method,
    /// a method that changes its state (`&mut self`), a component. A private helper does not: its
    /// callers' checks cover it, and its shape comes from the code.
    pub fn needs_more_than_shape(&self) -> bool {
        let public = self.signature.trim_start().starts_with("pub");
        match self.kind {
            Kind::Component => true,
            Kind::Function => public,
            Kind::Method => {
                public || self.params.first().is_some_and(|p| p.name == "self" && p.ty.contains("mut"))
            }
            _ => false,
        }
    }
}

impl Db {
    pub fn load(path: &Path) -> Result<Option<Db>> {
        if let Some(db) = held_db(path) {
            return Ok(Some(db));
        }
        if !path.is_file() {
            return Ok(None);
        }
        let bytes = std::fs::read(path)?;
        // The version comes first: another version's file is not read further.
        if postcard::take_from_bytes::<u32>(&bytes).map(|(v, _)| v) != Ok(DB_VERSION) {
            return Ok(None);
        }
        Ok(postcard::from_bytes(&bytes).ok())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if read_only() || hold_db(path, self) {
            return Ok(());
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, postcard::to_stdvec(self)?)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    pub fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Finds one node by id, by name (`parse`, `Expr.eval`, `Expr::eval`), or by the end of its id.
    pub fn resolve(&self, query: &str) -> Result<&Node> {
        let raw = query.trim().trim_matches('`').trim_end_matches(';').trim_end_matches("()").trim();
        let q = raw.replace("::", ".");
        if let Some(n) = self.nodes.iter().find(|n| n.id == raw || n.id.replace("::", ".") == q) {
            return Ok(n);
        }
        // Tolerate `crate::mod::item` and `krate::main::item` (binary crate root `main.rs`).
        let alt: Option<String> = if let Some(rest) = q.strip_prefix("crate.") {
            Some(rest.to_string())
        } else if q.contains(".main.") {
            Some(q.replacen(".main.", ".", 1))
        } else {
            None
        };
        if let Some(a) = &alt {
            if let Some(n) = self.nodes.iter().find(|n| n.id.replace("::", ".") == *a) {
                return Ok(n);
            }
            let by_alt: Vec<&Node> =
                self.nodes.iter().filter(|n| n.id.replace("::", ".").ends_with(&format!(".{a}"))).collect();
            if by_alt.len() == 1 {
                return Ok(by_alt[0]);
            }
        }
        let by_name: Vec<&Node> = self.nodes.iter().filter(|n| n.name == q).collect();
        if by_name.len() == 1 {
            return Ok(by_name[0]);
        }
        let mut by_suffix: Vec<&Node> = if by_name.is_empty() {
            self.nodes.iter().filter(|n| n.id.replace("::", ".").ends_with(&format!(".{q}"))).collect()
        } else {
            by_name
        };
        // A test is often named as what it tests: the code is meant.
        let is_test = |n: &Node| crate::rust::is_integration_test(&n.file, &n.module);
        if by_suffix.iter().any(|n| !is_test(n)) {
            by_suffix.retain(|n| !is_test(n));
        }
        // Of several, the only one with a contract is meant (a re-export wrapper has none).
        let with_contract: Vec<&&Node> = by_suffix.iter().filter(|n| n.contract.is_some()).collect();
        if by_suffix.len() > 1 && with_contract.len() == 1 {
            return Ok(with_contract[0]);
        }
        match by_suffix.len() {
            1 => Ok(by_suffix[0]),
            0 => {
                let near = nearest_nodes(&self.nodes, &q);
                if near.is_empty() {
                    bail!("no node named `{query}`. `nodewise find <part of a name>` lists nodes")
                }
                bail!("no node named `{query}`. Did you mean: {}", near.join(", "))
            }
            _ => bail!(
                "`{query}` names {} nodes; use one of: {}",
                by_suffix.len(),
                by_suffix
                    .iter()
                    .map(|n| format!("{} ({}:{})", n.id, n.file, n.span.start_line))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    pub fn callers(&self, id: &str) -> Vec<&Link> {
        self.links.iter().filter(|l| l.to == id).collect()
    }

    pub fn callees(&self, id: &str) -> Vec<&Link> {
        self.links.iter().filter(|l| l.from == id).collect()
    }

    /// Every node that reaches `id` through calls, nearest first (for retesting after a contract change).
    pub fn callers_transitive(&self, id: &str) -> Vec<String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut order = vec![];
        let mut queue = vec![id.to_string()];
        while let Some(at) = queue.pop() {
            for l in self.callers(&at) {
                if seen.insert(l.from.clone()) {
                    order.push(l.from.clone());
                    queue.insert(0, l.from.clone());
                }
            }
        }
        order.retain(|x| x != id);
        order
    }

    /// Recomputes `links` from the two sources.
    pub fn merge_links(&mut self) {
        if !self.scip_ran {
            self.links = self.name_links.clone();
            return;
        }
        let ids: BTreeSet<&str> = self.nodes.iter().map(|n| n.id.as_str()).collect();
        let stale_nodes: BTreeSet<&str> =
            self.nodes.iter().filter(|n| self.scip_stale.contains(&n.file)).map(|n| n.id.as_str()).collect();
        let mut out: BTreeSet<Link> = BTreeSet::new();
        for l in self.scip_links.iter() {
            if ids.contains(l.from.as_str())
                && ids.contains(l.to.as_str())
                && !stale_nodes.contains(l.from.as_str())
            {
                out.insert(l.clone());
            }
        }
        for l in self.name_links.iter() {
            if stale_nodes.contains(l.from.as_str()) {
                out.insert(l.clone());
            }
        }
        self.links = Arc::new(out.into_iter().collect());
    }

    /// How the two sources of links differ (on files where SCIP is current).
    pub fn link_diff(&self) -> (Vec<Link>, Vec<Link>) {
        let stale: BTreeSet<&str> =
            self.nodes.iter().filter(|n| self.scip_stale.contains(&n.file)).map(|n| n.id.as_str()).collect();
        let a: BTreeSet<&Link> =
            self.scip_links.iter().filter(|l| !stale.contains(l.from.as_str())).collect();
        let b: BTreeSet<&Link> =
            self.name_links.iter().filter(|l| !stale.contains(l.from.as_str())).collect();
        (a.difference(&b).map(|l| (*l).clone()).collect(), b.difference(&a).map(|l| (*l).clone()).collect())
    }

    pub fn by_id(&self) -> HashMap<&str, &Node> {
        self.nodes.iter().map(|n| (n.id.as_str(), n)).collect()
    }

    pub fn counts(&self) -> BTreeMap<&'static str, (usize, usize)> {
        let mut m: BTreeMap<&'static str, (usize, usize)> = BTreeMap::new();
        for n in self.nodes.iter() {
            let e = m.entry(n.kind.as_str()).or_default();
            e.0 += 1;
            if n.contract.is_some() {
                e.1 += 1;
            }
        }
        m
    }

    /// The method a method overrides: for Rust, its trait's method (required or default); for
    /// JavaScript, the nearest method of that name up the classes it extends. None for a method
    /// that overrides nothing in the project (a base class from a library included).
    pub fn overridden(&self, n: &Node) -> Option<&Node> {
        if n.kind != Kind::Method {
            return None;
        }
        let (ty, m) = n.name.split_once('.')?;
        let method_of = |owner: &str| -> Option<&Node> {
            let name = format!("{owner}.{m}");
            let mut hits =
                self.nodes.iter().filter(|x| x.kind == Kind::Method && x.name == name && x.id != n.id);
            let first = hits.next()?;
            Some(if first.krate == n.krate {
                first
            } else {
                hits.find(|x| x.krate == n.krate).unwrap_or(first)
            })
        };
        if let Some(tr) = &n.trait_impl {
            return method_of(&crate::rust::base_type(tr));
        }
        let class_of = |name: &str, krate: &str, module: Option<&str>| -> Option<&Node> {
            let mut hits = self
                .nodes
                .iter()
                .filter(|x| x.name == name && x.kind != Kind::Method && !x.name.contains('.'));
            let all: Vec<&Node> = hits.by_ref().collect();
            all.iter()
                .find(|x| x.krate == krate && module.is_none_or(|m| x.module == m))
                .or_else(|| all.iter().find(|x| x.krate == krate))
                .or(all.first())
                .copied()
        };
        let mut class = class_of(ty, &n.krate, Some(&n.module))?;
        for _ in 0..32 {
            let base = class.trait_impl.clone()?;
            if let Some(found) = method_of(&base) {
                return Some(found);
            }
            class = class_of(&base, &class.krate, None)?;
        }
        None
    }

    /// Every method that overrides `base`, through several levels (an override of an override).
    pub fn overrides_of(&self, base: &Node) -> Vec<&Node> {
        let m = base.name.rsplit('.').next().unwrap_or(&base.name);
        let same_name: Vec<&Node> = self
            .nodes
            .iter()
            .filter(|n| n.kind == Kind::Method && n.id != base.id && n.name.rsplit('.').next() == Some(m))
            .collect();
        let mut out: Vec<&Node> = vec![];
        let mut todo = vec![base.id.clone()];
        while let Some(id) = todo.pop() {
            for n in &same_name {
                if !out.iter().any(|o| o.id == n.id) && self.overridden(n).is_some_and(|b| b.id == id) {
                    out.push(n);
                    todo.push(n.id.clone());
                }
            }
        }
        out
    }

    /// The top of a method's family: what it overrides, up to the method that overrides nothing.
    pub fn family_base<'a>(&'a self, n: &'a Node) -> &'a Node {
        let mut top = n;
        for _ in 0..32 {
            match self.overridden(top) {
                Some(b) => top = b,
                None => break,
            }
        }
        top
    }
}

pub fn hash_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex()[..16].to_string()
}

/// Levenshtein edit distance between two ASCII/UTF-8 strings.
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Ranks the nearest node ids to an unknown `q` (dots replacing `::`): wrong module prefix,
/// case differences, typos (edit distance), reordered snake_case tokens, or substrings.
fn nearest_nodes(nodes: &[Node], q: &str) -> Vec<String> {
    let ql = q.to_lowercase();
    let tail = ql.rsplit('.').next().unwrap_or(&ql);
    let q_toks: BTreeSet<&str> = tail.split('_').filter(|t| t.len() >= 2).collect();
    let max_dist = (tail.len() / 2).clamp(2, 5);
    let mut scored: Vec<(usize, &Node)> = vec![];
    for n in nodes {
        let name_l = n.name.to_lowercase();
        let short_l = name_l.rsplit('.').next().unwrap_or(&name_l);
        let id_l = n.id.to_lowercase().replace("::", ".");
        let n_toks: BTreeSet<&str> = short_l.split('_').filter(|t| t.len() >= 2).collect();
        let score = if short_l == tail || name_l == ql {
            0
        } else if name_l.ends_with(&format!(".{tail}")) || id_l.ends_with(&format!(".{tail}")) {
            1
        } else if q_toks.len() >= 2 && q_toks == n_toks {
            1
        } else if short_l.contains(tail) || (tail.len() >= 4 && tail.contains(short_l) && short_l.len() >= 3)
        {
            2 + short_l.len().abs_diff(tail.len())
        } else {
            let d_short = edit_distance(tail, short_l);
            let d_name = edit_distance(&ql, &name_l);
            let d = d_short.min(d_name);
            if d <= max_dist {
                10 + d * 3
            } else if !q_toks.is_empty() {
                let shared = q_toks.intersection(&n_toks).count();
                if shared >= 1 && (shared * 2 >= q_toks.len() || shared >= 2) {
                    30 + (q_toks.len() + n_toks.len() - 2 * shared)
                } else {
                    continue;
                }
            } else {
                continue;
            }
        };
        scored.push((score, n));
    }
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.id.len().cmp(&b.1.id.len())).then(a.1.id.cmp(&b.1.id)));
    scored.into_iter().take(6).map(|(_, n)| format!("{} ({}:{})", n.id, n.file, n.span.start_line)).collect()
}

/// Opens in read-only mode while above zero: nothing is saved, no cache or record written, no
/// language server started.
pub static READ_ONLY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether this process reads only: saves, caches, records and servers are left alone.
pub fn read_only() -> bool {
    READ_ONLY.load(std::sync::atomic::Ordering::Relaxed) > 0
}

/// While a change runs (its journal open), the index and the parse cache stay in memory between
/// its operations, and are written once, when it commits (dropped when it is undone).
pub static HELD_DB: std::sync::Mutex<Option<(PathBuf, Db)>> = std::sync::Mutex::new(None);

/// The index a running change holds for `path`, if any.
pub fn held_db(path: &Path) -> Option<Db> {
    HELD_DB.lock().ok()?.as_ref().filter(|(p, _)| p == path).map(|(_, d)| d.clone())
}

/// Keeps the index in memory while a change runs; false when none runs (the caller writes it).
pub fn hold_db(path: &Path, db: &Db) -> bool {
    if !CHANGE_OPEN.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    if let Ok(mut h) = HELD_DB.lock() {
        *h = Some((path.to_path_buf(), db.clone()));
    }
    true
}

/// Whether a change is open (the journal says so when it opens and closes one): while it is, the
/// index is held in memory and written once at its end.
static CHANGE_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set by the journal: a change opens or closes.
pub fn set_change_open(open: bool) {
    CHANGE_OPEN.store(open, std::sync::atomic::Ordering::Relaxed);
}
