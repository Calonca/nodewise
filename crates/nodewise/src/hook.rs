//! The hook that keeps a coding agent's plain edit tools off a project's source files while nodewise is
//! active there, and `nodewise setup`, which installs it.
//!
//! The agent runs `nodewise hook` before each tool call (a PreToolUse hook), with the call as JSON on
//! stdin. Exit 0 lets the call go; exit 2 blocks it, and what is printed on stderr is shown to the
//! agent. The system is active in a project when `.nodewise/active` exists next to its `nodewise.toml`.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use nodewise_core::config::{Project, RULES_FILE};

const BLOCK_MESSAGE: &str = "This project's code is kept by nodewise: plain edits of its source files are blocked.
Change code through a nodewise script instead (all or nothing, one verdict; `nodewise api` lists the calls):
  nodewise spec add design.js                   a design: nodes with signatures and contracts, no bodies
  nodewise run script.js                        any changes: nodewise.node_add(module, code), nodewise.body_set,
                                           nodewise.example_add, nodewise.node_remove, nodewise.rename, ...
  nodewise run -e 'nodewise.body_set(\"f\", \"{ 1 }\")'  one small change
  nodewise check [<node>]                       run the generated checks
Find nodes with `nodewise find <text>` and `nodewise show <node>`.";

const READ_MESSAGE: &str = "This project's code is kept by nodewise: read it through nodewise, not from its source files.
  nodewise show <node|module|file.rs>[:A-B]   node (code or outline), module, or any .rs file slice
  nodewise find <text>                        names, fields, modules, code lines, and docs/skill/toml
  nodewise context <names> \"<texts>\"          relevant nodes and matching lines in one call
  nodewise callers <node> [--lines]           callers (with call-site lines)
  nodewise diff [<commit>]                    the change as a plain diff;  nodewise undo: takes back the last change
Docs, the skill, config, logs, build output and `git status` stay readable.";

/// The project with nodewise active that holds `path`, if any.
fn active_project_of(path: &Path) -> Option<PathBuf> {
    let mut at = path.parent();
    while let Some(d) = at {
        if d.join(RULES_FILE).is_file() {
            return is_active(d).then(|| d.to_path_buf());
        }
        at = d.parent();
    }
    None
}

/// Whether nodewise keeps the project at `root`: `nodewise setup` marked it (`.nodewise/active`), here or in the
/// repository's main checkout. `.nodewise/` is not in git, so another worktree of the same branch (one
/// under `.wt/`, say) has no mark of its own; it is the same project, kept the same way.
fn is_active(root: &Path) -> bool {
    if root.join(".nodewise/active").is_file() {
        return true;
    }
    let Ok(p) = Project::open(root) else { return false };
    let main = p.main_checkout_root();
    main != root && main.join(".nodewise/active").is_file()
}

/// The project (nodewise active or, with `any`, just a `nodewise.toml`) that holds `path`.
fn project_of(path: &Path, any: bool) -> Option<PathBuf> {
    let mut at = Some(path);
    while let Some(d) = at {
        // A copy under `.nodewise/` (check, debug, isolate) has a rules file too: its project is above.
        if d.join(RULES_FILE).is_file() && !d.components().any(|c| c.as_os_str() == ".nodewise") {
            return (any || is_active(d)).then(|| d.to_path_buf());
        }
        at = d.parent();
    }
    None
}

/// Whether reading `path` reads code nodewise keeps: a Rust source file of a project, not excluded,
/// or its copy under `.nodewise/` (the generated `__nodewise_*` files stay readable).
fn kept_source(path: &Path, any: bool) -> Option<PathBuf> {
    if !crate::ecma::kept_ext(path) {
        return None;
    }
    let root = project_of(path.parent()?, any)?;
    let rel = path.strip_prefix(&root).ok()?;
    if rel.starts_with(".nodewise") {
        let name = path.file_name()?.to_string_lossy();
        return (!name.starts_with("__nodewise") && rel.components().count() > 2).then_some(root);
    }
    let p = Project::open(&root).ok()?;
    (!p.is_excluded(rel) && crate::ecma::keeps(&p, path)).then_some(root)
}

/// Whether searching the folder `dir` reads code nodewise keeps (it is in a project).
fn kept_folder(dir: &Path, any: bool) -> bool {
    if !dir.is_dir() {
        return false;
    }
    // Only a folder with kept code under it: docs, the skill, notes and config are searched freely.
    // A folder's files of one kind are kept or not together: one answer per folder and kind.
    let mut known: std::collections::HashMap<(PathBuf, bool), bool> = Default::default();
    let walker = walkdir::WalkDir::new(dir).into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !(e.depth() > 0
            && e.file_type().is_dir()
            && (n == "target" || n == ".git" || n == ".nodewise" || n == "node_modules"))
    });
    for (seen, e) in walker.flatten().enumerate() {
        // A tree too big to look through: taken as holding code.
        if seen > 50_000 {
            return true;
        }
        let p = e.path();
        if !e.file_type().is_file() || !crate::ecma::kept_ext(p) {
            continue;
        }
        let Some(parent) = p.parent() else { continue };
        let key = (parent.to_path_buf(), crate::ecma::is_code_file(p));
        let kept = *known.entry(key).or_insert_with(|| kept_source(p, any).is_some());
        if kept {
            return true;
        }
    }
    false
}

