//! `nodewise.node_remove` and `nodewise.node_move`. A node goes with everything that is its own: the contract
//! and doc above it, its attributes, a type's impls, its approved pictures, the `use` lines only it
//! needed, and a module or crate it leaves empty. Nothing goes while something else still uses it.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};

use crate::edit::{Change, line_start, read, use_lines, with_head, write_checked};
use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Node};

/// A struct field or an enum variant: its type and name.
struct Member<'a> {
    ty: &'a Node,
    name: String,
}

/// What a name given to `remove` is.
enum Target<'a> {
    Node(&'a Node),
    Member(Member<'a>),
}

fn target<'a>(db: &'a Db, name: &str) -> Result<Target<'a>> {
    if let Ok(n) = db.resolve(name) {
        return Ok(Target::Node(n));
    }
    if let Some((t, m)) = name.rsplit_once('.')
        && let Ok(tn) = db.resolve(t)
        && tn.kind == Kind::Type
        && tn.members.iter().any(|(x, _)| x == m)
    {
        return Ok(Target::Member(Member { ty: tn, name: m.to_string() }));
    }
    db.resolve(name).map(Target::Node)
}

/// The end of an item and the blank line after it, so the code around closes up.
fn with_tail(src: &str, end: usize) -> usize {
    let mut e = src[end..].find('\n').map_or(src.len(), |i| end + i + 1);
    if src[e..].starts_with('\n') {
        e += 1;
    }
    e
}

/// The impl blocks of `ty` in `src`: (start with its head, end).
fn impls_of(src: &str, ty: &str) -> Vec<(usize, usize)> {
    let tree = nodewise_core::rust::parse(src);
    let root = tree.root_node();
    let mut out = vec![];
    for i in 0..root.named_child_count() {
        let x = root.named_child(i).unwrap();
        if x.kind() != "impl_item" {
            continue;
        }
        let Some(t) = x.child_by_field_name("type") else { continue };
        let head = nodewise_core::rustgen::head_args(&src[t.byte_range()]).0;
        if head.rsplit("::").next() == Some(ty) {
            out.push((with_head(src, x.start_byte()), x.end_byte()));
        }
    }
    out
}

/// The member's declaration in its type: (start with its head, end with its comma, line 1-based, col 0-based).
pub(crate) fn member_range(src: &str, ty: &Node, name: &str) -> Option<(usize, usize, usize, usize)> {
    let tree = nodewise_core::rust::parse(src);
    let mut stack = vec![tree.root_node()];
    while let Some(x) = stack.pop() {
        if x.start_byte() >= ty.span.start_byte
            && x.end_byte() <= ty.span.end_byte
            && matches!(x.kind(), "field_declaration" | "enum_variant")
            && let Some(nm) = x.child_by_field_name("name").filter(|nm| &src[nm.byte_range()] == name)
        {
            let mut e = x.end_byte();
            if src[e..].starts_with(',') {
                e += 1;
            }
            let pos = nm.start_position();
            // With its doc and attributes when it starts its line; else just itself.
            let line = line_start(src, x.start_byte());
            let start = if src[line..x.start_byte()].trim().is_empty() {
                with_head(src, x.start_byte())
            } else {
                x.start_byte()
            };
            return Some((start, e, pos.row + 1, pos.column));
        }
        for i in 0..x.child_count() {
            stack.push(x.child(i).unwrap());
        }
    }
    None
}

/// The node of `file` whose span holds `at`.
fn node_at<'a>(db: &'a Db, file: &str, at: usize) -> Option<&'a Node> {
    db.nodes
        .iter()
        .filter(|n| n.file == file && n.span.start_byte <= at && at < n.span.end_byte)
        .min_by_key(|n| n.span.end_byte - n.span.start_byte)
}

/// Words of `text` (names it mentions).
fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

/// `use` lines of `src` that name only things it no longer mentions, among `gone` (names the removed
/// code mentioned): taken out, or the names taken out of a `{...}` group. A re-export is for other
/// modules: its names go only when they are in `exports` (`dead_exports`).
fn drop_unused_uses(src: &str, gone: &BTreeSet<String>, exports: Option<&BTreeSet<String>>) -> String {
    let mut out = src.to_string();
    for (s, e, text) in use_lines(src).into_iter().rev() {
        // What the rest of the file names, its comments left out (a doc example is no use).
        let rest: String = format!("{}{}", &src[..s], &src[e..])
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let visible = text.starts_with("pub");
        let used = |name: &str| {
            if visible { !exports.is_some_and(|x| x.contains(name)) } else { words(&rest).contains(name) }
        };
        let body = text.trim_end_matches(';');
        let new_line = if let Some((head, group)) = body.split_once('{') {
            let items: Vec<&str> =
                group.trim_end_matches('}').split(',').map(str::trim).filter(|x| !x.is_empty()).collect();
            let keep: Vec<&str> = items
                .iter()
                .copied()
                .filter(|it| {
                    let local =
                        it.rsplit(" as ").next().unwrap_or(it).rsplit("::").next().unwrap_or(it).trim();
                    local == "self" || local == "*" || !gone.contains(local) || used(local)
                })
                .collect();
            if keep.len() == items.len() {
                continue;
            }
            match keep.as_slice() {
                [] => String::new(),
                [one] => format!("{head}{one};\n"),
                many => format!("{head}{{{}}};\n", many.join(", ")),
            }
        } else {
            let local = body.rsplit(" as ").next().unwrap_or(body).rsplit("::").next().unwrap_or(body).trim();
            if local == "*" || !gone.contains(local) || used(local) {
                continue;
            }
            String::new()
        };
        out.replace_range(s..e, &new_line);
    }
    // A blank line left doubled where a group of `use` lines went.
    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    out
}

/// The re-exports, by file, that the removal of `nodes` leaves with nothing to name, or that were
/// private to their crate and that no other file of it names. Never one of a library's public interface
/// while what it names is there.
fn dead_exports(project: &Project, db: &Db, nodes: &BTreeSet<String>) -> BTreeMap<String, BTreeSet<String>> {
    let mut texts: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for r in &db.reexports {
        let gone = !r.to.is_empty() && r.to.iter().all(|id| nodes.contains(id));
        let mut unnamed = || {
            let krate = db.files.iter().find(|f| f.path == r.file).map_or("", |f| f.krate.as_str());
            db.files.iter().filter(|f| f.krate == krate).for_each(|f| {
                texts
                    .entry(f.path.as_str())
                    .or_insert_with(|| words(&read(project, &f.path).unwrap_or_default()));
            });
            // In its own file once: the `use` itself.
            let own = read(project, &r.file).unwrap_or_default();
            let once =
                own.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|w| *w == r.name).count() <= 1;
            once && !db
                .files
                .iter()
                .any(|f| f.krate == krate && f.path != r.file && texts[f.path.as_str()].contains(&r.name))
        };
        if gone || (!r.public && unnamed()) {
            out.entry(r.file.clone()).or_default().insert(r.name.clone());
        }
    }
    out
}

/// Whether a file holds no item any more (only its doc, attributes, comments, plain `use` lines: a
/// re-export is there for other modules).
fn is_empty_module(src: &str) -> bool {
    let tree = nodewise_core::rust::parse(src);
    let root = tree.root_node();
    (0..root.named_child_count()).all(|i| {
        let n = root.named_child(i).unwrap();
        let mut c = n.walk();
        let visible = n.named_children(&mut c).any(|ch| ch.kind() == "visibility_modifier");
        matches!(n.kind(), "line_comment" | "block_comment" | "inner_attribute_item")
            || (n.kind() == "use_declaration" && !visible)
    })
}

/// The ranges to take out of each file for `targets`, the names gone, and the nodes gone.
struct Plan {
    cuts: BTreeMap<String, Vec<(usize, usize)>>,
    gone_words: BTreeMap<String, BTreeSet<String>>,
    /// Re-exports that go, by file (`dead_exports`).
    dead_exports: BTreeMap<String, BTreeSet<String>>,
    removed: Vec<String>,
    pictures: Vec<std::path::PathBuf>,
}

