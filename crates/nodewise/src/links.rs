//! Who uses what, asked of the project's resident rust-analyzer about the nodes a command points at,
//! as an IDE asks it: who uses a node (`references`), and what a node uses (the definition of each name
//! written in it). Nothing is swept: a command asks about its nodes, and about their users level by
//! level only as far as it needs ([`crate::index::exact_around`]). The links are those `rust-analyzer scip`
//! gives: a use through a renamed import is a use, `Self` and a trait method's implementation are not.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Link, LinkKind};

use crate::lsp::{Occurrence, refused};

/// Which texts rust-analyzer is asked about: the files as they are, or some files as given (as they
/// were before a change).
#[derive(Clone, Copy)]
pub enum Texts<'a> {
    Disk,
    Given(&'a [(String, String)]),
}

impl Texts<'_> {
    fn references(
        &self,
        project: &Project,
        queries: &[(String, usize, usize)],
    ) -> Result<Vec<Vec<Occurrence>>> {
        match self {
            Texts::Disk => crate::lsp::references(project, queries),
            Texts::Given(t) => crate::lsp::references_in(project, t, queries),
        }
        .map_err(|e| refused(&format!("{e:#}")))
    }

    fn definitions(
        &self,
        project: &Project,
        queries: Vec<(String, usize)>,
    ) -> Result<Vec<Vec<(String, usize)>>> {
        match self {
            Texts::Disk => crate::lsp::definitions(project, queries),
            Texts::Given(t) => crate::lsp::definitions_in(project, t, queries),
        }
        .map_err(|e| refused(&format!("{e:#}")))
    }
}

/// Whether a node is code rust-analyzer can be asked about (not a manifest or a build script).
fn code(db: &Db, i: usize) -> bool {
    !matches!(db.nodes[i].kind, Kind::Manifest | Kind::BuildScript)
}

/// A node's last name: `area` for `Square.area`.
fn short(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn kind_to(db: &Db, t: usize) -> LinkKind {
    match db.nodes[t].kind {
        Kind::Function | Kind::Method | Kind::Component | Kind::Test => LinkKind::Calls,
        _ => LinkKind::Uses,
    }
}

/// The links into each of `targets` (node indexes): from every node that uses it.
pub fn dependants(project: &Project, db: &Db, targets: &[usize], texts: Texts) -> Result<BTreeSet<Link>> {
    let targets: Vec<usize> = targets.iter().copied().filter(|&i| code(db, i)).collect();
    let refs = references_of(project, db, &targets, texts)?;
    Ok(reference_links(project, db, &targets, &refs, texts))
}

/// The links out of each of `from` (node indexes): to every node it uses. Each name written in the node
/// (not in a smaller node inside it) that may name a node is asked where it is defined; a name whose
/// definition is a node's name is a use of that node. The same links as [`dependants`] gives, seen from
/// the other end.
pub fn dependencies(project: &Project, db: &Db, from: &[usize], texts: Texts) -> Result<BTreeSet<Link>> {
    let from: Vec<usize> = from.iter().copied().filter(|&i| code(db, i)).collect();
    if from.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut sources = Sources::new(project, texts);
    // The names that may name a node: a node's own, and a name a renaming import gives one.
    let mut names: BTreeSet<String> =
        (0..db.nodes.len()).filter(|&i| code(db, i)).map(|i| short(&db.nodes[i].name).to_string()).collect();
    with_renamed(project, db, &mut sources, &mut names, true);
    names.remove("Self");
    let mut by_file: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, n) in db.nodes.iter().enumerate() {
        by_file.entry(n.file.as_str()).or_default().push(i);
    }
    // Where each node's name is: (file, byte) -> node.
    let mut named: HashMap<(String, usize), usize> = HashMap::new();
    for i in (0..db.nodes.len()).filter(|&i| code(db, i)) {
        let n = &db.nodes[i];
        if let Some(b) = sources.byte_at(&n.file, n.name_at) {
            named.insert((n.file.clone(), b), i);
        }
    }
    let mut places: Vec<(usize, String, usize)> = vec![];
    let mut trees: HashMap<String, Option<tree_sitter::Tree>> = HashMap::new();
    for &x in &from {
        let n = &db.nodes[x];
        let own = sources.byte_at(&n.file, n.name_at);
        let Some(src) = sources.text(&n.file) else {
            return Err(refused(&format!("{} cannot be read", n.file)));
        };
        let body = src.get(n.span.start_byte..n.span.end_byte.min(src.len())).unwrap_or("");
        let tree = trees.entry(n.file.clone()).or_insert_with(|| parse(src));
        for (at, w) in words(body) {
            let at = n.span.start_byte + at;
            if !names.contains(w) || Some(at) == own {
                continue;
            }
            // A name in a comment (a doc link) is no use, as `references` has it.
            if in_comment(tree, at) {
                continue;
            }
            // The smallest node the name is in is the one that uses what it names.
            let smallest = by_file[n.file.as_str()]
                .iter()
                .copied()
                .filter(|&i| db.nodes[i].span.start_byte <= at && at < db.nodes[i].span.end_byte)
                .min_by_key(|&i| db.nodes[i].span.end_byte - db.nodes[i].span.start_byte);
            if smallest == Some(x) {
                places.push((x, n.file.clone(), at));
            }
        }
    }
    let answers = texts.definitions(project, places.iter().map(|(_, f, at)| (f.clone(), *at)).collect())?;
    let mut out = BTreeSet::new();
    for ((x, _, _), leads) in places.into_iter().zip(answers) {
        for place in leads {
            if let Some(&t) = named.get(&place)
                && t != x
            {
                out.insert(Link {
                    from: db.nodes[x].id.clone(),
                    to: db.nodes[t].id.clone(),
                    kind: kind_to(db, t),
                });
            }
        }
    }
    Ok(out)
}

