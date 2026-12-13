//! Rust files a change wrote, formatted as the project formats its own: `rustfmt` with the project's
//! `rustfmt.toml` and the edition of the file's package. Only those files, never the whole project.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::Result;

use nodewise_core::config::Project;

/// Formats the Rust files the open change has written, as part of the change.
pub fn written(project: &Project) -> Result<()> {
    let mut formatted = false;
    for path in crate::journal::written_now() {
        if path.extension().is_none_or(|x| x != "rs") || !path.is_file() {
            continue;
        }
        let src = std::fs::read_to_string(&path)?;
        // A file the change made keeps its `use` lines in the order they were given.
        let made = matches!(crate::journal::pending().get(&path), Some(None));
        match rustfmt(project, &path, &src, made) {
            Ok(text) if text != src => {
                crate::journal::write(&path, text)?;
                formatted = true;
            }
            Ok(_) => {}
            Err(Failed::Missing) => {
                eprintln!(
                    "nodewise: rustfmt is not installed, so what was written is not formatted (`rustup component add rustfmt`)"
                );
                break;
            }
            Err(Failed::Says(why)) => eprintln!(
                "nodewise: {} is not formatted: {why}",
                path.strip_prefix(&project.root).unwrap_or(&path).display()
            ),
        }
    }
    if formatted {
        crate::index::open_after(project, "written by nodewise")?;
    }
    Ok(())
}

enum Failed {
    Missing,
    Says(String),
}

/// The text of `path` as `rustfmt` gives it. From its input, not by name: named a file, it formats
/// the modules below it too. `keep_imports`: the `use` lines stay in their order.
fn rustfmt(project: &Project, path: &Path, src: &str, keep_imports: bool) -> Result<String, Failed> {
    let says = |e: std::io::Error| Failed::Says(e.to_string());
    let mut cmd = Command::new("rustfmt");
    if let Some(edition) = edition(project, path) {
        cmd.args(["--edition", &edition]);
    }
    if keep_imports {
        cmd.args(["--config", "reorder_imports=false"]);
    }
    // It looks for `rustfmt.toml` from the folder it runs in.
    cmd.current_dir(path.parent().unwrap_or(&project.root));
    let child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let mut child = match child {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Failed::Missing),
        r => r.map_err(says)?,
    };
    // Its whole input is read before anything comes out. One that stops early says why below.
    let _ = child.stdin.take().map(|mut i| i.write_all(src.as_bytes()));
    let out = child.wait_with_output().map_err(says)?;
    if out.status.success() {
        return String::from_utf8(out.stdout).map_err(|e| Failed::Says(e.to_string()));
    }
    let err = String::from_utf8_lossy(&out.stderr);
    // rustup's stand-in for a component that is not there.
    if err.contains("is not installed") {
        return Err(Failed::Missing);
    }
    Err(Failed::Says(
        err.lines().find(|l| !l.trim().is_empty()).unwrap_or("rustfmt said nothing").to_string(),
    ))
}

/// The edition of the package that holds `path`, its workspace's when it takes that.
fn edition(project: &Project, path: &Path) -> Option<String> {
    let tables = path
        .ancestors()
        .skip(1)
        .take_while(|d| d.starts_with(&project.root))
        .filter_map(|d| std::fs::read_to_string(d.join("Cargo.toml")).ok()?.parse::<toml::Table>().ok());
    let mut inherited = false;
    for t in tables {
        if !inherited && let Some(p) = t.get("package") {
            match p.get("edition") {
                Some(toml::Value::String(e)) => return Some(e.clone()),
                Some(_) => inherited = true,
                None => return Some("2015".into()),
            }
        }
        if inherited
            && let Some(e) = t.get("workspace").and_then(|w| w.get("package")?.get("edition")?.as_str())
        {
            return Some(e.to_string());
        }
    }
    None
}