/// Whether a `git grep` reads kept code: unless its pathspecs (after `--`) keep it to other files
/// (`-- '*.md' '*.toml'`, `-- docs skill`, `-- ':!*.rs'`).
fn git_grep_reads_code(args: &[String], cwd: &Path, any: bool) -> bool {
    let Some(k) = args.iter().position(|a| a == "--") else { return kept_folder(cwd, any) };
    let specs = &args[k + 1..];
    if specs.is_empty() {
        return kept_folder(cwd, any);
    }
    let ext_of = |s: &str| s.rsplit_once("*.").map(|(_, e)| e.to_string());
    let (neg, pos): (Vec<&String>, Vec<&String>) =
        specs.iter().partition(|s| s.starts_with(":!") || s.starts_with(":^") || s.starts_with(":(exclude)"));
    let js =
        project_of(cwd, true).and_then(|r| Project::open(&r).ok()).is_some_and(|p| crate::ecma::is_js(&p));
    if pos.is_empty() {
        let out: Vec<String> = neg.iter().filter_map(|s| ext_of(s)).collect();
        let rs_out = out.iter().any(|e| e == "rs");
        let js_out = !js || out.iter().any(|e| e == "js");
        return !(rs_out && js_out) && kept_folder(cwd, any);
    }
    pos.iter().any(|s| {
        let s = s.trim_start_matches(":(glob)").trim_start_matches(":/");
        if let Some(e) = ext_of(s) {
            return e == "rs" || e == "js" || e == "mjs" || e.contains('*');
        }
        let base = s.split('*').next().unwrap_or(s);
        let p = absolute(&expand_home(base), cwd);
        if p.is_dir() {
            kept_folder(&p, any)
        } else {
            (s.contains('*') && kept_folder(p.parent().unwrap_or(cwd), any)) || kept_source(&p, any).is_some()
        }
    })
}

/// A shell word: its text without quotes, and whether any of it was quoted.
#[derive(Debug, Clone)]
struct Word {
    text: String,
    quoted: bool,
}

/// A command split into simple commands at unquoted `&&`, `||`, `;`, `|` and line ends, each a
/// list of words; heredoc bodies left out (they are data). Variables assigned in the command
/// (`C=/x/nodewise; $C show f.rs`) are put in where they are used as a program.
fn segments(cmd: &str) -> Vec<Vec<Word>> {
    let mut segs: Vec<Vec<Word>> = vec![];
    let mut cur: Vec<Word> = vec![];
    let mut word = String::new();
    let mut quoted = false;
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut heredoc: Option<String> = None;
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    let end_word = |cur: &mut Vec<Word>, word: &mut String, quoted: &mut bool, in_word: &mut bool| {
        if *in_word {
            cur.push(Word { text: std::mem::take(word), quoted: *quoted });
        }
        *quoted = false;
        *in_word = false;
    };
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' && i + 1 < chars.len() {
                i += 1;
                word.push(chars[i]);
            } else {
                word.push(c);
            }
            i += 1;
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                quoted = true;
                in_word = true;
            }
            '\\' if i + 1 < chars.len() => {
                i += 1;
                if chars[i] != '\n' {
                    word.push(chars[i]);
                    in_word = true;
                }
            }
            '\n' | ';' | '&' | '|' => {
                end_word(&mut cur, &mut word, &mut quoted, &mut in_word);
                // `2>&1`, `&>`: a redirection, not a separator.
                let redirect = c == '&'
                    && (cur.last().is_some_and(|w| !w.quoted && w.text.ends_with('>'))
                        || chars.get(i + 1) == Some(&'>'));
                if redirect {
                    word.push(c);
                    in_word = true;
                    i += 1;
                    continue;
                }
                if !cur.is_empty() {
                    segs.push(std::mem::take(&mut cur));
                }
                if c == '\n'
                    && let Some(tag) = heredoc.take()
                {
                    // Skip the body, up to the line that is the tag.
                    let rest: String = chars[i + 1..].iter().collect();
                    let mut skip = 0;
                    let mut found = false;
                    for line in rest.split_inclusive('\n') {
                        skip += line.chars().count();
                        if line.trim() == tag {
                            found = true;
                            break;
                        }
                    }
                    i += if found { skip } else { rest.chars().count() };
                }
            }
            c if c.is_whitespace() => end_word(&mut cur, &mut word, &mut quoted, &mut in_word),
            '<' if chars.get(i + 1) == Some(&'<') => {
                end_word(&mut cur, &mut word, &mut quoted, &mut in_word);
                let mut j = i + 2;
                while j < chars.len() && (chars[j] == '-' || chars[j] == '~' || chars[j] == ' ') {
                    j += 1;
                }
                let mut tag = String::new();
                while j < chars.len() && !chars[j].is_whitespace() && chars[j] != ';' {
                    if chars[j] != '\'' && chars[j] != '"' {
                        tag.push(chars[j]);
                    }
                    j += 1;
                }
                if !tag.is_empty() && !tag.starts_with('<') {
                    heredoc = Some(tag);
                }
                i = j;
                continue;
            }
            c => {
                word.push(c);
                in_word = true;
            }
        }
        i += 1;
    }
    end_word(&mut cur, &mut word, &mut quoted, &mut in_word);
    if !cur.is_empty() {
        segs.push(cur);
    }
    // Variables assigned in the command, put in where a program is named by one.
    let mut vars: std::collections::HashMap<String, String> = Default::default();
    for seg in &mut segs {
        for w in seg.iter() {
            if let Some((k, v)) = w.text.split_once('=')
                && !k.is_empty()
                && k.chars().all(|c| c.is_alphanumeric() || c == '_')
                && !w.text.starts_with('-')
            {
                vars.insert(k.to_string(), v.to_string());
            }
        }
        for w in seg.iter_mut() {
            if let Some(name) = w.text.strip_prefix('$') {
                let name = name.trim_start_matches('{').trim_end_matches('}');
                if let Some(v) = vars.get(name) {
                    w.text = v.clone();
                }
            }
        }
    }
    segs
}