fn parse(src: &str) -> Option<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&tree_sitter_rust::LANGUAGE.into()).ok()?;
    parser.parse(src, None)
}

/// Whether a byte is in a comment of the parsed text.
fn in_comment(tree: &Option<tree_sitter::Tree>, at: usize) -> bool {
    within(tree, at, &["line_comment", "block_comment"])
}

/// Whether a byte is in a syntax node of one of these kinds.
fn within(tree: &Option<tree_sitter::Tree>, at: usize, kinds: &[&str]) -> bool {
    let Some(mut n) = tree.as_ref().and_then(|t| t.root_node().descendant_for_byte_range(at, at + 1)) else {
        return false;
    };
    loop {
        if kinds.contains(&n.kind()) {
            return true;
        }
        match n.parent() {
            Some(p) => n = p,
            None => return false,
        }
    }
}

/// The names written in a text, each with its first byte.
fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut out = vec![];
    let mut start: Option<usize> = None;
    for (i, c) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
        let w = c.is_alphanumeric() || c == '_';
        match (w, start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                if !text[s..].starts_with(|c: char| c.is_ascii_digit()) {
                    out.push((s, &text[s..i]));
                }
                start = None;
            }
            _ => {}
        }
    }
    out.into_iter()
}

/// Every place rust-analyzer finds each target node used, as `rust-analyzer scip` gives them. A
/// `references` request looks for the item's own name, so a use through a new name (`use a::b as c`,
/// `pub use a::b as c`) comes only as the `use` line: each place the new name is written is then asked
/// where it leads (`textDocument/definition`), and kept when it leads to the target; and so on for a name
/// given to that one.
fn references_of(
    project: &Project,
    db: &Db,
    targets: &[usize],
    texts: Texts,
) -> Result<Vec<Vec<Occurrence>>> {
    let queries: Vec<(String, usize, usize)> = targets
        .iter()
        .map(|&i| (db.nodes[i].file.clone(), db.nodes[i].name_at.0, db.nodes[i].name_at.1))
        .collect();
    let mut refs = texts.references(project, &queries)?;
    let mut sources = Sources::new(project, texts);
    let mut searched = BTreeSet::new();
    let mut pending = vec![];
    for (t, occs) in refs.iter().enumerate() {
        renames_in(&mut sources, &mut searched, t, occs, &mut pending);
    }
    while !pending.is_empty() {
        // Each place a new name is written, asked where it leads: a use of the target when it leads
        // to the target's own name.
        let mut places: Vec<(usize, String, usize, usize)> = vec![];
        for (t, name) in &pending {
            for f in db.files.iter().filter(|f| f.path.ends_with(".rs")) {
                let Some(src) = sources.text(&f.path) else { continue };
                for at in word_places(src, name) {
                    places.push((*t, f.path.clone(), at, at + name.len()));
                }
            }
        }
        let answers =
            texts.definitions(project, places.iter().map(|(_, f, at, _)| (f.clone(), *at)).collect())?;
        let mut found: Vec<Vec<Occurrence>> = vec![vec![]; refs.len()];
        for ((t, file, at, end), leads) in places.into_iter().zip(answers) {
            let n = &db.nodes[targets[t]];
            let Some(name) = sources.byte_at(&n.file, n.name_at) else { continue };
            if leads.iter().any(|(f, b)| *f == n.file && *b == name) {
                found[t].push((file, at, end));
            }
        }
        let mut next = vec![];
        for (t, occs) in found.into_iter().enumerate() {
            renames_in(&mut sources, &mut searched, t, &occs, &mut next);
            refs[t].extend(occs);
        }
        pending = next;
    }
    Ok(refs)
}

