//! Modules instead of files: the agent names a module (`calc_core::convert`), and nodewise finds its
//! file, or makes it: the crate when it is new (a library under `crates/`), the parent modules, and
//! each `mod` line. Every write goes through the journal, so a failed change leaves nothing behind.

use std::collections::BTreeSet;

use anyhow::{Result, bail};

use nodewise_core::config::Project;

/// A crate of the project: its folder (from the root), and whether it is a program.
pub struct Crate {
    pub dir: String,
    pub package: String,
    pub bin: bool,
}

/// The feature flags of a cargo command on a package that builds `targets` (its target options:
/// `--bins`, `--test it`, ...; what follows `--` is not read): those nodewise.toml gives the package,
/// and those its targets require (`required-features`), which cargo would otherwise leave out or refuse.
pub fn feature_args(project: &Project, package: &str, targets: &[String]) -> Vec<String> {
    let mut features: BTreeSet<String> =
        project.rules.rust.features.get(package).into_iter().flatten().cloned().collect();
    if let Some((_, c)) = crates(project).into_iter().find(|(_, c)| c.package == package) {
        let manifest =
            std::fs::read_to_string(project.root.join(&c.dir).join("Cargo.toml")).unwrap_or_default();
        features.extend(required_features(&manifest, package, targets));
    }
    let mut out = vec![];
    if !features.is_empty() {
        out.extend(["--features".to_string(), features.into_iter().collect::<Vec<_>>().join(",")]);
    }
    if project.rules.rust.no_default_features.iter().any(|p| p == package) {
        out.push("--no-default-features".into());
    }
    out
}

// contract required_features
//   example required_features("[[bin]]\nname = \"v\"\nrequired-features = [\"paint\"]\n", "app", ["--bins"]) = ["paint"]
//   example required_features("[[bin]]\nname = \"v\"\nrequired-features = [\"paint\"]\n", "app", ["--lib"]) = []
//   example required_features("[[test]]\nname = \"web\"\nrequired-features = [\"net\"]\n", "app", ["--test", "w*"]) = ["net"]
//   example required_features("[[example]]\nname = \"demo\"\nrequired-features = [\"gui\"]\n", "app", ["--tests"]) = []
//   example required_features("[[example]]\nname = \"demo\"\ntest = true\nrequired-features = [\"gui\"]\n", "app", ["--tests"]) = ["gui"]
/// The features the targets of a manifest that `targets` selects require, sorted.
fn required_features(manifest: &str, package: &str, targets: &[String]) -> Vec<String> {
    let Ok(doc) = manifest.parse::<toml_edit::DocumentMut>() else { return vec![] };
    let selection: Vec<&str> = targets.iter().map(String::as_str).take_while(|a| *a != "--").collect();
    let mut out = BTreeSet::new();
    // (Section, the option for one, for all; whether `--tests` builds it unless it says.)
    for (section, one, all, tested) in [
        ("bin", "--bin", "--bins", true),
        ("test", "--test", "--tests", true),
        ("example", "--example", "--examples", false),
        ("bench", "--bench", "--benches", false),
    ] {
        let Some(list) = doc.get(section).and_then(|s| s.as_array_of_tables()) else { continue };
        for t in list.iter() {
            let path_stem = t
                .get("path")
                .and_then(|p| p.as_str())
                .and_then(|p| std::path::Path::new(p).file_stem())
                .map(|s| s.to_string_lossy().to_string());
            let name = t
                .get("name")
                .and_then(|n| n.as_str())
                .map(String::from)
                .or(path_stem)
                .unwrap_or_else(|| package.to_string());
            let in_tests = t.get("test").and_then(|v| v.as_bool()).unwrap_or(tested);
            let picked = selection.iter().enumerate().any(|(i, a)| {
                *a == "--all-targets"
                    || *a == all
                    || *a == "--tests" && in_tests
                    || *a == one && selection.get(i + 1).is_some_and(|n| matches(n, &name))
            });
            if picked {
                let wants = t.get("required-features").and_then(|r| r.as_array());
                out.extend(wants.into_iter().flatten().filter_map(|f| f.as_str()).map(String::from));
            }
        }
    }
    out.into_iter().collect()
}

/// Whether a target's name matches cargo's pattern for it (`*`: any text).
fn matches(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == name,
        Some((head, tail)) => name.strip_prefix(head).is_some_and(|rest| {
            rest.char_indices().map(|(i, _)| i).chain([rest.len()]).any(|i| matches(tail, &rest[i..]))
        }),
    }
}