fn plan(project: &Project, db: &Db, nodes: &BTreeSet<String>, members: &[Member]) -> Result<Plan> {
    let mut p = Plan {
        cuts: Default::default(),
        gone_words: Default::default(),
        dead_exports: Default::default(),
        removed: vec![],
        pictures: vec![],
    };
    let cut = |file: &str, s: usize, e: usize, src: &str, p: &mut Plan| {
        p.gone_words.entry(file.to_string()).or_default().extend(words(&src[s..e]));
        p.cuts.entry(file.to_string()).or_default().push((s, e));
    };
    for id in nodes {
        let n = db.node(id).unwrap();
        let src = read(project, &n.file)?;
        cut(&n.file, with_head(&src, n.span.start_byte), with_tail(&src, n.span.end_byte), &src, &mut p);
        p.removed.push(n.name.clone());
        if n.kind == Kind::Type {
            // Its impls: in its module, or anywhere in its crate when no other type there has its
            // name (never those of a type of the same name in another module).
            let unique = db
                .nodes
                .iter()
                .filter(|m| m.kind == Kind::Type && m.name == n.name && m.krate == n.krate)
                .count()
                == 1;
            for f in db.files.iter().filter(|f| f.krate == n.krate && (unique || f.module == n.module)) {
                let fsrc = read(project, &f.path)?;
                for (s, e) in impls_of(&fsrc, &n.name) {
                    cut(&f.path, s, with_tail(&fsrc, e), &fsrc, &mut p);
                }
            }
        }
        if n.kind == Kind::Component {
            p.pictures.push(crate::uicheck::picture_dir(&project.root.join(&project.rules.ui.pictures), n));
        }
    }
    for m in members {
        let src = read(project, &m.ty.file)?;
        let Some((s, e, _, _)) = member_range(&src, m.ty, &m.name) else {
            bail!("{} has no field or variant `{}` in its code", m.ty.name, m.name)
        };
        let ls = line_start(&src, s);
        let le = src[e..].find('\n').map_or(src.len(), |i| e + i + 1);
        if src[ls..s].trim().is_empty() && src[e..le].trim().is_empty() {
            // On a line of its own (with its doc above): the lines go.
            cut(&m.ty.file, ls, le, &src, &mut p);
        } else {
            // On a line with others (`enum Mode { Plain, Fancy }`): the member and one comma.
            let (mut s2, mut e2) = (s, e);
            if src[s..e].ends_with(',') {
                while src[e2..].starts_with(' ') {
                    e2 += 1;
                }
            } else {
                let before = src[..s].trim_end();
                if before.ends_with(',') {
                    s2 = before.len() - 1;
                }
                while s2 > 0 && src[..s2].ends_with(' ') && !src[..s2].trim_end().ends_with(['{', '(']) {
                    s2 -= 1;
                }
            }
            cut(&m.ty.file, s2, e2, &src, &mut p);
        }
        p.removed.push(format!("{}.{}", m.ty.name, m.name));
    }
    // Every file of their crates: `use` lines that named them go (a file with no cut gets none).
    let short: BTreeSet<String> =
        p.removed.iter().map(|n| n.rsplit('.').next().unwrap_or(n).to_string()).collect();
    let krates: BTreeSet<&str> =
        nodes.iter().filter_map(|id| db.node(id)).map(|n| n.krate.as_str()).collect();
    for f in db.files.iter().filter(|f| krates.contains(f.krate.as_str())) {
        p.gone_words.entry(f.path.clone()).or_default().extend(short.iter().cloned());
        p.cuts.entry(f.path.clone()).or_default();
    }
    // Ranges inside others go with them.
    for v in p.cuts.values_mut() {
        v.sort();
        let mut merged: Vec<(usize, usize)> = vec![];
        for (s, e) in v.drain(..) {
            match merged.last_mut() {
                Some(last) if s < last.1 => last.1 = last.1.max(e),
                _ => merged.push((s, e)),
            }
        }
        *v = merged;
    }
    Ok(p)
}

/// Applies a plan: the cuts, impls left empty, `use` lines left unused, modules and crates left
/// empty, pictures. Returns the files changed and notes on what else went.
fn apply(project: &Project, db: &Db, p: &Plan) -> Result<(Vec<String>, Vec<String>)> {
    let mut files = vec![];
    let mut notes = vec![];
    for (file, cuts) in &p.cuts {
        let src = read(project, file)?;
        let mut new = src.clone();
        if cuts.is_empty() {
            let gone = p.gone_words.get(file).cloned().unwrap_or_default();
            let without = drop_unused_uses(&src, &gone, p.dead_exports.get(file));
            // Only a `use` line gone counts; blank lines alone leave the file as it was.
            let gone_uses = removed_uses(&src, &without);
            if !gone_uses.is_empty() {
                write_checked(project, file, &without, "the use lines", 0)?;
                files.push(file.clone());
                notes.push(format!(
                    "in {}: removed {}",
                    crate::edit::module_name(project, file),
                    gone_uses.iter().map(|u| format!("`{u}`")).collect::<Vec<_>>().join(", ")
                ));
            }
            continue;
        }
        for (s, e) in cuts.iter().rev() {
            new.replace_range(*s..*e, "");
            // The last item of a block: the blank line before it goes too.
            if new[..*s].ends_with("\n\n") && new[*s..].trim_start_matches([' ', '\t']).starts_with('}') {
                new.remove(*s - 1);
            }
        }
        // An impl left with nothing in it goes.
        loop {
            let tree = nodewise_core::rust::parse(&new);
            let root = tree.root_node();
            let empty = (0..root.named_child_count()).map(|i| root.named_child(i).unwrap()).find(|x| {
                x.kind() == "impl_item"
                    && x.child_by_field_name("body").is_some_and(|b| b.named_child_count() == 0)
                    && !src.contains(&new[x.byte_range()])
            });
            let Some(x) = empty else { break };
            let (s, e) = (with_head(&new, x.start_byte()), with_tail(&new, x.end_byte()));
            new.replace_range(s..e, "");
        }
        // An inline module left with nothing in it (a `mod tests` whose last test went) goes, with its
        // attributes: what stays in it are `use` lines and comments.
        loop {
            let tree = nodewise_core::rust::parse(&new);
            let root = tree.root_node();
            let empty = (0..root.named_child_count()).map(|i| root.named_child(i).unwrap()).find(|x| {
                x.kind() == "mod_item"
                    && x.child_by_field_name("body")
                        .is_some_and(|b| is_empty_module(&new[b.start_byte() + 1..b.end_byte() - 1]))
                    && !src.contains(&new[x.byte_range()])
            });
            let Some(x) = empty else { break };
            let (s, e) = (with_head(&new, x.start_byte()), with_tail(&new, x.end_byte()));
            new.replace_range(s..e, "");
        }
        let before = new.clone();
        new = drop_unused_uses(
            &new,
            p.gone_words.get(file).unwrap_or(&BTreeSet::new()),
            p.dead_exports.get(file),
        );
        let gone_uses = removed_uses(&before, &new);
        if !gone_uses.is_empty() {
            notes.push(format!(
                "in {}: removed {}",
                crate::edit::module_name(project, file),
                gone_uses.iter().map(|u| format!("`{u}`")).collect::<Vec<_>>().join(", ")
            ));
        }
        while new.ends_with("\n\n") {
            new.pop();
        }
        write_checked(project, file, &new, "the removal", 0)?;
        files.push(file.clone());
        // A module left empty goes, with its `mod` line.
        let module = crate::modules::of_file(project, file);
        if is_empty_module(&new) {
            if let Some((parent, name)) = module.as_deref().and_then(|m| m.rsplit_once("::")) {
                let pfile = crate::modules::file_of(project, parent).ok();
                crate::journal::remove(&project.root.join(file))?;
                if let Some(pf) = pfile {
                    let psrc = read(project, &pf)?;
                    let kept: String = psrc
                        .split_inclusive('\n')
                        .filter(|l| {
                            l.trim().trim_start_matches("pub(crate) ").trim_start_matches("pub ")
                                != format!("mod {name};")
                        })
                        .collect();
                    write_checked(project, &pf, &kept, "the mod line", 0)?;
                    // Its crate's root left with nothing: the crate goes too.
                    if !parent.contains("::") && is_empty_module(&kept) {
                        remove_crate_if_empty(project, parent, &kept, &mut notes)?;
                    }
                    files.push(pf);
                }
                notes.push(format!("the module {} (left empty)", module.as_deref().unwrap_or(file)));
            } else if let Some(krate) = module.as_deref() {
                remove_crate_if_empty(project, krate, &new, &mut notes)?;
            }
        }
    }
    for d in &p.pictures {
        if d.is_dir() {
            crate::journal::remove_dir(d)?;
            notes.push(format!("its pictures ({})", d.strip_prefix(&project.root).unwrap_or(d).display()));
        }
    }
    let _ = db;
    Ok((files, notes))
}

/// A crate whose root holds nothing: its folder and its line in the workspace go, unless another
/// crate depends on it.
fn remove_crate_if_empty(
    project: &Project,
    krate: &str,
    root_src: &str,
    notes: &mut Vec<String>,
) -> Result<()> {
    let crates = crate::modules::crates(project);
    let Some((_, c)) = crates.iter().find(|(n, _)| n == krate) else { return Ok(()) };
    let users = crates.iter().any(|(n, other)| {
        n != krate
            && std::fs::read_to_string(project.root.join(&other.dir).join("Cargo.toml"))
                .ok()
                .and_then(|t| t.parse::<toml_edit::DocumentMut>().ok())
                .is_some_and(|d| d.get("dependencies").and_then(|x| x.get(&c.package)).is_some())
    });
    let has_mods = root_src.lines().any(|l| {
        l.trim_start().trim_start_matches("pub(crate) ").trim_start_matches("pub ").starts_with("mod ")
    });
    if users || c.dir.is_empty() || has_mods {
        return Ok(());
    }
    crate::journal::remove_dir(&project.root.join(&c.dir))?;
    let ws_path = project.root.join("Cargo.toml");
    let mut ws: toml_edit::DocumentMut = std::fs::read_to_string(&ws_path)?.parse()?;
    if let Some(arr) = ws["workspace"]["members"].as_array_mut() {
        arr.retain(|m| m.as_str() != Some(c.dir.as_str()));
    }
    crate::journal::write(&ws_path, ws.to_string())?;
    notes.push(format!("the crate {} (left empty)", c.package));
    Ok(())
}

/// A removal whose callers were still present at that step of a script: verified at script end
/// once every later edit (`body_replace`, another `node_remove`) has run.
struct DeferredTarget {
    label: String,
    short: String,
    is_member: bool,
    is_method: bool,
    /// `(caller_id_or_module, caller_display_name, caller_file, caller_line)`
    users: Vec<(String, String, String, usize)>,
}

struct DeferredRemoval {
    given_names: Vec<String>,
    removed_shorts: BTreeSet<String>,
    dead_exports: BTreeMap<String, BTreeSet<String>>,
    file_hashes: BTreeMap<String, String>,
    targets: Vec<DeferredTarget>,
}

static DEFERRED_REMOVALS: std::sync::Mutex<Vec<DeferredRemoval>> = std::sync::Mutex::new(Vec::new());