/// The new names that the `use ... as` lines holding the occurrences give the target (its place in the
/// list), each searched for once.
fn renames_in(
    sources: &mut Sources,
    searched: &mut BTreeSet<(usize, String)>,
    t: usize,
    occs: &[Occurrence],
    out: &mut Vec<(usize, String)>,
) {
    for (file, at, end) in occs {
        let Some(name) = sources.renamed_at(file, *at, *end) else { continue };
        if searched.insert((t, name.clone())) {
            out.push((t, name));
        }
    }
}

/// Where `name` is written in `src` as a whole word: its first bytes.
fn word_places(src: &str, name: &str) -> Vec<usize> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    src.match_indices(name)
        .map(|(at, _)| at)
        .filter(|&at| {
            !src[..at].chars().next_back().is_some_and(word)
                && !src[at + name.len()..].chars().next().is_some_and(word)
        })
        .collect()
}

/// The links the occurrences make: from the smallest node each is in, to its target. Not a use, as
/// `rust-analyzer scip` has it: the `Self` keyword, and another node's own name (a trait method's
/// implementation, which a `references` request gives with the method's uses).
fn reference_links(
    project: &Project,
    db: &Db,
    targets: &[usize],
    refs: &[Vec<Occurrence>],
    texts: Texts,
) -> BTreeSet<Link> {
    let mut by_file: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, n) in db.nodes.iter().enumerate() {
        by_file.entry(n.file.as_str()).or_default().push(i);
    }
    let mut sources = Sources::new(project, texts);
    let mut out = BTreeSet::new();
    for (&t, occs) in targets.iter().zip(refs) {
        let to = &db.nodes[t];
        for (file, at, end) in occs {
            let Some(here) = by_file.get(file.as_str()) else { continue };
            let from = here
                .iter()
                .map(|&i| &db.nodes[i])
                .filter(|n| n.span.start_byte <= *at && *at < n.span.end_byte)
                .min_by_key(|n| n.span.end_byte - n.span.start_byte);
            let Some(from) = from else { continue };
            if from.id == to.id {
                continue;
            }
            let Some(src) = sources.text(file) else { continue };
            let word = src.get(*at..*end).unwrap_or("");
            if word == "Self" {
                continue;
            }
            if word == short(&from.name) {
                let line_start = src[..*at].rfind('\n').map_or(0, |i| i + 1);
                if (src[..*at].matches('\n').count() + 1, *at - line_start) == from.name_at {
                    continue;
                }
            }
            out.insert(Link { from: from.id.clone(), to: to.id.clone(), kind: kind_to(db, t) });
        }
    }
    out
}

/// Adds to `words` the names that a `use ... as` anywhere in the project renames: with `to_new`, the
/// new names of names in `words` (`format_number`, after `pub use print::number as format_number`, when
/// `number` is in); else the old names of new names in `words`. Until none is new.
fn with_renamed(
    project: &Project,
    db: &Db,
    sources: &mut Sources,
    words: &mut BTreeSet<String>,
    to_new: bool,
) {
    let _ = project;
    let mut renames: Vec<(String, String)> = vec![];
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&tree_sitter_rust::LANGUAGE.into()).is_err() {
        return;
    }
    for f in db.files.iter().filter(|f| f.path.ends_with(".rs")) {
        let Some(src) = sources.text(&f.path) else { continue };
        if !(src.contains("use ") && src.contains(" as ")) {
            continue;
        }
        let src = src.to_string();
        let Some(tree) = parser.parse(&src, None) else { continue };
        let mut stack = vec![tree.root_node()];
        while let Some(n) = stack.pop() {
            if n.kind() == "use_as_clause" {
                if let (Some(path), Some(alias)) =
                    (n.child_by_field_name("path"), n.child_by_field_name("alias"))
                {
                    let old = path.utf8_text(src.as_bytes()).unwrap_or("").rsplit("::").next().unwrap_or("");
                    let new = alias.utf8_text(src.as_bytes()).unwrap_or("");
                    renames.push((new.to_string(), old.to_string()));
                }
                continue;
            }
            let mut c = n.walk();
            stack.extend(n.children(&mut c));
        }
    }
    loop {
        let before = words.len();
        for (new, old) in &renames {
            let (from, to) = if to_new { (old, new) } else { (new, old) };
            if words.contains(from) {
                words.insert(to.clone());
            }
        }
        if words.len() == before {
            break;
        }
    }
}

