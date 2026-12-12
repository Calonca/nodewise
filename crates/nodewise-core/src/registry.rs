//! The components the harness can render, written by nodewise (`[ui.registry]`): a new component needs
//! no line in a registry kept by hand. The list is `.nodewise/components.rs`; the crate it names puts it
//! in itself with a build script, as a module that calls its components by their crate paths.

use std::collections::BTreeMap;

use anyhow::Result;

use crate::config::Project;
use crate::db::{Db, Kind, Node};
use crate::rustgen::{head_args, strip_ref};

pub fn path(project: &Project) -> std::path::PathBuf {
    project.state_dir().join("components.rs")
}

/// Why a component has no arm, by node id.
pub type Skipped = BTreeMap<String, String>;

/// Writes the list (only when it changed, so the crate rebuilds only then). Returns the components
/// it could not list, with the reason.
pub fn write(project: &Project, db: &Db) -> Result<Skipped> {
    let mut skipped = Skipped::new();
    let Some(reg) = &project.rules.ui.registry else { return Ok(skipped) };
    let want_ret = reg.returns.rsplit("::").next().unwrap_or(&reg.returns).to_string();
    let mut arms = vec![];
    let mut ids = vec![];
    // Components, and functions with UI examples (one that sets up the window and returns `()`).
    let has_ui = |n: &Node| {
        n.kind == Kind::Function
            && n.contract
                .as_ref()
                .and_then(|c| nodewise_contract::parse_contract(&c.text).ok())
                .is_some_and(|c| !c.ui.is_empty() || c.size.is_some())
    };
    let mut comps: Vec<&Node> = db.nodes.iter().filter(|n| n.kind == Kind::Component || has_ui(n)).collect();
    comps.sort_by(|a, b| a.id.cmp(&b.id));
    for n in comps {
        if n.krate != reg.krate {
            skipped.insert(
                n.id.clone(),
                format!("it is in {}; the harness's list holds the components of {}", n.krate, reg.krate),
            );
            continue;
        }
        match arm(project, n, reg, &want_ret) {
            Ok(a) => {
                arms.push(a);
                ids.push(n.id.clone());
            }
            Err(why) => {
                skipped.insert(n.id.clone(), why);
            }
        }
    }
    let text = format!(
        "// Written by nodewise before each harness build: every component of {} it can call with the\n\
         // harness's values, by node id. Do not edit; `[ui.registry]` in nodewise.toml says how it is made.\n\
         #[allow(unused_variables, unreachable_patterns, unreachable_code)]\n\
         pub fn render(id: &str, {}) -> Option<{}> {{\n    Some(match id {{\n{}        _ => return None,\n    }})\n}}\n",
        reg.krate,
        reg.args,
        reg.returns,
        arms.iter().map(|a| format!("        {a}\n")).collect::<String>()
    ) + &state_code(db, reg, &ids)
        + &crate::statecode::code(project, db, reg);
    let p = path(project);
    if std::fs::read_to_string(&p).ok().as_deref() != Some(text.as_str()) {
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(&p, text)?;
    }
    Ok(skipped)
}

