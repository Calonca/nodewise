//! Notes on the code a change wrote, and the project's own rules: `[notes]` (long functions, too
//! many parameters, deep nesting, bodies like another node's, unused nodes) and `[[rule]]` in nodewise.toml,
//! each a note or a refusal. From the cache of per-node facts (`.nodewise/notes-cache.json`), so a change
//! compares only its own nodes against the stored ones.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use nodewise_core::config::{Limit, Project};
use nodewise_core::db::{Db, Kind, Node};

/// How many hashes a body's sketch keeps (its smallest shingle hashes).
const SKETCH: usize = 64;

/// What the notes need of a node, kept per file in .nodewise/notes-cache.json.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Facts {
    pub id: String,
    pub file: String,
    pub line: usize,
    /// Lines of the body.
    pub lines: usize,
    pub params: usize,
    /// Braces nested inside the body.
    pub depth: usize,
    pub tokens: usize,
    /// The body's tokens, hashed.
    pub hash: u64,
    /// The smallest hashes of its runs of four tokens.
    pub sketch: Vec<u64>,
    /// A unit of code (a function in any form, a method): hash and sketch are of its normalised
    /// tokens (`crate::clones::unit`), so its name, form and local names do not count.
    #[serde(default)]
    pub unit: bool,
    /// The same with literal values kept: two units equal in `hash` and not here differ only in
    /// their strings and numbers.
    #[serde(default)]
    pub lit_hash: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct Cache {
    /// nodewise itself: another build of nodewise may hash otherwise.
    nodewise: String,
    files: BTreeMap<String, (String, Vec<Facts>)>,
}

/// The code tokens of a text, with their bytes: comments left out, each string one token, a
/// macro with its `!`.
pub fn tokens(src: &str, js: bool) -> Vec<(usize, &str)> {
    let b = src.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
        } else if c == b'"'
            || c == b'\x60'
            || (c == b'\'' && (js || b.get(i + 2) == Some(&b'\'') || b.get(i + 1) == Some(&b'\\')))
        {
            let s = i;
            i += 1;
            while i < b.len() && b[i] != c {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            out.push((s, &src[s..i]));
        } else if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80 {
            let s = i;
            while i < b.len()
                && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$' || b[i] >= 0x80)
            {
                i += 1;
            }
            if !js && i < b.len() && b[i] == b'!' && b.get(i + 1) != Some(&b'=') {
                i += 1;
            }
            out.push((s, &src[s..i]));
        } else {
            out.push((i, &src[i..i + 1]));
            i += 1;
        }
    }
    out
}

fn hash_of<T: std::hash::Hash>(t: &T) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

/// The facts of a node from its file's text.
fn facts_of(n: &Node, src: &str) -> Facts {
    let js = n.file.ends_with(".js");
    let body = src.get(n.body.start_byte..n.body.end_byte.min(src.len())).unwrap_or("");
    let raw: Vec<&str> = tokens(body, js).into_iter().map(|(_, t)| t).collect();
    let whole = src.get(n.span.start_byte..n.span.end_byte.min(src.len())).unwrap_or("");
    // Normalised once with its literal values, which are then erased (their type kept).
    let lit = if matches!(n.kind, Kind::Function | Kind::Method | Kind::Constant) {
        crate::clones::unit_with(whole, js, false)
    } else {
        None
    };
    let unit: Option<Vec<String>> = lit.as_ref().map(|l| {
        l.iter()
            .map(|x| {
                if x.starts_with('"') || x.starts_with('\'') || x.starts_with('`') {
                    "\"\"".to_string()
                } else if x.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    "0".to_string()
                } else {
                    x.clone()
                }
            })
            .collect()
    });
    let owned: Vec<String> = unit.clone().unwrap_or_else(|| raw.iter().map(|t| t.to_string()).collect());
    let toks: Vec<&str> = owned.iter().map(String::as_str).collect();
    let (mut d, mut depth) = (0usize, 0usize);
    for t in &raw {
        if *t == "{" {
            d += 1;
            depth = depth.max(d);
        } else if *t == "}" {
            d = d.saturating_sub(1);
        }
    }
    let mut sketch: Vec<u64> =
        toks.windows(4).map(|w| hash_of(&w)).collect::<BTreeSet<_>>().into_iter().take(SKETCH).collect();
    sketch.sort_unstable();
    Facts {
        id: n.id.clone(),
        file: n.file.clone(),
        line: n.span.start_line,
        lines: body.lines().count(),
        params: n.params.iter().filter(|p| p.name != "self" && !p.name.ends_with("self")).count(),
        depth: depth.saturating_sub(1),
        tokens: toks.len(),
        hash: hash_of(&toks),
        sketch,
        unit: unit.is_some(),
        lit_hash: lit.map(|u| hash_of(&u)).unwrap_or(0),
    }
}

/// How much two sketches share (Jaccard, estimated from the smallest hashes of both).
fn similarity(a: &[u64], b: &[u64]) -> f64 {
    // Both sorted: walk the union's smallest hashes, counting those both hold.
    let (mut i, mut j, mut taken, mut both) = (0, 0, 0usize, 0usize);
    while taken < SKETCH && (i < a.len() || j < b.len()) {
        match (a.get(i), b.get(j)) {
            (Some(x), Some(y)) if x == y => {
                both += 1;
                i += 1;
                j += 1;
            }
            (Some(x), Some(y)) if x < y => i += 1,
            (Some(_), None) => i += 1,
            _ => j += 1,
        }
        taken += 1;
    }
    if taken == 0 { 0.0 } else { both as f64 / taken as f64 }
}

