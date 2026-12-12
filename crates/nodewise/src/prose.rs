//! The prose agents read (the skill, the docs): every `nodewise <command>` and `nodewise.<op>(` it names
//! must be one nodewise has. The files are `[prose] paths` in nodewise.toml (folders or files, from the
//! project's root), less `[prose] except` (a history that names removed commands).

use std::path::{Path, PathBuf};

use crate::check::{CheckResult, Status};
use nodewise_core::config::Project;

// contract names_in
//   example names_in("run `nodewise check --all` then `nodewise.body_set(n, b)`") = [["command", "check"], ["op", "body_set"]]
//   example names_in("`nodewise spec add design.js`") = [["command", "spec add"]]
//   example names_in("`nodewise <command>` and `nodewise.<op>(`") = []
//   example names_in("no nodewise here, cosine(x)") = []
/// The commands (`nodewise check`, two words for a command with its own: `nodewise spec add`) and ops
/// (`nodewise.body_set(`) a line names, as `[kind, name]`.
pub fn names_in(line: &str) -> Vec<[String; 2]> {
    let mut out = vec![];
    for (i, span) in line.split('`').enumerate() {
        let span = span.trim();
        if i % 2 == 1 {
            if let Some(rest) = span.strip_prefix("nodewise ") {
                let words: Vec<&str> = rest
                    .split_whitespace()
                    .take_while(|w| w.chars().all(|c| c.is_ascii_lowercase() || c == '-'))
                    .take(2)
                    .collect();
                if let Some(first) = words.first().filter(|w| !w.starts_with('-')) {
                    let two = words.get(1).filter(|w| !w.starts_with('-')).map(|w| format!("{first} {w}"));
                    out.push(["command".to_string(), two.unwrap_or_else(|| first.to_string())]);
                }
            }
        }
        let mut at = 0;
        while let Some(k) = span[at..].find("nodewise.") {
            let start = at + k + "nodewise.".len();
            let name: String =
                span[start..].chars().take_while(|c| c.is_ascii_lowercase() || *c == '_').collect();
            let before_ok =
                at + k == 0 || !span[..at + k].ends_with(|c: char| c.is_alphanumeric() || c == '_');
            if before_ok && !name.is_empty() && span[start + name.len()..].starts_with('(') {
                out.push(["op".to_string(), name]);
            }
            at = start;
        }
    }
    out.dedup();
    out
}

/// The commands nodewise has: each subcommand, and `<command> <sub>` for those with their own.
fn commands() -> Vec<String> {
    let cmd = <crate::Cli as clap::CommandFactory>::command();
    let mut out = vec![];
    for c in cmd.get_subcommands() {
        out.push(c.get_name().to_string());
        for s in c.get_subcommands() {
            out.push(format!("{} {}", c.get_name(), s.get_name()));
        }
    }
    out
}

fn files(project: &Project, key: &str) -> Vec<PathBuf> {
    let text = std::fs::read_to_string(project.root.join("nodewise.toml")).unwrap_or_default();
    let v: toml::Value = toml::from_str(&text).unwrap_or(toml::Value::Table(Default::default()));
    let mut out = vec![];
    for p in v
        .get("prose")
        .and_then(|p| p.get(key))
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str())
    {
        let at = project.root.join(p);
        if at.is_dir() {
            out.extend(
                walkdir::WalkDir::new(&at)
                    .into_iter()
                    .flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
                    .map(|e| e.path().to_path_buf()),
            );
        } else if at.is_file() {
            out.push(at);
        }
    }
    out.into_iter().map(|p| p.canonicalize().unwrap_or(p)).collect()
}

/// One failed check per command or op the prose names that nodewise does not have; one passed check
/// when all are there. None when nodewise.toml names no prose.
pub fn check(project: &Project) -> Vec<CheckResult> {
    let except = files(project, "except");
    let all = files(project, "paths");
    if all.is_empty() {
        return vec![];
    }
    let commands = commands();
    let ops: Vec<&str> = crate::api::ops().iter().map(|o| o.def.name).collect();
    let mut out = vec![];
    let mut named = 0;
    for f in all.iter().filter(|f| !except.contains(f)) {
        let text = std::fs::read_to_string(f).unwrap_or_default();
        let rel = f
            .strip_prefix(project.root.parent().unwrap_or(Path::new("/")))
            .unwrap_or(f)
            .display()
            .to_string();
        for (i, line) in text.lines().enumerate() {
            for [kind, name] in names_in(line) {
                named += 1;
                let first = name.split(' ').next().unwrap_or("");
                let known = if kind == "op" {
                    ops.contains(&name.as_str())
                } else {
                    commands.contains(&name)
                        || commands.iter().any(|c| c == first)
                            && !commands.iter().any(|c| c.starts_with(&format!("{first} ")))
                };
                if !known {
                    out.push(CheckResult {
                        node: "prose".into(),
                        check: format!("prose {rel}:{}", i + 1),
                        text: line.trim().chars().take(120).collect(),
                        status: Status::Failed,
                        ms: 0.0,
                        message: Some(format!(
                            "{rel}:{} names {} `{}`, which nodewise does not have",
                            i + 1,
                            kind,
                            if kind == "op" {
                                format!("nodewise.{name}(")
                            } else {
                                format!("nodewise {name}")
                            }
                        )),
                    });
                }
            }
        }
    }
    if out.is_empty() {
        out.push(CheckResult {
            node: "prose".into(),
            check: "prose".into(),
            text: format!("{named} commands and calls named in the prose"),
            status: Status::Passed,
            ms: 0.0,
            message: None,
        });
    }
    out
}