/// The crates of the project by their name in code (`calc_core` for the package `calc-core`).
pub fn crates(project: &Project) -> Vec<(String, Crate)> {
    let mut out = vec![];
    let read = |p: &std::path::Path| {
        std::fs::read_to_string(p).ok().and_then(|t| t.parse::<toml_edit::DocumentMut>().ok())
    };
    let Some(ws) = read(&project.root.join("Cargo.toml")) else { return out };
    let mut dirs: Vec<String> = ws
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if ws.get("package").is_some() {
        dirs.push(String::new());
    }
    for dir in dirs {
        let manifest = if dir.is_empty() {
            project.root.join("Cargo.toml")
        } else {
            project.root.join(&dir).join("Cargo.toml")
        };
        let Some(doc) = read(&manifest) else { continue };
        let Some(package) =
            doc.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str()).map(String::from)
        else {
            continue;
        };
        let lib = doc.get("lib").and_then(|l| l.get("name")).and_then(|n| n.as_str()).map(String::from);
        let code_name = lib.unwrap_or_else(|| package.replace('-', "_"));
        let src = if dir.is_empty() { project.root.join("src") } else { project.root.join(&dir).join("src") };
        let bin = !src.join("lib.rs").is_file() && src.join("main.rs").is_file();
        out.push((code_name, Crate { dir, package, bin }));
    }
    out
}

/// `calc_core::convert` as its parts, refused when it is a file path.
pub fn parts(module: &str) -> Result<Vec<String>> {
    let m = module.trim().trim_start_matches("crate::");
    if m.contains('/') || m.ends_with(".rs") {
        bail!(
            "`{module}` is a file: name a module instead, by its path in code (`calc_core::convert`, or `calc_core` for the crate's root); nodewise decides the files"
        );
    }
    let parts: Vec<String> = m.split("::").map(|p| p.trim().to_string()).collect();
    if parts.is_empty()
        || parts.iter().any(|p| {
            p.is_empty()
                || !p.chars().all(|c| c.is_alphanumeric() || c == '_')
                || p.starts_with(|c: char| c.is_ascii_digit())
        })
    {
        bail!("`{module}` is not a module path: write it as in code, `calc_core::convert`");
    }
    Ok(parts)
}

/// The file of an existing module (from the project's root), or why there is none.
pub fn file_of(project: &Project, module: &str) -> Result<String> {
    find(project, module, false, false).map(|(f, _)| f)
}

/// A module written inside its parent's file (`mod tests { ... }`): that file, the byte of the
/// module's closing brace, and the indent of its items.
pub fn inline_module(project: &Project, module: &str) -> Option<(String, usize, String)> {
    let parts = parts(module).ok()?;
    if parts.len() < 2 {
        return None;
    }
    let file = file_of(project, &parts[..parts.len() - 1].join("::")).ok()?;
    let src = std::fs::read_to_string(project.root.join(&file)).ok()?;
    let tree = nodewise_core::rust::parse(&src);
    let root = tree.root_node();
    let mut c = root.walk();
    let name = parts.last()?;
    for n in root.named_children(&mut c) {
        if n.kind() != "mod_item"
            || n.child_by_field_name("name").map(|x| &src[x.byte_range()]) != Some(name.as_str())
        {
            continue;
        }
        let body = n.child_by_field_name("body")?;
        let line = src[..n.start_byte()].rfind('\n').map_or(0, |i| i + 1);
        let indent: String = src[line..].chars().take_while(|c| *c == ' ' || *c == '\t').collect();
        return Some((file, body.end_byte() - 1, format!("{indent}    ")));
    }
    None
}

/// The file of `module`, made when it is new with what it needs (its crate, its parents, their
/// `mod` lines; `public` gives the new `mod` lines `pub`). Returns the file and what was made.
pub fn file_for(project: &Project, module: &str, public: bool) -> Result<(String, Vec<String>)> {
    find(project, module, true, public)
}