/// Every node's facts: from the cache for files whose hash it holds, read again for the others.
pub fn all_facts(project: &Project, db: &Db) -> BTreeMap<String, Facts> {
    let path = project.state_dir().join("notes-cache.json");
    let me = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .map(|t| format!("{t:?}"))
        .unwrap_or_default();
    let old: Cache = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(|c: &Cache| c.nodewise == me)
        .unwrap_or_default();
    let mut by_file: BTreeMap<&str, Vec<&Node>> = BTreeMap::new();
    for n in db.nodes.iter() {
        by_file.entry(n.file.as_str()).or_default().push(n);
    }
    let mut new = Cache { nodewise: me, files: BTreeMap::new() };
    let mut changed = false;
    for f in &db.files {
        let nodes = by_file.get(f.path.as_str()).cloned().unwrap_or_default();
        match old.files.get(&f.path) {
            Some((h, facts)) if *h == f.hash && facts.len() == nodes.len() => {
                new.files.insert(f.path.clone(), (h.clone(), facts.clone()));
            }
            _ => {
                let src = std::fs::read_to_string(project.root.join(&f.path)).unwrap_or_default();
                new.files.insert(
                    f.path.clone(),
                    (f.hash.clone(), nodes.iter().map(|n| facts_of(n, &src)).collect()),
                );
                changed = true;
            }
        }
    }
    if changed || new.files.len() != old.files.len() {
        let _ = std::fs::create_dir_all(project.state_dir());
        if let Ok(t) = serde_json::to_string(&new) {
            let _ = std::fs::write(&path, t);
        }
    }
    new.files.into_values().flat_map(|(_, v)| v).map(|f| (f.id.clone(), f)).collect()
}

/// The text of a node's code, tokens joined (comments and spacing left out).
fn joined(src: &str, js: bool) -> String {
    tokens(src, js).into_iter().map(|(_, t)| t).collect::<Vec<_>>().join(" ")
}

/// The nodes a change wrote: their code was not in their file before it. Also, for JavaScript, a
/// placement of a shared node written in a file (the node, the file).
pub fn written(
    project: &Project,
    db: &Db,
    originals: &BTreeMap<PathBuf, Option<Vec<u8>>>,
) -> (Vec<String>, Vec<(String, String)>) {
    // Each file as it was: its text, and its tokens joined (a node only reflowed is not written).
    let mut before: BTreeMap<String, Option<(String, String)>> = BTreeMap::new();
    for (p, b) in originals {
        let Ok(rel) = p.strip_prefix(&project.root) else { continue };
        let js = rel.extension().is_some_and(|x| x == "js");
        before.insert(
            rel.to_string_lossy().to_string(),
            b.as_ref().map(|b| {
                let raw = String::from_utf8_lossy(b).to_string();
                let j = joined(&raw, js);
                (raw, j)
            }),
        );
    }
    let mut raws: BTreeMap<String, String> = BTreeMap::new();
    let mut raw = |file: &str, s: usize, e: usize| -> String {
        let src = raws
            .entry(file.to_string())
            .or_insert_with(|| std::fs::read_to_string(project.root.join(file)).unwrap_or_default());
        src.get(s..e.min(src.len())).unwrap_or("").to_string()
    };
    let mut srcs: BTreeMap<String, String> = BTreeMap::new();
    let mut text = |file: &str, s: usize, e: usize| -> String {
        let src = srcs
            .entry(file.to_string())
            .or_insert_with(|| std::fs::read_to_string(project.root.join(file)).unwrap_or_default());
        joined(src.get(s..e.min(src.len())).unwrap_or(""), file.ends_with(".js"))
    };
    let mut nodes = vec![];
    for n in db.nodes.iter() {
        let Some(old) = before.get(&n.file) else { continue };
        // Its text as it was, or the same tokens: a node's tokens taken alone can differ from the
        // file's (a regex, a template), so the text is looked for first.
        if old.as_ref().is_some_and(|(r, _)| r.contains(&raw(&n.file, n.span.start_byte, n.span.end_byte))) {
            continue;
        }
        let t = text(&n.file, n.span.start_byte, n.span.end_byte);
        if old.as_ref().is_none_or(|(_, o)| !o.contains(&t)) {
            nodes.push(n.id.clone());
        }
    }
    let mut placed = vec![];
    for (id, places) in &db.placements {
        for (file, span) in places.iter().skip(1) {
            let Some(old) = before.get(file) else { continue };
            if old.as_ref().is_some_and(|(r, _)| r.contains(&raw(file, span.start_byte, span.end_byte))) {
                continue;
            }
            let t = text(file, span.start_byte, span.end_byte);
            if old.as_ref().is_none_or(|(_, o)| !o.contains(&t)) {
                placed.push((id.clone(), file.clone()));
            }
        }
    }
    (nodes, placed)
}

/// One note or breach.
#[derive(Debug, Clone)]
pub struct Note {
    pub node: String,
    /// The rule or note's name (`long_function`, `no-anyhow`).
    pub rule: String,
    pub text: String,
    pub refuse: bool,
}