/// The state's type, a fresh state, and the ids in the list, for a harness that knows no app.
fn state_code(db: &Db, reg: &crate::config::Registry, ids: &[String]) -> String {
    let ty = reg.args.split_once(':').map(|(_, t)| t.trim().to_string()).unwrap_or_default();
    if ty.is_empty() {
        return String::new();
    }
    let short = ty.rsplit("::").next().unwrap_or(&ty).to_string();
    let has_new = db.nodes.iter().any(|n| {
        n.owner.as_deref() == Some(short.as_str()) && n.name == format!("{short}.new") && n.params.is_empty()
    });
    format!(
        "/// The state the components take.\npub type State = {ty};\n\
         /// A fresh state, as a scene starts with.\npub fn new_state() -> State {{ {} }}\n\
         /// The components `render` knows, by node id.\npub const COMPONENTS: &[&str] = &[{}];\n\
         /// For `nodewise picture --window`: the calls in `NODEWISE_START` (one a line: the method's name and its\n\
         /// arguments, split by \\u{{1f}}) made on the program's state as it starts.\n\
         pub fn start(state: State) {{\n\
         \x20   let Ok(text) = std::env::var(\"NODEWISE_START\") else {{ return }};\n\
         \x20   for line in text.lines().filter(|l| !l.is_empty()) {{\n\
         \x20       let mut parts = line.split('\\u{{1f}}');\n\
         \x20       let name = parts.next().unwrap_or(\"\");\n\
         \x20       let args: Vec<J> = parts.map(|a| J::Str(a.to_string())).collect();\n\
         \x20       if !matches!(name, \"new\" | \"default\") {{ match call(state, name, &args) {{ Some(Ok(())) => {{}} Some(Err(e)) => eprintln!(\"nodewise-start-failed: {{name}}: {{e}}\"), None => eprintln!(\"nodewise-start-failed: {{name}}: the state has no such method\") }} }}\n\
         \x20   }}\n\
         \x20   eprintln!(\"nodewise-start-done\");\n\
         }}\n",
        if has_new { format!("{ty}::new()") } else { "Default::default()".into() },
        ids.iter().map(|i| format!("{i:?}")).collect::<Vec<_>>().join(", ")
    )
}

/// Whether a component is the program's window (`desktop::window()` in its body): a stage cannot
/// hold a window, so it is shot as the real program, with `nodewise picture --window`.
pub fn is_window(project: &Project, n: &Node) -> bool {
    std::fs::read(project.root.join(&n.file))
        .ok()
        .and_then(|b| {
            b.get(n.body.start_byte..n.body.end_byte).map(|s| String::from_utf8_lossy(s).into_owned())
        })
        .is_some_and(|body| opens_window(&body))
}

/// `desktop::window()`, or `window()` called bare (imported); not `look::window()`, a colour.
fn opens_window(body: &str) -> bool {
    body.match_indices("window()").any(|(i, _)| {
        let before = &body[..i];
        before.ends_with("desktop::")
            || !before
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == ':' || c == '.')
    })
}