/// The project's files, each read (and parsed, when needed) once; those `texts` gives, as given.
struct Sources<'a> {
    root: &'a Path,
    given: &'a [(String, String)],
    files: HashMap<String, Option<(String, Option<tree_sitter::Tree>)>>,
}

impl<'a> Sources<'a> {
    fn new(project: &'a Project, texts: Texts<'a>) -> Self {
        let given = match texts {
            Texts::Disk => &[][..],
            Texts::Given(t) => t,
        };
        Sources { root: &project.root, given, files: HashMap::new() }
    }

    fn entry(&mut self, file: &str) -> Option<&mut (String, Option<tree_sitter::Tree>)> {
        let (root, given) = (self.root, self.given);
        self.files
            .entry(file.to_string())
            .or_insert_with(|| {
                let text = match given.iter().find(|(f, _)| f == file) {
                    Some((_, t)) => Some(t.clone()),
                    None => std::fs::read_to_string(root.join(file)).ok(),
                };
                text.map(|t| (t, None))
            })
            .as_mut()
    }

    fn text(&mut self, file: &str) -> Option<&str> {
        Some(self.entry(file)?.0.as_str())
    }

    /// The new name when the occurrence `at..end` ends the path of a `use ... as <name>`.
    fn renamed_at(&mut self, file: &str, at: usize, end: usize) -> Option<String> {
        let (src, tree) = self.entry(file)?;
        // Most occurrences are no import: the text after them says so before any parse.
        let rest = src.get(end..)?.trim_start().strip_prefix("as")?;
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        if tree.is_none() {
            let mut parser = tree_sitter::Parser::new();
            parser.set_language(&tree_sitter_rust::LANGUAGE.into()).ok()?;
            *tree = parser.parse(src.as_str(), None);
        }
        let mut node = tree.as_ref()?.root_node().descendant_for_byte_range(at, end)?;
        loop {
            let parent = node.parent()?;
            if parent.kind() == "use_as_clause" {
                let path = parent.child_by_field_name("path")?;
                let alias = parent.child_by_field_name("alias")?;
                if path.end_byte() != end {
                    return None;
                }
                return Some(alias.utf8_text(src.as_bytes()).ok()?.to_string());
            }
            if !matches!(parent.kind(), "scoped_identifier" | "identifier") {
                return None;
            }
            node = parent;
        }
    }

    /// The byte a name starts at, from its line (from 1) and column.
    fn byte_at(&mut self, file: &str, (line, col): (usize, usize)) -> Option<usize> {
        let src = self.text(file)?;
        let start: usize = src.split_inclusive('\n').take(line.checked_sub(1)?).map(str::len).sum();
        Some(start + col)
    }
}

/// How long finding all that a change reaches may take ([`users_up`]).
const UP_LIMIT: Duration = Duration::from_secs(10);