/// `allow <rule>: <reason>` lines of a node's contract and doc: rule → reason (empty: none given).
fn allows(n: &Node, code: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    // The comments above it are in its span (`code`); a contract may be apart (a sidecar entry).
    let comments: String = code
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("//") || l.starts_with('*') || l.starts_with("/*"))
        .collect::<Vec<_>>()
        .join("\n");
    let text =
        format!("{}\n{}\n{comments}", n.contract.as_ref().map(|c| c.text.as_str()).unwrap_or(""), n.doc);
    for l in text.lines() {
        let l = l.trim().trim_start_matches(['/', '*', '!']).trim();
        if let Some(rest) = l.strip_prefix("allow ") {
            let (r, why) = rest.split_once(':').unwrap_or((rest, ""));
            out.insert(r.trim().to_string(), why.trim().to_string());
        }
    }
    out
}

/// The limits in force: `[notes]`, else the project's clippy.toml, else nodewise's own.
fn limits(project: &Project) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>, bool) {
    let n = &project.rules.notes;
    let clippy: toml::Value = std::fs::read_to_string(project.root.join("clippy.toml"))
        .ok()
        .or_else(|| std::fs::read_to_string(project.root.join(".clippy.toml")).ok())
        .and_then(|t| toml::from_str(&t).ok())
        .unwrap_or(toml::Value::Table(Default::default()));
    let c = |k: &str, d: f64| clippy.get(k).and_then(|v| v.as_integer()).map(|x| x as f64).unwrap_or(d);
    (
        Limit::get(&n.long_function, c("too-many-lines-threshold", 60.0)),
        Limit::get(&n.similar_body, 0.85),
        Limit::get(&n.too_many_params, c("too-many-arguments-threshold", 6.0)),
        Limit::get(&n.deep_nesting, 4.0),
        Limit::get(&n.unused, 1.0).is_some(),
    )
}

fn is_fn(n: &Node) -> bool {
    matches!(n.kind, Kind::Function | Kind::Method)
}

/// Where a shared one could live, for two nodes with the same body.
fn home_for(a: &Node, b: &Node) -> String {
    if a.file.ends_with(".js") {
        if a.krate != b.krate {
            return "give both the same code and nodewise keeps them as one shared node, written in each mod"
                .into();
        }
        return format!("one function in {} could serve both", a.krate);
    }
    if a.krate != b.krate {
        return format!("a crate both {} and {} use could hold one", a.krate, b.krate);
    }
    let (ma, mb): (Vec<&str>, Vec<&str>) = (a.module.split("::").collect(), b.module.split("::").collect());
    let common: Vec<&str> = ma.iter().zip(&mb).take_while(|(x, y)| x == y).map(|(x, _)| *x).collect();
    let m = if common.is_empty() { a.krate.clone() } else { format!("{}::{}", a.krate, common.join("::")) };
    format!("one function in {m} could serve both")
}

/// A finding's stable id, from the normalised code of the two (the same whatever their order).
fn dup_id(a: u64, b: u64) -> String {
    let (x, y) = (a.min(b), a.max(b));
    format!("dup-{:08x}", (x ^ y.rotate_left(17)) as u32)
}

/// The findings said in this run, with their weight (lines times similarity): the order of the
/// report, and the ignores that still match something.
static FOUND: std::sync::Mutex<BTreeMap<String, f64>> = std::sync::Mutex::new(BTreeMap::new());

fn found_dup(id: &str, weight: f64) {
    if let Ok(mut f) = FOUND.lock() {
        f.insert(id.to_string(), weight);
    }
}

/// JavaScript: two units with the same code are made one shared node by giving them one name;
/// which name stays is asked, with the two ways.
fn join_offer(a: &Node, b: &Node) -> Option<String> {
    if !a.file.ends_with(".js") || a.kind == Kind::Method || b.kind == Kind::Method {
        return None;
    }
    if a.name == b.name {
        return Some(format!("`== copies_join {} {}` makes them one shared node", b.name, b.file));
    }
    Some(format!(
        "to make them one shared node, which name stays? `{}`: `== rename {} {}` then `== copies_join {} {}`; `{}`: `== rename {} {}` then `== copies_join {} {}`",
        b.name, a.id, b.name, b.name, b.file, a.name, b.id, a.name, a.name, a.file
    ))
}

/// The methods of each class (or type): short name and normalised hash.
fn methods_by_class<'a>(
    db: &'a Db,
    facts: &'a BTreeMap<String, Facts>,
) -> BTreeMap<&'a str, Vec<(&'a str, u64)>> {
    let mut out: BTreeMap<&str, Vec<(&str, u64)>> = BTreeMap::new();
    for n in db.nodes.iter() {
        if n.kind == Kind::Method
            && let Some((c, m)) = n.id.rsplit_once('.')
            && let Some(f) = facts.get(&n.id)
        {
            out.entry(c).or_default().push((m, f.hash));
        }
    }
    out
}

/// The classes' methods, and for each class the one most like it, worked out once per check.
struct Classes<'a> {
    by: BTreeMap<&'a str, Vec<(&'a str, u64)>>,
    likest: std::cell::RefCell<BTreeMap<String, Option<(String, usize, usize, Vec<String>)>>>,
}

impl<'a> Classes<'a> {
    fn new(db: &'a Db, facts: &'a BTreeMap<String, Facts>) -> Self {
        Classes { by: methods_by_class(db, facts), likest: Default::default() }
    }

