//! Contracts for the program's own commands: "this command line, in this project, prints this
//! and exits with that". Case files are in the folder `[program] commands` of nodewise.toml names
//! (`*.cmd`); `check --all` runs each with the program being checked, in a scratch copy of its
//! project, so `nodewise promote` runs the new build's cases.
//!
//! A case file holds cases, one after another:
//!
//! ```text
//! # What the case shows (comments are free).
//! in projects/no-program          (optional: a folder, from the case file's, copied as the project)
//! $ nodewise promote --back            (the command line; `nodewise` is the program checked)
//! > error: nodewise.toml names no ...  (what it prints, stdout then stderr, without the `time:` line)
//! exit 1                          (its exit code)
//! ```

use std::path::{Path, PathBuf};

use crate::check::{CheckResult, Status};
use nodewise_core::config::Project;

/// One case: where it is written, its project folder, its words, what it prints, its exit code.
pub struct Case {
    pub file: String,
    pub line: usize,
    pub project: Option<String>,
    pub args: Vec<String>,
    pub out: Vec<String>,
    pub exit: i32,
}

// contract split_args
//   example split_args("body set parse '{ 1 }'") = ["body", "set", "parse", "{ 1 }"]
//   example split_args("run -e \"nodewise.find(\\\"a b\\\")\"") = ["run", "-e", "nodewise.find(\"a b\")"]
//   example split_args("  check   --all ") = ["check", "--all"]
//   example split_args("") = []
/// A command line's words, as a shell splits them: quotes group, `\\` escapes in double quotes.
pub fn split_args(line: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut has = false;
    let mut chars = line.chars();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, ' ' | '\t') => {
                if has {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            (None, '\'' | '"') => {
                quote = Some(c);
                has = true;
            }
            (Some(q), c) if c == q => quote = None,
            (Some('"') | None, '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
                has = true;
            }
            (_, c) => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has {
        out.push(cur);
    }
    out
}

/// The cases of one file's text.
pub fn parse_cases(file: &str, text: &str) -> Vec<Case> {
    let mut out: Vec<Case> = vec![];
    let mut project = None;
    for (i, l) in text.lines().enumerate() {
        if let Some(p) = l.strip_prefix("in ") {
            project = Some(p.trim().to_string());
        } else if let Some(cmd) = l.strip_prefix("$ nodewise") {
            out.push(Case {
                file: file.to_string(),
                line: i + 1,
                project: project.take(),
                args: split_args(cmd),
                out: vec![],
                exit: 0,
            });
        } else if let Some(c) = out.last_mut() {
            if let Some(o) = l.strip_prefix("> ").or((l == ">").then_some("")) {
                c.out.push(o.to_string());
            } else if let Some(e) = l.strip_prefix("exit ") {
                c.exit = e.trim().parse().unwrap_or(0);
            }
        }
    }
    out
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    for e in walkdir::WalkDir::new(from).into_iter().flatten() {
        let rel = e.path().strip_prefix(from).unwrap_or(e.path());
        let dest = to.join(rel);
        if e.file_type().is_dir() {
            std::fs::create_dir_all(&dest)?;
        } else {
            std::fs::copy(e.path(), &dest)?;
        }
    }
    Ok(())
}

fn cases_dir(project: &Project) -> Option<PathBuf> {
    let text = std::fs::read_to_string(project.root.join("nodewise.toml")).ok()?;
    let v: toml::Value = toml::from_str(&text).ok()?;
    let d = v.get("program")?.get("commands")?.as_str()?;
    Some(project.root.join(d))
}

/// Runs one case with this program, in a fresh scratch folder; the failure message when it
/// prints or exits otherwise.
fn run_case(project: &Project, dir: &Path, n: usize, c: &Case) -> Option<String> {
    let scratch = project.target_dir().join("nodewise-command-cases").join(n.to_string());
    std::fs::remove_dir_all(&scratch).ok();
    if let Err(e) = std::fs::create_dir_all(&scratch) {
        return Some(format!("cannot make {}: {e}", scratch.display()));
    }
    if let Some(p) = &c.project {
        if let Err(e) = copy_dir(&dir.join(p), &scratch) {
            return Some(format!("cannot copy the project {p}: {e}"));
        }
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return Some(format!("cannot find the program: {e}")),
    };
    let out = match std::process::Command::new(exe).args(&c.args).current_dir(&scratch).output() {
        Ok(o) => o,
        Err(e) => return Some(format!("cannot run it: {e}")),
    };
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let dir_s = scratch.to_string_lossy().to_string();
    let got: Vec<String> =
        text.lines().filter(|l| !l.starts_with("time: ")).map(|l| l.replace(&dir_s, "{dir}")).collect();
    let code = out.status.code().unwrap_or(-1);
    std::fs::remove_dir_all(&scratch).ok();
    if got == c.out && code == c.exit {
        return None;
    }
    let mut msg = String::new();
    if code != c.exit {
        msg.push_str(&format!("exit {code}, expected {}\n", c.exit));
    }
    if got != c.out {
        msg.push_str("it printed:\n");
        for l in &got {
            msg.push_str(&format!("> {l}\n"));
        }
    }
    Some(msg.trim_end().to_string())
}

/// One check per case of the project's command contracts; none when nodewise.toml names no folder.
pub fn check(project: &Project) -> Vec<CheckResult> {
    let Some(dir) = cases_dir(project) else { return vec![] };
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "cmd"))
        .collect();
    files.sort();
    let mut out = vec![];
    let mut n = 0;
    for f in files {
        let rel = f.strip_prefix(&project.root).unwrap_or(&f).display().to_string();
        let text = std::fs::read_to_string(&f).unwrap_or_default();
        for c in parse_cases(&rel, &text) {
            n += 1;
            let started = std::time::Instant::now();
            let failed = run_case(project, &dir, n, &c);
            out.push(CheckResult {
                node: "commands".into(),
                check: format!("command {}:{}", c.file, c.line),
                text: format!("nodewise {}", c.args.join(" ")),
                status: if failed.is_some() { Status::Failed } else { Status::Passed },
                ms: started.elapsed().as_secs_f64() * 1000.0,
                message: failed,
            });
        }
    }
    out
}