fn find(project: &Project, module: &str, make: bool, public: bool) -> Result<(String, Vec<String>)> {
    let parts = parts(module)?;
    let mut made = vec![];
    let all = crates(project);
    let krate =
        match all.into_iter().find(|(n, _)| *n == parts[0]) {
            Some((_, c)) => c,
            None if make => {
                let package = parts[0].replace('_', "-");
                crate::cratecmd::add(project, &package, false, &[], None)?;
                made.push(format!("the crate {package}"));
                crates(project).into_iter().find(|(n, _)| *n == parts[0]).map(|(_, c)| c).ok_or_else(
                    || anyhow::anyhow!("the crate {package} was made but is not in the workspace"),
                )?
            }
            None => {
                let names: Vec<String> = crates(project).into_iter().map(|(n, _)| n).collect();
                bail!("no crate `{}`; the crates are {}", parts[0], names.join(", "))
            }
        };
    if let Some(found) = integration_test(project, &krate.dir, &parts, make)? {
        return Ok(found);
    }
    let src = if krate.dir.is_empty() { "src".to_string() } else { format!("{}/src", krate.dir) };
    let root = if krate.bin { format!("{src}/main.rs") } else { format!("{src}/lib.rs") };
    let mut file = root;
    // Where a module's children live: `src/` for the root and `mod.rs`, `src/a/` for `src/a.rs`.
    let mut kids_dir = src.clone();
    for (i, name) in parts.iter().enumerate().skip(1) {
        let flat = format!("{kids_dir}/{name}.rs");
        let nested = format!("{kids_dir}/{name}/mod.rs");
        let parent_src = std::fs::read_to_string(project.root.join(&file)).unwrap_or_default();
        let declared = parent_src.lines().any(|l| {
            let t = l.trim_start().trim_start_matches("pub(crate) ").trim_start_matches("pub ");
            t == format!("mod {name};")
        });
        if parent_src.lines().any(|l| {
            l.trim_start()
                .trim_start_matches("pub(crate) ")
                .trim_start_matches("pub ")
                .starts_with(&format!("mod {name} {{"))
        }) {
            bail!(
                "{} is written inside {file} (`mod {name} {{ ... }}`): nodewise keeps modules in files of their own",
                parts[..=i].join("::")
            );
        }
        let child = if project.root.join(&flat).is_file() {
            flat
        } else if project.root.join(&nested).is_file() {
            nested
        } else if make {
            crate::journal::write(project.root.join(&flat), "")?;
            made.push(format!("the module {}", parts[..=i].join("::")));
            flat
        } else {
            bail!(
                "no module {}: `nodewise.node_add(\"{}\", code)` makes it",
                parts[..=i].join("::"),
                parts[..=i].join("::")
            )
        };
        if !declared {
            if !make {
                bail!(
                    "the module {} has a file but no `mod {name};` line in its parent",
                    parts[..=i].join("::")
                );
            }
            add_mod_line(project, &file, name, public)?;
        }
        kids_dir = if child.ends_with("/mod.rs") {
            child.trim_end_matches("/mod.rs").to_string()
        } else {
            child.trim_end_matches(".rs").to_string()
        };
        file = child;
    }
    Ok((file, made))
}

/// The file of `calc_core::tests::it`, an integration test of the crate in `dir` (`tests/it.rs`, or a
/// module of one); made when it is new, beside others. None for a module of the crate.
fn integration_test(
    project: &Project,
    dir: &str,
    parts: &[String],
    make: bool,
) -> Result<Option<(String, Vec<String>)>> {
    let in_crate = |p: &str| if dir.is_empty() { p.to_string() } else { format!("{dir}/{p}") };
    if parts.len() < 3
        || parts[1] != "tests"
        || ["src/tests.rs", "src/tests/mod.rs"].iter().any(|p| project.root.join(in_crate(p)).is_file())
    {
        return Ok(None);
    }
    let path = in_crate(&format!("tests/{}", parts[2..].join("/")));
    let files = [format!("{path}.rs"), format!("{path}/main.rs"), format!("{path}/mod.rs")];
    if let Some(f) = files.iter().find(|f| project.root.join(f).is_file()) {
        return Ok(Some((f.clone(), vec![])));
    }
    if !make || parts.len() > 3 || !project.root.join(in_crate("tests")).is_dir() {
        return Ok(None);
    }
    crate::journal::write(project.root.join(&files[0]), "")?;
    Ok(Some((files[0].clone(), vec![format!("the integration test {}", parts.join("::"))])))
}