    fn of(&self, class: &str) -> Option<(String, usize, usize, Vec<String>)> {
        if let Some(v) = self.likest.borrow().get(class) {
            return v.clone();
        }
        let v = likest(&self.by, class)
            .map(|(o, s, t, d)| (o.to_string(), s, t, d.into_iter().map(str::to_string).collect()));
        self.likest.borrow_mut().insert(class.to_string(), v.clone());
        v
    }
}

/// The class most like `class` among the others: how many of its methods are the same there.
fn likest<'a>(
    by: &BTreeMap<&'a str, Vec<(&'a str, u64)>>,
    class: &str,
) -> Option<(&'a str, usize, usize, Vec<&'a str>)> {
    let mine = by.get(class)?;
    by.iter()
        .filter(|(k, _)| **k != class)
        .map(|(k, theirs)| {
            let same: Vec<&str> = mine
                .iter()
                .filter(|(m, h)| theirs.iter().any(|(m2, h2)| m2 == m && h2 == h))
                .map(|(m, _)| *m)
                .collect();
            let differ: Vec<&str> = mine.iter().map(|(m, _)| *m).filter(|m| !same.contains(m)).collect();
            (*k, same.len(), mine.len(), differ)
        })
        .filter(|(_, same, total, _)| *same >= 2 && same * 2 >= *total)
        .max_by_key(|(_, same, _, _)| *same)
}

/// Whether a method's class is said as a whole (most of its methods are another class's).
fn class_said(classes: &Classes, n: &Node) -> bool {
    n.kind == Kind::Method && n.id.rsplit_once('.').is_some_and(|(c, _)| classes.of(c).is_some())
}

/// The note for a class most of whose methods are the same in another class: once per pair.
fn class_alike(
    db: &Db,
    classes: &Classes,
    n: &Node,
    seen: &mut BTreeSet<(String, String)>,
) -> Option<(String, String)> {
    let class = if n.kind == Kind::Method { n.id.rsplit_once('.')?.0 } else { n.id.as_str() };
    let (other, same, total, differ) = classes.of(class)?;
    let other = other.as_str();
    let pair = if class < other {
        (class.to_string(), other.to_string())
    } else {
        (other.to_string(), class.to_string())
    };
    if !seen.insert(pair) {
        return None;
    }
    let file = db.node(other).map(|o| o.file.clone()).unwrap_or_default();
    let short = class.rsplit("::").next().unwrap_or(class);
    let rest = if differ.is_empty() {
        "all the same".to_string()
    } else {
        format!("they differ in {}", differ.join(", "))
    };
    Some((
        class.to_string(),
        format!(
            "{same} of {total} methods of `{short}` are the same in {other} ({file}); {rest}; give both the same code and nodewise keeps them as one shared node"
        ),
    ))
}

/// Whether a name is in the language's style.
fn styled(n: &Node) -> Option<&'static str> {
    let short = n.name.rsplit('.').next().unwrap_or(&n.name);
    let js = n.file.ends_with(".js");
    let snake = |s: &str| s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    let camel = |s: &str| s.starts_with(|c: char| c.is_ascii_uppercase()) && !s.contains('_');
    let lower_camel = |s: &str| {
        s.trim_start_matches(['_', '#']).starts_with(|c: char| c.is_ascii_lowercase())
            && !s.trim_start_matches('_').contains('_')
    };
    let screaming = |s: &str| s.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    match (n.kind, js) {
        (Kind::Function | Kind::Method | Kind::Test, false) if !snake(short) => Some("snake_case"),
        (Kind::Type | Kind::Component, false) if !camel(short) => Some("CamelCase"),
        (Kind::Constant, false) if !screaming(short) => Some("SCREAMING_CASE"),
        (Kind::Function | Kind::Method, true) if !lower_camel(short) && short != "constructor" => {
            Some("camelCase")
        }
        (Kind::Type | Kind::Component, true) if !camel(short) => Some("PascalCase"),
        (Kind::Constant, true) if !lower_camel(short) && !screaming(short) => {
            Some("camelCase or SCREAMING_CASE")
        }
        _ => None,
    }
}

