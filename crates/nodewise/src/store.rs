//! Contracts kept beside the code (`[store] contracts = "sidecar"` in nodewise.toml): in
//! `.nodewise/contracts.json`, keyed by node, while the source files hold plain code. The index puts
//! each on its node, so reads, changes and checks work as with contracts in comments; `nodewise
//! convert` moves them both ways.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use nodewise_core::config::Project;
use nodewise_core::db::{ContractRef, Db, Node, Span, hash_hex};

/// One node's contract, as kept.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    /// The contract's text, comment marks stripped (`contract <name>` first), as the index reads it.
    pub text: String,
    /// The block as it stood in the file (its lines, comment marks and indentation): written back as it is.
    pub raw: String,
    /// What stood between the block and its node's first line (an `impl` line, a blank line), for the way back.
    #[serde(default)]
    pub gap: String,
    /// The line right after the block (its node's doc, attribute or first line): the block goes back above it.
    #[serde(default)]
    pub lead: String,
    /// The node's body fingerprint when last seen: a node renamed or moved by hand is found again by it.
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub name: String,
}

/// A block nodewise wrote into code (a `node_add` with its contract): taken out of the file, and given
/// to its node by the next index.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Pending {
    pub file: String,
    pub name: String,
    pub raw: String,
    pub text: String,
}

/// `.nodewise/contracts.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Store {
    pub entries: BTreeMap<String, Entry>,
    /// Contracts whose node is gone and was not found again: kept, never dropped in silence.
    #[serde(default)]
    pub orphans: BTreeMap<String, Entry>,
    #[serde(default)]
    pub pending: Vec<Pending>,
}

/// The root of the sidecar project open in this process: nodewise's own writes of its Rust files there
/// have their contract blocks taken out (`decompose`).
static ROOT: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Whether the project keeps its contracts beside the code.
pub fn sidecar(project: &Project) -> bool {
    project.rules.store.contracts == "sidecar"
}

pub fn path(project: &Project) -> PathBuf {
    project.state_dir().join("contracts.json")
}

fn path_at(root: &Path) -> PathBuf {
    root.join(".nodewise").join("contracts.json")
}

