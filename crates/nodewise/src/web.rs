//! `nodewise web`: the viewer's server (crate `nodewise-view`), given what it reads of a project through
//! nodewise's own functions. Read only: the index is taken as nodewise last stored it (`.nodewise/db.bin`, or
//! `.nodewise/js-index.json` for mods), never rebuilt here, so the viewer starts no language server and
//! writes nothing in a project.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};

use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Node};

pub struct NodewiseSource;

/// The index as nodewise last stored it, and when.
fn stored(p: &Project) -> Result<(Db, u64)> {
    let (path, js) = if crate::ecma::is_js(p) {
        (p.state_dir().join("js-index.json"), true)
    } else {
        (crate::index::db_path(p), false)
    };
    let when = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if !path.is_file() {
        anyhow::bail!("nodewise has no index here yet: any nodewise command in the project makes one");
    }
    let _ = js;
    // As the files are now, writing nothing and starting no server.
    let db = crate::index::open_read(p).context("reading nodewise's index")?;
    Ok((db, when))
}

fn module_key(n: &Node) -> String {
    if n.module.is_empty() { n.krate.clone() } else { format!("{}::{}", n.krate, n.module) }
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).to_string_lossy().to_string()
}

/// A component's pictures (Rust), or a mod's (mods: `.nodewise/pictures/<mod>.png`).
fn pictures(p: &Project, db: &Db, n: &Node) -> Vec<String> {
    let mut out = vec![];
    if db.js {
        return out;
    }
    if n.kind == Kind::Component {
        let dir = crate::uicheck::picture_dir(&p.root.join(&p.rules.ui.pictures), n);
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut v: Vec<String> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|x| x.extension().is_some_and(|e| e == "png"))
                .map(|x| rel(&p.root, &x))
                .collect();
            v.sort();
            out = v;
        }
    }
    out
}

fn mod_picture(p: &Project, name: &str) -> Option<String> {
    let f = p.state_dir().join("pictures").join(format!("{name}.png"));
    f.is_file().then(|| rel(&p.root, &f))
}

/// Who uses what (the index's links, plus format captures), the entry points, and what nothing
/// reaches from them, as `nodewise unused` finds them.
fn reach(root: &Path, db: &Db) -> (BTreeSet<String>, BTreeSet<String>, BTreeSet<String>) {
    let roots = crate::query::roots(root, db);
    let (users, unsure) = crate::query::users(root, db);
    let mut uses: HashMap<&str, Vec<&str>> = HashMap::new();
    for (to, froms) in &users {
        for f in froms {
            uses.entry(f.as_str()).or_default().push(to.as_str());
        }
    }
    let mut live: BTreeSet<&str> = roots.iter().map(String::as_str).collect();
    let mut todo: Vec<&str> = live.iter().copied().collect();
    while let Some(id) = todo.pop() {
        for to in uses.get(id).cloned().unwrap_or_default() {
            if live.insert(to) {
                todo.push(to);
            }
        }
    }
    let dead = db
        .nodes
        .iter()
        .filter(|n| {
            !live.contains(n.id.as_str())
                && !matches!(n.kind, Kind::Test | Kind::Manifest | Kind::BuildScript)
        })
        .map(|n| n.id.clone())
        .collect();
    (roots, dead, unsure)
}

/// The files of the project nodewise does not keep as nodes (a short list).
fn outside(p: &Project, db: &Db) -> (usize, Vec<String>) {
    let kept: BTreeSet<&str> =
        db.files.iter().map(|f| f.path.as_str()).chain(db.nodes.iter().map(|n| n.file.as_str())).collect();
    let mut out = vec![];
    let walker = walkdir::WalkDir::new(&p.root).into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !(e.depth() > 0 && (n.starts_with('.') || n == "target" || n == "node_modules"))
    });
    for e in walker.flatten().filter(|e| e.file_type().is_file()) {
        let r = rel(&p.root, e.path());
        if !kept.contains(r.as_str()) && !r.ends_with(".png") {
            out.push(r);
        }
    }
    out.sort();
    let n = out.len();
    out.truncate(60);
    (n, out)
}