/// The names a file brings in from elsewhere: (full path, local name). Rust `use` lines (braces
/// expanded) and JavaScript `import`s (`<source>::<name>`).
fn imports(src: &str, js: bool) -> Vec<(String, String)> {
    let mut out = vec![];
    if js {
        for stmt in src.split(';') {
            let s = stmt.trim();
            let Some(rest) = s.strip_prefix("import ") else { continue };
            let Some((what, from)) = rest.rsplit_once(" from ") else { continue };
            let from = from.trim().trim_matches(['"', '\'']).to_string();
            let what = what.trim();
            if let (Some(a), Some(b)) = (what.find('{'), what.rfind('}')) {
                for part in what[a + 1..b].split(',') {
                    let part = part.trim();
                    if part.is_empty() {
                        continue;
                    }
                    let (name, local) = part.split_once(" as ").unwrap_or((part, part));
                    out.push((format!("{from}::{}", name.trim()), local.trim().to_string()));
                }
            }
            let head = what.split('{').next().unwrap_or("").trim().trim_end_matches(',').trim();
            if !head.is_empty() {
                let local = head.rsplit(" as ").next().unwrap_or(head).trim().to_string();
                out.push((from.clone(), local));
            }
        }
        return out;
    }
    fn expand(prefix: &str, tree: &str, out: &mut Vec<(String, String)>) {
        let tree = tree.trim();
        if let Some(i) = tree.find('{') {
            let head = tree[..i].trim().trim_end_matches("::");
            let close = tree.rfind('}').filter(|c| *c > i).unwrap_or(tree.len());
            let inner = &tree[i + 1..close];
            let p = if head.is_empty() {
                prefix.to_string()
            } else if prefix.is_empty() {
                head.to_string()
            } else {
                format!("{prefix}::{head}")
            };
            let (mut d, mut s) = (0, 0);
            let bytes = inner.as_bytes();
            for (k, c) in bytes.iter().enumerate() {
                match c {
                    b'{' => d += 1,
                    b'}' => d -= 1,
                    b',' if d == 0 => {
                        expand(&p, &inner[s..k], out);
                        s = k + 1;
                    }
                    _ => {}
                }
            }
            expand(&p, &inner[s..], out);
            return;
        }
        if tree.is_empty() {
            return;
        }
        let (path, local) = match tree.split_once(" as ") {
            Some((a, b)) => (a.trim(), b.trim().to_string()),
            None => (tree, tree.rsplit("::").next().unwrap_or(tree).to_string()),
        };
        let full = if prefix.is_empty() { path.to_string() } else { format!("{prefix}::{path}") };
        let local =
            if local == "self" { full.rsplit("::").nth(1).unwrap_or(&full).to_string() } else { local };
        out.push((full.trim_end_matches("::self").to_string(), local));
    }
    let mut rest = src;
    while let Some(i) = rest.find("use ") {
        // A `use` line: only white space or `pub` before it on its line.
        let line = &rest[rest[..i].rfind('\n').map_or(0, |k| k + 1)..i];
        let at_start = line.trim().is_empty() || line.trim_start().starts_with("pub");
        let after = &rest[i + 4..];
        let end = after.find(';').unwrap_or(after.len());
        if at_start {
            expand("", &after[..end], &mut out);
        }
        rest = &after[end.min(after.len())..];
    }
    out
}

/// Whether code uses a path a rule forbids: written out (`a::b`, `a.b`: `console.log`,
/// `std::process::exit`, its first part not a member of something else), through a name imported
/// from it or below it (`use anyhow::Result`; `import { readFile } from "fs"` for `fs`), or through
/// a name imported from above it and the rest written (`use std::process;` then `process::exit`).
fn uses_path(toks: &[(usize, &str)], code: &str, p: &str, imported: &[(String, String)]) -> bool {
    let _ = code;
    let split = |s: &str| -> Vec<String> {
        s.split("::").flat_map(|x| x.split('.')).filter(|x| !x.is_empty()).map(str::to_string).collect()
    };
    let segs = split(p);
    if segs.is_empty() {
        return false;
    }
    let flat: Vec<&str> = toks.iter().map(|(_, t)| *t).collect();
    // The parts written from token `i`, each joined to the last by `::` or `.`.
    let at = |segs: &[String], mut i: usize| -> bool {
        for (k, s) in segs.iter().enumerate() {
            if k > 0 {
                match (flat.get(i), flat.get(i + 1)) {
                    (Some(&":"), Some(&":")) => i += 2,
                    (Some(&"."), _) => i += 1,
                    _ => return false,
                }
            }
            if flat.get(i) != Some(&s.as_str()) {
                return false;
            }
            i += 1;
        }
        true
    };
    let written = |segs: &[String]| {
        (0..flat.len()).any(|i| flat[i] == segs[0] && (i == 0 || flat[i - 1] != ".") && at(segs, i))
    };
    if written(&segs) {
        return true;
    }
    imported.iter().any(|(full, local)| {
        let full = split(full);
        if full.len() >= segs.len() {
            // From the path or below it: the name used at all.
            full[..segs.len()] == segs[..] && flat.contains(&local.as_str())
        } else {
            // From above it: the name, then the rest of the path.
            full[..] == segs[..full.len()]
                && written(&[vec![local.clone()], segs[full.len()..].to_vec()].concat())
        }
    })
}