fn load_at(root: &Path) -> Store {
    std::fs::read(path_at(root)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn load(project: &Project) -> Store {
    load_at(&project.root)
}

fn save_at(root: &Path, s: &Store) -> Result<()> {
    crate::journal::write(path_at(root), serde_json::to_vec_pretty(s)?)
}

pub fn save(project: &Project, s: &Store) -> Result<()> {
    save_at(&project.root, s)
}

/// From the start of the block's first line to the end of its last line, newline included.
fn whole_block(src: &str, s: usize, e: usize) -> (usize, usize) {
    let a = src[..s].rfind('\n').map_or(0, |i| i + 1);
    // An end at a line's start (after the newline) is that line's end already.
    let b = if e > 0 && src.as_bytes()[e - 1] == b'\n' {
        e
    } else {
        src[e..].find('\n').map_or(src.len(), |i| e + i + 1)
    };
    (a, b)
}

fn line_start(src: &str, at: usize) -> usize {
    src[..at.min(src.len())].rfind('\n').map_or(0, |i| i + 1)
}

/// The contract text the index reads from a rendered block (`// contract f` and its lines).
fn text_of(raw: &str) -> String {
    nodewise_core::rust::contract_blocks(raw).into_iter().next().map(|b| b.text).unwrap_or_default()
}

/// Sets (or, with None, takes out) a node's contract in the store; `indent` is the node's.
pub fn put(project: &Project, n: &Node, text: Option<&str>, indent: &str) -> Result<()> {
    let mut s = load(project);
    match text {
        Some(t) => {
            let raw = crate::edit::render_block(t, &n.name, indent)?;
            let raw = if raw.ends_with('\n') { raw } else { format!("{raw}\n") };
            let gap = s.entries.get(&n.id).map(|e| e.gap.clone()).unwrap_or_default();
            let lead = s.entries.get(&n.id).map(|e| e.lead.clone()).unwrap_or_default();
            s.entries.insert(
                n.id.clone(),
                Entry {
                    text: text_of(&raw),
                    raw,
                    gap,
                    lead,
                    body: n.fingerprint.clone(),
                    file: n.file.clone(),
                    name: n.name.clone(),
                },
            );
        }
        None => {
            s.entries.remove(&n.id);
        }
    }
    save(project, &s)
}

/// Entries under a node's new id (a rename, a move): the node's own and its members' (`Type.f`).
pub fn rekey(project: &Project, old: &str, new: &str) -> Result<()> {
    if old == new {
        return Ok(());
    }
    let mut s = load(project);
    let ids: Vec<String> =
        s.entries.keys().filter(|k| *k == old || k.starts_with(&format!("{old}."))).cloned().collect();
    for id in &ids {
        if let Some(e) = s.entries.remove(id) {
            s.entries.insert(format!("{new}{}", &id[old.len()..]), e);
        }
    }
    if !ids.is_empty() {
        save(project, &s)?;
    }
    Ok(())
}

/// Kept blocks given again as a whole (a rename changed names in them); their text read again.
pub fn set_raw(project: &Project, raws: &BTreeMap<String, String>) -> Result<()> {
    if raws.is_empty() {
        return Ok(());
    }
    let mut s = load(project);
    for (id, raw) in raws {
        if let Some(e) = s.entries.get_mut(id) {
            e.raw = raw.clone();
            e.text = text_of(raw);
            if let Some(name) = e.text.lines().next().and_then(|l| l.trim().strip_prefix("contract ")) {
                e.name = name.trim().to_string();
            }
        }
    }
    save(project, &s)
}

/// Takes out the entries of nodes a change removed.
pub fn drop_ids(project: &Project, ids: &[String]) -> Result<()> {
    let mut s = load(project);
    let before = s.entries.len();
    for id in ids {
        s.entries.retain(|k, _| k != id && !k.starts_with(&format!("{id}.")));
    }
    if s.entries.len() != before {
        save(project, &s)?;
    }
    Ok(())
}

/// In a sidecar project, the contract blocks in a Rust file nodewise is about to write are taken out of
/// its text and kept as pending (the next index gives each to its node): the file gets plain code.
/// None: nothing to take out, or not such a project.
pub fn decompose(path: &Path, bytes: &[u8]) -> Option<Vec<u8>> {
    let root = ROOT.lock().ok()?.clone()?;
    if path.extension().is_none_or(|x| x != "rs")
        || !path.starts_with(&root)
        || path.starts_with(root.join(".nodewise"))
    {
        return None;
    }
    let src = std::str::from_utf8(bytes).ok()?;
    if !src.contains("contract ") {
        return None;
    }
    let tree = nodewise_core::rust::parse(src);
    let blocks: Vec<nodewise_core::rust::Block> = nodewise_core::rust::contract_blocks(src)
        .into_iter()
        .filter(|b| !nodewise_core::rust::in_string(tree.root_node(), b.span.start_byte))
        .collect();
    if blocks.is_empty() {
        return None;
    }
    let rel = path.strip_prefix(&root).ok()?.to_string_lossy().to_string();
    let mut out = src.to_string();
    let mut s = load_at(&root);
    for b in blocks.iter().rev() {
        let (a, e) = whole_block(src, b.span.start_byte, b.span.end_byte);
        s.pending.push(Pending {
            file: rel.clone(),
            name: b.name.clone(),
            raw: src[a..e].to_string(),
            text: b.text.clone(),
        });
        out.replace_range(a..e, "");
    }
    save_at(&root, &s).ok()?;
    Some(out.into_bytes())
}

/// After an index in a sidecar project: pending blocks go to their nodes, entries whose node is gone
/// are found again (same body, else same name) or kept as orphans, and each entry is put on its
/// node. What moved or was lost is said on stderr, once.
pub fn attach(project: &Project, db: &mut Db) {
    *ROOT.lock().unwrap_or_else(|e| e.into_inner()) = Some(project.root.clone());
    let mut s = load(project);
    let before = serde_json::to_string(&s).unwrap_or_default();
    let mut notes = vec![];
    for p in std::mem::take(&mut s.pending) {
        let hit = db
            .nodes
            .iter()
            .find(|n| n.file == p.file && (n.name == p.name || n.id.ends_with(&format!("::{}", p.name))));
        let e = Entry {
            text: p.text,
            raw: p.raw,
            file: p.file.clone(),
            name: p.name.clone(),
            ..Default::default()
        };
        match hit {
            Some(n) => {
                s.entries
                    .insert(n.id.clone(), Entry { body: n.fingerprint.clone(), name: n.name.clone(), ..e });
            }
            None => {
                notes.push(format!("contract `{}` written in {} names no node there: kept with the orphans in .nodewise/contracts.json", p.name, p.file));
                s.orphans.insert(format!("{}::{}", p.file, p.name), e);
            }
        }
    }
    let ids: BTreeSet<&str> = db.nodes.iter().map(|n| n.id.as_str()).collect();
    // Inside a change script a node can be gone for a moment (a move writes one file, then the
    // other): the change itself carries its entries; only edits outside nodewise are matched here.
    let lost: Vec<String> = if crate::journal::is_open() {
        vec![]
    } else {
        s.entries.keys().filter(|k| !ids.contains(k.as_str())).cloned().collect()
    };
    for id in lost {
        let Some(e) = s.entries.remove(&id) else { continue };
        let taken: BTreeSet<String> = s.entries.keys().cloned().collect();
        let free = |n: &&Node| n.contract.is_none() && !taken.contains(&n.id);
        let by_body: Vec<&Node> = db
            .nodes
            .iter()
            .filter(free)
            .filter(|n| {
                !e.body.is_empty()
                    && n.fingerprint == e.body
                    && n.name.rsplit('.').next() == e.name.rsplit('.').next()
            })
            .collect();
        let by_body_any: Vec<&Node> =
            db.nodes.iter().filter(free).filter(|n| !e.body.is_empty() && n.fingerprint == e.body).collect();
        let by_name: Vec<&Node> = db.nodes.iter().filter(free).filter(|n| n.name == e.name).collect();
        let pick = match (by_body.as_slice(), by_body_any.as_slice(), by_name.as_slice()) {
            ([one], _, _) => Some((*one, "the same name and body")),
            (_, [one], _) => Some((*one, "the same body")),
            (_, _, [one]) => Some((*one, "the same name")),
            _ => None,
        };
        match pick {
            Some((n, why)) => {
                let mut e = e;
                if n.name != e.name {
                    let old_head = format!("contract {}", e.name);
                    let new_head = format!("contract {}", n.name);
                    e.text = e.text.replacen(&old_head, &new_head, 1);
                    e.raw = e.raw.replacen(&old_head, &new_head, 1);
                }
                notes.push(format!("contract of {id} is now on {} ({why})", n.id));
                s.entries.insert(n.id.clone(), e);
            }
            None => {
                notes.push(format!("contract of {id}: no node has it any more (renamed or removed outside nodewise); kept with the orphans in .nodewise/contracts.json, not checked"));
                s.orphans.insert(id, e);
            }
        }
    }
    for n in std::sync::Arc::make_mut(&mut db.nodes).iter_mut() {
        let Some(e) = s.entries.get_mut(&n.id) else { continue };
        // A block written in the file itself is the node's: it wins.
        if n.contract.is_some() {
            continue;
        }
        e.body = n.fingerprint.clone();
        e.file = n.file.clone();
        e.name = n.name.clone();
        let error = nodewise_contract::parse_contract(&e.text).err().map(|x| x.to_string());
        let at = n.span.start_byte;
        n.contract = Some(ContractRef {
            text: e.text.clone(),
            span: Span {
                start_line: n.span.start_line,
                end_line: n.span.start_line,
                start_byte: at,
                end_byte: at,
            },
            error,
            fingerprint: hash_hex(e.text.as_bytes()),
        });
    }
    if serde_json::to_string(&s).unwrap_or_default() != before {
        let _ = save(project, &s);
    }
    for n in notes {
        eprintln!("nodewise: {n}");
    }
}

/// `nodewise convert --to sidecar`: every contract block out of the code, into `.nodewise/contracts.json`, and
/// `[store] contracts = "sidecar"` in nodewise.toml. The files keep everything else as it was.
pub fn to_sidecar(project: &Project) -> Result<String> {
    if sidecar(project) {
        bail!("this project keeps its contracts beside the code already (`[store] contracts = \"sidecar\"`)");
    }
    let db = crate::index::open(project)?;
    let mut s = Store::default();
    let mut cuts: BTreeMap<String, Vec<(usize, usize, String, usize)>> = BTreeMap::new();
    let mut texts: BTreeMap<String, String> = BTreeMap::new();
    for n in db.nodes.iter() {
        let Some(c) = &n.contract else { continue };
        let src = texts
            .entry(n.file.clone())
            .or_insert_with(|| std::fs::read_to_string(project.root.join(&n.file)).unwrap_or_default());
        let (a, e) = whole_block(src, c.span.start_byte, c.span.end_byte);
        let node_line = line_start(src, n.span.start_byte);
        s.entries.insert(
            n.id.clone(),
            Entry {
                text: c.text.clone(),
                raw: src[a..e].to_string(),
                body: n.fingerprint.clone(),
                file: n.file.clone(),
                name: n.name.clone(),
                ..Default::default()
            },
        );
        cuts.entry(n.file.clone()).or_default().push((a, e, n.id.clone(), node_line));
    }
    let mut files = 0;
    for (file, mut list) in cuts {
        let src = &texts[&file];
        list.sort();
        list.dedup_by(|x, y| x.0 == y.0);
        // Where a byte of the file is once the blocks are out.
        let clean_at = |x: usize| {
            x - list.iter().filter(|(_, e, _, _)| *e <= x).map(|(a, e, _, _)| e - a).sum::<usize>()
        };
        let mut out = String::with_capacity(src.len());
        let mut at = 0;
        for (a, e, _, _) in &list {
            out.push_str(&src[at..*a]);
            at = *e;
        }
        out.push_str(&src[at..]);
        for (_, e, id, node_line) in &list {
            let Some(en) = s.entries.get_mut(id) else { continue };
            if node_line > e {
                en.gap = out[clean_at(*e)..clean_at(*node_line)].to_string();
            } else {
                en.lead = src[*e..].split_inclusive('\n').next().unwrap_or("").to_string();
            }
        }
        std::fs::write(project.root.join(&file), out)?;
        files += 1;
    }
    save(project, &s)?;
    set_mode(project, "sidecar")?;
    Ok(format!(
        "{} contracts moved out of {files} files into .nodewise/contracts.json; the files hold plain code. `nodewise convert --to comments` writes them back",
        s.entries.len()
    ))
}

/// `nodewise convert --to comments`: every kept contract written back above its node, as it stood, and
/// `[store] contracts = "comments"`.
pub fn to_comments(project: &Project) -> Result<String> {
    if !sidecar(project) {
        bail!("this project keeps its contracts in comments already");
    }
    let db = crate::index::open(project)?;
    let s = load(project);
    let mut inserts: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    let mut texts: BTreeMap<String, String> = BTreeMap::new();
    let mut left = vec![];
    for (id, e) in &s.entries {
        let Some(n) = db.node(id) else {
            left.push(id.clone());
            continue;
        };
        let src = texts
            .entry(n.file.clone())
            .or_insert_with(|| std::fs::read_to_string(project.root.join(&n.file)).unwrap_or_default());
        let node_line = line_start(src, n.span.start_byte);
        // The node's doc and attributes above it count as its own lines.
        let mut from = node_line;
        while from > 0 {
            let prev = line_start(src, from - 1);
            let t = src[prev..from].trim_start();
            if !(t.starts_with("///") || t.starts_with("#[") || t.starts_with("//!")) {
                break;
            }
            from = prev;
        }
        let end = n.span.end_byte.min(src.len());
        let mut found = None;
        let mut p = from;
        while !e.lead.is_empty() && p < end {
            if src[p..].starts_with(&e.lead) {
                found = Some(p);
                break;
            }
            p = src[p..].find('\n').map_or(end, |i| p + i + 1);
        }
        let at = match found {
            Some(p) => p,
            None if !e.gap.is_empty() && src[..node_line].ends_with(&e.gap) => node_line - e.gap.len(),
            None => from,
        };
        let raw = if e.raw.ends_with('\n') { e.raw.clone() } else { format!("{}\n", e.raw) };
        inserts.entry(n.file.clone()).or_default().push((at, raw));
    }
    let mut files = 0;
    let mut count = 0;
    for (file, mut list) in inserts {
        let mut out = texts[&file].clone();
        // Last first; two blocks at one place keep their order.
        list.sort_by(|a, b| b.0.cmp(&a.0));
        for (at, raw) in list.iter().rev().collect::<Vec<_>>().into_iter().rev() {
            out.insert_str(*at, raw);
            count += 1;
        }
        std::fs::write(project.root.join(&file), out)?;
        files += 1;
    }
    let kept = path(project).with_extension("json.bak");
    let _ = std::fs::rename(path(project), &kept);
    *ROOT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    set_mode(project, "comments")?;
    let mut out = format!(
        "{count} contracts written back as comments into {files} files; the store is kept as {}",
        kept.strip_prefix(&project.root).unwrap_or(&kept).display()
    );
    if !left.is_empty() || !s.orphans.is_empty() {
        out.push_str(&format!(
            "\nnot written (no node): {}",
            left.iter().chain(s.orphans.keys()).cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(out)
}

fn set_mode(project: &Project, mode: &str) -> Result<()> {
    let toml = project.root.join("nodewise.toml");
    let text = std::fs::read_to_string(&toml).unwrap_or_default();
    let mut doc: toml_edit::DocumentMut =
        text.parse().map_err(|e| anyhow::anyhow!("nodewise.toml does not read: {e}"))?;
    if mode == "comments" {
        if let Some(t) = doc.get_mut("store").and_then(|t| t.as_table_mut()) {
            t.remove("contracts");
            if t.is_empty() {
                doc.remove("store");
            }
        }
    } else {
        if doc.get("store").is_none() {
            doc["store"] = toml_edit::table();
        }
        doc["store"]["contracts"] = toml_edit::value(mode);
    }
    std::fs::write(&toml, doc.to_string())?;
    Ok(())
}

/// `--no-trace`: nodewise.toml and `.nodewise/` kept out of git in this clone only (the repository's
/// `info/exclude`, never a committed file).
pub fn no_trace(project: &Project) -> Result<String> {
    let o = std::process::Command::new("git")
        .args(["rev-parse", "--git-common-dir", "--show-prefix"])
        .current_dir(&project.root)
        .output()?;
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    let mut lines = out.lines();
    let (Some(dir), prefix) = (lines.next(), lines.next().unwrap_or("")) else {
        bail!("not in a git repository")
    };
    let dir = project.root.join(dir);
    let exclude = dir.join("info").join("exclude");
    let have = std::fs::read_to_string(&exclude).unwrap_or_default();
    let mut add = vec![];
    for p in [format!("/{prefix}nodewise.toml"), format!("/{prefix}.nodewise/")] {
        if !have.lines().any(|l| l.trim() == p) {
            add.push(p);
        }
    }
    if !add.is_empty() {
        std::fs::create_dir_all(exclude.parent().unwrap_or(&dir))?;
        std::fs::write(
            &exclude,
            format!(
                "{have}{}{}\n",
                if have.is_empty() || have.ends_with('\n') { "" } else { "\n" },
                add.join("\n")
            ),
        )?;
    }
    let tracked = std::process::Command::new("git")
        .args(["ls-files", "--error-unmatch", "nodewise.toml"])
        .current_dir(&project.root)
        .output()
        .is_ok_and(|o| o.status.success());
    Ok(if tracked {
        "nodewise.toml is committed: `git rm --cached nodewise.toml` takes it out of the repository (it stays here, ignored)".to_string()
    } else {
        "nodewise.toml and .nodewise/ are ignored in this clone only (.git/info/exclude): the repository shows no trace of nodewise".to_string()
    })
}