/// The program of a simple command, past assignments and wrappers (`env`, `time`, `timeout 60`).
fn program(seg: &[Word]) -> Option<(usize, String)> {
    let mut i = 0;
    while i < seg.len() {
        let t = &seg[i].text;
        if t.contains('=') && !t.starts_with('-')
            || ["sudo", "command", "xargs", "time", "nice", "env", "exec"].contains(&t.as_str())
        {
            i += 1;
        } else if t == "timeout" {
            i += 2;
        } else {
            break;
        }
    }
    let prog = seg.get(i)?.text.rsplit('/').next().unwrap_or("").to_string();
    Some((i, prog))
}

/// The files of kept code a shell command reads: `cat`, `head`, `tail`, `sed`, `awk`, `less`,
/// `bat`, `grep`, `rg` and the like on source files, and recursive searches over a project.
pub fn shell_reads(cmd: &str, cwd: &Path, any: bool) -> Vec<PathBuf> {
    const READERS: &[&str] = &[
        "cat", "tac", "head", "tail", "less", "more", "bat", "batcat", "nl", "sed", "awk", "gawk", "mawk",
        "view", "strings", "cut", "sort", "uniq", "rev", "paste", "fold", "column", "diff", "xxd", "od",
        "hexdump", "vim", "vi", "nvim", "nano", "emacs", "ed", "ex", "cp", "tee", "dd", "base64",
    ];
    const SEARCHERS: &[&str] = &["grep", "egrep", "fgrep", "rg", "ag"];
    let mut out = vec![];
    let mut cwd = cwd.to_path_buf();
    for seg in segments(cmd) {
        let Some((i, prog)) = program(&seg) else { continue };
        let w: Vec<String> = seg.iter().map(|w| w.text.clone()).collect();
        let args = &w[i + 1..];
        if prog == "cd" {
            if let Some(d) = args.first() {
                let next = absolute(&expand_home(d), &cwd);
                // A folder that is not there (a glob, a variable): somewhere outside any project.
                cwd = if next.is_dir() { next } else { PathBuf::from("/nonexistent") };
            }
            continue;
        }
        if prog == "nodewise" {
            continue;
        }
        // A shell run on a text: what it runs.
        if ["sh", "bash", "zsh", "dash"].contains(&prog.as_str()) {
            if let Some(k) = args.iter().position(|a| a == "-c") {
                if let Some(inner) = args.get(k + 1) {
                    out.extend(shell_reads(inner, &cwd, any));
                }
            }
            continue;
        }
        // A script (python, perl, node, ...) that names Rust files, or walks folders, in a project:
        // it reads the code; its text may be a heredoc, so the whole command is what is looked at.
        if ["python", "python3", "perl", "ruby", "node", "deno", "bun", "php", "lua"].contains(&prog.as_str())
        {
            let walks = ["glob(", "rglob", "os.walk", "walkdir", "readdir", "listdir", "scandir"]
                .iter()
                .any(|t| cmd.contains(t));
            // Naming a Rust file is reading it only with a call that opens it (a print of the name is not).
            let opens = [
                "open(",
                "read_text",
                "read_bytes",
                "readFile",
                "File.read",
                "IO.read",
                "file_get_contents",
                "slurp",
            ]
            .iter()
            .any(|t| cmd.contains(t));
            if (walks || (opens && cmd.contains(".rs"))) && kept_folder(&cwd, any) {
                out.push(cwd.clone());
            }
            continue;
        }
        // git's ways to print code: a file at a commit, a search, a diff with its lines.
        if prog == "git" {
            let sub = args.iter().find(|a| !a.starts_with('-')).map(String::as_str).unwrap_or("");
            let summary = args.iter().any(|a| {
                [
                    "--stat",
                    "--name-only",
                    "--name-status",
                    "--shortstat",
                    "--numstat",
                    "--quiet",
                    "--exit-code",
                    "--oneline",
                    "--format=%H",
                    "-s",
                ]
                .contains(&a.as_str())
                    || a.starts_with("--format")
                    || a.starts_with("--pretty")
            });
            let prints = match sub {
                "show" | "grep" | "blame" | "annotate" | "cat-file" => true,
                "diff" => !summary,
                "log" => args
                    .iter()
                    .any(|a| a == "-p" || a == "--patch" || a.starts_with("-L") || a == "-G" || a == "-S"),
                _ => false,
            };
            let reads =
                if sub == "grep" { git_grep_reads_code(args, &cwd, any) } else { kept_folder(&cwd, any) };
            if prints && reads && (sub != "show" || summary == false) {
                out.push(cwd.clone());
            }
            continue;
        }
        let reader = READERS.contains(&prog.as_str());
        let searcher = SEARCHERS.contains(&prog.as_str());
        if !reader && !searcher {
            continue;
        }
        if reader
            && prog == "sed"
            && args.iter().any(|a| a == "-i" || a.starts_with("-i") || a == "--in-place")
        {
            continue; // a write: the edit hook's business
        }
        for a in args.iter().filter(|a| !a.starts_with('-')) {
            if a.ends_with(".rs") {
                let p = absolute(&expand_home(a), &cwd);
                let exists_or_glob = p.is_file() || a.contains('*');
                if exists_or_glob && kept_source(&p, any).is_some() {
                    out.push(p);
                }
            }
        }
        if searcher {
            // A recursive search over a folder of a project reads its code, unless a filter keeps
            // it off Rust files.
            let recursive = prog != "grep" && prog != "egrep" && prog != "fgrep"
                || args.iter().any(|a| {
                    a == "-r"
                        || a == "-R"
                        || a == "--recursive"
                        || (a.starts_with('-')
                            && !a.starts_with("--")
                            && (a.contains('r') || a.contains('R')))
                });
            let filters: Vec<&String> = args
                .iter()
                .enumerate()
                .filter(|(k, a)| {
                    a.starts_with("--include")
                        || a.starts_with("--glob")
                        || a.starts_with("--type")
                        || ((*a == "-g" || *a == "-t") && *k + 1 < args.len())
                })
                .map(|(k, a)| {
                    if a.contains('=') || a.len() > 2 && !a.starts_with("--") {
                        a
                    } else {
                        args.get(k + 1).unwrap_or(a)
                    }
                })
                .collect();
            // A filter naming Rust or JavaScript (`*.rs`, `rust`, `*.{rs,toml}`, `*.js`) keeps code in.
            let names_code = |f: &str| {
                f.split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|t| ["rs", "rust", "js", "mjs"].contains(&t))
            };
            let off_rust = !filters.is_empty() && filters.iter().all(|f| !names_code(f));
            if recursive && !off_rust {
                let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
                let has_e = args.iter().any(|a| a == "-e" || a.starts_with("--regexp"));
                let paths: Vec<&String> = positional.into_iter().skip(if has_e { 0 } else { 1 }).collect();
                let dirs: Vec<PathBuf> = if paths.is_empty() {
                    vec![cwd.clone()]
                } else {
                    paths.iter().map(|p| absolute(&expand_home(p), &cwd)).collect()
                };
                for d in dirs {
                    if kept_folder(&d, any) {
                        out.push(d);
                    }
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The kept code a tool call reads directly (Read, Grep, or a shell command), as paths.
pub fn source_reads(tool: &str, input: &Value, cwd: &Path, any: bool) -> Vec<PathBuf> {
    match tool {
        "Read" => input["file_path"]
            .as_str()
            .map(|f| absolute(f, cwd))
            .filter(|p| kept_source(p, any).is_some())
            .into_iter()
            .collect(),
        "Grep" => {
            let path = input["path"].as_str().map(|p| absolute(p, cwd)).unwrap_or(cwd.to_path_buf());
            if path.is_file() {
                return kept_source(&path, any).map(|_| path).into_iter().collect();
            }
            let glob = input["glob"].as_str().unwrap_or("");
            let ty = input["type"].as_str().unwrap_or("");
            let off_rust = (!glob.is_empty() && !glob.contains("rs")) || (!ty.is_empty() && ty != "rust");
            if !off_rust && kept_folder(&path, any) { vec![path] } else { vec![] }
        }
        "Bash" => shell_reads(input["command"].as_str().unwrap_or(""), cwd, any),
        _ => vec![],
    }
}

/// Whether the system keeps this file: a Rust source file of an active project, not excluded.
fn guarded(path: &Path) -> Option<PathBuf> {
    if !crate::ecma::kept_ext(path) {
        return None;
    }
    let root = active_project_of(path)?;
    let p = Project::open(&root).ok()?;
    let rel = path.strip_prefix(&root).ok()?;
    (!p.is_excluded(rel) && crate::ecma::keeps(&p, path)).then_some(root)
}

fn absolute(p: &str, cwd: &Path) -> PathBuf {
    let p = Path::new(p);
    let joined = if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) };
    // Resolve `..` without needing the file to exist.
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

fn expand_home(p: &str) -> String {
    match (p.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(h)) => format!("{h}/{rest}"),
        _ if p == "~" => std::env::var("HOME").unwrap_or_default(),
        _ => p.to_string(),
    }
}

// contract bash_writes
//   example bash_writes("cd x && echo hi > 'q.rs'") = ["q.rs"]
//   example bash_writes("cp /x/new.rs src/d.rs") = ["src/d.rs"]
//   example bash_writes("sed -i 's/a/b/' src/c.rs") = ["src/c.rs"]
//   example bash_writes("echo x >> b.rs") = ["b.rs"]
//   example bash_writes("cat > src/a.rs <<EOF") = ["src/a.rs"]
/// The files a shell command writes: redirections, `tee`, `cp`/`mv` targets and in-place editors
/// (`sed -i`, `perl -pi`), simple command by simple command. nodewise itself is never one: its
/// arguments are code and contracts, not writes.
fn bash_writes(cmd: &str) -> Vec<String> {
    let mut out = vec![];
    for seg in segments(cmd) {
        let Some((i, prog)) = program(&seg) else { continue };
        if prog == "nodewise" {
            continue;
        }
        for (k, w) in seg.iter().enumerate() {
            if w.quoted {
                continue;
            }
            let t = w.text.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
            if let Some(target) = t.strip_prefix(">>").or_else(|| t.strip_prefix('>')) {
                let target = target.trim_start_matches('|');
                if target.starts_with('&') {
                    continue; // 2>&1
                }
                if !target.is_empty() {
                    out.push(expand_home(target));
                } else if let Some(next) = seg.get(k + 1) {
                    out.push(expand_home(&next.text));
                }
            }
        }
        let args: Vec<&str> = seg[i + 1..].iter().map(|w| w.text.as_str()).collect();
        match prog.as_str() {
            "tee" => out.extend(args.iter().filter(|a| !a.starts_with('-')).map(|a| expand_home(a))),
            "cp" | "mv" | "install" | "ln" => {
                if let Some(last) = args.iter().rev().find(|a| !a.starts_with('-')) {
                    out.push(expand_home(last));
                }
            }
            "sed" | "perl" | "ruby"
                if args.iter().any(|a| {
                    *a == "-i"
                        || a.starts_with("-i")
                        || *a == "--in-place"
                        || *a == "-pi"
                        || a.starts_with("-pi")
                }) =>
            {
                out.extend(args.iter().filter(|a| a.ends_with(".rs")).map(|a| expand_home(a)));
            }
            _ => {}
        }
    }
    out.retain(|p| p.ends_with(".rs"));
    out
}

// contract bash_targets
//   example bash_targets("cd a && echo x > b.rs", "/p") = [["/p/a/b.rs", "echo x > b.rs"]]
//   example bash_targets("echo x > /q/c.rs; cd /r; cp x d.rs", "/p") = [["/q/c.rs", "echo x > /q/c.rs"], ["/r/d.rs", "cp x d.rs"]]
//   example bash_targets("ls | wc -l", "/p") = []
/// The files a shell command writes, each as a path from `cwd` (following its `cd`s), with
/// the part of the command that writes it.
pub fn bash_targets(cmd: &str, cwd: &str) -> Vec<[String; 2]> {
    let mut dir = PathBuf::from(cwd);
    let mut out = vec![];
    for part in cmd.split(['\n', ';', '|', '&']).map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(to) = part.strip_prefix("cd ") {
            dir = absolute(to.trim().trim_matches(['\'', '"']), &dir);
            continue;
        }
        for w in bash_writes(part) {
            out.push([absolute(&w, &dir).to_string_lossy().to_string(), part.to_string()]);
        }
    }
    out
}

/// `nodewise hook`: reads one PreToolUse call on stdin; exits 2 to block it. With `reads`, it blocks
/// reading the kept source files instead of writing them.
pub fn run(reads: bool) -> Result<()> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let v: Value = match serde_json::from_str(&input) {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };
    let tool = v["tool_name"].as_str().unwrap_or("");
    let cwd =
        v["cwd"].as_str().map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let ti = &v["tool_input"];
    if reads {
        let found = source_reads(tool, ti, &cwd, false);
        if let Some(p) = found.first() {
            let rel_s = project_of(p, false)
                .or_else(|| project_of(&cwd, false))
                .and_then(|root| {
                    if let Ok(pr) = Project::open(&root) {
                        let _ = nodewise_core::log::record(&pr, "hook-block-read", json!({"tool": tool, "file": p.strip_prefix(&root).unwrap_or(p).to_string_lossy()}));
                    }
                    p.strip_prefix(&root).ok().map(|r| r.to_string_lossy().to_string())
                })
                .unwrap_or_else(|| p.display().to_string());
            let suggestion = match tool {
                "Read" => {
                    let off = ti["offset"].as_u64().unwrap_or(0) as usize;
                    let lim = ti["limit"].as_u64().unwrap_or(0) as usize;
                    if off > 0 && lim > 0 {
                        format!("\nTry: nodewise show {rel_s}:{}-{}", off, off + lim - 1)
                    } else if off > 0 {
                        format!("\nTry: nodewise show {rel_s}:{}-{}", off, off + 80)
                    } else {
                        format!(
                            "\nTry: nodewise show {rel_s}  (or `nodewise show {rel_s}:1-80` / `--match <text>`)"
                        )
                    }
                }
                "Grep" => {
                    let pat = ti["pattern"].as_str().unwrap_or("<text>");
                    format!("\nTry: nodewise find '{pat}'")
                }
                "Bash" => {
                    let cmd = ti["command"].as_str().unwrap_or("");
                    if cmd.contains("git diff") || cmd.contains("git show") {
                        "\nTry: nodewise diff  (or `nodewise diff <commit>`)".to_string()
                    } else if rel_s.ends_with(".rs") {
                        format!(
                            "\nTry: nodewise show {rel_s}  (or `nodewise show {rel_s}:1-80` / `--match <text>`)"
                        )
                    } else {
                        "\nTry: nodewise find '<text>'".to_string()
                    }
                }
                _ => String::new(),
            };
            eprintln!("{READ_MESSAGE}\n(blocked: {tool} reads {}){suggestion}", p.display());
            std::process::exit(2);
        }
        return Ok(());
    }
    // Each file with the part of the command that writes it.
    let targets: Vec<[String; 2]> = match tool {
        "Edit" | "MultiEdit" | "Write" => {
            ti["file_path"].as_str().map(|s| vec![[s.to_string(), String::new()]]).unwrap_or_default()
        }
        "NotebookEdit" => {
            ti["notebook_path"].as_str().map(|s| vec![[s.to_string(), String::new()]]).unwrap_or_default()
        }
        "Bash" => bash_targets(ti["command"].as_str().unwrap_or(""), &cwd.to_string_lossy()),
        _ => vec![],
    };
    for [t, part] in targets {
        let p = absolute(&t, &cwd);
        if let Some(root) = guarded(&p) {
            let _ = nodewise_core::log::record(
                &Project::open(&root)?,
                "hook-block",
                json!({"tool": tool, "file": p.strip_prefix(&root).unwrap_or(&p).to_string_lossy()}),
            );
            let rel = p.strip_prefix(&root).unwrap_or(&p).display().to_string();
            let part = if part.is_empty() {
                String::new()
            } else {
                format!(
                    "\nThe part refused: `{part}`. Nothing of the command ran; its other parts can run on their own."
                )
            };
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let whole = name == "build.rs"
                || name == "main.rs"
                || p.parent().and_then(|d| d.file_name()).is_some_and(|d| d == "bin");
            let hint = if whole {
                format!(
                    "\nA build script or program root is written whole: nodewise run -e 'nodewise.file_set(\"{rel}\", code)'"
                )
            } else {
                String::new()
            };
            eprintln!("{BLOCK_MESSAGE}\n(blocked: {tool} on {}){part}{hint}", p.display());
            std::process::exit(2);
        }
    }
    Ok(())
}

