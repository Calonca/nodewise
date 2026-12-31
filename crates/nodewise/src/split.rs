//! `nodewise crate split <crate> --plan`: a crate's modules in groups that could be crates of their own,
//! read only. A group becomes a crate the rest depends on, so it may use nothing of the rest: each
//! group offered is a module with everything it uses. For each: its lines, the links that would
//! cross the new boundary, what must become public, and what a typical change would rebuild (from
//! the crate's history: how often a change touched the group). Modules that cannot go alone are
//! listed with the cycles that keep them in, and the smallest move that breaks each.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};

use nodewise_core::config::Project;
use nodewise_core::db::{Db, Node};

/// A crate's modules, the links between them, and their sizes.
pub struct Graph {
    pub krate: String,
    /// Top-level module of each node (`""`: the crate's root file).
    pub top_of: BTreeMap<String, String>,
    pub lines: BTreeMap<String, usize>,
    pub files: BTreeMap<String, Vec<String>>,
    /// (user module, used module) -> the node links that make it.
    pub uses: BTreeMap<(String, String), Vec<(String, String)>>,
    pub total: usize,
}

/// A module path's top-level module, without the crate's name.
fn top(krate: &str, module: &str) -> String {
    let m = module.strip_prefix(krate).map(|r| r.trim_start_matches("::")).unwrap_or(module);
    m.split("::").next().unwrap_or("").to_string()
}

pub fn graph(project: &Project, db: &Db, krate: &str) -> Result<Graph> {
    let k = krate.replace('-', "_");
    let files: Vec<&nodewise_core::db::FileInfo> =
        db.files.iter().filter(|f| f.krate == k && f.path.ends_with(".rs")).collect();
    if files.is_empty() {
        let known: BTreeSet<&str> = db.files.iter().map(|f| f.krate.as_str()).collect();
        bail!("no crate `{krate}` (crates: {})", known.into_iter().collect::<Vec<_>>().join(", "));
    }
    let mut g = Graph {
        krate: k.clone(),
        top_of: BTreeMap::new(),
        lines: BTreeMap::new(),
        files: BTreeMap::new(),
        uses: BTreeMap::new(),
        total: 0,
    };
    for f in &files {
        let t = top(&k, &f.module);
        let n = std::fs::read_to_string(project.root.join(&f.path)).map(|s| s.lines().count()).unwrap_or(0);
        *g.lines.entry(t.clone()).or_default() += n;
        g.files.entry(t).or_default().push(f.path.clone());
        g.total += n;
    }
    for n in db.nodes.iter().filter(|n| n.krate == k) {
        g.top_of.insert(n.id.clone(), top(&k, &n.module));
    }
    // What each node of the crate uses, from rust-analyzer: the split needs all of the crate's links.
    let ids: Vec<String> = g.top_of.keys().cloned().collect();
    let db = crate::index::around(project, db, &ids, crate::index::Around { up: 0, down: 1 })?;
    for l in db.links.iter() {
        let (Some(a), Some(b)) = (g.top_of.get(&l.from), g.top_of.get(&l.to)) else { continue };
        if a != b {
            g.uses.entry((a.clone(), b.clone())).or_default().push((l.from.clone(), l.to.clone()));
        }
    }
    Ok(g)
}

impl Graph {
    /// The modules `m` uses, directly.
    fn used_by(&self, m: &str) -> Vec<&str> {
        self.uses.keys().filter(|(a, _)| a == m).map(|(_, b)| b.as_str()).collect()
    }

    /// A group and everything it uses, transitively.
    pub fn closure(&self, start: &BTreeSet<String>) -> BTreeSet<String> {
        let mut out = start.clone();
        let mut todo: Vec<String> = start.iter().cloned().collect();
        while let Some(m) = todo.pop() {
            for u in self.used_by(&m) {
                if out.insert(u.to_string()) {
                    todo.push(u.to_string());
                }
            }
        }
        out
    }

    /// Whether module `from` reaches `to` through uses.
    fn reaches(&self, from: &str, to: &str) -> bool {
        self.closure(&BTreeSet::from([from.to_string()])).contains(to)
    }

    pub fn lines_of(&self, g: &BTreeSet<String>) -> usize {
        g.iter().map(|m| self.lines.get(m).copied().unwrap_or(0)).sum()
    }

    /// Links from the rest into the group (they cross the boundary).
    pub fn crossing(&self, g: &BTreeSet<String>) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = self
            .uses
            .iter()
            .filter(|((a, b), _)| !g.contains(a) && g.contains(b))
            .flat_map(|(_, l)| l.iter().cloned())
            .collect();
        v.sort();
        v.dedup();
        v
    }
}