fn arm(project: &Project, n: &Node, reg: &crate::config::Registry, want_ret: &str) -> Result<String, String> {
    let ret = n.returns.as_deref().unwrap_or("()");
    let unit = ret.trim() == "()" && !reg.empty.is_empty();
    if is_window(project, n) {
        return Err("it is the program's window, which a stage cannot hold: `nodewise picture --window` shoots the real program; the view in it is `[ui] app` and is pictured as a component".into());
    }
    let wrapped = !unit && head_args(strip_ref(ret)).0.rsplit("::").next() != Some(want_ret);
    if wrapped && (reg.wrap.is_empty() || !ret.trim().starts_with("impl ")) {
        return Err(format!(
            "it returns `{ret}`, and the harness's list gives `{}` (or an `impl` of what it holds)",
            reg.returns
        ));
    }
    if !reachable(project, n) {
        return Err(format!(
            "the crate root cannot reach it: `nodewise.visibility_set(\"{}\", \"crate\")` makes it reachable",
            n.name
        ));
    }
    let mut vals = vec![];
    for p in &n.params {
        let t = strip_ref(&p.ty);
        let last = head_args(t).0.rsplit("::").next().unwrap_or(t).to_string();
        // By the whole type (`&'static str`, `ReadSignal<Entry>`), then by its last name.
        let whole: String = p.ty.split_whitespace().collect::<Vec<_>>().join(" ");
        let found =
            reg.values.get(&whole).or_else(|| reg.values.get(t.trim())).or_else(|| reg.values.get(&last));
        let Some(v) = found else {
            return Err(format!(
                "it takes `{}: {}`, which the harness has no value for (`[ui.registry] values` names {})",
                p.name,
                p.ty,
                reg.values.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        };
        let by_whole = reg.values.contains_key(&whole) || reg.values.contains_key(t.trim());
        vals.push(if p.ty.trim().starts_with('&') && !by_whole { format!("&{v}") } else { v.clone() });
    }
    let call = if n.module.is_empty() {
        format!("crate::{}", n.name)
    } else {
        format!("crate::{}::{}", n.module, n.name)
    };
    let call = format!("{call}({})", vals.join(", "));
    let root = project.rules.ui.app.as_deref().is_some_and(|a| a == n.id || a == n.name);
    let call = match (wrapped, root && !reg.wrap_root.is_empty()) {
        (false, _) => call,
        (true, true) => reg.wrap_root.replacen("{}", &call, 1),
        (true, false) => reg.wrap.replacen("{}", &call, 1),
    };
    let around =
        reg.around.get(&n.id).map(|a| format!("{}; ", a.trim().trim_end_matches(';'))).unwrap_or_default();
    Ok(if unit {
        format!("{:?} => {{ {around}{call}; {} }},", n.id, reg.empty)
    } else if around.is_empty() {
        format!("{:?} => {call},", n.id)
    } else {
        format!("{:?} => {{ {around}{call} }},", n.id)
    })
}

/// Whether code at the crate root can call `n`: a node of the root module, or a `pub`/`pub(crate)`
/// one whose modules below the first are declared `pub` or `pub(crate)` too.
pub fn reachable(project: &Project, n: &Node) -> bool {
    if n.module.is_empty() {
        return true;
    }
    let sig = n.signature.trim_start();
    let visible = sig.starts_with("pub ")
        || sig.starts_with("pub(crate)")
        || (sig.starts_with("pub(super)") && !n.module.contains("::"));
    if !visible {
        return false;
    }
    let parts: Vec<&str> = n.module.split("::").collect();
    if parts.len() == 1 {
        return true;
    }
    // `a::b`: `mod b` in a's file must be pub or pub(crate).
    let Some(src) = n.file.find("/src/").map(|i| &n.file[..i + 5]) else { return false };
    let mut file = project.root.join(src).join(format!("{}.rs", parts[0]));
    if !file.is_file() {
        file = project.root.join(src).join(parts[0]).join("mod.rs");
    }
    let mut dir = project.root.join(src).join(parts[0]);
    for m in &parts[1..] {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let ok = text
            .lines()
            .map(str::trim)
            .any(|l| l == format!("pub mod {m};") || l == format!("pub(crate) mod {m};"));
        if !ok {
            return false;
        }
        file = if dir.join(format!("{m}.rs")).is_file() {
            dir.join(format!("{m}.rs"))
        } else {
            dir.join(m).join("mod.rs")
        };
        dir = dir.join(m);
    }
    true
}

/// Whether a PNG is all one color: the component drew nothing on its stage.
pub fn blank(png: &[u8]) -> bool {
    let decoder = png::Decoder::new(std::io::Cursor::new(png));
    let Ok(mut reader) = decoder.read_info() else { return false };
    let mut buf = vec![0; reader.output_buffer_size()];
    let Ok(info) = reader.next_frame(&mut buf) else { return false };
    let bpp = info.color_type.samples() * if info.bit_depth == png::BitDepth::Sixteen { 2 } else { 1 };
    let data = &buf[..info.buffer_size()];
    if bpp == 0 || data.len() < bpp {
        return false;
    }
    let first = &data[..bpp];
    data.chunks(bpp).all(|px| px == first)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_window_is_opened_by_window_not_by_a_colour_named_window() {
        assert!(super::opens_window("{ desktop::window().id(\"main\") }"));
        assert!(super::opens_window("{ let a = 1; window().title(t) }"));
        assert!(!super::opens_window("{ view().bg(look::window()) }"));
        assert!(!super::opens_window("{ let (w, h) = window_size(); }"));
    }
}