/// `nodewise setup`: a rules file if there is none, the hook in the agent's local settings
/// (`<settings dir>/.claude/settings.local.json`, not committed), and `.nodewise/active`. With `off`,
/// only the marker goes: the hook stays and lets everything through.
pub fn setup(root: &Path, settings_dir: Option<&Path>, off: bool) -> Result<Vec<String>> {
    let root = root.canonicalize().with_context(|| format!("no folder {}", root.display()))?;
    let mut done = vec![];
    let active = root.join(".nodewise/active");
    if off {
        if active.is_file() {
            std::fs::remove_file(&active)?;
            done.push(format!("nodewise is off in {}: plain edits are allowed again", root.display()));
        } else {
            done.push("nodewise was not active here".into());
        }
        return Ok(done);
    }
    let rules = root.join(RULES_FILE);
    if !rules.is_file() {
        std::fs::write(&rules, NEW_RULES)?;
        done.push(format!("wrote {}", rules.display()));
    }
    let settings_dir = match settings_dir {
        Some(d) => d.to_path_buf(),
        // The repository's root, where the agent starts; but a project git ignores (a scratch copy
        // under `target/`) is not that repository's: its own folder then.
        None => match git_root(&root) {
            Some(g) if !git_ignores(&root) => g,
            _ => root.clone(),
        },
    };
    let exe = match crate::promote::kept(&root) {
        Some(k) => k,
        None => std::env::current_exe()?.canonicalize()?,
    };
    let file = settings_dir.join(".claude/settings.local.json");
    let mut settings: Value =
        std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!({}));
    // Two hooks: one blocks plain edits of the kept source files, one blocks reading them.
    let hooks = [
        ("Edit|MultiEdit|Write|NotebookEdit|Bash", format!("{} hook", exe.display()), "the edit hook"),
        ("Read|Grep|Bash", format!("{} hook --reads", exe.display()), "the read hook"),
    ];
    if !settings.is_object() {
        bail!("{} is not a JSON object", file.display());
    }
    let mut pre = settings["hooks"]["PreToolUse"].as_array().cloned().unwrap_or_default();
    let mut changed = false;
    for (matcher, command, what) in hooks {
        let suffix = command.rsplit_once(" hook").map(|(_, s)| format!(" hook{s}")).unwrap_or_default();
        let already = pre.iter().any(|e| {
            e["hooks"].as_array().is_some_and(|h| {
                h.iter().any(|x| {
                    x["command"].as_str().is_some_and(|c| c.ends_with(&suffix) && c.contains("nodewise"))
                })
            })
        });
        if already {
            done.push(format!("{what} is already in {}", file.display()));
        } else {
            pre.push(json!({"matcher": matcher, "hooks": [{"type": "command", "command": command}]}));
            done.push(format!("added {what} to {}", file.display()));
            changed = true;
        }
    }
    if changed {
        settings["hooks"]["PreToolUse"] = Value::Array(pre);
        std::fs::create_dir_all(file.parent().unwrap())?;
        std::fs::write(&file, serde_json::to_string_pretty(&settings)? + "\n")?;
    }
    // The skills, where the agent finds them: nodewise's own, kept up to date with this nodewise.
    for (name, text) in SKILLS {
        let file = settings_dir.join(".claude/skills").join(name).join("SKILL.md");
        if std::fs::read_to_string(&file).ok().as_deref() != Some(text) {
            std::fs::create_dir_all(file.parent().unwrap())?;
            std::fs::write(&file, text)?;
            done.push(format!("wrote the skill {}", file.display()));
        }
    }
    // Folded into `nodewise help flow`: an old copy would be read before anything else.
    let old = settings_dir.join(".claude/skills/nodewise-few-calls");
    if old.is_dir() && std::fs::remove_dir_all(&old).is_ok() {
        done.push(format!("removed the skill {} (now `nodewise help flow`)", old.display()));
    }
    done.extend(what_to_commit(&settings_dir));
    std::fs::create_dir_all(root.join(".nodewise"))?;
    std::fs::write(
        &active,
        "nodewise keeps this project's source files: plain edits and reads are blocked by its hooks\n",
    )?;
    done.push(format!("nodewise is active in {}: `nodewise setup --off` turns it off", root.display()));
    Ok(done)
}