/// Who uses `start` (node indexes), and who uses those, as far as it goes; through a method, who uses the
/// method it overrides too (a call through the trait may run it). The nodes reached, `start` included, and
/// the files with a use outside every node that is no `use` line (in a macro's body): what reaches that is
/// not known. None when it takes longer than [`UP_LIMIT`]: a change under much of a large project (one that
/// goes through a trait method everything implements) reaches nearly all of it, one question after another;
/// the caller then takes every package that uses the changed ones as reached, which holds all it reaches.
pub fn users_up(
    project: &Project,
    db: &Db,
    start: &[usize],
) -> Result<Option<(BTreeSet<usize>, BTreeSet<String>)>> {
    let until = Instant::now() + UP_LIMIT;
    let index: HashMap<&str, usize> = db.nodes.iter().enumerate().map(|(i, n)| (n.id.as_str(), i)).collect();
    let mut by_file: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, n) in db.nodes.iter().enumerate() {
        by_file.entry(n.file.as_str()).or_default().push(i);
    }
    let mut seen: BTreeSet<usize> = BTreeSet::new();
    let mut loose: BTreeSet<String> = BTreeSet::new();
    let mut sources = Sources::new(project, Texts::Disk);
    let mut trees: HashMap<String, Option<tree_sitter::Tree>> = HashMap::new();
    let mut next: BTreeSet<usize> = start.iter().copied().collect();
    while !next.is_empty() {
        let mut now: Vec<usize> = vec![];
        for i in std::mem::take(&mut next) {
            if seen.insert(i) {
                now.push(i);
                if let Some(b) = db.overridden(&db.nodes[i]).and_then(|b| index.get(b.id.as_str())) {
                    next.insert(*b);
                }
            }
        }
        let now: Vec<usize> = now.into_iter().filter(|&i| code(db, i)).collect();
        if now.is_empty() {
            continue;
        }
        // A few at a time: one level may hold thousands.
        let mut refs = vec![];
        for part in now.chunks(64) {
            let left = until.saturating_duration_since(Instant::now());
            let at: Vec<(String, usize, usize)> = part
                .iter()
                .map(|&i| (db.nodes[i].file.clone(), db.nodes[i].name_at.0, db.nodes[i].name_at.1))
                .collect();
            // Asked first within the time left; the daemon keeps the answers, which `references_of` then takes
            // (or, when it was refused in time, says why).
            let answered = crate::lsp::references_within(project, &at, left.max(Duration::from_millis(1)));
            if answered.is_none() && Instant::now() >= until {
                return Ok(None);
            }
            refs.extend(references_of(project, db, part, Texts::Disk)?);
        }
        for occs in &refs {
            for (file, at, _) in occs {
                let inside = by_file.get(file.as_str()).is_some_and(|v| {
                    v.iter().any(|&i| db.nodes[i].span.start_byte <= *at && *at < db.nodes[i].span.end_byte)
                });
                if inside || !file.ends_with(".rs") {
                    continue;
                }
                let Some(src) = sources.text(file) else { continue };
                let tree = trees.entry(file.clone()).or_insert_with(|| parse(src));
                if !within(tree, *at, &["use_declaration", "mod_item", "line_comment", "block_comment"]) {
                    loose.insert(file.clone());
                }
            }
        }
        for l in reference_links(project, db, &now, &refs, Texts::Disk) {
            if let Some(&f) = index.get(l.from.as_str())
                && !seen.contains(&f)
            {
                next.insert(f);
            }
        }
    }
    Ok(Some((seen, loose)))
}

/// Who uses each of `target_ids` (by id), from rust-analyzer: for a removal.
pub fn callers_of(
    project: &Project,
    db: &Db,
    target_ids: &[String],
) -> Result<HashMap<String, BTreeSet<String>>> {
    crate::lsp::require(project)?;
    let targets: Vec<usize> =
        target_ids.iter().filter_map(|id| db.nodes.iter().position(|n| &n.id == id)).collect();
    let mut out: HashMap<String, BTreeSet<String>> =
        target_ids.iter().map(|id| (id.clone(), BTreeSet::new())).collect();
    for l in dependants(project, db, &targets, Texts::Disk)? {
        out.entry(l.to).or_default().insert(l.from);
    }
    Ok(out)
}

/// The nodes used only by `of` and by each other (none of `roots`), from rust-analyzer, found from what
/// `of` uses, level by level: what would be left unused if `of` went. With who uses each node asked about.
pub fn only_used_by(
    project: &Project,
    db: &Db,
    of: &BTreeSet<String>,
    roots: &BTreeSet<String>,
) -> Result<(BTreeSet<String>, HashMap<String, BTreeSet<String>>)> {
    crate::lsp::require(project)?;
    let mut set = of.clone();
    let initial: Vec<String> = of.iter().cloned().collect();
    let mut users = callers_of(project, db, &initial)?;
    let mut checked: BTreeSet<String> = of.clone();
    let mut frontier: Vec<usize> = (0..db.nodes.len()).filter(|&i| of.contains(&db.nodes[i].id)).collect();
    loop {
        let cands: Vec<String> = dependencies(project, db, &frontier, Texts::Disk)?
            .into_iter()
            .map(|l| l.to)
            .filter(|to| !set.contains(to) && !roots.contains(to) && !checked.contains(to))
            .collect::<BTreeSet<String>>()
            .into_iter()
            .collect();
        if cands.is_empty() {
            break;
        }
        let more = callers_of(project, db, &cands)?;
        let mut grew = vec![];
        for c in cands {
            checked.insert(c.clone());
            if let Some(by) = more.get(&c) {
                if !by.is_empty() && by.iter().all(|u| set.contains(u)) {
                    set.insert(c.clone());
                    grew.push(c.clone());
                }
                users.insert(c, by.clone());
            }
        }
        if grew.is_empty() {
            // One that was asked about before a user of it joined the set: asked again.
            let again: Vec<String> = users
                .iter()
                .filter(|(id, by)| {
                    !set.contains(*id)
                        && !roots.contains(*id)
                        && !by.is_empty()
                        && by.iter().all(|u| set.contains(u))
                })
                .map(|(id, _)| id.clone())
                .collect();
            if again.is_empty() {
                break;
            }
            grew = again;
            set.extend(grew.iter().cloned());
        }
        frontier = (0..db.nodes.len()).filter(|&i| grew.contains(&db.nodes[i].id)).collect();
    }
    Ok((set.difference(of).cloned().collect(), users))
}

