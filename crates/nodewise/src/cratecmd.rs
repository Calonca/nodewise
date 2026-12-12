//! `nodewise.crate_add` and `nodewise.crate_dep`: the Cargo workspace through commands. A new crate gets its
//! own `Cargo.toml` and root file and is added to the workspace's members (the workspace is made
//! when there is none), so a project can start from an empty folder.

use anyhow::{Context, Result, bail};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, value};

use crate::edit::Change;
use nodewise_core::config::Project;

fn read_doc(path: &std::path::Path) -> Result<DocumentMut> {
    std::fs::read_to_string(path)?
        .parse::<DocumentMut>()
        .with_context(|| format!("reading {}", path.display()))
}

/// The workspace's `Cargo.toml`, made when there is none.
fn workspace(project: &Project) -> Result<(std::path::PathBuf, DocumentMut, bool)> {
    let path = project.root.join("Cargo.toml");
    if !path.is_file() {
        let doc: DocumentMut = "[workspace]\nresolver = \"3\"\nmembers = []\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n".parse()?;
        return Ok((path, doc, true));
    }
    let doc = read_doc(&path)?;
    if doc.get("workspace").is_none() {
        bail!("{} is a package, not a workspace: nodewise adds crates to a workspace", path.display());
    }
    Ok((path, doc, false))
}

/// One dependency: a crate of the workspace (`calc-core`), or `name@version` from the registry,
/// with `+feature` parts and `-default` to turn default features off (`nsh-core@0.8.1-default`).
/// A crate of the workspace by its name in code (`calc_app`) or its package's (`calc-app`): its
/// folder and package name.
fn workspace_crate(project: &Project, name: &str) -> Option<(String, String)> {
    let code = name.replace('-', "_");
    if let Some((_, c)) =
        crate::modules::crates(project).into_iter().find(|(n, c)| *n == code || c.package == name)
    {
        return Some((c.dir.trim_end_matches('/').to_string(), c.package));
    }
    let dir = format!("crates/{name}");
    project.root.join(&dir).join("Cargo.toml").is_file().then(|| (dir, name.to_string()))
}

fn dependency(project: &Project, spec: &str, from_dir: &str) -> Result<(String, Item)> {
    let (rest, no_default) = match spec.strip_suffix("-default") {
        Some(r) => (r, true),
        None => (spec, false),
    };
    let mut parts = rest.split('+');
    let head = parts.next().unwrap_or_default();
    let features: Vec<&str> = parts.collect();
    let mut t = InlineTable::new();
    let name = match head.split_once('@') {
        Some((name, version)) => {
            t.insert("version", version.into());
            name.to_string()
        }
        None => {
            let Some((dir, package)) = workspace_crate(project, head) else {
                bail!(
                    "`{head}` is not a crate of the workspace (no crates/{head}/Cargo.toml); a registry crate is `name@version`"
                );
            };
            let up = "../".repeat(from_dir.split('/').count());
            t.insert("path", format!("{up}{dir}").into());
            package
        }
    };
    if no_default {
        t.insert("default-features", false.into());
    }
    if !features.is_empty() {
        let mut a = Array::new();
        for f in features {
            a.push(f);
        }
        t.insert("features", toml_edit::Value::Array(a));
    }
    Ok((name, value(t)))
}

/// `nodewise.crate_add(name, {bin, deps, doc})`.
pub fn add(project: &Project, name: &str, bin: bool, deps: &[String], doc: Option<&str>) -> Result<Change> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("`{name}` cannot be a crate name");
    }
    let dir = format!("crates/{name}");
    if project.root.join(&dir).exists() {
        bail!("{dir} exists already");
    }
    let (ws_path, mut ws, new_ws) = workspace(project)?;
    let mut pkg = DocumentMut::new();
    let mut package = Table::new();
    package.insert("name", value(name));
    for k in ["version", "edition", "publish"] {
        let mut t = InlineTable::new();
        t.insert("workspace", true.into());
        package.insert(k, value(t));
    }
    pkg.insert("package", Item::Table(package));
    let mut dtable = Table::new();
    for d in deps {
        let (n, item) = dependency(project, d, &dir)?;
        dtable.insert(&n, item);
    }
    pkg.insert("dependencies", Item::Table(dtable));
    let root_file = if bin { "src/main.rs" } else { "src/lib.rs" };
    let doc_lines: String = doc
        .unwrap_or(if bin { "The program." } else { "The library." })
        .lines()
        .map(|l| format!("//! {l}\n"))
        .collect();
    let root_text = if bin {
        // `main` gets its contract and body like any node: `nodewise.contract_set("main", ...)`, `nodewise.body_set("main", ...)`.
        format!("{doc_lines}\nfn main() {{}}\n")
    } else {
        doc_lines
    };
    // Members, kept in order.
    let members = ws["workspace"]["members"].or_insert(value(Array::new()));
    let arr = members.as_array_mut().context("workspace.members is not a list")?;
    if !arr.iter().any(|m| m.as_str() == Some(&dir)) {
        arr.push(dir.as_str());
    }
    crate::journal::create_dir_all(project.root.join(&dir).join("src"))?;
    crate::journal::write(project.root.join(&dir).join("Cargo.toml"), pkg.to_string())?;
    crate::journal::write(project.root.join(&dir).join(root_file), root_text)?;
    crate::journal::write(&ws_path, ws.to_string())?;
    let mut files = vec![format!("{dir}/Cargo.toml"), format!("{dir}/{root_file}"), "Cargo.toml".into()];
    if new_ws {
        files.push("(the workspace was made)".into());
    }
    let code = name.replace('-', "_");
    let note = format!(
        "crate {name} added ({}), in the workspace's members{}. Add nodes, and modules with them: `nodewise.node_add(\"{code}::<module>\", code)`",
        if bin { "a program" } else { "a library" },
        if deps.is_empty() { String::new() } else { format!(", depending on {}", deps.join(", ")) }
    );
    Ok(Change { op: "crate_add".into(), node: String::new(), files, note })
}