/// Which of the files `nodewise setup` wrote under `.claude/` belong in the repository: the skills do
/// (an agent in another clone finds them before it runs nodewise); the settings do not (they name this
/// machine's nodewise), and are put in the repository's local exclude list so they do not show as new.
fn what_to_commit(settings_dir: &Path) -> Vec<String> {
    let mut out = vec![];
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(settings_dir)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let excluded = match (git(&["rev-parse", "--show-toplevel"]), git(&["rev-parse", "--git-common-dir"])) {
        (Some(top), Some(common)) => {
            let dir = settings_dir.canonicalize().unwrap_or(settings_dir.to_path_buf());
            let top = Path::new(&top).canonicalize().unwrap_or(PathBuf::from(&top));
            let rel = dir.strip_prefix(&top).map(|r| r.join(".claude/settings.local.json")).ok();
            let common =
                if Path::new(&common).is_absolute() { PathBuf::from(&common) } else { dir.join(&common) };
            let exclude = common.join("info").join("exclude");
            match rel {
                Some(rel) => {
                    let line = format!("/{}", rel.to_string_lossy());
                    let text = std::fs::read_to_string(&exclude).unwrap_or_default();
                    if !text.lines().any(|l| l.trim() == line) {
                        let _ = std::fs::create_dir_all(exclude.parent().unwrap_or(Path::new(".")));
                        let _ = std::fs::write(
                            &exclude,
                            format!(
                                "{text}{}{line}\n",
                                if text.is_empty() || text.ends_with('\n') { "" } else { "\n" }
                            ),
                        );
                    }
                    true
                }
                None => false,
            }
        }
        _ => false,
    };
    out.push(format!(
        "commit {}: nodewise's skills, for agents in other clones (`nodewise setup` rewrites them when nodewise changes)",
        settings_dir.join(".claude/skills").display()
    ));
    out.push(format!(
        "do not commit {}: it names this machine's nodewise{}",
        settings_dir.join(".claude/settings.local.json").display(),
        if excluded { " (put in the repository's .git/info/exclude, so git does not list it)" } else { "" }
    ));
    out
}