/// Whether a node is visible outside its crate already.
fn is_pub(n: &Node) -> bool {
    let s = n.signature.trim_start();
    s.starts_with("pub ") || s.starts_with("pub fn") || n.owner.is_some() && n.trait_impl.is_some()
}

/// How a node is visible, as written (`pub(crate)`, `private`).
fn vis_of(n: &Node) -> String {
    let s = n.signature.trim_start();
    match s.strip_prefix("pub(") {
        Some(r) => format!("pub({})", r.split(')').next().unwrap_or("")),
        None if s.starts_with("pub ") => "pub".into(),
        None => "private".into(),
    }
}

/// How often a change touched each module: the share of the crate's last commits that wrote it.
fn history(project: &Project, g: &Graph) -> (usize, Vec<BTreeSet<String>>) {
    let file_top: BTreeMap<&str, &str> =
        g.files.iter().flat_map(|(t, fs)| fs.iter().map(move |f| (f.as_str(), t.as_str()))).collect();
    let dirs: BTreeSet<String> = g
        .files
        .values()
        .flatten()
        .map(|f| {
            if f.starts_with("src/") {
                "src".to_string()
            } else {
                f.split("/src/").next().unwrap_or("").to_string()
            }
        })
        .collect();
    let Ok(out) = std::process::Command::new("git")
        .arg("-C")
        .arg(&project.root)
        .args(["log", "-n", "300", "--format=@", "--name-only", "--relative", "--"])
        .args(&dirs)
        .output()
    else {
        return (0, vec![]);
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut commits: Vec<BTreeSet<String>> = vec![];
    for line in text.lines() {
        if line == "@" {
            commits.push(BTreeSet::new());
        } else if let (Some(c), Some(t)) = (commits.last_mut(), file_top.get(line)) {
            c.insert(t.to_string());
        }
    }
    commits.retain(|c| !c.is_empty());
    (commits.len(), commits)
}

/// One group offered by the plan.
pub struct Group {
    pub modules: BTreeSet<String>,
    pub lines: usize,
    /// Share of the crate's changes that touched it.
    pub touched: f64,
    /// Lines a typical change rebuilds after the split.
    pub rebuild: f64,
}

/// The groups, best first (most lines a typical change no longer rebuilds); the same crate gives the
/// same plan.
pub fn groups(project: &Project, g: &Graph) -> Vec<Group> {
    let (n, commits) = history(project, g);
    let share = |s: &BTreeSet<String>| -> f64 {
        if n == 0 {
            return g.lines_of(s) as f64 / g.total.max(1) as f64;
        }
        commits.iter().filter(|c| c.iter().any(|m| s.contains(m))).count() as f64 / n as f64
    };
    // Each module with what it uses; the root file stays (it holds `main` or the crate's `mod`
    // lines), so one that reaches it cannot go. Then unions of those: two at a time, and all.
    let single: BTreeSet<BTreeSet<String>> = g
        .lines
        .keys()
        .filter(|m| !m.is_empty())
        .map(|m| g.closure(&BTreeSet::from([m.clone()])))
        .filter(|c| !c.contains(""))
        .collect();
    let mut cands: BTreeSet<BTreeSet<String>> = single.clone();
    let v: Vec<&BTreeSet<String>> = single.iter().collect();
    for i in 0..v.len() {
        for j in i + 1..v.len() {
            cands.insert(v[i].union(v[j]).cloned().collect());
        }
    }
    cands.insert(single.iter().flatten().cloned().collect());
    let mut out = vec![];
    for c in cands {
        let lines = g.lines_of(&c);
        if lines * 50 < g.total || lines * 10 > g.total * 9 {
            continue;
        }
        let touched = share(&c);
        // A change to the group rebuilds both crates; one to the rest, only the rest.
        let rebuild = touched * g.total as f64 + (1.0 - touched) * (g.total - lines) as f64;
        out.push(Group { modules: c, lines, touched, rebuild });
    }
    out.sort_by(|a, b| a.rebuild.total_cmp(&b.rebuild).then_with(|| a.modules.cmp(&b.modules)));
    out.truncate(5);
    out
}

/// Why a module cannot go alone: each module it uses that uses it back (through others), with the
/// links that make it, and the smallest move that breaks it.
fn cycles(g: &Graph, m: &str) -> Vec<String> {
    let mut out = vec![];
    for u in g.used_by(m) {
        if u.is_empty() || !g.reaches(u, m) {
            if u.is_empty() {
                let l = &g.uses[&(m.to_string(), String::new())];
                out.push(format!(
                    "uses the crate's root ({} links, e.g. {} -> {}): move {} out of the root file",
                    l.len(),
                    l[0].0,
                    l[0].1,
                    plural(l.iter().map(|x| &x.1).collect::<BTreeSet<_>>().len(), "node")
                ));
            }
            continue;
        }
        let there: BTreeSet<&String> = g.uses[&(m.to_string(), u.to_string())].iter().map(|x| &x.1).collect();
        let back: BTreeSet<&String> = g
            .uses
            .get(&(u.to_string(), m.to_string()))
            .map(|v| v.iter().map(|x| &x.0).collect())
            .unwrap_or_default();
        let e = &g.uses[&(m.to_string(), u.to_string())][0];
        let fix = if !back.is_empty() && back.len() < there.len() {
            format!("move {} of {u} that use {m} into {m} ({})", plural(back.len(), "node"), list(&back))
        } else {
            format!("move the {} of {u} it uses into {m} ({})", plural(there.len(), "node"), list(&there))
        };
        out.push(format!(
            "{m} uses {u} (e.g. {} -> {}) and {u} uses {m}{}: {fix}",
            e.0,
            e.1,
            if back.is_empty() { " through others" } else { "" }
        ));
    }
    out
}

fn plural(n: usize, what: &str) -> String {
    if n == 1 { format!("1 {what}") } else { format!("{n} {what}s") }
}

fn list(v: &BTreeSet<&String>) -> String {
    let mut s: Vec<&str> = v.iter().take(4).map(|x| x.as_str()).collect();
    if v.len() > 4 {
        s.push("...");
    }
    s.join(", ")
}

/// The plan as text.
pub fn plan(project: &Project, db: &Db, krate: &str) -> Result<String> {
    let g = graph(project, db, krate)?;
    let nodes = g.top_of.len();
    let mut out = format!(
        "crate `{}`: {} lines in {} files, {nodes} nodes, {} modules. A change to it rebuilds its checks of all {} lines.\n",
        g.krate,
        g.total,
        g.files.values().map(|v| v.len()).sum::<usize>(),
        g.lines.len(),
        g.total
    );
    let gs = groups(project, &g);
    if gs.is_empty() {
        out.push_str("\nno group can be a crate of its own: each module, with what it uses, reaches the crate's root or holds most of the crate. Below, what keeps the largest modules in.\n");
    } else {
        out.push_str("\nGroups that can be a crate of their own (the rest depends on it; it uses nothing of the rest), best first:\n");
    }
    for (i, grp) in gs.iter().enumerate() {
        let cross = g.crossing(&grp.modules);
        let widen: Vec<String> = cross
            .iter()
            .map(|(_, to)| to)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|id| db.node(id))
            .filter(|n| !is_pub(n))
            .map(|n| format!("{} ({})", n.id, vis_of(n)))
            .collect();
        out.push_str(&format!(
            "\n{}. {} ({} lines, {:.0}% of the crate; {:.0}% of its last changes touched it)\n",
            i + 1,
            grp.modules.iter().cloned().collect::<Vec<_>>().join(", "),
            grp.lines,
            grp.lines as f64 * 100.0 / g.total as f64,
            grp.touched * 100.0
        ));
        out.push_str(&format!("   crossing the boundary: {} links from the rest into it", cross.len()));
        if let Some((a, b)) = cross.first() {
            out.push_str(&format!(" (e.g. {a} -> {b})"));
        }
        out.push('\n');
        if widen.is_empty() {
            out.push_str("   must become public: nothing\n");
        } else {
            out.push_str(&format!(
                "   must become public ({}): {}{}\n",
                widen.len(),
                widen.iter().take(8).cloned().collect::<Vec<_>>().join(", "),
                if widen.len() > 8 { ", ..." } else { "" }
            ));
        }
        out.push_str(&format!(
            "   a typical change rebuilds {:.0} lines instead of {} ({:.0}% less); `== crate_split {} into <name> plan={}` makes it\n",
            grp.rebuild,
            g.total,
            (1.0 - grp.rebuild / g.total as f64) * 100.0,
            g.krate,
            i + 1
        ));
    }
    // The largest modules that cannot go alone, and why.
    let mut big: Vec<(&String, &usize)> =
        g.lines.iter().filter(|(m, l)| !m.is_empty() && **l * 20 >= g.total).collect();
    big.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let mut said = false;
    for (m, l) in big {
        let c = cycles(&g, m);
        if c.is_empty() {
            continue;
        }
        if !said {
            out.push_str("\nCycles that keep the largest modules from going alone:\n");
            said = true;
        }
        out.push_str(&format!("  {m} ({l} lines):\n"));
        for x in c.iter().take(4) {
            out.push_str(&format!("    {x}\n"));
        }
        if c.len() > 4 {
            out.push_str(&format!("    and {} more\n", c.len() - 4));
        }
    }
    out.push_str(&core_text(&g));
    out.push_str("\n(read only; `nodewise help split` says how a split is made and taken back)\n");
    Ok(out)
}