/// `nodewise.crate_dep(crate, spec)`: one more dependency of a crate of the workspace.
pub fn dep(project: &Project, krate: &str, spec: &str) -> Result<Change> {
    let Some((dir, _)) = workspace_crate(project, krate) else {
        bail!("no crate {krate} in the workspace (no crates/{krate}/Cargo.toml)")
    };
    let path = project.root.join(&dir).join("Cargo.toml");
    let mut doc = read_doc(&path)?;
    let (name, item) = dependency(project, spec, &dir)?;
    doc["dependencies"].or_insert(Item::Table(Table::new()))[&name] = item;
    crate::journal::write(&path, doc.to_string())?;
    Ok(Change {
        op: "crate_dep".into(),
        node: String::new(),
        files: vec![format!("{dir}/Cargo.toml")],
        note: format!("{krate} depends on {name} now"),
    })
}

/// `nodewise.crate_dep_remove(crate, name)`: a dependency taken out of a crate (from every table it is
/// in: plain, dev, build, and per target). Refused while the crate's code still names it.
pub fn dep_remove(project: &Project, krate: &str, name: &str) -> Result<Change> {
    let Some((dir, _)) = workspace_crate(project, krate) else {
        bail!("no crate {krate} in the workspace (no crates/{krate}/Cargo.toml)")
    };
    let path = project.root.join(&dir).join("Cargo.toml");
    let mut doc = read_doc(&path)?;
    let keys = [name.to_string(), name.replace('_', "-"), name.replace('-', "_")];
    let code = name.replace('-', "_");
    // The crate's code still using it: `code::` or `use code` in its files.
    let mut users = vec![];
    let mut stack = vec![project.root.join(&dir).join("src")];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs")
                && std::fs::read_to_string(&p)
                    .is_ok_and(|t| t.contains(&format!("{code}::")) || t.contains(&format!("use {code}")))
            {
                users.push(p.strip_prefix(&project.root).unwrap_or(&p).display().to_string());
            }
        }
    }
    if !users.is_empty() {
        bail!("{krate}'s code still uses {code} ({}): take those uses out first", users.join(", "));
    }
    let mut removed = 0;
    let mut drop_from = |t: &mut dyn toml_edit::TableLike| {
        for k in &keys {
            if t.remove(k).is_some() {
                removed += 1;
            }
        }
    };
    for table in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(t) = doc.get_mut(table).and_then(|t| t.as_table_like_mut()) {
            drop_from(t);
        }
    }
    if let Some(targets) = doc.get_mut("target").and_then(|t| t.as_table_like_mut()) {
        for (_, cfg) in targets.iter_mut() {
            for table in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(t) = cfg.get_mut(table).and_then(|t| t.as_table_like_mut()) {
                    drop_from(t);
                }
            }
        }
    }
    if removed == 0 {
        bail!("{krate} has no dependency {name}");
    }
    // Features that turned it on (`dep:name`) lose it.
    if let Some(features) = doc.get_mut("features").and_then(|t| t.as_table_like_mut()) {
        for (_, list) in features.iter_mut() {
            if let Some(a) = list.as_array_mut() {
                a.retain(|v| {
                    v.as_str().is_none_or(|s| {
                        !keys.iter().any(|k| s == format!("dep:{k}") || s.starts_with(&format!("{k}/")))
                    })
                });
            }
        }
    }
    crate::journal::write(&path, doc.to_string())?;
    Ok(Change {
        op: "crate_dep_remove".into(),
        node: String::new(),
        files: vec![format!("{dir}/Cargo.toml")],
        note: format!("{krate} no longer depends on {name}"),
    })
}