/// The links of some nodes (who uses them and what they use) from the project's rust-analyzer, with
/// the files as `texts` has them: the error ([`refused`]) when it cannot be asked or does not answer.
pub fn links_touching(
    project: &Project,
    db: &Db,
    ids: &BTreeSet<String>,
    texts: Texts,
) -> Result<BTreeSet<Link>> {
    if ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    crate::lsp::require(project)?;
    let at: Vec<usize> = (0..db.nodes.len()).filter(|&i| ids.contains(&db.nodes[i].id)).collect();
    let mut out = dependants(project, db, &at, texts)?;
    out.extend(dependencies(project, db, &at, texts)?);
    Ok(out)
}

/// Brings `db.scip_links` up to the resident rust-analyzer's answer for the files in `db.scip_stale` (all of
/// them when it never answered): who uses every node of the project. Only for what needs all of it (the
/// nodes nothing uses): a command about some nodes asks about those ([`crate::index::exact_around`]).
pub fn refresh_stale_links(project: &Project, db: &mut Db) -> Result<()> {
    if db.scip_ran && db.scip_stale.is_empty() {
        return Ok(());
    }
    crate::lsp::require(project)?;
    let stale_files: BTreeSet<String> = db.scip_stale.clone();
    // Every word of the stale files, to catch a new use from a stale file of any node.
    let mut stale_words: BTreeSet<String> = BTreeSet::new();
    for f in &stale_files {
        if let Ok(src) = std::fs::read_to_string(project.root.join(f)) {
            stale_words.extend(
                src.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .filter(|w| !w.is_empty())
                    .map(str::to_string),
            );
        }
    }
    let mut sources = Sources::new(project, Texts::Disk);
    with_renamed(project, db, &mut sources, &mut stale_words, false);
    let stale_node_ids: BTreeSet<&str> =
        db.nodes.iter().filter(|n| stale_files.contains(&n.file)).map(|n| n.id.as_str()).collect();
    let mut previously_linked: BTreeSet<&str> = BTreeSet::new();
    for l in db.scip_links.iter() {
        if stale_node_ids.contains(l.from.as_str()) || stale_node_ids.contains(l.to.as_str()) {
            previously_linked.insert(l.to.as_str());
        }
    }
    // The nodes asked about: those of a stale file, those a stale file used, those a stale file names.
    let targets: Vec<usize> = (0..db.nodes.len())
        .filter(|&i| code(db, i))
        .filter(|&i| {
            let n = &db.nodes[i];
            stale_files.contains(&n.file)
                || previously_linked.contains(n.id.as_str())
                || stale_words.contains(short(&n.name))
        })
        .collect();
    let found = dependants(project, db, &targets, Texts::Disk)?;
    let queried_ids: BTreeSet<String> = targets.iter().map(|&i| db.nodes[i].id.clone()).collect();
    let mut new_links: BTreeSet<Link> = db
        .scip_links
        .iter()
        .filter(|l| !queried_ids.contains(&l.to) && !stale_node_ids.contains(l.from.as_str()))
        .cloned()
        .collect();
    new_links.extend(found);
    db.scip_links = std::sync::Arc::new(new_links.into_iter().collect());
    for f in &db.files {
        db.scip_hashes.insert(f.path.clone(), f.hash.clone());
    }
    db.scip_stale.clear();
    db.scip_ran = true;
    db.merge_links();
    db.save(&crate::index::db_path(project)).context("saving the index")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_of_a_text_are_its_names_with_their_bytes() {
        let w: Vec<(usize, &str)> = words("fn a1(x: u8) { b_c(2, \"d\") }").collect();
        assert_eq!(w, vec![(0, "fn"), (3, "a1"), (6, "x"), (9, "u8"), (15, "b_c"), (23, "d")]);
    }
}