/// `mod <name>;` in `parent`: after its last top-level `mod` line, else after its leading `//!`
/// and `#![...]` lines.
pub fn add_mod_line(project: &Project, parent: &str, name: &str, public: bool) -> Result<()> {
    let psrc = std::fs::read_to_string(project.root.join(parent))?;
    let mut at = 0;
    let mut last_mod = None;
    let mut pos = 0;
    let mut before_next: Option<usize> = None;
    for line in psrc.split_inclusive('\n') {
        let t = line.trim_end();
        let bare = t.trim_start_matches("pub(crate) ").trim_start_matches("pub ");
        if bare.starts_with("mod ") && bare.ends_with(';') && !line.starts_with(' ') {
            last_mod = Some(pos + line.len());
            // In order by name, as rustfmt keeps them: before the first that sorts after it.
            let other = bare.trim_start_matches("mod ").trim_end_matches(';');
            if before_next.is_none() && other > name {
                before_next = Some(pos);
            }
        }
        if (t.starts_with("//!") || t.starts_with("#![") || t.is_empty()) && last_mod.is_none() && pos == at {
            at = pos + line.len();
        }
        pos += line.len();
    }
    let at = before_next.or(last_mod).unwrap_or(at);
    let decl = format!("{}mod {name};\n", if public { "pub " } else { "" });
    let mut new = psrc.clone();
    // A blank line between the module's doc and its first `mod` line.
    let decl = if last_mod.is_none() && at > 0 && !psrc[..at].ends_with("\n\n") {
        format!("\n{decl}")
    } else {
        decl
    };
    new.insert_str(at, &decl);
    crate::journal::write(project.root.join(parent), new)
}

/// The module of a node's file, as code names it: `calc_core::convert`.
pub fn of_file(project: &Project, file: &str) -> Option<String> {
    for (name, c) in crates(project) {
        let src = if c.dir.is_empty() { "src/".to_string() } else { format!("{}/src/", c.dir) };
        if let Some(rest) = file.strip_prefix(&src) {
            let rest = rest.trim_end_matches(".rs").trim_end_matches("/mod");
            if rest == "lib" || rest == "main" {
                return Some(name);
            }
            return Some(format!("{name}::{}", rest.replace('/', "::")));
        }
        let tests = if c.dir.is_empty() { "tests/".to_string() } else { format!("{}/tests/", c.dir) };
        if let Some(rest) = file.strip_prefix(&tests) {
            let rest = rest.trim_end_matches(".rs").trim_end_matches("/mod").trim_end_matches("/main");
            return Some(format!("{name}::tests::{}", rest.replace('/', "::")));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str, manifest: &str, toml: &str) -> Project {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-fixtures").join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("app/src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").unwrap();
        std::fs::write(root.join("nodewise.toml"), toml).unwrap();
        std::fs::write(root.join("app/Cargo.toml"), manifest).unwrap();
        std::fs::write(root.join("app/src/lib.rs"), "").unwrap();
        Project::open(&root).unwrap()
    }

    const MANIFEST: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[features]\npaint = []\nnet = []\nslow = []\n\n\
        [[bin]]\nname = \"viewer\"\npath = \"src/viewer.rs\"\nrequired-features = [\"paint\"]\n\n\
        [[test]]\nname = \"online\"\nrequired-features = [\"net\"]\n\n\
        [[bench]]\nname = \"speed\"\nrequired-features = [\"slow\"]\n";

    fn args(targets: &[&str]) -> Vec<String> {
        let p = project("required-features", MANIFEST, "[rust]\nfeatures = { app = [\"extra\"] }\n");
        let targets: Vec<String> = targets.iter().map(|t| t.to_string()).collect();
        feature_args(&p, "app", &targets)
    }

    #[test]
    fn a_target_is_built_with_the_features_it_requires() {
        assert_eq!(args(&["--bin", "viewer"]), ["--features", "extra,paint"]);
        assert_eq!(args(&["--bins"]), ["--features", "extra,paint"]);
        assert_eq!(args(&["--test", "online", "--", "--exact", "a"]), ["--features", "extra,net"]);
        assert_eq!(args(&["--test", "*"]), ["--features", "extra,net"]);
        assert_eq!(args(&["--tests"]), ["--features", "extra,net,paint"]);
        assert_eq!(args(&["--all-targets"]), ["--features", "extra,net,paint,slow"]);
        assert_eq!(args(&["--lib"]), ["--features", "extra"]);
    }

    #[test]
    fn no_required_features_no_flags() {
        let p = project(
            "no-required-features",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            "",
        );
        assert!(feature_args(&p, "app", &["--tests".to_string()]).is_empty());
    }
}