impl nodewise_view::server::Source for NodewiseSource {
    fn model(&self, root: &Path) -> Result<Value> {
        let p = Project::open(root)?;
        let (db, when) = stored(&p)?;
        let (roots, dead, unsure) = reach(&p.root, &db);
        let records = crate::check::load_records(&p);
        // Rule breaches: the checks that failed at each node's last run.
        let failing: BTreeMap<String, Vec<String>> = records
            .iter()
            .filter_map(|(id, r)| {
                let bad: Vec<String> = r
                    .results
                    .iter()
                    .filter(|x| x.status != crate::check::Status::Passed)
                    .map(|x| {
                        format!(
                            "{}: {}",
                            x.check,
                            x.message.as_deref().unwrap_or("").lines().next().unwrap_or("")
                        )
                    })
                    .collect();
                (!bad.is_empty()).then(|| (id.clone(), bad))
            })
            .collect();
        let mut modules: BTreeMap<String, (String, BTreeSet<String>, usize, usize, usize)> = BTreeMap::new();
        let mut nodes = vec![];
        for n in db.nodes.iter() {
            let key = module_key(n);
            let m = modules.entry(key.clone()).or_insert_with(|| (n.krate.clone(), BTreeSet::new(), 0, 0, 0));
            m.1.insert(n.file.clone());
            let lines = n.span.end_line.saturating_sub(n.span.start_line) + 1;
            if !matches!(n.kind, Kind::Manifest | Kind::BuildScript) {
                m.2 += lines;
                m.3 += 1;
            }
            if roots.contains(&n.id) && n.kind != Kind::Test {
                m.4 += 1;
            }
            let mut notes: Vec<String> = vec![];
            if let Some(e) = n.contract.as_ref().and_then(|c| c.error.as_ref()) {
                notes.push(format!("contract does not parse: {e}"));
            }
            nodes.push(json!({
                "id": n.id, "name": n.name, "kind": n.kind.as_str(), "module": key, "crate": n.krate, "file": n.file,
                "lines": [n.span.start_line, n.span.end_line], "owner": n.owner, "public": n.public, "signature": n.signature,
                "root": roots.contains(&n.id), "unused": dead.contains(&n.id), "unsure": unsure.contains(&n.id),
                "contract": n.contract.is_some(), "failing": failing.get(&n.id), "notes": notes,
                "placements": db.placements.get(&n.id).filter(|v| v.len() > 1).map(|v| v.iter().map(|(f, _)| f.clone()).collect::<Vec<_>>()),
                "pictures": pictures(&p, &db, n),
            }));
        }
        let links: Vec<Value> = db
            .links
            .iter()
            .filter(|l| l.from != l.to)
            .map(|l| json!({"from": l.from, "to": l.to, "kind": if l.kind == nodewise_core::db::LinkKind::Calls { "calls" } else { "uses" }}))
            .chain(db.unknown_links.iter().map(|l| json!({"from": l.from, "to": l.to, "kind": "calls", "unknown": true})))
            .collect();
        let crates: BTreeSet<&str> = modules.values().map(|m| m.0.as_str()).collect();
        let containers: Vec<Value> = crates
            .iter()
            .map(|c| json!({"id": c, "kind": if db.js { "mod" } else { "crate" }, "picture": if db.js { mod_picture(&p, c) } else { None }}))
            .collect();
        let (n_out, out) = outside(&p, &db);
        Ok(json!({
            "root": p.root, "name": p.root.file_name().map(|n| n.to_string_lossy().to_string()),
            "kind": if db.js { "js" } else { "rust" }, "indexed": when, "links_note": db.links_note,
            "links_from": if db.js { "typescript" } else if db.scip_ran && db.scip_stale.is_empty() { "rust-analyzer" } else if db.scip_ran { "partly" } else { "names" },
            "links_stale": db.scip_stale.len(),
            "precise": if db.js { "exact links from the TypeScript server; calls on a receiver nothing resolved are unknown" } else if db.scip_ran { "rust-analyzer's links (files changed since it read them: links from names)" } else { "links from names only (rust-analyzer has not run)" },
            "containers": containers,
            "modules": modules.iter().map(|(k, m)| json!({"id": k, "crate": m.0, "files": m.1, "lines": m.2, "nodes": m.3, "roots": m.4})).collect::<Vec<_>>(),
            "nodes": nodes, "links": links,
            "orphans": db.orphans.iter().map(|(n, f, l)| format!("{f}:{l}: contract `{n}` belongs to no node")).collect::<Vec<_>>(),
            "outside": {"count": n_out, "files": out},
        }))
    }

    fn node(&self, root: &Path, id: &str) -> Result<Value> {
        let p = Project::open(root)?;
        let (db, _) = stored(&p)?;
        let n = db.node(id).ok_or_else(|| anyhow!("no node `{id}` in the stored index"))?;
        let mut v = crate::showing::node_view(&p, &db, n, true)?;
        let contract = n.contract.as_ref().map(|c| c.text.clone()).or_else(|| {
            crate::store::sidecar(&p)
                .then(|| crate::store::load(&p))
                .and_then(|s| serde_json::to_value(&s).ok())
                .and_then(|s| s["entries"][id]["text"].as_str().map(String::from))
        });
        v["contract_text"] = json!(contract);
        v["pictures"] = json!(pictures(&p, &db, n));
        if db.js {
            v["unknown_callers"] =
                json!(db.unknown_links.iter().filter(|l| l.to == id).map(|l| &l.from).collect::<Vec<_>>());
        }
        Ok(v)
    }

    fn picture_dirs(&self, root: &Path) -> Vec<PathBuf> {
        let Ok(p) = Project::open(root) else { return vec![] };
        vec![p.root.join(&p.rules.ui.pictures), p.state_dir().join("pictures")]
    }
}

/// `nodewise web`: serves until stopped.
pub fn run(host: Option<&str>, port: u16, projects: Vec<PathBuf>) -> Result<()> {
    let host: std::net::IpAddr = match host {
        Some(h) => {
            h.parse().map_err(|_| anyhow!("`--host {h}`: give an IP address (127.0.0.1 is the default)"))?
        }
        None => std::net::Ipv4Addr::LOCALHOST.into(),
    };
    let spaces = nodewise_core::config::Web::machine().spaces;
    let opts = nodewise_view::server::Options { host, port, projects, spaces };
    nodewise_view::server::serve(opts, Box::new(NodewiseSource), |addr| {
        println!("nodewise web: http://{addr}/  (read only; Ctrl-C stops it)");
        if !addr.ip().is_loopback() {
            println!(
                "note: listening on {} — anyone who can reach this address can read the projects' code",
                addr.ip()
            );
        }
    })
}