/// The core: the modules most others use (a third of the modules or more). It is the natural lower
/// crate; what it uses outside itself is what keeps it from going, each with its links.
fn core_text(g: &Graph) -> String {
    let mods: Vec<&String> = g.lines.keys().filter(|m| !m.is_empty()).collect();
    let need = (mods.len() / 3).max(3);
    // Used by many, using few (a hub that calls everything is not core).
    let core: BTreeSet<String> = mods
        .iter()
        .filter(|m| {
            let used = g.uses.keys().filter(|(a, b)| b == **m && a != b).count();
            let uses = g.uses.keys().filter(|(a, b)| a == **m && a != b).count();
            used >= need && uses * 3 <= used
        })
        .map(|m| m.to_string())
        .collect();
    if core.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "\nThe core (modules a third of the others use, using few themselves): {} ({} lines). To be a crate below the rest it may use nothing of the rest; today it uses:\n",
        core.iter().cloned().collect::<Vec<_>>().join(", "),
        g.lines_of(&core)
    );
    let mut by: BTreeMap<String, Vec<&(String, String)>> = BTreeMap::new();
    for ((a, b), l) in &g.uses {
        if core.contains(a) && !core.contains(b) {
            by.entry(format!("{a} -> {}", if b.is_empty() { "the crate's root" } else { b }))
                .or_default()
                .extend(l.iter());
        }
    }
    let mut v: Vec<(String, Vec<&(String, String)>)> = by.into_iter().collect();
    v.sort_by(|a, b| a.1.len().cmp(&b.1.len()).then(a.0.cmp(&b.0)));
    for (m, l) in v {
        let to: BTreeSet<&String> = l.iter().map(|x| &x.1).collect();
        out.push_str(&format!(
            "  {m}: {} ({} -> {}{}); move {} into the core, or out of the core what uses it\n",
            plural(l.len(), "link"),
            l[0].0,
            l[0].1,
            if l.len() > 1 { ", ..." } else { "" },
            list(&to)
        ));
    }
    out
}

