//! The UI harness nodewise ships for Native Shell apps (`[ui] kind = "nsh"`). An app needs no harness of
//! its own: nodewise writes this one into `.nodewise/harness/` (its own workspace, with the project's lock
//! file and profiles, depending on the app's crate by path) and builds it with `build.sh`. All it
//! knows of the app comes from the list nodewise writes into the app (`nodewise_components`: its state, how to
//! make one, its components, methods and fields), so it is the same for every app.

use anyhow::{Context, Result, bail};

use nodewise_core::config::Project;
use nodewise_core::config::RUNTIME;

const FILES: &[(&str, &str)] = &[
    ("src/lib.rs", include_str!("../harness-nsh/src/lib.rs")),
    ("src/main.rs", include_str!("../harness-nsh/src/main.rs")),
    ("src/painter.rs", include_str!("../harness-nsh/src/painter.rs")),
    ("src/tree.rs", include_str!("../harness-nsh/src/tree.rs")),
    ("src/bin/painter.rs", include_str!("../harness-nsh/src/bin/painter.rs")),
    ("build.sh", include_str!("../harness-nsh/build.sh")),
    ("gtk.sh", include_str!("../harness-nsh/gtk.sh")),
    ("window.sh", include_str!("../harness-nsh/window.sh")),
];
const MANIFEST: &str = include_str!("../harness-nsh/Cargo.toml.in");

/// Writes the harness crate for the app (`[ui.registry] krate`), when it is not as it should be.
pub fn write(project: &Project) -> Result<()> {
    if project.rules.ui.kind.as_deref() != Some("nsh") {
        return Ok(());
    }
    let Some(reg) = &project.rules.ui.registry else {
        bail!(
            "`[ui] kind = \"nsh\"` needs `[ui.registry]`: `krate` (the app's crate, as code names it) and `args` (`state: crate::State`)"
        )
    };
    let crates = crate::modules::crates(project);
    let Some((_, app)) = crates.iter().find(|(n, _)| *n == reg.krate) else {
        bail!(
            "`[ui.registry] krate = \"{}\"` is no crate of the workspace; the crates are {}",
            reg.krate,
            crates.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")
        )
    };
    let manifest_path = project.root.join(&app.dir).join("Cargo.toml");
    let app_manifest: toml_edit::DocumentMut = std::fs::read_to_string(&manifest_path)?
        .parse()
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let nsh = nsh_version(&app_manifest).with_context(|| {
        format!("{} has no `nsh-core` dependency with a version", manifest_path.display())
    })?;
    let mut manifest = MANIFEST
        .replace("__APP_PACKAGE__", &app.package)
        .replace("__APP_PATH__", &format!("../../{}", app.dir))
        .replace("__NSH__", &nsh);
    // The project's profiles and patches: the harness builds as the app does, with the same units.
    let root: toml_edit::DocumentMut = std::fs::read_to_string(project.root.join("Cargo.toml"))?.parse()?;
    for key in ["profile", "patch"] {
        if let Some(item) = root.get(key) {
            let mut doc = toml_edit::DocumentMut::new();
            doc.insert(key, item.clone());
            manifest.push('\n');
            manifest.push_str(&doc.to_string());
        }
    }
    let dir = project.state_dir().join("harness");
    let mut files: Vec<(String, String)> =
        FILES.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect();
    files.push(("Cargo.toml".into(), manifest));
    for (p, text) in files {
        let path = dir.join(&p);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, text)?;
        }
        #[cfg(unix)]
        if p.ends_with(".sh") {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    // The project's lock file, so the harness resolves the versions the app was built with. A lock
    // the harness's build extended is kept until the project's changes.
    let lock = project.root.join("Cargo.lock");
    if let Ok(text) = std::fs::read_to_string(&lock) {
        let seen = dir.join("Cargo.lock.project");
        if std::fs::read_to_string(&seen).ok().as_deref() != Some(text.as_str()) {
            std::fs::write(dir.join("Cargo.lock"), &text)?;
            std::fs::write(&seen, &text)?;
        }
    }
    Ok(())
}