/// The notes and breaches of the given nodes.
pub fn check(
    project: &Project,
    db: &Db,
    ids: &[String],
    placed: &[(String, String)],
    only: Option<&str>,
) -> Vec<Note> {
    let facts = crate::timing::part("notes facts", || all_facts(project, db));
    let (long, similar, params, nesting, unused) = limits(project);
    let mut out = vec![];
    let mut srcs: BTreeMap<String, String> = BTreeMap::new();
    let mut seen_pairs: BTreeSet<(String, String)> = BTreeSet::new();
    // Said on a class, whichever of its nodes the change wrote.
    let mut class_notes: Vec<Note> = vec![];
    let classes = crate::timing::part("notes classes", || Classes::new(db, &facts));
    let users: BTreeSet<&str> = db
        .links
        .iter()
        .filter(|l| l.from != l.to)
        .map(|l| l.to.as_str())
        .chain(db.unknown_links.iter().map(|l| l.to.as_str()))
        .collect();
    // Rust: a name no link reaches may still be used where links do not see (a format string, a
    // macro): its name as a word anywhere else in its crate's files keeps it.
    let mut crate_text: BTreeMap<String, String> = BTreeMap::new();
    let mut used_after_all = |n: &Node| -> bool {
        if n.file.ends_with(".js") {
            return false;
        }
        let text = crate_text.entry(n.krate.clone()).or_insert_with(|| {
            db.files
                .iter()
                .filter(|f| f.krate == n.krate)
                .filter_map(|f| std::fs::read_to_string(project.root.join(&f.path)).ok())
                .collect::<Vec<_>>()
                .join("\n")
        });
        let short = n.name.rsplit('.').next().unwrap_or(&n.name);
        let word = |i: usize| {
            let before = text[..i].chars().next_back();
            let after = text[i + short.len()..].chars().next();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
        };
        text.match_indices(short).filter(|(i, _)| word(*i)).count() > 1
    };
    for id in ids {
        let Some(n) = db.node(id) else { continue };
        let Some(f) = facts.get(id) else { continue };
        let own = {
            let src = srcs
                .entry(n.file.clone())
                .or_insert_with(|| std::fs::read_to_string(project.root.join(&n.file)).unwrap_or_default());
            src.get(n.span.start_byte..n.span.end_byte.min(src.len())).unwrap_or("").to_string()
        };
        let allow = allows(n, &own);
        let mut add = |rule: &str, text: String, refuse: bool| {
            if only.is_some_and(|o| o != rule) {
                return;
            }
            match allow.get(rule) {
                Some(why) if !why.is_empty() => {}
                Some(_) => out.push(Note {
                    node: id.clone(),
                    rule: rule.into(),
                    text: format!("{text} (its \x60allow {rule}\x60 gives no reason, so it does not count)"),
                    refuse,
                }),
                None => out.push(Note { node: id.clone(), rule: rule.into(), text, refuse }),
            }
        };
        if is_fn(n) {
            if let Some(l) = long
                && f.lines as f64 > l
            {
                add("long_function", format!("{} lines (long_function = {l})", f.lines), false);
            }
            if let Some(l) = params
                && f.params as f64 > l
            {
                add("too_many_params", format!("{} parameters (too_many_params = {l})", f.params), false);
            }
            if let Some(l) = nesting
                && f.depth as f64 > l
            {
                add("deep_nesting", format!("nested {} deep (deep_nesting = {l})", f.depth), false);
            }
        }
        if let Some(t) = similar
            && only.is_none_or(|o| o == "similar_body")
            && (is_fn(n) || f.unit)
        {
            // A method whose class is mostly another's: said once, for the class.
            if let Some((class, line)) = class_alike(db, &classes, n, &mut seen_pairs) {
                class_notes.push(Note {
                    node: class,
                    rule: "similar_body".into(),
                    text: line,
                    refuse: false,
                });
            }
            if f.tokens >= 30 && !class_said(&classes, n) {
                // Dice of the two sketches; sizes too far apart cannot reach it.
                let lo = t / (2.0 - t);
                let mut alike: Vec<(f64, &Facts)> = facts
                    .values()
                    .filter(|g| {
                        g.id != f.id
                            && g.tokens >= 30
                            && (g.tokens.min(f.tokens) as f64) >= lo * g.tokens.max(f.tokens) as f64
                            && (g.unit || db.node(&g.id).is_some_and(is_fn))
                    })
                    .filter_map(|g| {
                        let s = if g.hash == f.hash {
                            1.0
                        } else {
                            let j = similarity(&f.sketch, &g.sketch);
                            2.0 * j / (1.0 + j)
                        };
                        // A short wrapper around helpers that exist (a few lines that mostly call
                        // them) is not a duplicate unless it is the same code.
                        let small = f.lines.min(g.lines) < 7;
                        (s >= t && (s >= 1.0 || !small)).then_some((s, g))
                    })
                    .collect();
                // The largest first: lines times similarity.
                alike.sort_by(|a, b| {
                    (b.0 * b.1.lines.max(1) as f64).total_cmp(&(a.0 * a.1.lines.max(1) as f64))
                });
                if let Some((s, g)) = alike.first() {
                    let pair =
                        if f.id < g.id { (f.id.clone(), g.id.clone()) } else { (g.id.clone(), f.id.clone()) };
                    if seen_pairs.insert(pair)
                        && let Some(gn) = db.node(&g.id)
                    {
                        let dup = dup_id(f.hash, g.hash);
                        let short = |x: &Node| x.name.rsplit('.').next().unwrap_or(&x.name).to_string();
                        let what = if *s >= 1.0 && f.lit_hash != g.lit_hash {
                            "the same code but for its strings and numbers as".to_string()
                        } else if *s >= 1.0 && short(n) != short(gn) {
                            "the same code, whatever the name, form and local names, as".to_string()
                        } else if *s >= 1.0 {
                            "the same body as".to_string()
                        } else {
                            format!("nearly the same body ({:.0}%) as", s * 100.0)
                        };
                        let more = if alike.len() > 1 {
                            format!(" and {} more", alike.len() - 1)
                        } else {
                            String::new()
                        };
                        let offer = if *s >= 1.0 && f.lit_hash == g.lit_hash {
                            join_offer(n, gn).unwrap_or_else(|| home_for(n, gn))
                        } else {
                            home_for(n, gn)
                        };
                        found_dup(&dup, (f.lines.max(g.lines) as f64) * s);
                        match project.rules.notes.ignore.get(&dup) {
                            Some(why) if !why.trim().is_empty() => {}
                            Some(_) => add(
                                "similar_body",
                                format!(
                                    "{what} {} ({}:{}){more}; {offer} [{dup}] (its ignore gives no reason, so it does not count)",
                                    g.id, g.file, g.line
                                ),
                                false,
                            ),
                            None => add(
                                "similar_body",
                                format!("{what} {} ({}:{}){more}; {offer} [{dup}]", g.id, g.file, g.line),
                                false,
                            ),
                        }
                    }
                }
            }
        }
        if unused
            && matches!(n.kind, Kind::Function | Kind::Method | Kind::Constant)
            && !users.contains(id.as_str())
            && !db.roots.contains(id)
            && n.name != "main"
            && n.trait_impl.is_none()
            && (n.file.ends_with(".js") || !n.public)
            && !n.name.ends_with("constructor")
            && !used_after_all(n)
        {
            add("unused", "nothing uses it".into(), false);
        }
        // The project's rules.
        let js = n.file.ends_with(".js");
        for r in &project.rules.rule_defs {
            if r.lang.as_deref().is_some_and(|l| (l == "js" || l == "javascript") != js) {
                continue;
            }
            if let Some(w) = &r.within
                && !(n.krate == *w || n.id.starts_with(&format!("{w}::")) || n.file.starts_with(w.as_str()))
            {
                continue;
            }
            let refuse = r.level == "refuse";
            let say = |what: String| if r.say.is_empty() { what } else { format!("{what}: {}", r.say) };
            let src = srcs
                .entry(n.file.clone())
                .or_insert_with(|| std::fs::read_to_string(project.root.join(&n.file)).unwrap_or_default())
                .clone();
            let code = src.get(n.span.start_byte..n.span.end_byte.min(src.len())).unwrap_or("");
            // A JavaScript class holds its methods, which are nodes of their own.
            let holds_methods = js && matches!(n.kind, Kind::Type | Kind::Component);
            if let Some(p) = r.forbid_use.as_ref().filter(|_| !holds_methods) {
                let toks = tokens(code, js);
                if uses_path(&toks, code, p, &imports(&src, js)) {
                    add(&r.name, say(format!("uses {p}")), refuse);
                }
            }
            if let Some(t) = r.forbid_text.as_ref().filter(|_| !holds_methods)
                && src
                    .get(n.body.start_byte..n.body.end_byte.min(src.len()))
                    .unwrap_or("")
                    .contains(t.as_str())
            {
                add(&r.name, say(format!("holds \x60{t}\x60")), refuse);
            }
            if let Some(l) = r.max_lines
                && is_fn(n)
                && f.lines > l
            {
                add(&r.name, say(format!("{} lines (at most {l})", f.lines)), refuse);
            }
            if let Some(l) = r.max_params
                && is_fn(n)
                && f.params > l
            {
                add(&r.name, say(format!("{} parameters (at most {l})", f.params)), refuse);
            }
            if let Some(l) = r.max_depth
                && is_fn(n)
                && f.depth > l
            {
                add(&r.name, say(format!("nested {} deep (at most {l})", f.depth)), refuse);
            }
            if r.name_style == Some(true)
                && let Some(style) = styled(n)
            {
                add(&r.name, say(format!("its name is not {style}")), refuse);
            }
        }
    }
    for (id, file) in placed {
        // A shared class is said once, not once per method.
        if id.rsplit_once('.').is_some_and(|(c, _)| placed.iter().any(|(p, _)| p == c)) {
            continue;
        }
        let n = db.placements.get(id).map_or(0, |v| v.len());
        out.push(Note { node: id.clone(), rule: "copies".into(), text: format!("written in {file} as one more placement: the same code in {n} files, one node, changed together"), refuse: false });
    }
    if only.is_none_or(|o| o == "similar_body") {
        out.extend(class_notes);
    }
    out
}