/// `path` written from `from_dir` (both absolute, made of plain components).
fn relative(from_dir: &std::path::Path, path: &std::path::Path) -> String {
    let a: Vec<_> = from_dir.components().collect();
    let b: Vec<_> = path.components().collect();
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut out: Vec<String> = vec!["..".to_string(); a.len() - common];
    out.extend(b[common..].iter().map(|c| c.as_os_str().to_string_lossy().to_string()));
    out.join("/")
}

/// A path with its `..` and `.` resolved (no file system access).
fn clean(p: &std::path::Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `crate::m` (and longer paths from it) written `to::m`, where `m` is one of `mods`.
fn rewrite_paths(src: &str, from: &str, to: &str, mods: &BTreeSet<String>) -> String {
    let mut out = String::with_capacity(src.len());
    let b = src.as_bytes();
    let mut i = 0;
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    while i < src.len() {
        let at = src[i..].starts_with(from)
            && (i == 0 || !ident(b[i - 1]))
            && src[i + from.len()..].starts_with("::");
        if at {
            let rest = &src[i + from.len() + 2..];
            let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            if mods.contains(&name) {
                out.push_str(to);
                out.push_str("::");
                out.push_str(&name);
                i += from.len() + 2 + name.len();
                continue;
            }
        }
        let ch = src[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// `include_str!("...")` and the like in a file that moves: their paths written from its new folder.
fn move_includes(src: &str, old_dir: &std::path::Path, new_dir: &std::path::Path) -> String {
    let mut out = src.to_string();
    for mac in ["include_str!(\"", "include_bytes!(\"", "include!(\""] {
        let mut from = 0;
        while let Some(p) = out[from..].find(mac).map(|p| from + p + mac.len()) {
            let Some(e) = out[p..].find('"').map(|e| p + e) else { break };
            let path = out[p..e].to_string();
            if path.starts_with('/') || path.contains("env!") {
                from = e;
                continue;
            }
            let target = clean(&old_dir.join(&path));
            let new = relative(new_dir, &target);
            out.replace_range(p..e, &new);
            from = p + new.len();
        }
    }
    out
}

/// The `mod m;` declaration of a top-level module in the root file: its range with the doc lines
/// and attributes above it, and whether it was `pub`.
fn mod_decl(root: &str, m: &str) -> Option<(usize, usize, String)> {
    let mut start = 0;
    for line in root.split_inclusive('\n') {
        let t = line.trim();
        let vis = ["pub mod ", "pub(crate) mod ", "mod "].into_iter().find(|v| t.starts_with(v));
        if let Some(v) = vis
            && t[v.len()..].trim_end_matches(';').trim() == m
            && t.ends_with(';')
        {
            // Doc lines and attributes right above it go with it.
            let mut s = start;
            let before: Vec<&str> = root[..start].split_inclusive('\n').collect();
            for l in before.iter().rev() {
                let lt = l.trim();
                if lt.starts_with("///") || lt.starts_with("#[") {
                    s -= l.len();
                } else {
                    break;
                }
            }
            return Some((s, start + line.len(), v.trim_end_matches("mod ").trim().to_string()));
        }
        start += line.len();
    }
    None
}

/// `== crate_split <crate> into <new-crate> <modules...>` (or `plan=<n>`): the modules become a
/// crate of their own that the crate depends on. Refused, naming the cycle, when the two would
/// depend on each other. All in one change: `nodewise undo` takes it back.
pub fn crate_split(
    project: &Project,
    db: &Db,
    krate: &str,
    new: &str,
    what: &[String],
    plan_no: Option<usize>,
) -> Result<crate::edit::Change> {
    let g = graph(project, db, krate)?;
    let k = g.krate.clone();
    let lib = new.replace('-', "_");
    let group: BTreeSet<String> = match plan_no {
        Some(n) => {
            let gs = groups(project, &g);
            let Some(grp) = gs.get(n.wrapping_sub(1)) else {
                bail!("the plan has {} groups (`nodewise crate split {krate} --plan`)", gs.len())
            };
            grp.modules.clone()
        }
        None => {
            let mut s = BTreeSet::new();
            for w in what {
                let m = w.strip_prefix(&format!("{k}::")).unwrap_or(w).to_string();
                if !g.lines.contains_key(&m) || m.is_empty() {
                    if db.node(w).is_some() || db.resolve(w).is_ok() {
                        bail!(
                            "`{w}` is a node: a split takes modules; `nodewise.node_move` it into a module of its own first, then name that module"
                        );
                    }
                    bail!(
                        "no top-level module `{m}` in {k} (modules: {})",
                        g.lines.keys().filter(|x| !x.is_empty()).cloned().collect::<Vec<_>>().join(", ")
                    );
                }
                s.insert(m);
            }
            s
        }
    };
    if group.is_empty() {
        bail!("name the modules to split off, or `plan=<n>` (`nodewise crate split {krate} --plan`)");
    }
    // The new crate may use nothing that stays: else the two would depend on each other.
    let c = g.closure(&group);
    let outside: Vec<&String> = c.difference(&group).collect();
    if !outside.is_empty() {
        let mut why = vec![];
        for m in outside.iter().take(4) {
            let link =
                group.iter().find_map(|a| g.uses.get(&(a.clone(), (*m).clone())).map(|l| l[0].clone()));
            let m_name = if m.is_empty() { "the crate's root".to_string() } else { (*m).clone() };
            match link {
                Some((a, b)) => why.push(format!("{a} uses {b} ({m_name} stays in {k})")),
                None => why.push(format!("it reaches {m_name} through others")),
            }
        }
        bail!(
            "refused: {k} and {new} would depend on each other: {}. Name {} too, or move what is used into the group first (`nodewise crate split {krate} --plan` shows the smallest moves)",
            why.join("; "),
            outside
                .iter()
                .map(|m| if m.is_empty() { "the root".to_string() } else { (*m).clone() })
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    // Where things are.
    let any = g.files.values().flatten().next().cloned().unwrap_or_default();
    // A package at the project's root has its files in `src/`.
    let crate_dir = std::path::PathBuf::from(if any.starts_with("src/") {
        ""
    } else {
        any.split("/src/").next().unwrap_or("")
    });
    let abs_crate = project.root.join(&crate_dir);
    let new_dir_rel =
        crate_dir.parent().map(|p| p.join(new)).unwrap_or_else(|| std::path::PathBuf::from(new));
    let abs_new = project.root.join(&new_dir_rel);
    if abs_new.exists() {
        bail!("{} exists already", new_dir_rel.display());
    }
    let root_rel = g
        .files
        .get("")
        .and_then(|v| v.iter().find(|f| f.ends_with("src/main.rs") || f.ends_with("src/lib.rs")))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no root file (src/main.rs or src/lib.rs) of {k}"))?;
    let mut files: Vec<String> = vec![];
    let mut widened: Vec<String> = vec![];
    // What the rest uses of the group and is not public: widened where it is written.
    let cross = g.crossing(&group);
    let mut widen_at: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    let mut targets: BTreeSet<String> = cross.iter().map(|(_, to)| to.clone()).collect();
    // A type the signature of one of them names is needed across the boundary too.
    for _ in 0..3 {
        let sigs: String = targets
            .iter()
            .filter_map(|id| db.node(id))
            .map(|n| n.signature.clone())
            .collect::<Vec<_>>()
            .join(" ");
        let words: BTreeSet<&str> = sigs.split(|c: char| !c.is_alphanumeric() && c != '_').collect();
        for n in db.nodes.iter().filter(|n| {
            matches!(n.kind, nodewise_core::db::Kind::Type)
                && g.top_of.get(&n.id).is_some_and(|m| group.contains(m))
        }) {
            if words.contains(n.name.as_str()) {
                targets.insert(n.id.clone());
            }
        }
    }
    for id in &targets {
        let Some(n) = db.node(id) else { continue };
        let sig = n.signature.trim_start();
        if let Some(rest) = sig.strip_prefix("pub(") {
            let vis = format!("pub({}", rest.split(')').next().unwrap_or(""));
            widen_at.entry(n.file.clone()).or_default().push((n.span.start_byte, format!("{vis})")));
            widened.push(format!("{} ({vis}) -> pub)", n.id));
        }
    }
    let moved: Vec<String> = group.iter().flat_map(|m| g.files.get(m).cloned().unwrap_or_default()).collect();
    let rest_text: String = g
        .files
        .iter()
        .filter(|(m, _)| !group.contains(*m))
        .flat_map(|(_, v)| v.iter())
        .filter_map(|f| std::fs::read_to_string(project.root.join(f)).ok())
        .collect::<Vec<_>>()
        .join("\n");
    // The files move, written from their new place.
    let mut moved_text = String::new();
    for f in &moved {
        let mut src = std::fs::read_to_string(project.root.join(f))?;
        if let Some(w) = widen_at.get(f) {
            let mut w = w.clone();
            w.sort_by(|a, b| b.0.cmp(&a.0));
            for (at, vis) in w {
                if let Some(p) = src[at..].find(&vis).map(|p| at + p)
                    && p < at + 400
                {
                    src.replace_range(p..p + vis.len(), "pub");
                }
            }
        }
        // Fields and inner modules the rest names, written `pub(crate)`: public.
        let mut lines: Vec<String> = src.lines().map(str::to_string).collect();
        for l in lines.iter_mut() {
            let t = l.trim_start();
            if let Some(after) = t.strip_prefix("pub(crate) ") {
                let name: String = after
                    .trim_start_matches("mod ")
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                let field = after.contains(':')
                    && !after.starts_with("fn ")
                    && !after.starts_with("struct ")
                    && !after.starts_with("enum ")
                    && !after.starts_with("mod ");
                let used = (field && rest_text.contains(&format!(".{name}")))
                    || (after.starts_with("mod ") && rest_text.contains(&format!("::{name}::")));
                if used && !name.is_empty() {
                    *l = l.replacen("pub(crate) ", "pub ", 1);
                    widened.push(format!("{f}: `{name}` (pub(crate) -> pub)"));
                }
            }
        }
        let mut src2 = lines.join("\n");
        if src.ends_with('\n') {
            src2.push('\n');
        }
        let rel_in_src =
            f.strip_prefix("src/").or_else(|| f.split_once("/src/").map(|(_, r)| r)).unwrap_or(f);
        let to_rel = new_dir_rel.join("src").join(rel_in_src);
        let old_abs_dir = project.root.join(f).parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let new_abs_dir = project.root.join(&to_rel).parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let src3 = move_includes(&src2, &old_abs_dir, &new_abs_dir);
        moved_text.push_str(&src3);
        crate::journal::create_dir_all(&new_abs_dir)?;
        crate::journal::write(project.root.join(&to_rel), &src3)?;
        crate::journal::remove(&project.root.join(f))?;
        files.push(to_rel.to_string_lossy().to_string());
        files.push(f.clone());
    }
    // Folders left empty go.
    for m in &group {
        let d = abs_crate.join("src").join(m);
        if d.is_dir() && std::fs::read_dir(&d).map(|mut r| r.next().is_none()).unwrap_or(false) {
            crate::journal::remove_dir(&d)?;
        }
    }
    // The root: each `mod m;` becomes a `use` of the new crate's module; the new crate's root has
    // the `mod` lines (public), with their doc lines.
    let mut root = std::fs::read_to_string(project.root.join(&root_rel))?;
    let mut lib_rs = format!(
        "//! Split from `{k}` by nodewise: {}.\n\n",
        group.iter().cloned().collect::<Vec<_>>().join(", ")
    );
    for line in root.lines().filter(|l| l.trim_start().starts_with("#![")) {
        lib_rs.push_str(line);
        lib_rs.push('\n');
    }
    for m in &group {
        let Some((s, e, vis)) = mod_decl(&root, m) else { bail!("no `mod {m};` in {root_rel}") };
        let decl = root[s..e].to_string();
        let docs: String = decl
            .lines()
            .filter(|l| {
                !l.trim_start().starts_with("pub mod ")
                    && !l.trim_start().starts_with("mod ")
                    && !l.trim_start().starts_with("pub(crate) mod ")
            })
            .map(|l| format!("{}\n", l.trim_start()))
            .collect();
        lib_rs.push_str(&format!("{docs}pub mod {m};\n"));
        let keep_vis = if vis == "pub" { "pub " } else { "" };
        // Kept only where something still names it through the root: a bare `m::` there,
        // `super::m` below it, a grouped `crate::{...}`, or a public module of the crate.
        let without = format!("{}{}", &root[..s], &root[e..]);
        let bare = without.match_indices(&format!("{m}::")).any(|(i, _)| {
            !without[..i].ends_with("::")
                && !without[..i].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_')
        });
        let grouped = rest_text.match_indices("crate::{").any(|(i, _)| {
            let inner = &rest_text[i + 8..];
            let inner = &inner[..inner.find(';').unwrap_or(inner.len())];
            inner.split(|c: char| !c.is_alphanumeric() && c != '_').any(|w| w == m.as_str())
        });
        let needed = vis == "pub" || bare || grouped || rest_text.contains(&format!("super::{m}"));
        root.replace_range(
            s..e,
            &if needed { format!("{keep_vis}use {lib}::{m};\n") } else { String::new() },
        );
    }
    crate::journal::write(abs_new.join("src/lib.rs"), &lib_rs)?;
    files.push(new_dir_rel.join("src/lib.rs").to_string_lossy().to_string());
    // Paths in the rest: `crate::m::...` names the new crate.
    let rest_files: Vec<String> =
        g.files.iter().filter(|(m, _)| !group.contains(*m)).flat_map(|(_, v)| v.iter().cloned()).collect();
    for f in &rest_files {
        let src = if *f == root_rel { root.clone() } else { std::fs::read_to_string(project.root.join(f))? };
        let new_src = rewrite_paths(&src, "crate", &lib, &group);
        if new_src != std::fs::read_to_string(project.root.join(f)).unwrap_or_default() {
            crate::journal::write(project.root.join(f), &new_src)?;
            if !files.contains(f) {
                files.push(f.clone());
            }
        }
    }
    // Other crates that named these modules through the crate: the new crate's name.
    for fi in db.files.iter().filter(|fi| fi.krate != k && fi.path.ends_with(".rs")) {
        let src = std::fs::read_to_string(project.root.join(&fi.path)).unwrap_or_default();
        let new_src = rewrite_paths(&src, &k, &lib, &group);
        if new_src != src {
            crate::journal::write(project.root.join(&fi.path), &new_src)?;
            files.push(fi.path.clone());
            // Its manifest gets the dependency.
            let their_dir = std::path::PathBuf::from(fi.path.split("/src/").next().unwrap_or(""));
            add_dep(
                &project.root.join(&their_dir).join("Cargo.toml"),
                new,
                &relative(&project.root.join(&their_dir), &abs_new),
            )?;
        }
    }
    // Manifests: the new crate's (with the dependencies its code names), the crate's dependency on
    // it, the workspace's member.
    let manifest = std::fs::read_to_string(abs_crate.join("Cargo.toml"))?;
    let doc: toml_edit::DocumentMut = manifest.parse()?;
    let mut out = toml_edit::DocumentMut::new();
    let mut pkg = toml_edit::Table::new();
    pkg.insert("name", toml_edit::value(new));
    pkg.insert(
        "description",
        toml_edit::value(format!(
            "Split from {k}: {}.",
            group.iter().cloned().collect::<Vec<_>>().join(", ")
        )),
    );
    if let Some(p) = doc.get("package").and_then(|p| p.as_table()) {
        for (key, v) in p.iter() {
            if !matches!(key, "name" | "description" | "default-run" | "build" | "autobins") {
                pkg.insert(key, v.clone());
            }
        }
    }
    out.insert("package", toml_edit::Item::Table(pkg));
    for section in ["dependencies", "dev-dependencies"] {
        let Some(t) = doc.get(section).and_then(|d| d.as_table()) else { continue };
        let mut nt = toml_edit::Table::new();
        for (key, v) in t.iter() {
            let ident = key.replace('-', "_");
            let named = [
                format!("{ident}::"),
                format!("use {ident}"),
                format!("{ident}!"),
                format!("extern crate {ident}"),
            ]
            .iter()
            .any(|p| moved_text.contains(p.as_str()));
            if named {
                nt.insert(key, v.clone());
            }
        }
        if !nt.is_empty() {
            out.insert(section, toml_edit::Item::Table(nt));
        }
    }
    crate::journal::write(abs_new.join("Cargo.toml"), out.to_string())?;
    files.push(new_dir_rel.join("Cargo.toml").to_string_lossy().to_string());
    add_dep(&abs_crate.join("Cargo.toml"), new, &relative(&abs_crate, &abs_new))?;
    files.push(crate_dir.join("Cargo.toml").to_string_lossy().to_string());
    let ws = project.root.join("Cargo.toml");
    if let Ok(t) = std::fs::read_to_string(&ws)
        && let Ok(mut w) = t.parse::<toml_edit::DocumentMut>()
        && let Some(members) =
            w.get_mut("workspace").and_then(|x| x.get_mut("members")).and_then(|m| m.as_array_mut())
    {
        let me = new_dir_rel.to_string_lossy().to_string();
        let globbed = members
            .iter()
            .filter_map(|v| v.as_str())
            .any(|m| m.ends_with("/*") && me.starts_with(m.trim_end_matches('*')));
        if !globbed && !members.iter().any(|v| v.as_str() == Some(me.as_str())) {
            members.push(me);
            crate::journal::write(&ws, w.to_string())?;
            files.push("Cargo.toml".into());
        }
    }
    // Contracts kept beside the code follow their nodes' new ids.
    if crate::store::sidecar(project) {
        for n in
            db.nodes.iter().filter(|n| n.krate == k && g.top_of.get(&n.id).is_some_and(|m| group.contains(m)))
        {
            let new_id = format!("{lib}{}", &n.id[k.len()..]);
            crate::store::rekey(project, &n.id, &new_id)?;
        }
    }
    let lines = g.lines_of(&group);
    let mut note = format!(
        "crate {new} made of {} ({lines} lines, {} files moved); {k} depends on it",
        group.iter().cloned().collect::<Vec<_>>().join(", "),
        moved.len()
    );
    if widened.is_empty() {
        note.push_str("; nothing had to become public");
    } else {
        note.push_str(&format!("; made public for {k} ({}): {}", widened.len(), widened.join(", ")));
    }
    files.sort();
    files.dedup();
    Ok(crate::edit::Change { op: "crate_split".into(), node: k, files, note })
}

/// A path dependency in a manifest (kept when it is there).
fn add_dep(manifest: &std::path::Path, name: &str, path: &str) -> Result<()> {
    let text = std::fs::read_to_string(manifest)?;
    let mut doc: toml_edit::DocumentMut = text.parse()?;
    if doc.get("dependencies").is_none() {
        doc.insert("dependencies", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let deps = doc["dependencies"]
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("[dependencies] of {} is not a table", manifest.display()))?;
    if deps.contains_key(name) {
        return Ok(());
    }
    let mut t = toml_edit::InlineTable::new();
    t.insert("path", path.into());
    deps.insert(name, toml_edit::value(t));
    crate::journal::write(manifest, doc.to_string())
}