/// The skills nodewise ships, by the folder each goes in.
const SKILLS: [(&str, &str); 1] = [("nodewise", include_str!("../skill/SKILL.md"))];

const NEW_RULES: &str = r#"# Rules for nodewise: limits, layout and what is left out.
exclude = ["target", ".nodewise"]
"#;

fn git_ignores(dir: &Path) -> bool {
    std::process::Command::new("git")
        .args(["check-ignore", "-q"])
        .arg(dir)
        .current_dir(dir)
        .status()
        .is_ok_and(|s| s.success())
}

fn git_root(dir: &Path) -> Option<PathBuf> {
    let mut at = Some(dir);
    while let Some(d) = at {
        if d.join(".git").exists() {
            return Some(d.to_path_buf());
        }
        at = d.parent();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{bash_writes, shell_reads};

    #[test]
    fn finds_shell_writes_to_rust_files() {
        assert_eq!(bash_writes("cat > src/a.rs <<EOF"), vec!["src/a.rs"]);
        assert_eq!(bash_writes("echo x >> b.rs"), vec!["b.rs"]);
        assert_eq!(bash_writes("sed -i 's/a/b/' src/c.rs"), vec!["src/c.rs"]);
        assert_eq!(bash_writes("cp /x/new.rs src/d.rs"), vec!["src/d.rs"]);
        assert!(bash_writes("cat src/a.rs | grep fn").is_empty());
        assert!(bash_writes("cargo test > out.txt").is_empty());
        // From a session: nodewise through a variable, a pipe, `-i` of grep, `>` inside a contract.
        assert!(bash_writes("C=/x/nodewise; $C show crates/a/src/h.rs | head -12; $C api 2>&1 | grep -n -i -E \"use\" | head").is_empty());
        assert!(bash_writes("NODEWISE=/x/target/debug/nodewise; $NODEWISE contract set m 'contract m\n  rule f(x) > 0 when x > a.rs'").is_empty());
        assert!(bash_writes("nodewise body set f '{ x }' && nodewise check f 2>&1 | tail -3").is_empty());
        assert_eq!(bash_writes("cd x && echo hi > 'q.rs'"), vec!["q.rs"]);
    }

    #[test]
    fn finds_shell_reads_of_kept_code() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../target/hook-test-{}", std::process::id()));
        let dir = super::absolute(&dir.to_string_lossy(), std::path::Path::new("/"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("p/src")).unwrap();
        std::fs::write(dir.join("p/nodewise.toml"), "").unwrap();
        std::fs::write(dir.join("p/src/a.rs"), "fn a() {}").unwrap();
        std::fs::write(dir.join("p/notes.md"), "").unwrap();
        let p = dir.join("p");
        let reads = |c: &str| shell_reads(c, &dir, true).len();
        assert_eq!(reads("cat p/src/a.rs"), 1);
        assert_eq!(reads("cd p && sed -n '1,5p' src/a.rs | head"), 1);
        assert_eq!(reads("cd p && head -20 src/*.rs"), 1);
        assert_eq!(reads("grep -rn fn p"), 1);
        assert_eq!(reads("cd p && rg parse"), 1);
        assert_eq!(reads("rg parse p -g '*.toml'"), 0);
        assert_eq!(reads("grep -rn x p --include=*.md"), 0);
        assert_eq!(reads("cat p/notes.md p/nodewise.toml"), 0);
        assert_eq!(reads("python3 - <<'EOF'\nprint('cat p/src/a.rs')\nEOF"), 0);
        assert_eq!(reads("sed -i 's/a/b/' p/src/a.rs"), 0);
        assert_eq!(shell_reads("cargo build", &p, true).len(), 0);
        assert_eq!(reads("C=/x/nodewise; cd p && $C show src/a.rs | head -12"), 0);
        assert_eq!(reads("cd p && cd ~/.cargo/registry/src/*/x-1 && grep -rn fn src"), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