/// The notes printed after a change: one line each, the refusals apart. True when a rule refuses.
pub fn after_change(project: &Project, originals: &BTreeMap<PathBuf, Option<Vec<u8>>>) -> Result<bool> {
    let db = crate::timing::part("notes index", || crate::index::open(project))?;
    let (ids, placed) = crate::timing::part("notes written", || written(project, &db, originals));
    crate::timing::part("notes facts", || all_facts(project, &db));
    let notes = crate::timing::part("notes check", || check(project, &db, &ids, &placed, None));
    crate::record::notes(&notes);
    let (refused, advice): (Vec<&Note>, Vec<&Note>) = notes.iter().partition(|n| n.refuse);
    if !advice.is_empty() {
        println!(
            "notes ({}, advice; \x60allow <name>: <reason>\x60 in a node's contract or doc keeps one):",
            advice.len()
        );
        for n in &advice {
            println!("  {}: {} [{}]", n.node, n.text, n.rule);
        }
    }
    if !refused.is_empty() {
        println!(
            "refused by the project's rules (nodewise.toml [[rule]]); the code stays, change it or add \x60allow <rule>: <reason>\x60:"
        );
        for n in &refused {
            println!("  {}: {} [{}]", n.node, n.text, n.rule);
        }
    }
    Ok(!refused.is_empty())
}

