//! `nodewise api <crate>`: a page of a dependency's API, read from its source as the project builds it
//! (the version in the lock file): the functions that make things, the builder methods by the
//! trait or type that has them, and the events (`on_*`) apart. `nodewise api nsh` is Native Shell's
//! (nsh-core; `nodewise api nsh-base` for its widgets). Each line: the signature, then the first line of its doc.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use nodewise_core::config::Project;

/// The source folders of the packages, from `cargo metadata` of the project.
fn sources(project: &Project, packages: &[&str]) -> Result<Vec<(String, PathBuf)>> {
    let out = crate::work::keeping_lock(project, || {
        std::process::Command::new("cargo")
            .args(["metadata", "--format-version", "1", "--offline"])
            .current_dir(&project.root)
            .output()
    })
    .context("running cargo metadata")?;
    if !out.status.success() {
        bail!("cargo metadata failed: {}", String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or(""));
    }
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let mut found = vec![];
    for want in packages {
        // The newest of the versions the project has.
        let dir = meta["packages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p["name"] == *want)
            .max_by_key(|p| p["version"].as_str().unwrap_or("").to_string())
            .and_then(|p| {
                p["manifest_path"]
                    .as_str()
                    .map(|m| Path::new(m).parent().unwrap_or(Path::new(".")).join("src"))
            });
        match dir {
            Some(d) => found.push((want.to_string(), d)),
            None => bail!("{want} is not a dependency of this project (cargo metadata does not list it)"),
        }
    }
    Ok(found)
}

#[derive(Default)]
struct Page {
    /// Free functions by module.
    functions: BTreeMap<String, Vec<String>>,
    /// Methods by the trait or type that has them.
    methods: BTreeMap<String, Vec<String>>,
    /// `on_*` methods by the trait or type that has them.
    events: BTreeMap<String, Vec<String>>,
    /// `IntoReactive<T>`: by `T`, the types a parameter of it takes.
    conversions: BTreeMap<String, std::collections::BTreeSet<String>>,
    /// Public structs (their public fields) and enums (their variants), by name.
    types: BTreeMap<String, Vec<String>>,
    /// Key names: (the named keys, the shifted characters as `shift+<key>`).
    keys: Option<(Vec<String>, Vec<String>)>,
    /// The palette's hues (`hues! { RED = 0, ... }`), by the module that has them.
    hues: Option<(String, Vec<String>)>,
    /// Functions outside the prelude that make a type it brings in, each with its `use` line.
    outside: Vec<String>,
    /// The text of each module's `pub use` items.
    reexports: BTreeMap<String, String>,
}

/// The page for `name` (`nsh`, or a package of the project's dependencies).
pub fn page(project: &Project, name: &str) -> Result<String> {
    let packages: Vec<&str> = if name == "nsh" { vec!["nsh-core"] } else { vec![name] };
    let mut text = String::new();
    if name == "nsh" {
        text.push_str("Native Shell's core (the widgets library is `nodewise api nsh-base`). Find a word with grep in .nodewise/api/nsh.md.\n\n");
    }
    for (package, dir) in sources(project, &packages)? {
        let mut page = Page::default();
        let mut files = vec![];
        let mut stack = vec![dir.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    if !["tests", "benches", "examples"].contains(&e.file_name().to_string_lossy().as_ref()) {
                        stack.push(p);
                    }
                } else if p.extension().is_some_and(|x| x == "rs") {
                    files.push(p);
                }
            }
        }
        files.sort();
        // What `prelude` brings in: the names in its `pub use` lists (a crate with none: all).
        let prelude: Option<std::collections::BTreeSet<String>> =
            std::fs::read_to_string(dir.join("prelude.rs")).ok().map(|t| {
                let mut names = std::collections::BTreeSet::new();
                for part in t.split("pub use").skip(1) {
                    let part = part.split(';').next().unwrap_or("");
                    for w in
                        part.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|w| !w.is_empty())
                    {
                        names.insert(w.to_string());
                    }
                }
                names
            });
        for f in &files {
            let module = f
                .strip_prefix(&dir)
                .unwrap_or(f)
                .with_extension("")
                .to_string_lossy()
                .replace('/', "::")
                .replace("::mod", "");
            let module = if module == "lib" { String::new() } else { module };
            let src = std::fs::read_to_string(f)?;
            read_file(&src, &module, &mut page);
        }
        if let Some(names) = &prelude {
            let keep_fn = |l: &String| names.contains(l.split(['(', '<']).next().unwrap_or(""));
            // A function is kept when the prelude names it or its module (`desktop::window`).
            // One the prelude leaves out that makes a type it brings in (`input() -> Input`) is
            // listed apart, with the `use` line it needs.
            let makes_named = |l: &String| {
                let ret = l.split(" -> ").nth(1).unwrap_or("").split(" — ").next().unwrap_or("");
                let ty = ret
                    .trim_start_matches("impl ")
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .next()
                    .unwrap_or("");
                !ty.is_empty() && names.contains(ty)
            };
            let crate_name = package.replace('-', "_");
            for (module, lines) in page.functions.iter_mut() {
                let last = module.rsplit("::").next().unwrap_or("");
                if !names.contains(last) {
                    for l in lines.iter().filter(|l| !keep_fn(l) && makes_named(l)) {
                        let name = l.split(['(', '<']).next().unwrap_or("");
                        let path = public_path(&page.reexports, module, name);
                        page.outside.push(format!("use {crate_name}::{path};  {l}"));
                    }
                    lines.retain(keep_fn);
                }
            }
            page.functions.retain(|_, l| !l.is_empty());
            let owner_named = |o: &String| {
                let base = o.trim_start_matches("trait ");
                names.contains(base.split('<').next().unwrap_or(base))
            };
            page.methods.retain(|o, _| owner_named(o));
            page.events.retain(|o, _| owner_named(o));
        }
        // The types the kept lines name, with their fields or variants.
        let words: std::collections::BTreeSet<String> = page
            .functions
            .values()
            .chain(page.methods.values())
            .chain(page.events.values())
            .flatten()
            .flat_map(|l| {
                l.split(|c: char| !(c.is_alphanumeric() || c == '_')).map(str::to_string).collect::<Vec<_>>()
            })
            .chain(prelude.iter().flatten().cloned())
            .collect();
        page.types.retain(|n, members| words.contains(n) && !members.is_empty() && members.len() <= 60);
        let count = |m: &BTreeMap<String, Vec<String>>| m.values().map(Vec::len).sum::<usize>();
        text.push_str(&format!(
            "# {package}\n\n{} functions, {} methods, {} events. `use {}::prelude::*;` brings most in.\n",
            count(&page.functions),
            count(&page.methods),
            count(&page.events),
            package.replace('-', "_")
        ));
        for (title, map) in [
            ("Functions that make things, by module", &page.functions),
            ("Builder and style methods, by the trait or type that has them", &page.methods),
            ("Events (`on_*`), by the trait or type that has them", &page.events),
        ] {
            text.push_str(&format!("\n## {title}\n"));
            for (owner, lines) in map {
                text.push_str(&format!("\n{}\n", if owner.is_empty() { "(crate root)" } else { owner }));
                for l in lines {
                    text.push_str(&format!("  {l}\n"));
                }
            }
        }
        if !page.conversions.is_empty() {
            text.push_str("\n## What a parameter `impl IntoReactive<T>` takes (a signal or a closure of T works too)\n\n");
            for (t, from) in &page.conversions {
                text.push_str(&format!("  {t}: {}\n", from.iter().cloned().collect::<Vec<_>>().join(", ")));
            }
        }
        if let Some((named, shifted)) = &page.keys {
            text.push_str(&format!(
                "\n## Key names (keymap: `\"mod+k\"`, `\"ctrl+shift+p\"`; a key by the character it types on the US layout without Shift)\n\n  named: {}, f1 to f24\n  modifiers: ctrl, alt (option), shift, cmd (super, win), mod (Command on Apple, Control elsewhere)\n  shifted characters: {}\n",
                named.join(", "),
                shifted.join(", ")
            ));
        }
        if !page.outside.is_empty() {
            text.push_str("\n## Not in the prelude: these need their own `use` line\n\n");
            for l in &page.outside {
                text.push_str(&format!("  {l}\n"));
            }
        }
        if let Some((module, hues)) = &page.hues {
            text.push_str(&format!(
                "\n## Colours\n\n  rgb(0xRRGGBB), rgba(0xRRGGBBAA), hsla(h, s, l, a) (in the prelude); the palette `{}::{{NAME}}.shade(50..950) -> Hsla` (`{}::SKY.shade(500)` is Tailwind's sky-500): {}\n",
                package.replace('-', "_") + "::" + module,
                package.replace('-', "_") + "::" + module,
                hues.join(", ")
            ));
        }
        if !page.types.is_empty() {
            text.push_str("\n## Types the lines above name: fields and variants\n");
            for (n, members) in &page.types {
                text.push_str(&format!("\n{n}\n"));
                for m in members {
                    text.push_str(&format!("  {m}\n"));
                }
            }
        }
        text.push('\n');
    }
    if name == "nsh" {
        // The steps every length helper has (`p_4()`), from the macro that makes them.
        if let Ok(found) = sources(project, &["nsh-macros"])
            && let Some((_, dir)) = found.first()
            && let Ok(src) = std::fs::read_to_string(dir.join("lib.rs"))
            && let Some(table) = src.split("const STEPS").nth(1).and_then(|t| t.split("];").next())
        {
            let steps: Vec<String> = table
                .split('(')
                .skip(1)
                .filter_map(|t| {
                    let (name, rest) = t.split_once(',')?;
                    let name = name.trim();
                    name.starts_with('"').then(|| {
                        format!(
                            "{}={}pt",
                            name.trim_matches('"'),
                            rest.split(')').next().unwrap_or("").trim().trim_end_matches(".0")
                        )
                    })
                })
                .collect();
            text.push_str(&format!(
                "## Fixed steps of every length helper (`p`, `gap`, `w`, ...): `<helper>_<step>()`, as `p_4()` = 16pt\n\n  {}\n",
                steps.join(", ")
            ));
        }
    }
    let path = project.state_dir().join("api").join(format!("{name}.md"));
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, &text)?;
    Ok(text)
}

