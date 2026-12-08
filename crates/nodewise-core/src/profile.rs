use std::path::Path;

/// The build profile nodewise builds with (`fast`): the dependencies at the release level, built once;
/// the project's own crates at `opt-level = 1`, so a change rebuilds in seconds. Named crate by crate
/// (not `package."*"`): the UI harness is a workspace of its own, where the project's crates are
/// not members, and `"*"` would build them at the release level there. Adds what is missing to
/// the root manifest and `build.profile` to nodewise.toml; changes nothing already there.
pub fn ensure(root: &Path) -> Vec<String> {
    let mut done = vec![];
    let manifest = root.join("Cargo.toml");
    let Ok(text) = std::fs::read_to_string(&manifest) else { return done };
    let Ok(mut doc) = text.parse::<toml_edit::DocumentMut>() else { return done };
    let mut changed = false;
    if doc.get("profile").and_then(|p| p.get("fast")).is_none() {
        let mut t = toml_edit::Table::new();
        t["inherits"] = toml_edit::value("release");
        t["lto"] = toml_edit::value(false);
        t["incremental"] = toml_edit::value(true);
        t["codegen-units"] = toml_edit::value(256);
        if doc.get("profile").is_none() {
            let mut p = toml_edit::Table::new();
            p.set_implicit(true);
            doc["profile"] = toml_edit::Item::Table(p);
        }
        doc["profile"]["fast"] = toml_edit::Item::Table(t);
        changed = true;
    }
    for name in packages(root) {
        if doc["profile"]["fast"].get("package").and_then(|p| p.get(&name)).is_some() {
            continue;
        }
        if doc["profile"]["fast"].get("package").is_none() {
            let mut p = toml_edit::Table::new();
            p.set_implicit(true);
            doc["profile"]["fast"]["package"] = toml_edit::Item::Table(p);
        }
        let mut t = toml_edit::Table::new();
        t["opt-level"] = toml_edit::value(1);
        doc["profile"]["fast"]["package"][&name] = toml_edit::Item::Table(t);
        changed = true;
    }
    if changed && std::fs::write(&manifest, doc.to_string()).is_ok() {
        done.push(format!("{}: the build profile `fast` (dependencies at the release level, built once; the project's crates at opt-level 1, rebuilt in seconds)", manifest.display()));
    }
    let rules = root.join(crate::config::RULES_FILE);
    if let Ok(t) = std::fs::read_to_string(&rules)
        && let Ok(mut r) = t.parse::<toml_edit::DocumentMut>()
        && r.get("build").and_then(|b| b.get("profile")).is_none()
    {
        if r.get("build").is_none() {
            r["build"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        r["build"]["profile"] = toml_edit::value("fast");
        if std::fs::write(&rules, r.to_string()).is_ok() {
            done.push(format!("{}: build.profile = \"fast\"", rules.display()));
        }
    }
    done
}

/// The names of the packages under `root` (not in `target`, `.nodewise`, `.git`).
fn packages(root: &Path) -> Vec<String> {
    let mut out = vec![];
    let walker = walkdir::WalkDir::new(root).into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !(e.file_type().is_dir() && (n == "target" || n == ".nodewise" || n == ".git" || n == "node_modules"))
    });
    for e in walker.flatten().filter(|e| e.file_name() == "Cargo.toml") {
        if let Ok(t) = std::fs::read_to_string(e.path()).unwrap_or_default().parse::<toml::Table>()
            && let Some(n) = t.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str())
        {
            out.push(n.to_string());
        }
    }
    out.sort();
    out.dedup();
    out
}