/// Drops any pending deferred removal checks (called on script rollback).
pub fn clear_deferred() {
    DEFERRED_REMOVALS.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Formats an actionable `"is used by"` error with caller locations and the exact call that
/// removes targets and callers together.
fn format_used_error(
    given_names: &[String],
    entries: &[(String, Vec<(String, String, String, usize)>)],
) -> String {
    let mut parts = vec![];
    let mut all_callers: Vec<String> = vec![];
    for (target, callers) in entries {
        let mut by = vec![];
        for (cid, cname, cfile, cline) in callers {
            if cline > &0 && !cfile.is_empty() {
                by.push(format!("{cname} ({cfile}:{cline})"));
            } else if !cfile.is_empty() {
                by.push(format!("{cname} ({cfile})"));
            } else {
                by.push(cname.clone());
            }
            if !all_callers.contains(cid) && !given_names.contains(cid) {
                all_callers.push(cid.clone());
            }
        }
        parts.push(format!("{target} is used by {}", by.join(", ")));
    }
    let together: Vec<String> = given_names.iter().cloned().chain(all_callers).collect();
    let targets_str = given_names.join(" ");
    format!(
        "{}.\nRemove them together:\n  == node_remove {}\nor with callers:\n  == node_remove {targets_str} with_callers=true\nor edit the callers in the same change file; nothing was removed",
        parts.join("; "),
        together.join(" "),
    )
}

/// Whether `code` still references `short` as an identifier outside comments and string/char literals.
fn still_mentions(code: &str, short: &str, is_member: bool, is_method: bool) -> bool {
    if !code.contains(short) {
        return false;
    }
    let tree = nodewise_core::rust::parse(code);
    let mut stack = vec![tree.root_node()];
    while let Some(x) = stack.pop() {
        match x.kind() {
            "line_comment" | "block_comment" | "string_literal" | "raw_string_literal" | "char_literal"
            | "use_declaration" => {
                continue;
            }
            "identifier" | "field_identifier" | "type_identifier" if &code[x.byte_range()] == short => {
                if is_member || is_method {
                    return true;
                }
                let p = x.parent();
                let is_field = p.is_some_and(|p| {
                    (p.kind() == "field_expression" && p.child_by_field_name("field") == Some(x))
                        || (matches!(p.kind(), "field_initializer" | "field_declaration")
                            && p.child_by_field_name("name") == Some(x))
                });
                if !is_field {
                    return true;
                }
            }
            _ => {}
        }
        for i in 0..x.child_count() {
            stack.push(x.child(i).unwrap());
        }
    }
    false
}

/// At a script's end: verifies that every deferred `node_remove` has no remaining users after all
/// later steps (`body_replace`, other removals) ran, and cleans newly unused `use` lines in files
/// edited after the removal.
pub fn deferred_remove_check(project: &Project) -> Result<()> {
    let pending: Vec<DeferredRemoval> =
        std::mem::take(&mut *DEFERRED_REMOVALS.lock().unwrap_or_else(|e| e.into_inner()));
    if pending.is_empty() {
        return Ok(());
    }
    let mut db_end = crate::index::open_after(project, "written by nodewise")?;
    // Clean any `use` lines for removed items in files edited by later steps of the script.
    let mut cleaned = false;
    for rem in &pending {
        for f in &db_end.files {
            if rem.file_hashes.get(&f.path).is_some_and(|h| h == &f.hash) {
                continue;
            }
            let Ok(src) = read(project, &f.path) else { continue };
            let without = drop_unused_uses(&src, &rem.removed_shorts, rem.dead_exports.get(&f.path));
            if !removed_uses(&src, &without).is_empty() {
                write_checked(project, &f.path, &without, "the use lines", 0)?;
                cleaned = true;
            }
        }
    }
    if cleaned {
        db_end = crate::index::open_after(project, "written by nodewise")?;
    }
    let current_hashes: BTreeMap<&str, &str> =
        db_end.files.iter().map(|f| (f.path.as_str(), f.hash.as_str())).collect();
    let mut file_cache: BTreeMap<String, String> = Default::default();

    for rem in pending {
        let mut still_used: Vec<(String, Vec<(String, String, String, usize)>)> = vec![];
        for t in rem.targets {
            let mut remaining: Vec<(String, String, String, usize)> = vec![];
            for (cid, cname, cfile, cline) in t.users {
                let file_unchanged = current_hashes
                    .get(cfile.as_str())
                    .is_some_and(|h| rem.file_hashes.get(&cfile).map(String::as_str) == Some(*h));
                if let Some(caller) = db_end.node(&cid) {
                    if file_unchanged {
                        remaining.push((cid, cname, caller.file.clone(), caller.span.start_line));
                    } else {
                        let fsrc = file_cache
                            .entry(caller.file.clone())
                            .or_insert_with(|| read(project, &caller.file).unwrap_or_default());
                        let body = fsrc
                            .get(caller.span.start_byte..caller.span.end_byte.min(fsrc.len()))
                            .unwrap_or("");
                        if still_mentions(body, &t.short, t.is_member, t.is_method) {
                            remaining.push((cid, cname, caller.file.clone(), caller.span.start_line));
                        }
                    }
                } else if !cfile.is_empty() && current_hashes.contains_key(cfile.as_str()) {
                    // File-level (non-node) user: check if file still exists and still mentions it.
                    let is_node_gone = cid.contains("::")
                        || db_end
                            .files
                            .iter()
                            .all(|f| f.path != cid && crate::edit::module_name(project, &f.path) != cid);
                    if !is_node_gone {
                        if file_unchanged {
                            remaining.push((cid, cname, cfile, cline));
                        } else {
                            let fsrc = file_cache
                                .entry(cfile.clone())
                                .or_insert_with(|| read(project, &cfile).unwrap_or_default());
                            if still_mentions(fsrc, &t.short, t.is_member, t.is_method) {
                                remaining.push((cid, cname, cfile, cline));
                            }
                        }
                    }
                }
            }
            if !remaining.is_empty() {
                still_used.push((t.label, remaining));
            }
        }
        if !still_used.is_empty() {
            bail!("{}", format_used_error(&rem.given_names, &still_used));
        }
    }
    Ok(())
}

/// JavaScript removals whose users a later step of the script may still change: (removed node,
/// its short name, whether it is a method, the ids of its users). Judged at the script's end.
static JS_DEFERRED: std::sync::Mutex<Vec<(String, String, bool, BTreeSet<String>)>> =
    std::sync::Mutex::new(Vec::new());

/// Defers a JavaScript removal's "still used" judgment to the end of the script.
pub fn defer_js(removed: &str, short: &str, is_method: bool, users: BTreeSet<String>) {
    JS_DEFERRED.lock().unwrap_or_else(|e| e.into_inner()).push((
        removed.to_string(),
        short.to_string(),
        is_method,
        users,
    ));
}

/// The match arms `node_remove` took out with their variants in this run: (variant, the function
/// that held the arm, the arm's text). A later step of the script that edits one finds it gone.
static ARMS_GONE: std::sync::Mutex<Vec<(String, String, String)>> = std::sync::Mutex::new(Vec::new());

/// When `old` is no longer in the code because it was in a match arm that `node_remove` took out
/// with its variant: the line that says so, for a step that becomes a no-op.
pub fn gone_with_arm(old: &str) -> Option<String> {
    let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let want = squash(old);
    if want.is_empty() {
        return None;
    }
    let gone = ARMS_GONE.lock().unwrap_or_else(|e| e.into_inner());
    gone.iter()
        .find(|(_, _, arm)| squash(arm).contains(&want))
        .map(|(variant, holder, _)| format!("nothing to do: that text was in the match arm of {variant} in {holder}, which node_remove of {variant} took out already"))
}

/// At the script's end: a JavaScript node removed while something used it is refused (the script
/// undone) only if a user still names it now, after every step.
pub fn deferred_js_check(project: &Project) -> Result<()> {
    let pending = std::mem::take(&mut *JS_DEFERRED.lock().unwrap_or_else(|e| e.into_inner()));
    if pending.is_empty() {
        return Ok(());
    }
    let db = crate::index::open_after(project, "written by nodewise")?;
    let mut still = vec![];
    for (removed, short, is_method, users) in pending {
        let mut by = vec![];
        for u in &users {
            let Some(n) = db.node(u) else { continue };
            let Ok(src) = read(project, &n.file) else { continue };
            let code = src.get(n.span.start_byte..n.span.end_byte.min(src.len())).unwrap_or("");
            if still_mentions(code, &short, false, is_method) {
                by.push(format!("{} ({}:{})", n.name, n.file, n.span.start_line));
            }
        }
        if !by.is_empty() {
            still.push(format!("{} is still used at the end of the script by {}", removed, by.join(", ")));
        }
    }
    if !still.is_empty() {
        bail!(
            "{}. Change them in the same script, or pass {{ with_callers: true }}; the script was undone",
            still.join("; ")
        );
    }
    Ok(())
}

/// `nodewise.node_remove(nodes)`: the nodes (and fields, variants) with what is theirs. Refused while
/// anything else uses them, unless `with_callers` (then those go too, and theirs).
#[cfg(test)]
pub fn node_remove(project: &Project, db: &Db, names: &[String], with_callers: bool) -> Result<Change> {
    node_remove_with(project, db, names, with_callers, false)
}

/// `node_remove`, and with `with_used` also everything only the removed nodes used (`nodewise only`).
pub fn node_remove_with(
    project: &Project,
    db: &Db,
    names: &[String],
    with_callers: bool,
    with_used: bool,
) -> Result<Change> {
    // A variant's match arms go with it (`Command::Dups { .. } => { .. }`): they are its, not their
    // function's, so the function stays and the rest of the removal sees them gone.
    let family = crate::query::family_on_remove(db, names)?;
    let (arms, arm_files, holders) = drop_variant_arms(project, db, names)?;
    if arms == 0 {
        let mut ch = node_remove_core(project, db, names, with_callers, with_used)?;
        for l in family {
            ch.note.push('\n');
            ch.note.push_str(&l);
        }
        return Ok(ch);
    }
    let fresh = crate::index::open_after(project, "written by nodewise")?;
    let mut ch = node_remove_core(project, &fresh, names, with_callers, with_used)?;
    for f in arm_files {
        if !ch.files.contains(&f) {
            ch.files.push(f);
        }
    }
    let what = if arms == 1 { "1 match arm".to_string() } else { format!("{arms} match arms") };
    ch.note.push_str(&format!(
        "\n{what} removed with it: {} (a later step that edits one does nothing, and says so)",
        holders.join(", ")
    ));
    Ok(ch)
}

/// Takes out every `match` arm whose pattern is one of the named enum variants alone
/// (`Command::Dups { json } => ...`, `Self::Dups(..) => ...`; not `A | Dups`): returns how many, and
/// the files changed.
fn drop_variant_arms(
    project: &Project,
    db: &Db,
    names: &[String],
) -> Result<(usize, Vec<String>, Vec<String>)> {
    let mut wanted: Vec<(String, String)> = vec![];
    for name in names {
        if let Ok(Target::Member(m)) = target(db, name) {
            let src = read(project, &m.ty.file)?;
            let code = src.get(m.ty.span.start_byte..m.ty.span.end_byte.min(src.len())).unwrap_or("");
            if code.contains("enum ") {
                wanted.push((m.ty.name.clone(), m.name.clone()));
            }
        }
    }
    if wanted.is_empty() {
        return Ok((0, vec![], vec![]));
    }
    let variant_of = |pat: &str| -> Option<String> {
        let head = pat.split(|c: char| c == '{' || c == '(' || c.is_whitespace()).next().unwrap_or("");
        wanted
            .iter()
            .find(|(ty, v)| {
                let full = format!("{ty}::{v}");
                head == full || head.ends_with(&format!("::{full}")) || head == format!("Self::{v}")
            })
            .map(|(ty, v)| format!("{ty}::{v}"))
    };
    let mut count = 0;
    let mut files = vec![];
    let mut holders: Vec<String> = vec![];
    for f in db.files.iter().filter(|f| f.path.ends_with(".rs")) {
        let Ok(src) = read(project, &f.path) else { continue };
        if !wanted.iter().any(|(_, v)| src.contains(v.as_str())) {
            continue;
        }
        let Some(tree) = nodewise_core::rust::parser().parse(&src, None) else { continue };
        let mut cuts: Vec<(usize, usize)> = vec![];
        let mut stack = vec![tree.root_node()];
        while let Some(n) = stack.pop() {
            if n.kind() == "match_arm"
                && let Some(pat) = n.child_by_field_name("pattern")
            {
                let t = src[pat.byte_range()].split_whitespace().collect::<Vec<_>>().join(" ");
                if !t.contains('|')
                    && let Some(variant) = variant_of(&t)
                {
                    let holder = db
                        .nodes
                        .iter()
                        .filter(|x| {
                            x.file == f.path
                                && x.span.start_byte <= n.start_byte()
                                && n.end_byte() <= x.span.end_byte
                        })
                        .min_by_key(|x| x.span.end_byte - x.span.start_byte)
                        .map(|x| x.name.clone())
                        .unwrap_or_else(|| f.path.clone());
                    ARMS_GONE.lock().unwrap_or_else(|e| e.into_inner()).push((
                        variant,
                        holder.clone(),
                        src[n.byte_range()].to_string(),
                    ));
                    holders.push(holder);
                    // Whole lines: from the line's start to the end of the line the arm ends on.
                    let a = src[..n.start_byte()].rfind('\n').map_or(0, |i| i + 1);
                    let a = if src[a..n.start_byte()].trim().is_empty() { a } else { n.start_byte() };
                    let mut b = n.end_byte();
                    let rest = &src[b..];
                    let tail = rest.find('\n').map_or(rest.len(), |i| i + 1);
                    if rest[..tail].trim().trim_start_matches(',').trim().is_empty() {
                        b += tail;
                    }
                    cuts.push((a, b));
                    continue;
                }
            }
            let mut c = n.walk();
            for ch in n.children(&mut c) {
                stack.push(ch);
            }
        }
        if cuts.is_empty() {
            continue;
        }
        cuts.sort();
        let mut out = src.clone();
        for (a, b) in cuts.iter().rev() {
            out.replace_range(*a..*b, "");
        }
        crate::edit::write_checked(project, &f.path, &out, "taking out the variant's match arms", cuts[0].0)?;
        count += cuts.len();
        files.push(f.path.clone());
    }
    Ok((count, files, holders))
}

/// `node_remove_with` once the removed variants' match arms are out.
fn node_remove_core(
    project: &Project,
    db: &Db,
    names: &[String],
    with_callers: bool,
    with_used: bool,
) -> Result<Change> {
    let mut nodes: BTreeSet<String> = BTreeSet::new();
    let mut members = vec![];
    for name in names {
        match target(db, name)? {
            Target::Node(n) => {
                nodes.insert(n.id.clone());
            }
            Target::Member(m) => members.push(m),
        }
    }
    // A type's methods go with it.
    // Its own: in its module, or anywhere in its crate when no other type there has its name (an
    // impl can live in another module); never those of a type of the same name elsewhere.
    let types: Vec<(String, String, String)> = nodes
        .iter()
        .filter_map(|id| db.node(id))
        .filter(|n| n.kind == Kind::Type)
        .map(|n| (n.name.clone(), n.krate.clone(), n.module.clone()))
        .collect();
    let unique = |t: &str, k: &str| {
        db.nodes.iter().filter(|m| m.kind == Kind::Type && m.name == t && m.krate == k).count() == 1
    };
    for n in &db.nodes {
        if n.kind == Kind::Method
            && types.iter().any(|(t, k, m)| {
                n.owner.as_deref() == Some(t.as_str()) && &n.krate == k && (&n.module == m || unique(t, k))
            })
        {
            nodes.insert(n.id.clone());
        }
    }
    // Map target label -> set of `(caller_id_or_mod, caller_display_name, caller_file, caller_line)`
    let mut member_users: BTreeMap<String, BTreeSet<(String, String, String, usize)>> = BTreeMap::new();
    for m in &members {
        let src = read(project, &m.ty.file)?;
        let Some((s, e, line, col)) = member_range(&src, m.ty, &m.name) else {
            bail!("{} has no field or variant `{}` in its code", m.ty.name, m.name)
        };
        let occ = crate::index::symbol_occurrences_at(project, &m.ty.file, line, col, &format!("{}.{}", m.ty.name, m.name))
            .map_err(|e| anyhow::anyhow!("removing a field follows rust-analyzer's references, and it could not give them: {e:#}. Nothing was removed"))?;
        for (file, at, _) in occ {
            if file == m.ty.file && at >= s && at < e {
                continue;
            }
            let user = node_at(db, &file, at);
            if with_callers && let Some(u) = user {
                nodes.insert(u.id.clone());
                continue;
            }
            if !nodes.contains(&user.map(|n| n.id.clone()).unwrap_or_default()) {
                let entry = match user {
                    Some(u) => (u.id.clone(), u.name.clone(), u.file.clone(), u.span.start_line),
                    None => {
                        let mname = crate::edit::module_name(project, &file);
                        (mname.clone(), mname, file.clone(), 0)
                    }
                };
                member_users.entry(format!("{}.{}", m.ty.name, m.name)).or_default().insert(entry);
            }
        }
    }

    // Who uses what, from rust-analyzer only. While its links lag behind the files: asked of the
    // resident one for the targets alone (and, with `with_used`, their callees), else its links
    // brought up to date first. Without its answer the removal is refused.
    let mut lsp_callers: Option<std::collections::HashMap<String, BTreeSet<String>>> = None;
    let stale = !nodes.is_empty() && !db.js && (!db.scip_ran || !db.scip_stale.is_empty());
    let fast = stale && !with_callers && crate::lsp::require(project).is_ok();
    let current: Db;
    let db = if stale && !fast {
        let mut d = db.clone();
        crate::index::exact(project, &mut d)?;
        current = d;
        &current
    } else {
        db
    };
    if fast {
        let initial: Vec<String> = nodes.iter().cloned().collect();
        let mut callers_map = crate::lsp::exact_callers_for(project, db, &initial)?;
        if with_used {
            let roots = crate::query::roots(&project.root, db);
            let mut checked: BTreeSet<String> = initial.into_iter().collect();
            loop {
                let mut cands: Vec<String> = vec![];
                for id in &nodes {
                    for l in db.links.iter().chain(&db.name_links).filter(|l| l.from == *id) {
                        if !nodes.contains(&l.to)
                            && !roots.contains(&l.to)
                            && !checked.contains(&l.to)
                            && !cands.contains(&l.to)
                        {
                            cands.push(l.to.clone());
                        }
                    }
                }
                if cands.is_empty() {
                    break;
                }
                let more = crate::lsp::exact_callers_for(project, db, &cands)?;
                let mut grew = false;
                for c in cands {
                    checked.insert(c.clone());
                    if let Some(by) = more.get(&c) {
                        if !by.is_empty() && by.iter().all(|u| nodes.contains(u)) {
                            nodes.insert(c.clone());
                            grew = true;
                        }
                        callers_map.insert(c, by.clone());
                    }
                }
                if !grew {
                    break;
                }
            }
        }
        lsp_callers = Some(callers_map);
    }

    if with_callers {
        for id in nodes.clone() {
            nodes.extend(db.callers_transitive(&id));
        }
    }
    if with_used && lsp_callers.is_none() {
        let roots = crate::query::roots(&project.root, db);
        let (users, _) = crate::query::users(&project.root, db);
        let only = crate::query::only_used_by(&users, db, &nodes, &roots);
        nodes.extend(only);
    }
    // Who still uses them.
    let mut deferred_targets: Vec<DeferredTarget> = vec![];
    for m in &members {
        let label = format!("{}.{}", m.ty.name, m.name);
        if let Some(by) = member_users.remove(&label)
            && !by.is_empty()
        {
            deferred_targets.push(DeferredTarget {
                label,
                short: m.name.clone(),
                is_member: true,
                is_method: false,
                users: by.into_iter().collect(),
            });
        }
    }
    for id in &nodes {
        // An override whose base stays and has a body: its callers fall back to the base.
        if db
            .node(id)
            .and_then(|n| db.overridden(n))
            .is_some_and(|b| b.body.end_byte > b.body.start_byte && !nodes.contains(&b.id))
        {
            continue;
        }
        // Else the index's links: rust-analyzer's for every file (or the TypeScript server's).
        let callers_of: Vec<String> = match &lsp_callers {
            Some(map) => map.get(id).into_iter().flatten().cloned().collect(),
            None => db.callers(id).into_iter().map(|l| l.from.clone()).collect(),
        };
        let mut by: BTreeSet<(String, String, String, usize)> = BTreeSet::new();
        for from_id in callers_of {
            if !nodes.contains(&from_id) && from_id != *id {
                let entry = match db.node(&from_id) {
                    Some(cn) => (cn.id.clone(), cn.name.clone(), cn.file.clone(), cn.span.start_line),
                    None => (from_id.clone(), from_id, String::new(), 0),
                };
                by.insert(entry);
            }
        }
        if !by.is_empty() {
            let n = db.node(id);
            let label = n.map_or(id.clone(), |n| n.name.clone());
            let short = label.rsplit('.').next().unwrap_or(&label).to_string();
            let is_method = n.is_some_and(|n| n.kind == Kind::Method);
            deferred_targets.push(DeferredTarget {
                label,
                short,
                is_member: false,
                is_method,
                users: by.into_iter().collect(),
            });
        }
    }
    if !deferred_targets.is_empty() && !crate::journal::is_open() {
        let entries: Vec<(String, Vec<(String, String, String, usize)>)> =
            deferred_targets.into_iter().map(|t| (t.label, t.users)).collect();
        bail!("{}", format_used_error(names, &entries));
    }
    let markers = if with_used && !nodes.is_empty() {
        crate::query::only_markers(&project.root, db, &nodes)
    } else {
        vec![]
    };
    let mut p = plan(project, db, &nodes, &members)?;
    // (Not for a move: there a re-export's path follows the node.)
    p.dead_exports = dead_exports(project, db, &nodes);
    for r in db.reexports.iter().filter(|r| !r.to.is_empty() && r.to.iter().all(|id| nodes.contains(id))) {
        p.gone_words.entry(r.file.clone()).or_default().insert(r.name.clone());
        p.cuts.entry(r.file.clone()).or_default();
    }
    // Contracts kept beside the code go with their nodes.
    if crate::store::sidecar(project) {
        crate::store::drop_ids(project, &nodes.iter().cloned().collect::<Vec<_>>())?;
    }
    // Contracts elsewhere that name what goes: listed, not changed.
    let mut naming = vec![];
    for n in db.nodes.iter().filter(|n| !nodes.contains(&n.id)) {
        if let Some(c) = &n.contract {
            // A function by a call, a type by its name, a field or variant as `.name`.
            let names_one = p.removed.iter().any(|r| match r.split_once('.') {
                Some((_, m)) => c.text.contains(&format!(".{m}")) && words(&c.text).contains(m),
                None if r.starts_with(char::is_uppercase) => words(&c.text).contains(r),
                None => c.text.contains(&format!("{r}(")) && words(&c.text).contains(r),
            });
            if names_one {
                naming.push(n.name.clone());
            }
        }
    }
    let (files, also) = apply(project, db, &p)?;
    if !deferred_targets.is_empty() {
        let mut file_hashes: BTreeMap<String, String> = BTreeMap::new();
        for f in &db.files {
            if let Ok(bytes) = std::fs::read(project.root.join(&f.path)) {
                file_hashes.insert(f.path.clone(), nodewise_core::db::hash_hex(&bytes));
            }
        }
        let removed_shorts: BTreeSet<String> =
            p.removed.iter().map(|r| r.rsplit('.').next().unwrap_or(r).to_string()).collect();
        DEFERRED_REMOVALS.lock().unwrap_or_else(|e| e.into_inner()).push(DeferredRemoval {
            given_names: names.to_vec(),
            removed_shorts,
            dead_exports: p.dead_exports.clone(),
            file_hashes,
            targets: deferred_targets,
        });
    }
    let mut note = format!("removed: {}", p.removed.join(", "));
    if !also.is_empty() {
        note.push_str(&format!("; also {}", also.join(", ")));
    }
    if !naming.is_empty() {
        note.push_str(&format!(". Contracts that name them (check what they say): {}", naming.join(", ")));
    }
    // Their names left in docs, the skill and other text files: a removal does not change prose.
    let mut left = vec![];
    for id in &p.removed {
        // A method, field or variant by its type (`Type.name`, `Type::name`): its name alone is often a
        // plain word. Those of a type that goes too are found by the type's name.
        let forms: Vec<String> = match id.rsplit_once('.') {
            Some((ty, _)) if p.removed.contains(&ty.to_string()) => continue,
            Some((ty, m)) => {
                let ty = ty.rsplit("::").next().unwrap_or(ty);
                vec![format!("{ty}.{m}"), format!("{ty}::{m}")]
            }
            None => vec![id.rsplit(':').next().unwrap_or(id).to_string()],
        };
        let mut at: Vec<String> = forms.iter().flat_map(|f| crate::query::word_in_docs(project, f)).collect();
        at.sort();
        at.dedup();
        if !at.is_empty() {
            let more = if at.len() > 8 { format!(" and {} more", at.len() - 8) } else { String::new() };
            left.push(format!(
                "\"{}\": {}{more}",
                forms[0],
                at.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    if !left.is_empty() {
        note.push_str(&format!(
            "\nstill named in docs or other text files (not changed): {}",
            left.join("; ")
        ));
    } else if !p.removed.is_empty() {
        // Said outright, so nobody greps the docs again to be sure.
        note.push_str(&format!(
            "\nno doc, skill or other text file of the repository names them ({} files searched)",
            crate::query::text_files(project).len()
        ));
    }
    if !markers.is_empty() {
        let list: Vec<String> =
            markers.iter().map(|(m, h, f, l, _)| format!("\"{m}\" at {f}:{l} ({h})")).collect();
        note.push_str(&format!(
            ". Markers shared only with removed nodes (check if dead): {}",
            list.join(", ")
        ));
    }
    Ok(Change { op: "node_remove".into(), node: String::new(), files, note })
}

/// All free identifiers and type names referenced in `src` (via tree-sitter, so comments, string
/// and char literals like `'"'`, `use` lines, struct field names, and `.method()` / `.field`
/// accesses like `.map(` are ignored).
pub(crate) fn free_idents(src: &str) -> BTreeSet<String> {
    let tree = nodewise_core::rust::parse(src);
    let mut out = BTreeSet::new();
    let mut stack = vec![tree.root_node()];
    while let Some(x) = stack.pop() {
        match x.kind() {
            "use_declaration" | "line_comment" | "block_comment" | "string_literal"
            | "raw_string_literal" | "char_literal" => {
                continue;
            }
            "identifier" | "type_identifier" => {
                let p = x.parent();
                let is_field = p.is_some_and(|p| {
                    (p.kind() == "field_expression" && p.child_by_field_name("field") == Some(x))
                        || (matches!(p.kind(), "field_initializer" | "field_declaration")
                            && p.child_by_field_name("name") == Some(x))
                        || (p.kind() == "scoped_identifier" && p.child_by_field_name("name") == Some(x))
                        || (matches!(
                            p.kind(),
                            "function_item"
                                | "struct_item"
                                | "enum_item"
                                | "type_item"
                                | "trait_item"
                                | "const_item"
                                | "static_item"
                        ) && p.child_by_field_name("name") == Some(x))
                });
                if !is_field {
                    out.insert(src[x.byte_range()].to_string());
                }
            }
            _ => {}
        }
        for i in 0..x.child_count() {
            stack.push(x.child(i).unwrap());
        }
    }
    out
}

/// Whether `src` uses `ident` as a free identifier in code.
pub(crate) fn uses_free_ident(src: &str, ident: &str) -> bool {
    free_idents(src).contains(ident)
}

/// Replaces whole path `old_path` with `new_path` on identifier boundaries outside string literals
/// and comments.
fn replace_path_bounded(src: &str, old_path: &str, new_path: &str) -> String {
    if old_path == new_path || !src.contains(old_path) {
        return src.to_string();
    }
    let is_id = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(src.len());
    let mut from = 0;
    while let Some(k) = src[from..].find(old_path) {
        let at = from + k;
        let end = at + old_path.len();
        let before = src[..at].chars().next_back();
        let after = src[end..].chars().next();
        let ls = line_start(src, at);
        let in_comment = src[ls..at].trim_start().starts_with("//");
        let ok_before = !before.is_some_and(|c| is_id(c) || c == ':');
        let ok_after = !after.is_some_and(is_id);
        // Quick quote parity on the line before `at` to skip string literals.
        let quotes = src[ls..at].bytes().filter(|&b| b == b'"').count();
        if !in_comment && quotes % 2 == 0 && ok_before && ok_after {
            out.push_str(&src[from..at]);
            out.push_str(new_path);
            from = end;
        } else {
            out.push_str(&src[from..at + 1]);
            from = at + 1;
        }
    }
    out.push_str(&src[from..]);
    out
}

/// The re-exports `names` of `src` (what they name is moving to module `to`): each on a line of its
/// own, from there; taken out of the file it moves to (`to` is none).
fn follow_reexports(src: &str, names: &BTreeSet<String>, to: Option<&str>) -> String {
    let mut out = src.to_string();
    for (s, e, text) in use_lines(src).into_iter().rev().filter(|u| u.2.starts_with("pub")) {
        let Some((head, body)) = text.trim_end_matches(';').split_once("use ") else { continue };
        let last = |item: &str| {
            item.rsplit(" as ").next().unwrap_or(item).rsplit("::").next().unwrap_or(item).trim().to_string()
        };
        let (path, items): (&str, Vec<&str>) = match body.split_once('{') {
            Some((path, group)) if !group.contains('{') => (
                path,
                group
                    .trim_end()
                    .trim_end_matches('}')
                    .split(',')
                    .map(str::trim)
                    .filter(|i| !i.is_empty())
                    .collect(),
            ),
            Some(_) => continue,
            None => {
                let at = body.rfind("::").map_or(0, |i| i + 2);
                (&body[..at], vec![&body[at..]])
            }
        };
        let (moved, stay): (Vec<&str>, Vec<&str>) =
            items.iter().partition(|i| !i.contains("::") && names.contains(&last(i)));
        if moved.is_empty() {
            continue;
        }
        let mut new = match stay.as_slice() {
            [] => String::new(),
            [one] => format!("{head}use {path}{one};\n"),
            many => format!("{head}use {path}{{{}}};\n", many.join(", ")),
        };
        for item in to.iter().flat_map(|to| moved.iter().map(move |i| (to, i))) {
            new.push_str(&format!("{head}use {}::{};\n", item.0, item.1));
        }
        out.replace_range(s..e, &new);
    }
    out
}

/// Removes a self-import (`use crate::<target>::<name>;` or `name` inside a group of `target`)
/// from the target module's file.
fn strip_self_uses(src: &str, target_rel: &str, moved_names: &BTreeSet<String>) -> String {
    let mut out = src.to_string();
    for (s, e, text) in use_lines(src).into_iter().rev() {
        let mut cur = text.clone();
        let mut changed = false;
        for name in moved_names {
            let exact = format!("crate::{target_rel}::{name}").replace("crate::::", "crate::");
            let norm = |t: &str| {
                t.split_whitespace()
                    .collect::<String>()
                    .trim_end_matches(';')
                    .trim_start_matches("pub(crate)")
                    .trim_start_matches("pub")
                    .trim_start_matches("use")
                    .to_string()
            };
            if norm(&cur) == exact {
                cur.clear();
                changed = true;
                break;
            }
            if let Some(without) = crate::edit::use_without(&cur, &exact) {
                cur = without;
                changed = true;
            }
        }
        if changed {
            let repl = if cur.is_empty() { String::new() } else { format!("{cur}\n") };
            out.replace_range(s..e, &repl);
        }
    }
    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    out
}

/// `nodewise.node_move(node, module)`: the node (a type with its impls) into another module of its
/// crate, made when new. `use` lines and `crate::` paths that named it follow it.
#[allow(dead_code)]
pub fn node_move(project: &Project, db: &Db, name: &str, module: &str) -> Result<Change> {
    node_move_many(project, db, &[name.to_string()], module)
}

/// Moves one or more nodes together into `module` (within their crate). Moving siblings in one
/// batch keeps them together without bogus cross-imports or self-imports, updates both
/// `crate::old::Name` and `old::Name` paths across the crate, and avoids `.map(` false positives.
pub fn node_move_many(project: &Project, db: &Db, names: &[String], module: &str) -> Result<Change> {
    if names.is_empty() {
        bail!("node_move needs at least one node name");
    }
    let target = module.trim().trim_start_matches("crate::");
    let parts = crate::modules::parts(target)?;
    let mut resolved: Vec<&Node> = vec![];
    for raw in names {
        for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let n = db.resolve(part)?;
            if matches!(n.kind, Kind::Method) {
                bail!(
                    "{} is a method: it moves with its type (`nodewise.node_move(\"{}\", \"{module}\")`)",
                    n.name,
                    n.owner.as_deref().unwrap_or("<type>")
                );
            }
            if parts[0] != n.krate {
                bail!(
                    "{} is in the crate {}: a node moves within its crate (to `{}::...`)",
                    n.name,
                    n.krate,
                    n.krate
                );
            }
            let from_module =
                if n.module.is_empty() { n.krate.clone() } else { format!("{}::{}", n.krate, n.module) };
            if from_module == target {
                bail!("{} is in {target} already", n.name);
            }
            if !resolved.iter().any(|r| r.id == n.id) {
                resolved.push(n);
            }
        }
    }
    if resolved.is_empty() {
        bail!("node_move needs at least one node name");
    }
    let krate = resolved[0].krate.clone();
    // Preserve original file order for cleanly moved blocks.
    resolved.sort_by(|a, b| a.file.cmp(&b.file).then(a.span.start_byte.cmp(&b.span.start_byte)));

    let mut moved_ids: BTreeSet<String> = BTreeSet::new();
    let mut moved_names: BTreeSet<String> = BTreeSet::new();
    let mut from_modules: BTreeMap<String, String> = BTreeMap::new(); // node_name -> from_module
    let mut from_files: BTreeMap<String, String> = BTreeMap::new(); // node_name -> old_file
    for n in &resolved {
        let fm = if n.module.is_empty() { n.krate.clone() } else { format!("{}::{}", n.krate, n.module) };
        from_modules.insert(n.name.clone(), fm);
        from_files.insert(n.name.clone(), n.file.clone());
        moved_ids.insert(n.id.clone());
        moved_names.insert(n.name.clone());
        if n.kind == Kind::Type {
            for m in db.nodes.iter().filter(|m| {
                m.kind == Kind::Method && m.owner.as_deref() == Some(n.name.as_str()) && m.file == n.file
            }) {
                moved_ids.insert(m.id.clone());
            }
        }
    }

    let mut chunks: Vec<String> = vec![];
    for n in &resolved {
        let src = read(project, &n.file)?;
        let mut text = src[with_head(&src, n.span.start_byte)..n.span.end_byte].to_string();
        if n.kind == Kind::Type {
            for (s, e) in impls_of(&src, &n.name) {
                text.push_str("\n\n");
                text.push_str(&src[s..e]);
            }
        }
        // Used from outside the moved batch and private: promote to `pub(crate)`.
        let sig = n.signature.trim_start();
        let external_caller = db.callers(&n.id).iter().any(|l| !moved_ids.contains(&l.from));
        if !(sig.starts_with("pub ") || sig.starts_with("pub(")) && external_caller {
            let head_end = text.find(n.signature.split_whitespace().next().unwrap_or("fn")).unwrap_or(0);
            let at = line_start(&text, head_end);
            let indent: String = text[at..].chars().take_while(|c| c.is_whitespace()).collect();
            text.insert_str(at + indent.len(), "pub(crate) ");
        }
        chunks.push(text);
    }
    let combined_text = chunks.join("\n\n");
    let mentioned = words(&combined_text);
    let moved_free = free_idents(&combined_text);

    // Collect `use` lines needed by the moved batch: remaining siblings in the old files, and old
    // files' own `use` lines that the moved code mentions.
    let mut uses: Vec<String> = vec![];
    let mut push_use = |u: String| {
        if !uses.contains(&u) {
            uses.push(u);
        }
    };
    let old_files_set: BTreeSet<&str> = resolved.iter().map(|n| n.file.as_str()).collect();
    let mut promote_siblings: Vec<(String, usize)> = vec![];
    for old_file in &old_files_set {
        let src = read(project, old_file)?;
        let fm = db
            .files
            .iter()
            .find(|f| f.path == *old_file)
            .map(|f| if f.module.is_empty() { f.krate.clone() } else { format!("{}::{}", f.krate, f.module) })
            .unwrap_or_else(|| krate.clone());
        let old_rel = fm.split_once("::").map_or("", |(_, m)| m);
        for o in db
            .nodes
            .iter()
            .filter(|o| o.file == *old_file && !moved_ids.contains(&o.id) && o.kind != Kind::Method)
        {
            if moved_free.contains(&o.name) {
                let u = format!("use crate::{old_rel}::{};", o.name).replace("crate::::", "crate::");
                push_use(u);
                let osig = o.signature.trim_start();
                if !(osig.starts_with("pub ") || osig.starts_with("pub(")) {
                    promote_siblings.push((o.file.clone(), crate::work::head_start(&src, o)));
                }
            }
        }
        for (_, _, u) in use_lines(&src) {
            let local = u
                .trim_end_matches(';')
                .rsplit(" as ")
                .next()
                .unwrap_or(&u)
                .rsplit("::")
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            let mentions_any = mentioned.contains(&local)
                || (u.contains('{')
                    && words(&u).iter().any(|w| {
                        mentioned.contains(w)
                            && w != "crate"
                            && w != "super"
                            && w != "self"
                            && w != "use"
                            && w != "pub"
                    }));
            if mentions_any {
                push_use(u.trim().to_string());
            }
        }
    }

    // Promote any private remaining sibling in the old file that the moved code now imports.
    if !promote_siblings.is_empty() {
        let mut by_f: BTreeMap<String, Vec<usize>> = Default::default();
        for (f, at) in promote_siblings {
            by_f.entry(f).or_default().push(at);
        }
        for (f, mut ats) in by_f {
            ats.sort();
            ats.dedup();
            let mut fsrc = read(project, &f)?;
            for at in ats.into_iter().rev() {
                fsrc.insert_str(at, "pub(crate) ");
            }
            write_checked(project, &f, &fsrc, "sibling visibility", 0)?;
        }
    }

    // Re-open db if siblings were promoted so spans stay exact before removal.
    let db_before_cut;
    let db_cut = if old_files_set.is_empty() {
        db
    } else {
        db_before_cut = crate::index::open_after(project, "written by nodewise")?;
        &db_before_cut
    };
    let p = plan(project, db_cut, &moved_ids, &[])?;
    let _ = apply(project, db_cut, &p)?;

    let db2 = crate::index::open_after(project, "written by nodewise")?;
    // Never carry a `use` of the module the code goes to, nor one whose names the target imports
    // already.
    let target_text = crate::modules::file_of(project, target)
        .ok()
        .and_then(|f| std::fs::read_to_string(project.root.join(f)).ok())
        .unwrap_or_default();
    let target_rel = target.split_once("::").map_or("", |(_, m)| m);
    let have: Vec<String> =
        use_lines(&target_text).into_iter().map(|(_, _, u)| u.trim().to_string()).collect();
    let have_names: std::collections::BTreeSet<String> =
        have.iter().flat_map(|u| imported_names(u)).collect();
    uses.retain(|u| {
        let own = !target_rel.is_empty()
            && (u.contains(&format!("crate::{target_rel}::"))
                || u.contains(&format!("crate::{target_rel};")));
        let names = imported_names(u);
        !own && !have.contains(u) && !(!names.is_empty() && names.iter().all(|n| have_names.contains(n)))
    });
    // A grouped line some of whose names the target has: only the others.
    for u in uses.iter_mut() {
        if let (Some(a), Some(b)) = (u.find('{'), u.rfind('}'))
            && a < b
            && !u[a + 1..b].contains('{')
        {
            let keep: Vec<&str> = u[a + 1..b]
                .split(',')
                .map(str::trim)
                .filter(|i| !i.is_empty())
                .filter(|i| imported_names(&format!("use x::{i};")).iter().all(|n| !have_names.contains(n)))
                .collect();
            *u = if keep.len() == 1 {
                format!("{}{}{}", &u[..a], keep[0], &u[b + 1..])
            } else {
                format!("{}{{{}}}{}", &u[..a], keep.join(", "), &u[b + 1..])
            };
        }
    }
    let code =
        if uses.is_empty() { combined_text } else { format!("{}\n\n{combined_text}", uses.join("\n")) };
    let mut ch = crate::edit::node_add(project, &db2, target, &code, &crate::edit::AddOptions::default())?;
    let target_file = crate::modules::file_of(project, target)?;
    let new_rel = target.split_once("::").map_or("", |(_, m)| m);
    let new_last = target.rsplit("::").next().unwrap_or(target);

    // Clean any self-imports in the target file and rewrite paths in every file of the crate.
    let db3 = crate::index::open_after(project, "written by nodewise")?;
    let mut touched = vec![];
    let new_home = if new_rel.is_empty() { "crate".to_string() } else { format!("crate::{new_rel}") };
    for f in db3.files.iter().filter(|f| f.krate == krate) {
        let fsrc = read(project, &f.path)?;
        let mut new = fsrc.clone();
        // (From the database as it was before the move.)
        let follow: BTreeSet<String> = db
            .reexports
            .iter()
            .filter(|r| r.file == f.path && !r.to.is_empty() && r.to.iter().all(|id| moved_ids.contains(id)))
            .map(|r| r.name.clone())
            .collect();
        if !follow.is_empty() {
            new = follow_reexports(&new, &follow, (f.path != target_file).then_some(new_home.as_str()));
        }
        if nodewise_core::rust::is_integration_test(&f.path, &f.module)
            && !target.starts_with(&format!("{krate}::tests::"))
        {
            // A crate of its own: it names the code by the crate's name.
            for (name, fm) in
                from_modules.iter().filter(|(_, fm)| !fm.starts_with(&format!("{krate}::tests::")))
            {
                let (old, home) = (format!("{fm}::{name}"), format!("{target}::{name}"));
                for (s, e, ut) in use_lines(&new).into_iter().rev() {
                    if let Some(without) = crate::edit::use_without(&ut, &old) {
                        new.replace_range(s..e, &format!("{}\nuse {home};\n", without.trim_end()));
                    }
                }
                new = replace_path_bounded(&new, &old, &home);
            }
        } else if f.path == target_file {
            new = strip_self_uses(&new, new_rel, &moved_names);
            for (name, fm) in &from_modules {
                let old_rel = fm.split_once("::").map_or("", |(_, m)| m);
                let old_last = fm.rsplit("::").next().unwrap_or(fm);
                let old_crate_path = format!("crate::{old_rel}::{name}").replace("crate::::", "crate::");
                new = replace_path_bounded(&new, &old_crate_path, name);
                if !old_rel.is_empty() {
                    new = replace_path_bounded(&new, &format!("{old_last}::{name}"), name);
                }
            }
        } else {
            let has_mod_new = new.lines().any(|l| {
                let t = l.trim().trim_start_matches("pub(crate) ").trim_start_matches("pub ");
                t == format!("mod {new_last};")
            });
            for (name, fm) in &from_modules {
                let old_rel = fm.split_once("::").map_or("", |(_, m)| m);
                let old_last = fm.rsplit("::").next().unwrap_or(fm);
                let old_crate_path = format!("crate::{old_rel}::{name}").replace("crate::::", "crate::");
                let new_crate_path = format!("crate::{new_rel}::{name}").replace("crate::::", "crate::");
                // Update grouped `use crate::old::{A, B};` first.
                let u_lines = use_lines(&new);
                for (s, e, ut) in u_lines.into_iter().rev() {
                    if let Some(without) = crate::edit::use_without(&ut, &old_crate_path) {
                        new.replace_range(s..e, &format!("{without}\n"));
                        if let Some((with, _)) =
                            crate::edit::insert_use(&new, &format!("use {new_crate_path};"))
                        {
                            new = with;
                        }
                    }
                }
                new = replace_path_bounded(&new, &old_crate_path, &new_crate_path);
                // Short module-qualified calls like `query::context(...)` in `main.rs` or files with `use crate::query;`:
                if !old_rel.is_empty() {
                    let old_short = format!("{old_last}::{name}");
                    let new_short =
                        if has_mod_new { format!("{new_last}::{name}") } else { new_crate_path.clone() };
                    new = replace_path_bounded(&new, &old_short, &new_short);
                }
                // Old module itself: only add `use crate::new::Name;` if remaining code truly uses
                // `Name` as a free identifier (never triggered by `.map(` or comments).
                if from_files.get(name).is_some_and(|of| of == &f.path)
                    && uses_free_ident(&new, name)
                    && !new.contains(&new_crate_path)
                    && let Some((with, _)) = crate::edit::insert_use(&new, &format!("use {new_crate_path};"))
                {
                    new = with;
                }
            }
        }
        if new != fsrc {
            write_checked(project, &f.path, &new, "the paths", 0)?;
            touched.push(crate::edit::module_name(project, &f.path));
            if !ch.files.contains(&f.path) {
                ch.files.push(f.path.clone());
            }
        }
    }
    let moved_list: Vec<String> = resolved.iter().map(|n| n.name.clone()).collect();
    // Contracts kept beside the code follow their nodes' new ids.
    if crate::store::sidecar(project) {
        for n in &resolved {
            crate::store::rekey(project, &n.id, &format!("{target}::{}", n.name))?;
        }
    }
    ch.op = "node_move".into();
    ch.note = format!(
        "{} moved to {target}{}",
        moved_list.join(", "),
        if touched.is_empty() { String::new() } else { format!("; paths changed in {}", touched.join(", ")) }
    );
    Ok(ch)
}

/// The names a `use` line brings in (`use a::{B, C as D};` brings `B` and `D`).
fn imported_names(u: &str) -> Vec<String> {
    let body = u.trim().trim_start_matches("pub ").trim_start_matches("use ").trim_end_matches(';').trim();
    let items: Vec<&str> = match (body.find('{'), body.rfind('}')) {
        (Some(a), Some(b)) if a < b => body[a + 1..b].split(',').collect(),
        _ => vec![body],
    };
    items
        .into_iter()
        .map(str::trim)
        .filter(|i| !i.is_empty() && !i.contains('{'))
        .map(|i| match i.split_once(" as ") {
            Some((_, alias)) => alias.trim().to_string(),
            None => i.rsplit("::").next().unwrap_or(i).trim().to_string(),
        })
        .filter(|n| n != "self" && n != "*")
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_re_export_stays_when_removed_code_only_named_it() {
        let gone: BTreeSet<String> = ["Thing", "Other", "Gone"].map(String::from).into();
        let src =
            "pub use inner::{Other, Thing};\npub use inner::Thing as Other;\nuse inner::Gone;\n\nfn f() {}\n";
        assert_eq!(
            drop_unused_uses(src, &gone, None),
            "pub use inner::{Other, Thing};\npub use inner::Thing as Other;\n\nfn f() {}\n"
        );
        let dead: BTreeSet<String> = ["Thing".to_string()].into();
        assert_eq!(
            drop_unused_uses("pub use inner::{Other, Thing};\n", &gone, Some(&dead)),
            "pub use inner::Other;\n"
        );
    }
    use crate::edit::{AddOptions, node_add};
    use crate::index;

    #[test]
    fn a_node_in_use_is_kept_and_removing_the_last_takes_its_module_and_crate() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-fixtures/node-remove");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let ws = "[workspace]\nresolver = \"3\"\nmembers = []\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n";
        std::fs::write(root.join("Cargo.toml"), ws).unwrap();
        std::fs::write(root.join("nodewise.toml"), "exclude = [\"target\", \".nodewise\"]\n").unwrap();
        let p = Project::open(&root).unwrap();
        let db = index::open(&p).unwrap();
        let code = "use std::fmt::Write;\n\n// contract f\n//   example f() = 1\n/// One.\npub fn f() -> u8 {\n    g()\n}\n\nfn g() -> u8 {\n    let mut s = String::new();\n    let _ = write!(s, \"x\");\n    1\n}\n\npub struct T;\n\nimpl T {\n    pub fn h(&self) -> u8 {\n        1\n    }\n}\n";
        node_add(&p, &db, "b_c::m", code, &AddOptions::default()).unwrap();
        let read = |f: &str| std::fs::read_to_string(root.join(f)).unwrap();

        let db = index::open(&p).unwrap();
        let err = node_remove(&p, &db, &["g".into()], false).unwrap_err();
        assert!(format!("{err:#}").contains("g is used by f"), "{err:#}");
        assert!(read("crates/b-c/src/m.rs").contains("fn g()"));

        // A type goes with its impl and methods; the `use` only g needed goes with g.
        let db = index::open(&p).unwrap();
        node_remove(&p, &db, &["T".into(), "g".into()], true).unwrap();
        assert!(
            !root.join("crates/b-c").exists(),
            "f called g, so with_callers took it: the module and crate were left empty"
        );
        assert!(!read("Cargo.toml").contains("crates/b-c"));

        // A rollback brings back the folder and its files.
        let db = index::open(&p).unwrap();
        node_add(&p, &db, "b_c::m", code, &AddOptions::default()).unwrap();
        let before = read("crates/b-c/src/m.rs");
        crate::journal::begin();
        let db = index::open(&p).unwrap();
        node_remove(&p, &db, &["f".into(), "g".into(), "T".into()], false).unwrap();
        assert!(!root.join("crates/b-c").exists());
        crate::journal::rollback();
        assert_eq!(read("crates/b-c/src/m.rs"), before);

        let db = index::open(&p).unwrap();
        let ch = node_remove(&p, &db, &["T".into(), "g".into(), "f".into()], false).unwrap();
        assert!(ch.note.contains("the crate b-c"), "{}", ch.note);
    }

    /// Without rust-analyzer's answer a removal is refused and nothing is written: who uses the node is
    /// never judged by name.
    #[test]
    fn without_rust_analyzer_a_removal_is_refused() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-fixtures/remove-no-rust-analyzer");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("crates/a/src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/a\"]\n").unwrap();
        std::fs::write(root.join("nodewise.toml"), "exclude = [\"target\", \".nodewise\"]\n").unwrap();
        std::fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        let lib = "pub fn f() -> u8 {\n    1\n}\n\npub fn g() -> u8 {\n    2\n}\n";
        std::fs::write(root.join("crates/a/src/lib.rs"), lib).unwrap();
        let p = Project::open(&root).unwrap();
        let db = index::open(&p).unwrap();
        // SAFETY: the tests that run rust-analyzer hold the same lock.
        unsafe { std::env::set_var("NODEWISE_RUST_ANALYZER", root.join("no-rust-analyzer")) };
        let res = node_remove(&p, &db, &["f".into()], false);
        unsafe { std::env::remove_var("NODEWISE_RUST_ANALYZER") };
        let err = res.err().expect("removed without rust-analyzer's answer");
        assert!(format!("{err:#}").contains("rust-analyzer did not answer"), "{err:#}");
        assert_eq!(std::fs::read_to_string(root.join("crates/a/src/lib.rs")).unwrap(), lib);
    }

    #[test]
    fn free_idents_skips_char_quotes_and_method_calls() {
        let code = r#"
fn demo(s: &str, xs: Vec<i32>) {
    if s.chars().any(|c| c == '"' || c == '`') {
        let _ = xs.iter().map(|x| x + 1).collect::<Vec<_>>();
        let _ = real_helper(s);
    }
}
"#;
        let ids = free_idents(code);
        assert!(ids.contains("real_helper"), "char literal '\"' must not hide identifiers after it");
        assert!(!ids.contains("map"), ".map(...) method call must not be treated as free function `map`");
    }

    #[test]
    fn deferred_removal_judges_whole_script_and_reports_dead_markers() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_deferred();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-fixtures/deferred-remove");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let ws = "[workspace]\nresolver = \"3\"\nmembers = []\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n";
        std::fs::write(root.join("Cargo.toml"), ws).unwrap();
        std::fs::write(root.join("nodewise.toml"), "exclude = [\"target\", \".nodewise\"]\n").unwrap();
        let p = Project::open(&root).unwrap();
        let db = index::open(&p).unwrap();
        let code = r#"
pub fn caller() -> u8 {
    let x = target();
    x
}

pub fn producer() -> String {
    format!("PROTO_MARKER\t1")
}

pub fn target() -> u8 {
    let s = "PROTO_MARKER\t";
    if s.starts_with("PROTO_MARKER") { 1 } else { 0 }
}
"#;
        node_add(&p, &db, "demo::m", code, &AddOptions::default()).unwrap();
        let read = |f: &str| std::fs::read_to_string(root.join(f)).unwrap();

        // 1. Dead protocol marker detected by only_markers and node_remove with_used=true.
        let db = index::open(&p).unwrap();
        let only_out = crate::query::only_text(&p.root, &db, &["target".into()]).unwrap();
        assert!(only_out.contains("PROTO_MARKER"), "expected dead marker in nodewise only:\n{only_out}");

        // 2. node_remove before body_replace in one script succeeds when caller drops the call.
        crate::journal::begin();
        let db = index::open(&p).unwrap();
        let ch = node_remove_with(&p, &db, &["target".into()], false, true).unwrap();
        assert!(ch.note.contains("PROTO_MARKER"), "expected marker note in node_remove: {}", ch.note);
        let db2 = index::open(&p).unwrap();
        crate::edit::body_replace(&p, &db2, "caller", "let x = target();", "let x = 2;").unwrap();
        deferred_remove_check(&p).unwrap();
        crate::journal::commit();
        assert!(!read("crates/demo/src/m.rs").contains("fn target"));
        assert!(read("crates/demo/src/m.rs").contains("let x = 2;"));

        // 3. node_remove in a script WITHOUT fixing the caller fails at script end with exact command.
        let db = index::open(&p).unwrap();
        node_add(
            &p,
            &db,
            "demo::m",
            "pub fn c2() -> u8 { helper() }\nfn helper() -> u8 { 1 }\n",
            &AddOptions::default(),
        )
        .unwrap();
        crate::journal::begin();
        let db = index::open(&p).unwrap();
        node_remove_with(&p, &db, &["helper".into()], false, false).unwrap();
        let err = deferred_remove_check(&p).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("helper is used by c2"), "{msg}");
        assert!(msg.contains("== node_remove helper demo::m::c2"), "{msg}");
        crate::journal::rollback();
        assert!(read("crates/demo/src/m.rs").contains("fn helper"));
    }

    /// A test module whose last test goes goes with it, with its `#[cfg(test)]` and the `use` lines
    /// that were all it had left.
    #[test]
    fn a_test_module_left_empty_goes() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-fixtures/remove-last-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("crates/a/src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/a\"]\n").unwrap();
        std::fs::write(root.join("nodewise.toml"), "exclude = [\"target\", \".nodewise\"]\n").unwrap();
        std::fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        let lib = "pub fn f() -> u8 {\n    1\n}\n";
        std::fs::write(root.join("crates/a/src/lib.rs"), format!("{lib}\n#[cfg(test)]\nmod tests {{\n    use super::*;\n\n    #[test]\n    fn one() {{\n        assert_eq!(f(), 1);\n    }}\n}}\n")).unwrap();
        let p = Project::open(&root).unwrap();
        let db = index::open(&p).unwrap();
        node_remove(&p, &db, &["a::tests::one".into()], false).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("crates/a/src/lib.rs")).unwrap(), lib);
    }

    /// The methods of a type removed with it are not searched for in the docs by their names alone,
    /// which are often plain words (`full` is in the README).
    #[test]
    fn a_removed_types_methods_are_not_looked_for_as_words() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-fixtures/remove-method-words");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("crates/a/src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/a\"]\n").unwrap();
        std::fs::write(root.join("nodewise.toml"), "exclude = [\"target\", \".nodewise\"]\n").unwrap();
        std::fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(root.join("crates/a/src/lib.rs"), "pub fn keep() {}\n\npub struct Sx;\n\nimpl Sx {\n    pub fn full(&self) -> u8 {\n        1\n    }\n}\n").unwrap();
        let p = Project::open(&root).unwrap();
        let db = index::open(&p).unwrap();
        let ch = node_remove(&p, &db, &["Sx".into()], false).unwrap();
        assert!(ch.note.contains("Sx.full"), "{}", ch.note);
        assert!(!ch.note.contains("\"full\""), "{}", ch.note);
    }
}

// contract removed_uses
//   example removed_uses("use a::b;\n\nuse c::d;\nfn f() {}\n", "use c::d;\nfn f() {}\n") = ["use a::b;"]
//   example removed_uses("use a::b;\n\n\nfn f() {}\n", "use a::b;\n\nfn f() {}\n") = []
/// The `use` lines of `before` that `after` no longer has, as written (blank lines do not count).
pub fn removed_uses(before: &str, after: &str) -> Vec<String> {
    let mut left: Vec<&str> = after.lines().map(str::trim).collect();
    let mut out = vec![];
    for l in before.lines().map(str::trim) {
        let is_use = l.starts_with("use ") || l.starts_with("pub use ") || l.starts_with("pub(crate) use ");
        match left.iter().position(|x| *x == l) {
            Some(k) => {
                left.remove(k);
            }
            None if is_use => out.push(l.to_string()),
            None => {}
        }
    }
    out
}