fn read_file(src: &str, module: &str, page: &mut Page) {
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&tree_sitter_rust::LANGUAGE.into()).is_err() {
        return;
    }
    let Some(tree) = parser.parse(src, None) else { return };
    let root = tree.root_node();
    let mut cur = root.walk();
    for item in root.children(&mut cur) {
        match item.kind() {
            "use_declaration" if text(item, src).starts_with("pub use") => {
                let t = page.reexports.entry(module.to_string()).or_default();
                t.push_str(&text(item, src));
                t.push('\n');
            }
            "function_item" if is_pub(item, src) && !hidden(item, src) => {
                if let Some(l) = line(item, src) {
                    page.functions.entry(module.to_string()).or_default().push(l);
                }
            }
            "trait_item" if is_pub(item, src) && !hidden(item, src) => {
                let name = item.child_by_field_name("name").map(|n| text(n, src)).unwrap_or_default();
                if let Some(body) = item.child_by_field_name("body") {
                    let mut c = body.walk();
                    for m in body.children(&mut c) {
                        if matches!(m.kind(), "function_item" | "function_signature_item") && !hidden(m, src)
                        {
                            push_method(page, &format!("trait {name}"), m, src);
                        } else if m.kind() == "macro_invocation" && text(m, src).contains("style_helpers!") {
                            // `/// doc` then `name => [Keys],`: a length setter each, and its fixed steps.
                            let mut doc = String::new();
                            for l in text(m, src).lines().map(str::trim) {
                                if let Some(d) = l.strip_prefix("///") {
                                    doc = d.trim().to_string();
                                } else if let Some((n, _)) = l.split_once("=>") {
                                    page.methods.entry(format!("trait {name}")).or_default().push(format!(
                                        "{}(length: impl IntoReactive<Length>) -> Self — {doc}; also `{}_<step>()` (the steps at the end)",
                                        n.trim(),
                                        n.trim()
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            "impl_item"
                if item
                    .child_by_field_name("trait")
                    .is_some_and(|t| text(t, src).starts_with("IntoReactive<")) =>
            {
                let t = item.child_by_field_name("trait").map(|t| text(t, src)).unwrap_or_default();
                let target = t.trim_start_matches("IntoReactive<").trim_end_matches('>').to_string();
                let from = item.child_by_field_name("type").map(|n| text(n, src)).unwrap_or_default();
                page.conversions.entry(target).or_default().insert(from);
            }
            "macro_invocation" | "expression_statement" if text(item, src).contains("static_reactive!(") => {
                // `static_reactive!(T: A, B)`: T from A and B.
                let t = text(item, src);
                if let Some(inner) = t.split("static_reactive!(").nth(1).and_then(|r| r.split(')').next())
                    && let Some((target, froms)) = inner.split_once(':')
                {
                    let set = page.conversions.entry(target.trim().to_string()).or_default();
                    for f in froms.split(',').map(str::trim).filter(|f| !f.is_empty()) {
                        set.insert(f.to_string());
                    }
                }
            }
            "struct_item" | "enum_item" if is_pub(item, src) && !hidden(item, src) => {
                let name = item.child_by_field_name("name").map(|n| text(n, src)).unwrap_or_default();
                let mut members = vec![];
                if let Some(body) = item.child_by_field_name("body") {
                    let mut c = body.walk();
                    for m in body.children(&mut c) {
                        let keep = match m.kind() {
                            "field_declaration" => is_pub(m, src),
                            "enum_variant" => true,
                            _ => false,
                        };
                        if keep {
                            let sig = text(m, src).split_whitespace().collect::<Vec<_>>().join(" ");
                            let sig = sig.trim_start_matches("pub ").to_string();
                            let doc = doc_line(m, src);
                            members.push(if doc.is_empty() { sig } else { format!("{sig} — {doc}") });
                        }
                    }
                }
                page.types.insert(name, members);
            }
            "macro_invocation" | "expression_statement"
                if text(item, src).trim_start().starts_with("hues!") =>
            {
                let hues: Vec<String> = text(item, src)
                    .lines()
                    .filter_map(|l| l.trim().split_once(" = ").map(|(n, _)| n.trim().to_string()))
                    .filter(|n| n.chars().all(|c| c.is_ascii_uppercase()))
                    .collect();
                page.hues = Some((module.to_string(), hues));
            }
            "const_item" if module == "keymap" => {
                let name = item.child_by_field_name("name").map(|n| text(n, src)).unwrap_or_default();
                let body = text(item, src);
                if name == "NAMED" {
                    let named: Vec<String> = body
                        .split("(\"")
                        .skip(1)
                        .filter_map(|t| t.split('"').next().map(str::to_string))
                        .collect();
                    page.keys.get_or_insert_with(Default::default).0 = named;
                } else if name == "SHIFTED" {
                    // `('+', '='),` a line each: `+` is `shift+=`.
                    let pairs: Vec<String> =
                        body.lines().filter_map(char_pair).map(|(a, b)| format!("{a} = shift+{b}")).collect();
                    page.keys.get_or_insert_with(Default::default).1 = pairs;
                }
            }
            "impl_item" if item.child_by_field_name("trait").is_none() => {
                let ty = item.child_by_field_name("type").map(|n| text(n, src)).unwrap_or_default();
                if let Some(body) = item.child_by_field_name("body") {
                    let mut c = body.walk();
                    for m in body.children(&mut c) {
                        if m.kind() == "function_item" && is_pub(m, src) && !hidden(m, src) {
                            push_method(page, &ty, m, src);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn push_method(page: &mut Page, owner: &str, m: tree_sitter::Node, src: &str) {
    let name = m.child_by_field_name("name").map(|n| text(n, src)).unwrap_or_default();
    if name.starts_with("__") {
        return;
    }
    let Some(l) = line(m, src) else { return };
    let map = if name.starts_with("on_") { &mut page.events } else { &mut page.methods };
    map.entry(owner.to_string()).or_default().push(l);
}

fn text(n: tree_sitter::Node, src: &str) -> String {
    src[n.byte_range()].to_string()
}

fn is_pub(n: tree_sitter::Node, src: &str) -> bool {
    let mut c = n.walk();
    n.children(&mut c).any(|k| k.kind() == "visibility_modifier" && text(k, src) == "pub")
}

/// `#[doc(hidden)]` just above, or a name with `__`.
fn hidden(n: tree_sitter::Node, src: &str) -> bool {
    let name = n.child_by_field_name("name").map(|x| text(x, src)).unwrap_or_default();
    if name.starts_with("__") {
        return true;
    }
    let mut p = n.prev_sibling();
    while let Some(s) = p {
        match s.kind() {
            "attribute_item" if text(s, src).contains("doc(hidden)") => return true,
            "attribute_item" | "line_comment" | "block_comment" => p = s.prev_sibling(),
            _ => break,
        }
    }
    false
}

/// The shortest path to `name` of `module`: a parent module that re-exports it (`pub use
/// host::{input, ...}` in `element` makes `element::input` of `element::host::input`).
fn public_path(reexports: &BTreeMap<String, String>, module: &str, name: &str) -> String {
    let parts: Vec<&str> = module.split("::").filter(|p| !p.is_empty()).collect();
    for at in 0..parts.len() {
        let parent = parts[..at].join("::");
        let child = parts[at];
        let says = reexports.get(&parent).is_some_and(|t| {
            let words: Vec<&str> = t.split(|c: char| !(c.is_alphanumeric() || c == '_')).collect();
            words.contains(&child) && (words.contains(&name) || t.contains(&format!("{child}::*")))
        });
        if says {
            return if parent.is_empty() { name.to_string() } else { format!("{parent}::{name}") };
        }
    }
    format!("{module}::{name}")
}

/// Where a dependency's public item `name` is: the `use` line with its shortest public path
/// (through `pub use`), when the package defines it.
pub fn use_line(project: &Project, package: &str, name: &str) -> Option<String> {
    // Each name once per run: a verdict may ask for it from several errors.
    static SEEN: std::sync::Mutex<BTreeMap<(String, String), Option<String>>> =
        std::sync::Mutex::new(BTreeMap::new());
    let key = (package.to_string(), name.to_string());
    if let Some(v) = SEEN.lock().ok().and_then(|s| s.get(&key).cloned()) {
        return v;
    }
    let found = use_line_now(project, package, name);
    if let Ok(mut s) = SEEN.lock() {
        s.insert(key, found.clone());
    }
    found
}

/// `use_line`, read from the package's sources.
fn use_line_now(project: &Project, package: &str, name: &str) -> Option<String> {
    let (_, dir) = sources(project, &[package]).ok()?.into_iter().next()?;
    let mut files = vec![];
    let mut stack = vec![dir.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                files.push(p);
            }
        }
    }
    files.sort();
    let mut page = Page::default();
    let mut home: Option<String> = None;
    for f in &files {
        let module = f
            .strip_prefix(&dir)
            .unwrap_or(f)
            .with_extension("")
            .to_string_lossy()
            .replace('/', "::")
            .replace("::mod", "");
        let module = if module == "lib" { String::new() } else { module };
        let Ok(src) = std::fs::read_to_string(f) else { continue };
        read_file(&src, &module, &mut page);
        if home.is_none() && defines(&src, name) {
            home = Some(module);
        }
    }
    let module = home?;
    Some(format!("use {}::{};", package.replace('-', "_"), public_path(&page.reexports, &module, name)))
}

// contract defines
//   example defines("pub struct KeyOptions {", "KeyOptions") = true
//   example defines("pub struct KeyOptionsX;", "KeyOptions") = false
//   example defines("pub fn input() -> Input", "input") = true
//   example defines("fn input()", "input") = false
/// Whether a source defines a public item of that name.
pub fn defines(src: &str, name: &str) -> bool {
    ["struct", "enum", "fn", "trait", "type", "const", "static"].iter().any(|k| {
        let head = format!("pub {k} {name}");
        src.match_indices(&head)
            .any(|(i, _)| !src[i + head.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    })
}

/// For a compile error that does not find a name (`unresolved import`, `cannot find ... in this
/// scope`): the `use` line where the dependency has it. A name with no crate is looked for in
/// the UI library of the project's kind.
pub fn compile_hint(project: &Project, message: &str) -> Option<String> {
    let mut out: Vec<String> = vec![];
    for l in message.lines() {
        let (krate, name) = if let Some(r) = l.split("unresolved import `").nth(1) {
            let path = r.split('`').next().unwrap_or("");
            (path.split("::").next().map(String::from), path.rsplit("::").next().unwrap_or("").to_string())
        } else if let Some(r) =
            l.split("cannot find ").nth(1).filter(|r| r.contains(" in this scope") || r.contains(" in crate"))
        {
            let name = r.split('`').nth(1).unwrap_or("").to_string();
            (r.split(" in crate `").nth(1).and_then(|c| c.split('`').next()).map(String::from), name)
        } else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let packages: Vec<String> = match krate.filter(|k| !["crate", "self", "super"].contains(&k.as_str()))
        {
            Some(k) => vec![k.replace('_', "-"), k],
            None if project.rules.ui.kind.as_deref() == Some("nsh") => vec!["nsh-core".to_string()],
            None => vec![],
        };
        if let Some(u) = packages.iter().find_map(|p| use_line(project, p, &name)) {
            let h = format!("nodewise: `{name}` is at `{u}` (nodewise.use_add(module, path) adds it)");
            if !out.contains(&h) {
                out.push(h);
            }
        }
    }
    (!out.is_empty()).then(|| out.join("\n"))
}

/// The hints nodewise can add to failed checks: where a name that is not found is.
pub fn add_hints(project: &Project, results: &mut [crate::check::CheckResult]) {
    // One look per message: many checks share one compile error.
    let mut hints: BTreeMap<String, Option<String>> = BTreeMap::new();
    for r in results.iter_mut().filter(|r| r.status != crate::check::Status::Passed) {
        let Some(m) = r.message.clone() else { continue };
        // A key pressed in a field goes to the field: a window key fires there only when told to.
        if project.rules.ui.kind.as_deref() == Some("nsh")
            && r.check.starts_with("ui")
            && r.text.contains("on focus(")
            && r.text.contains("key(")
            && !m.contains("nodewise: a key")
        {
            let uses: Vec<String> =
                ["KeyOptions", "When"].iter().filter_map(|n| use_line(project, "nsh-core", n)).collect();
            r.message = Some(format!(
                "{m}\nnodewise: a key pressed while a field has the focus goes to the field; a key the window binds fires there only with `on_key_with(\"<key>\", KeyOptions {{ when: When::Always, ..Default::default() }}, ...)`{}",
                if uses.is_empty() { String::new() } else { format!(" ({})", uses.join(" ")) }
            ));
            continue;
        }
        if !(m.contains("unresolved import") || m.contains("cannot find ")) {
            continue;
        }
        let hint = hints.entry(m.clone()).or_insert_with(|| compile_hint(project, &m)).clone();
        if let Some(h) = hint {
            r.message = Some(format!("{m}\n{h}"));
        }
    }
}

// contract char_pair
//   example char_pair("    ('\"', '\\''),") = ("\"", "'")
//   example char_pair("    ('|', '\\\\'),") = ("|", "\\")
//   example char_pair("    ('(', '9'),") = ("(", "9")
/// A line `('+', '='),` as its two characters.
fn char_pair(line: &str) -> Option<(String, String)> {
    let inner = line.trim().strip_prefix('(')?.trim_end_matches(',').strip_suffix(')')?;
    let lit = |t: &str| -> Option<(String, usize)> {
        let t = t.strip_prefix('\'')?;
        let (c, len) = if let Some(rest) = t.strip_prefix('\\') {
            (rest.chars().next()?.to_string(), 2 + rest.chars().next()?.len_utf8())
        } else {
            let c = t.chars().next()?;
            (c.to_string(), 1 + c.len_utf8())
        };
        t[len - 1..].starts_with('\'').then_some((c, len + 1))
    };
    let (a, used) = lit(inner)?;
    let rest = inner[used..].trim_start().strip_prefix(',')?.trim_start();
    let (b, _) = lit(rest)?;
    Some((a, b))
}

/// `name(params) -> Ret — first doc line`, on one line.
fn line(n: tree_sitter::Node, src: &str) -> Option<String> {
    let name = text(n.child_by_field_name("name")?, src);
    let params = n.child_by_field_name("parameters").map(|p| text(p, src)).unwrap_or_default();
    let ret =
        n.child_by_field_name("return_type").map(|r| format!(" -> {}", text(r, src))).unwrap_or_default();
    let generics = n.child_by_field_name("type_parameters").map(|g| text(g, src)).unwrap_or_default();
    let sig = format!("{name}{generics}{params}{ret}").split_whitespace().collect::<Vec<_>>().join(" ");
    let doc = doc_line(n, src);
    Some(if doc.is_empty() { sig } else { format!("{sig} — {doc}") })
}

/// The first line of the `///` doc above a node.
fn doc_line(n: tree_sitter::Node, src: &str) -> String {
    let mut docs = vec![];
    let mut p = n.prev_sibling();
    while let Some(s) = p {
        match s.kind() {
            "line_comment" => {
                let t = text(s, src);
                match t.strip_prefix("///") {
                    Some(d) => docs.push(d.trim().to_string()),
                    None => break,
                }
                p = s.prev_sibling();
            }
            "attribute_item" => p = s.prev_sibling(),
            _ => break,
        }
    }
    docs.reverse();
    // The first sentence of the first paragraph.
    let para: Vec<String> = docs.into_iter().take_while(|l| !l.is_empty()).collect();
    let joined = para.join(" ");
    match joined.find(". ") {
        Some(i) => joined[..=i].to_string(),
        None => joined,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_line_is_the_signature_and_the_doc_s_first_sentence() {
        let src = "/// A text field. It edits one line.\npub fn input() -> Input { todo!() }\n#[doc(hidden)]\npub fn secret() {}\npub trait Styled { /// Children in a row.\n fn flex_row(mut self) -> Self { self }\n fn on_click(self, f: F) -> Self; }\n";
        let mut page = Page::default();
        read_file(src, "element", &mut page);
        assert_eq!(page.functions["element"], ["input() -> Input — A text field."]);
        assert_eq!(page.methods["trait Styled"], ["flex_row(mut self) -> Self — Children in a row."]);
        assert_eq!(page.events["trait Styled"], ["on_click(self, f: F) -> Self"]);
        assert_eq!(char_pair("    ('(', '9'),"), Some(("(".into(), "9".into())));
        assert_eq!(char_pair("    ('|', '\\\\'),"), Some(("|".into(), "\\".into())));
        assert_eq!(char_pair("    ('\"', '\\''),"), Some(("\"".into(), "'".into())));
    }
}