fn nsh_version(doc: &toml_edit::DocumentMut) -> Option<String> {
    let mut tables = vec![doc.get("dependencies")];
    if let Some(t) = doc.get("target").and_then(|t| t.as_table_like()) {
        for (_, v) in t.iter() {
            tables.push(v.get("dependencies"));
        }
    }
    for t in tables.into_iter().flatten() {
        if let Some(d) = t.get("nsh-core") {
            if let Some(v) = d.as_str() {
                return Some(v.to_string());
            }
            if let Some(v) = d.get("version").and_then(|v| v.as_str()) {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// The build script an app's crate needs for the harness: it puts the list nodewise writes in as
/// `nodewise_components` (empty when built without nodewise).
pub const BUILD_RS: &str = r#"//! What nodewise writes for its UI harness (`[ui.registry]` in nodewise.toml): put in this crate as
//! `nodewise_components` when nodewise builds the harness (it sets `NODEWISE_COMPONENTS`); empty otherwise, as only
//! the harness uses it.
fn main() {
    println!("cargo:rerun-if-env-changed=NODEWISE_COMPONENTS");
    let text = match std::env::var("NODEWISE_COMPONENTS") {
        Ok(path) => {
            println!("cargo:rerun-if-changed={path}");
            std::fs::read_to_string(&path).unwrap_or_default()
        }
        // Without nodewise: only what the app's own code calls (the program's start, which does nothing).
        Err(_) => "pub fn start<T>(_: T) {}\n".to_string(),
    };
    let out = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("nodewise_components.rs");
    std::fs::write(out, text).unwrap();
}
"#;

const MODULE: &str = "
/// What nodewise writes for its UI harness (`[ui.registry]` in nodewise.toml): the components, the state's
/// methods and fields. Empty when built without nodewise.
#[doc(hidden)]
pub mod nodewise_components {
    #![allow(dead_code, unused_imports, clippy::all)]
    include!(concat!(env!(\"OUT_DIR\"), \"/nodewise_components.rs\"));
}
";

/// The Native Shell version a new app is made with.
const NSH: &str = "0.8.1";

/// For an empty folder or a workspace without the app: the workspace (with a `fast` profile) and the
/// app's crate: a library the checks build without GTK, and a program (feature `desktop`, on by
/// default) that opens the window with `App`, the root view in it.
fn make_app(
    root: &std::path::Path,
    app: &str,
    state: &str,
    view: Option<&str>,
    title: Option<&str>,
) -> Result<Vec<String>> {
    let mut done = vec![];
    let ws = root.join("Cargo.toml");
    if !ws.is_file() {
        std::fs::write(
            &ws,
            "[workspace]\nresolver = \"3\"\nmembers = []\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n\n\
             # The workspace's own crates rebuild fast; the dependencies keep the release level.\n\
             [profile.fast]\ninherits = \"release\"\nlto = false\nincremental = true\ncodegen-units = 256\n",
        )?;
        done.push(format!("wrote {} (a workspace)", ws.display()));
    }
    let package = app.replace('_', "-");
    let dir = root.join("crates").join(&package);
    if dir.join("Cargo.toml").is_file() {
        return Ok(done);
    }
    let project = Project::open(root)?;
    if crate::modules::crates(&project).iter().any(|(n, _)| n == app) {
        return Ok(done);
    }
    let title = title.map(str::to_string).unwrap_or_else(|| {
        let t = app.trim_end_matches("_app").replace('_', " ");
        let mut c = t.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
    });
    let state_path = format!("crate::{}", state.trim_start_matches("crate::"));
    let view_path = match view {
        Some(v) => format!("crate::{}", v.strip_prefix(&format!("{app}::")).unwrap_or(v)),
        None => "crate::screen".into(),
    };
    std::fs::create_dir_all(dir.join("src"))?;
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{package}\"\nversion.workspace = true\nedition.workspace = true\npublish.workspace = true\n\n\
             [lib]\nname = \"{app}\"\n\n\
             # The program: the window, with GTK. `cargo run -p {package}`; nodewise builds and shoots it headless\n\
             # with `nodewise picture --window`.\n[[bin]]\nname = \"{package}\"\npath = \"src/main.rs\"\nrequired-features = [\"desktop\"]\n\n\
             [features]\ndefault = [\"desktop\"]\n# The GTK 4 window. The checks build without it (no GTK needed for them).\ndesktop = [\"dep:nsh-platform-linux\"]\n\n\
             [dependencies]\nnsh-core = {{ version = \"{NSH}\", default-features = false }}\nnsh-base = {{ version = \"{NSH}\", default-features = false }}\n\n\
             [target.'cfg(target_os = \"linux\")'.dependencies]\nnsh-platform-linux = {{ version = \"{NSH}\", default-features = false, optional = true }}\n"
        ),
    )?;
    std::fs::write(
        dir.join("src/lib.rs"),
        format!(
            "//! {title}.\n\nuse nsh_core::element::desktop;\nuse nsh_core::prelude::*;\n\n\
             /// The program's window, with the root view in it ({view_path}, on a new {state_path}).\n\
             #[component]\npub fn App() -> impl IntoElement {{\n    let state = {state_path}::new();\n    nodewise_components::start(state);\n    \
             desktop::window()\n        .id(\"main\")\n        .title({title:?}.to_owned())\n        .default_size(size(px(760.0), px(540.0)))\n        .content(move || {view_path}(state))\n}}\n{MODULE}"
        ),
    )?;
    std::fs::write(
        dir.join("src/main.rs"),
        format!(
            "//! The program: {title} in a desktop window.\n\nuse nsh_platform_linux as platform;\n\n\
             fn main() -> impl std::process::Termination {{\n    platform::run_app(\n        platform::AppSource::Rust(platform::Root::of::<{app}::App>()),\n        \
             platform::AppOptions {{ title: {title:?}.to_owned(), app_id: \"app.{app}\".to_owned(), ..Default::default() }},\n    )\n}}\n"
        ),
    )?;
    std::fs::write(dir.join("build.rs"), BUILD_RS)?;
    let mut wsdoc: toml_edit::DocumentMut = std::fs::read_to_string(&ws)?.parse()?;
    let member = format!("crates/{package}");
    if let Some(arr) = wsdoc["workspace"]["members"].as_array_mut()
        && !arr.iter().any(|m| m.as_str() == Some(member.as_str()))
    {
        arr.push(member.as_str());
    }
    std::fs::write(&ws, wsdoc.to_string())?;
    done.push(format!(
        "made the crate {package}: a library (the checks build it without GTK), the program that opens its window (`App`: {view_path} on {state_path}::new()), its build script; the state and the root view come with the design"
    ));
    Ok(done)
}

/// `nodewise setup --ui nsh --app <crate> --state <Type>`: the rules for the shipped harness, and the two
/// things the app's crate holds for it (its build script, the `nodewise_components` module).
pub fn setup(
    root: &std::path::Path,
    app: &str,
    state: &str,
    view: Option<&str>,
    title: Option<&str>,
) -> Result<Vec<String>> {
    let mut done = vec![];
    // The root view's node id, with the crate: `calc_app::view::screen`.
    let mut view = view.map(|v| {
        let v = v.trim_start_matches("crate::");
        if v.starts_with(&format!("{app}::")) { v.to_string() } else { format!("{app}::{v}") }
    });
    let made = make_app(root, app, state, view.as_deref(), title)?;
    // A crate made here shows `screen` unless told otherwise.
    if view.is_none() && made.iter().any(|l| l.starts_with("made the crate")) {
        view = Some(format!("{app}::screen"));
    }
    done.extend(made);
    let rules_path = root.join(nodewise_core::config::RULES_FILE);
    let mut doc: toml_edit::DocumentMut = std::fs::read_to_string(&rules_path).unwrap_or_default().parse()?;
    let ui = doc
        .entry("ui")
        .or_insert(toml_edit::table())
        .as_table_mut()
        .context("[ui] in nodewise.toml is not a table")?;
    ui["kind"] = toml_edit::value("nsh");
    if !ui.contains_key("pictures") {
        ui["pictures"] = toml_edit::value("pictures");
    }
    ui.remove("harness");
    ui.remove("harness_build");
    let reg = ui
        .entry("registry")
        .or_insert(toml_edit::table())
        .as_table_mut()
        .context("[ui.registry] is not a table")?;
    let short = state.rsplit("::").next().unwrap_or(state);
    let var = short.to_lowercase();
    // What the project says already stays (its own name for the state, say).
    if !reg.contains_key("krate") {
        reg["krate"] = toml_edit::value(app);
    }
    if !reg.contains_key("args") {
        reg["args"] = toml_edit::value(format!("{var}: crate::{}", state.trim_start_matches("crate::")));
    }
    let values = reg
        .entry("values")
        .or_insert(toml_edit::table())
        .as_table_mut()
        .context("[ui.registry.values] is not a table")?;
    if !values.contains_key(short) {
        values[short] = toml_edit::value(var.as_str());
    }
    // Every line the checks and the harness use, written out so they can be read and changed (the
    // same are the defaults of `kind = "nsh"`).
    if let Some(v) = &view {
        doc["ui"]["app"] = toml_edit::value(v.as_str());
    }
    let package = app.replace('_', "-");
    let rust =
        doc.entry("rust").or_insert(toml_edit::table()).as_table_mut().context("[rust] is not a table")?;
    let mut inline = |key: &str, pairs: &[(&str, &str)]| {
        if !rust.contains_key(key) {
            let mut t = toml_edit::InlineTable::new();
            for (k, v) in pairs {
                t.insert(*k, (*v).into());
            }
            rust[key] = toml_edit::value(t);
        }
    };
    // How a field held in a signal is read (without subscribing), made and written.
    inline("readers", &[("Signal", "{}.get_untracked()"), ("ReadSignal", "{}.get_untracked()")]);
    inline("makers", &[("Signal", "nsh_core::prelude::signal({})")]);
    inline("writers", &[("Signal", "{}.set({})")]);
    // The app's checks run in a reactive runtime, built without the desktop window.
    inline("test_wrapper", &[(package.as_str(), RUNTIME)]);
    if !rust.contains_key("no_default_features") {
        let mut a = toml_edit::Array::new();
        a.push(package.as_str());
        rust["no_default_features"] = toml_edit::value(a);
    }
    if root.join("Cargo.toml").is_file()
        && std::fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default().contains("[profile.fast]")
        && doc.get("build").and_then(|b| b.get("profile")).is_none()
    {
        doc["build"]["profile"] = toml_edit::value("fast");
    }
    std::fs::write(&rules_path, doc.to_string())?;
    done.push(format!(
        "{}: the shipped Native Shell harness for {app}, its state {state}",
        rules_path.display()
    ));
    let project = Project::open(root)?;
    let crates = crate::modules::crates(&project);
    let Some((_, c)) = crates.iter().find(|(n, _)| n == app) else {
        bail!(
            "no crate `{app}` in the workspace; the crates are {}",
            crates.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")
        )
    };
    let dir = project.root.join(&c.dir);
    let build = dir.join("build.rs");
    match std::fs::read_to_string(&build) {
        Err(_) => {
            std::fs::write(&build, BUILD_RS)?;
            done.push(format!("wrote {}", build.display()));
        }
        Ok(t) if t.contains("NODEWISE_COMPONENTS") => {}
        Ok(_) => done.push(format!(
            "{} is the crate's own: it must also write $OUT_DIR/nodewise_components.rs from the file $NODEWISE_COMPONENTS names (empty when unset)",
            build.display()
        )),
    }
    let lib = dir.join("src/lib.rs");
    let src = std::fs::read_to_string(&lib)
        .with_context(|| format!("{app} has no src/lib.rs: the harness uses the app as a library"))?;
    if !src.contains("mod nodewise_components") {
        std::fs::write(
            &lib,
            format!("{}{MODULE}", if src.ends_with('\n') { src.clone() } else { format!("{src}\n") }),
        )?;
        done.push(format!("added the `nodewise_components` module to {}", lib.display()));
    }
    done.push("the harness is written and built by the first UI check or `nodewise picture` (headless; it needs GTK 4's development files: the system's, found by pkg-config, or on Fedora unpacked once per machine into ~/.cache/nodewise/gtk-dev)".into());
    Ok(done)
}