/// \x60nodewise notes\x60: the notes of the given nodes, or of every node (each shared JavaScript node too,
/// with its copies); one rule's with \x60rule\x60.
pub fn report(project: &Project, nodes: &[String], rule: Option<&str>) -> Result<String> {
    let db = crate::index::open(project)?;
    let ids: Vec<String> = if nodes.is_empty() {
        db.nodes.iter().map(|n| n.id.clone()).collect()
    } else {
        nodes.iter().map(|x| db.resolve(x).map(|n| n.id.clone())).collect::<Result<_>>()?
    };
    let mut notes = crate::timing::part("notes check", || check(project, &db, &ids, &[], rule));
    // Duplicates: the largest first (lines times similarity).
    let weight = |n: &Note| -> f64 {
        let id = n
            .text
            .rsplit_once("[dup-")
            .and_then(|(_, r)| r.split(']').next())
            .map(|h| format!("dup-{h}"))
            .unwrap_or_default();
        FOUND.lock().ok().and_then(|f| f.get(&id).copied()).unwrap_or(0.0)
    };
    notes.sort_by(|a, b| {
        if a.rule == "similar_body" && b.rule == "similar_body" {
            weight(b).total_cmp(&weight(a))
        } else {
            std::cmp::Ordering::Equal
        }
    });
    if rule.is_none_or(|r| r == "copies") {
        for (id, places) in &db.placements {
            // A shared class is said once, not once per method.
            let method_of_shared =
                id.rsplit_once('.').is_some_and(|(c, _)| !c.ends_with(':') && db.placements.contains_key(c));
            if (nodes.is_empty() || ids.contains(id)) && places.len() > 1 && !method_of_shared {
                let files: Vec<&str> = places.iter().map(|(f, _)| f.as_str()).collect();
                notes.push(Note {
                    node: id.clone(),
                    rule: "copies".into(),
                    text: format!("the same code in {} files, one node: {}", files.len(), files.join(", ")),
                    refuse: false,
                });
            }
        }
    }
    let mut out = String::new();
    let mut by: BTreeMap<&str, Vec<&Note>> = BTreeMap::new();
    for n in &notes {
        by.entry(n.rule.as_str()).or_default().push(n);
    }
    for (r, v) in &by {
        out.push_str(&format!(
            "{r} ({}{}):\n",
            v.len(),
            if v.iter().any(|n| n.refuse) { ", refused in a change" } else { "" }
        ));
        for n in v {
            out.push_str(&format!("  {}: {}\n", n.node, n.text));
        }
    }
    // Ignores that match no finding any more.
    if nodes.is_empty() && rule.is_none_or(|r| r == "similar_body") {
        let found = FOUND.lock().map(|f| f.clone()).unwrap_or_default();
        let stale: Vec<&String> =
            project.rules.notes.ignore.keys().filter(|k| !found.contains_key(*k)).collect();
        if !stale.is_empty() {
            out.push_str(&format!(
                "ignores that match nothing now ({}; take them out of [notes.ignore] in nodewise.toml): {}\n",
                stale.len(),
                stale.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
            ));
        }
    }
    if out.is_empty() {
        out.push_str("no notes\n");
    }
    Ok(out)
}

/// A note on each crate whose checks this change built when it is large and that build was slow
/// (`[notes] large_crate_lines`, default 15000, and `slow_build_seconds`, default 3): splitting it
/// would make changes faster. Once per session per crate.
pub fn large_crates(project: &Project, db: &Db) -> Vec<Note> {
    let r = &project.rules.notes;
    let (Some(lines_at), Some(secs_at)) =
        (Limit::get(&r.large_crate_lines, 15000.0), Limit::get(&r.slow_build_seconds, 3.0))
    else {
        return vec![];
    };
    let build = crate::timing::part_total("build checks").as_secs_f64();
    if build < secs_at {
        return vec![];
    }
    let total = crate::timing::elapsed().as_secs_f64();
    let session = std::env::var("CLAUDE_CODE_SESSION_ID")
        .or_else(|_| std::env::var("NODEWISE_SESSION"))
        .unwrap_or_else(|_| {
            format!(
                "day {}",
                nodewise_core::db::hash_hex(
                    format!(
                        "{}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() / 86400)
                            .unwrap_or(0)
                    )
                    .as_bytes()
                )
            )
        });
    let said_path = project.state_dir().join("said-large.json");
    let mut said: BTreeMap<String, BTreeSet<String>> = std::fs::read_to_string(&said_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let (built, _) = crate::checking::programs();
    let mut out = vec![];
    for b in built {
        let Some(pkg) = b.strip_prefix("the test program of ") else { continue };
        let krate = pkg.replace('-', "_");
        if said.get(&session).is_some_and(|s| s.contains(&krate)) {
            continue;
        }
        let files: Vec<&nodewise_core::db::FileInfo> = db.files.iter().filter(|f| f.krate == krate).collect();
        let lines: usize = files
            .iter()
            .map(|f| {
                std::fs::read_to_string(project.root.join(&f.path)).map(|t| t.lines().count()).unwrap_or(0)
            })
            .sum();
        if (lines as f64) < lines_at {
            continue;
        }
        let nodes = db.nodes.iter().filter(|n| n.krate == krate).count();
        said.entry(session.clone()).or_default().insert(krate.clone());
        out.push(Note {
            node: krate.clone(),
            rule: "large_crate".into(),
            text: format!(
                "crate `{krate}` is large: {lines} lines in {} files, {nodes} nodes. This change took {total:.1} s, {build:.1} s of it building this crate's checks. Splitting it would make changes faster: `nodewise crate split {krate} --plan` shows a split, `nodewise help split` how.",
                files.len()
            ),
            refuse: false,
        });
    }
    if !out.is_empty() {
        said.retain(|k, _| *k == session);
        let _ = std::fs::write(&said_path, serde_json::to_string(&said).unwrap_or_default());
    }
    out
}
