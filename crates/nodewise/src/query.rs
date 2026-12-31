//! Queries on the database: find a node, show it, who calls it, what it calls, search by shape.

use nodewise_core::db::{Db, Kind, Link, Node};

/// Nodes whose name contains `text` (case ignored); `*` matches anything.
pub fn find<'a>(db: &'a Db, text: &str) -> Vec<&'a Node> {
    let pat = text.to_lowercase().replace("::", ".");
    let parts: Vec<&str> = pat.split('*').collect();
    db.nodes
        .iter()
        .filter(|n| {
            let name = n.name.to_lowercase();
            let id = n.id.to_lowercase().replace("::", ".");
            glob(&parts, &name) || glob(&parts, &id)
        })
        .collect()
}

fn glob(parts: &[&str], s: &str) -> bool {
    if parts.len() == 1 {
        return s.contains(parts[0]);
    }
    let mut at = 0;
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty() {
            continue;
        }
        match s[at..].find(p) {
            Some(k) if i > 0 || k == 0 || parts[0].is_empty() => at += k + p.len(),
            Some(k) => at += k + p.len(),
            None => return false,
        }
    }
    true
}

/// A shape pattern: `(text, _) -> number`, `(&str) -> Result`, `(..) -> View`, `-> bool`.
pub struct Shape {
    params: Option<Vec<String>>,
    rest: bool,
    ret: Option<String>,
}

pub fn parse_shape(p: &str) -> Shape {
    let (lhs, ret) = match p.split_once("->") {
        Some((l, r)) => (l.trim(), Some(r.trim().to_string())),
        None => (p.trim(), None),
    };
    let lhs = lhs.trim();
    let (params, rest) = if lhs.is_empty() {
        (None, true)
    } else {
        let inner = lhs.trim_start_matches('(').trim_end_matches(')');
        let mut ps: Vec<String> =
            split_top(inner).into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        let rest = ps.last().is_some_and(|s| s == "..");
        if rest {
            ps.pop();
        }
        (Some(ps), rest)
    };
    Shape { params, rest, ret }
}

fn split_top(s: &str) -> Vec<&str> {
    let mut out = vec![];
    let (mut depth, mut start) = (0i32, 0);
    for (i, c) in s.char_indices() {
        match c {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

/// Whether a written type matches a pattern word: a part of it, or a contract type name.
fn type_matches(pat: &str, ty: &str) -> bool {
    let pat = pat.trim().to_lowercase();
    let ty = ty.to_lowercase().replace(' ', "");
    if pat == "_" {
        return true;
    }
    let synonyms: &[&str] = match pat.as_str() {
        "number" => &["f64", "f32", "i32", "i64", "u32", "u64", "usize", "isize", "u8", "i8", "u16", "i16"],
        "int" => &["i32", "i64", "u32", "u64", "usize", "isize", "u8", "i8", "u16", "i16"],
        "text" => &["str", "string", "char"],
        "bool" => &["bool"],
        "list" => &["vec<", "[", "&["],
        "option" => &["option<"],
        "error" => &["result<", "error"],
        "none" => &["()"],
        _ => &[],
    };
    ty.contains(&pat.replace(' ', "")) || synonyms.iter().any(|s| ty.contains(s))
}

pub fn by_shape<'a>(db: &'a Db, pattern: &str) -> Vec<&'a Node> {
    let shape = parse_shape(pattern);
    db.nodes
        .iter()
        .filter(|n| matches!(n.kind, Kind::Function | Kind::Method | Kind::Component))
        .filter(|n| {
            let params: Vec<&str> =
                n.params.iter().filter(|p| p.name != "self").map(|p| p.ty.as_str()).collect();
            let ok_params = match &shape.params {
                None => true,
                Some(ps) => {
                    (if shape.rest { params.len() >= ps.len() } else { params.len() == ps.len() })
                        && ps.iter().zip(&params).all(|(p, t)| type_matches(p, t))
                }
            };
            let ret = n.returns.as_deref().unwrap_or("()");
            let ok_ret = shape.ret.as_deref().is_none_or(|r| type_matches(r, ret));
            ok_params && ok_ret
        })
        .collect()
}

pub fn node_line(n: &Node) -> String {
    let mark = match &n.contract {
        Some(c) if c.error.is_some() => "!",
        Some(_) => "c",
        None => "-",
    };
    format!("{mark} {} {}  ({}:{})", n.kind.as_str(), n.id, n.file, n.span.start_line)
}

pub fn link_lines(db: &Db, links: &[&Link], other_end: impl Fn(&Link) -> String) -> Vec<String> {
    let by = db.by_id();
    links
        .iter()
        .map(|l| {
            let id = other_end(l);
            match by.get(id.as_str()) {
                Some(n) => format!(
                    "  {:<5} {}",
                    if l.kind == nodewise_core::db::LinkKind::Calls { "calls" } else { "uses" },
                    node_line(n)
                ),
                None => format!("  {id}"),
            }
        })
        .collect()
}

/// Caller lines with the matching call-site line(s) from each caller's code (`nodewise callers --lines`).
pub fn caller_lines_with_code(
    root: &std::path::Path,
    db: &Db,
    target: &Node,
    links: &[&Link],
) -> Vec<String> {
    let short = target.name.rsplit('.').next().unwrap_or(&target.name);
    let by = db.by_id();
    let mut files: std::collections::HashMap<&str, String> = Default::default();
    let mut out = vec![];
    for l in links {
        let Some(caller) = by.get(l.from.as_str()) else {
            out.push(format!("  {}", l.from));
            continue;
        };
        let src = files
            .entry(caller.file.as_str())
            .or_insert_with(|| std::fs::read_to_string(root.join(&caller.file)).unwrap_or_default());
        let code = src.get(caller.span.start_byte..caller.span.end_byte.min(src.len())).unwrap_or("");
        let mut hits = vec![];
        for (i, line) in code.lines().enumerate() {
            if line.contains(short) {
                hits.push((caller.span.start_line + i, snippet_line(line, short, 120)));
            }
        }
        if hits.is_empty() {
            out.push(format!("  {}  ({}:{})", caller.id, caller.file, caller.span.start_line));
        } else {
            for (ln, txt) in hits.iter().take(4) {
                out.push(format!("  {}:{}  {}  {}", caller.file, ln, caller.id, txt));
            }
            if hits.len() > 4 {
                out.push(format!("    ... {} more lines in {}", hits.len() - 4, caller.id));
            }
        }
    }
    out
}

/// The lines of code that hold `text`: each with the smallest node it is in, then the lines of the
/// project's Rust files that no node holds (a file pulled in with `include_str!`, not a module),
/// with no node: what `nodewise.grep` returns and `nodewise find` prints when no name matches.
pub fn grep(root: &std::path::Path, db: &Db, text: &str) -> Vec<serde_json::Value> {
    let mut best: std::collections::BTreeMap<(String, usize), (usize, String, String)> = Default::default();
    let mut files: std::collections::BTreeMap<String, String> = Default::default();
    for n in db.nodes.iter() {
        let src = files
            .entry(n.file.clone())
            .or_insert_with(|| std::fs::read_to_string(root.join(&n.file)).unwrap_or_default());
        let Some(code) = src.get(n.span.start_byte..n.span.end_byte) else { continue };
        let size = n.span.end_byte - n.span.start_byte;
        for (i, l) in code.lines().enumerate().filter(|(_, l)| l.contains(text)) {
            let key = (n.file.clone(), n.span.start_line + i);
            if best.get(&key).is_none_or(|b| size < b.0) {
                best.insert(key, (size, n.id.clone(), l.trim().to_string()));
            }
        }
    }
    // Lines of those files no node holds: imports, `use` lines, a file's header.
    for (file, src) in &files {
        let spans: Vec<(usize, usize)> = db
            .nodes
            .iter()
            .filter(|n| &n.file == file)
            .map(|n| (n.span.start_byte, n.span.end_byte))
            .collect();
        let mut off = 0;
        for (i, l) in src.split_inclusive('\n').enumerate() {
            if l.contains(text) && !spans.iter().any(|(s, e)| *s <= off && off < *e) {
                best.entry((file.clone(), i + 1)).or_insert((
                    usize::MAX,
                    String::new(),
                    l.trim().to_string(),
                ));
            }
            off += l.len();
        }
    }
    let mut out: Vec<serde_json::Value> = best
        .into_iter()
        .map(|((file, line), (_, node, text))| {
            let node =
                if node.is_empty() { serde_json::Value::Null } else { serde_json::Value::String(node) };
            serde_json::json!({"node": node, "file": file, "line": line, "text": text})
        })
        .collect();
    let walker = walkdir::WalkDir::new(root).into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !(e.file_type().is_dir() && (n == "target" || n == ".nodewise" || n == ".git" || n == "node_modules"))
    });
    // JavaScript files that hold nodes (not the copies of shared modules in mods).
    let js: std::collections::BTreeSet<&str> = db
        .files
        .iter()
        .map(|f| f.path.as_str())
        .filter(|p| p.ends_with(".js") || p.ends_with(".mjs"))
        .collect();
    for e in walker.flatten().filter(|e| {
        e.path().extension().is_some_and(|x| x == "rs")
            || (crate::ecma::is_code_file(e.path())
                && e.path().strip_prefix(root).is_ok_and(|r| js.contains(r.to_string_lossy().as_ref())))
    }) {
        let rel = e.path().strip_prefix(root).unwrap_or(e.path()).to_string_lossy().to_string();
        if files.contains_key(&rel) || db.nodes.iter().any(|n| n.file == rel) {
            continue;
        }
        let src = std::fs::read_to_string(e.path()).unwrap_or_default();
        for (i, l) in src.lines().enumerate().filter(|(_, l)| l.contains(text)) {
            out.push(serde_json::json!({"node": null, "file": rel, "line": i + 1, "text": l.trim()}));
        }
    }
    out
}

/// Matching struct fields and enum variants (`Type.field`, `Enum.Variant`).
pub fn find_members<'a>(db: &'a Db, text: &str) -> Vec<(&'a Node, &'a str, &'a str)> {
    let pat = text.to_lowercase().replace("::", ".");
    let parts: Vec<&str> = pat.split('*').collect();
    let mut out = vec![];
    for n in db.nodes.iter().filter(|n| n.kind == Kind::Type) {
        for (m, ty) in &n.members {
            if m == "=" {
                continue;
            }
            let full = format!("{}.{}", n.name, m).to_lowercase();
            let id_full = format!("{}.{}", n.id.replace("::", "."), m).to_lowercase();
            let ml = m.to_lowercase();
            if glob(&parts, &ml) || glob(&parts, &full) || glob(&parts, &id_full) {
                out.push((n, m.as_str(), ty.as_str()));
            }
        }
    }
    out
}

/// Matching modules: `(module_path, file, node_count)`.
pub fn find_modules(db: &Db, text: &str) -> Vec<(String, String, usize)> {
    let pat = text.to_lowercase().replace("::", ".");
    let parts: Vec<&str> = pat.split('*').collect();
    let mut mods: std::collections::BTreeMap<String, (String, usize)> = Default::default();
    for f in &db.files {
        let m = if f.module.is_empty() { f.krate.clone() } else { format!("{}::{}", f.krate, f.module) };
        mods.entry(m).or_insert((f.path.clone(), 0));
    }
    for n in db.nodes.iter() {
        if matches!(n.kind, Kind::Manifest | Kind::BuildScript) {
            continue;
        }
        let m = if n.module.is_empty() { n.krate.clone() } else { format!("{}::{}", n.krate, n.module) };
        mods.entry(m).or_insert((n.file.clone(), 0)).1 += 1;
    }
    mods.into_iter()
        .filter(|(m, _)| {
            let ml = m.to_lowercase().replace("::", ".");
            let last = ml.rsplit('.').next().unwrap_or(&ml);
            glob(&parts, last) || glob(&parts, &ml)
        })
        .map(|(m, (f, k))| (m, f, k))
        .collect()
}

/// Docs and non-code text files of the project (`.md`, `.toml`, `.cmd`, `.sh`, `.js`, `.txt`)
/// plus `[prose] paths` named in `nodewise.toml` (e.g. `docs`, `crates/nodewise-core/help`). Returns `(display_rel, abs_path)`.
pub fn doc_files(project: &nodewise_core::config::Project) -> Vec<(String, std::path::PathBuf)> {
    const EXTS: &[&str] = &["md", "toml", "cmd", "sh", "js", "txt", "json"];
    let js_project = crate::ecma::is_js(project);
    let mut seen: std::collections::BTreeSet<std::path::PathBuf> = Default::default();
    let mut out: Vec<(String, std::path::PathBuf)> = vec![];
    let mut add_file = |rel: String, abs: std::path::PathBuf| {
        let canon = abs.canonicalize().unwrap_or_else(|_| abs.clone());
        if seen.contains(&canon) {
            return;
        }
        if abs.file_name().is_some_and(|n| n == "Cargo.lock") {
            return;
        }
        if abs.metadata().is_ok_and(|m| m.len() > 512 * 1024) {
            return;
        }
        seen.insert(canon);
        out.push((rel, abs));
    };
    let walker = walkdir::WalkDir::new(&project.root).sort_by_file_name().into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !(e.file_type().is_dir() && (n == "target" || n == ".nodewise" || n == ".git" || n == "node_modules"))
    });
    for e in walker.flatten().filter(|e| e.file_type().is_file()) {
        // A JavaScript project's modules are code, searched as code lines.
        if e.path().extension().and_then(|x| x.to_str()).is_some_and(|x| EXTS.contains(&x))
            && !(js_project && crate::ecma::is_code_file(e.path()))
        {
            let rel =
                e.path().strip_prefix(&project.root).unwrap_or(e.path()).to_string_lossy().replace('\\', "/");
            add_file(rel, e.path().to_path_buf());
        }
    }
    if let Ok(text) = std::fs::read_to_string(project.root.join("nodewise.toml"))
        && let Ok(v) = toml::from_str::<toml::Value>(&text)
    {
        for p in v
            .get("prose")
            .and_then(|p| p.get("paths"))
            .and_then(|p| p.as_array())
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str())
        {
            let at = project.root.join(p);
            if at.is_dir() {
                for e in walkdir::WalkDir::new(&at)
                    .sort_by_file_name()
                    .into_iter()
                    .flatten()
                    .filter(|e| e.file_type().is_file())
                {
                    if e.path().extension().and_then(|x| x.to_str()).is_some_and(|x| EXTS.contains(&x)) {
                        let sub = e
                            .path()
                            .strip_prefix(&at)
                            .unwrap_or(e.path())
                            .to_string_lossy()
                            .replace('\\', "/");
                        let rel = format!("{}/{}", p.trim_end_matches('/'), sub);
                        add_file(rel, e.path().to_path_buf());
                    }
                }
            } else if at.is_file() {
                add_file(p.to_string(), at);
            }
        }
    }
    out
}

/// Lines in docs and non-code files matching `text` (case-insensitive).
pub fn grep_docs(project: &nodewise_core::config::Project, text: &str) -> Vec<serde_json::Value> {
    let needle = text.to_lowercase();
    if needle.is_empty() {
        return vec![];
    }
    let mut out = vec![];
    for (rel, abs) in doc_files(project) {
        let Ok(src) = std::fs::read_to_string(&abs) else { continue };
        for (i, l) in src.lines().enumerate() {
            if l.to_lowercase().contains(&needle) {
                out.push(serde_json::json!({"file": rel, "line": i + 1, "text": l.trim()}));
            }
        }
    }
    out
}

/// Where `name` is still written as a word in the project's text files (docs, skill, toml, scripts:
/// every file `nodewise find` searches beyond the code), as `file:line`. A rename or removal changes code,
/// never prose: this is what it leaves for the agent to fix.
pub fn word_in_docs(project: &nodewise_core::config::Project, name: &str) -> Vec<String> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = vec![];
    if name.is_empty() {
        return out;
    }
    for (rel, abs) in text_files(project) {
        let Ok(src) = std::fs::read_to_string(&abs) else { continue };
        for (i, l) in src.lines().enumerate() {
            let word = l.match_indices(name).any(|(k, _)| {
                !l[..k].chars().next_back().is_some_and(is_word)
                    && !l[k + name.len()..].chars().next().is_some_and(is_word)
            });
            if word {
                out.push(format!("{rel}:{}", i + 1));
            }
        }
    }
    out
}

/// Every text file a rename or removal looks through for the old name: the project's docs
/// (`doc_files`) and every other text file of its git repository (a README beside the project,
/// notes), never code, build output or nodewise's state.
pub fn text_files(project: &nodewise_core::config::Project) -> Vec<(String, std::path::PathBuf)> {
    const EXTS: &[&str] = &["md", "toml", "cmd", "sh", "txt", "json", "yml", "yaml"];
    let mut out = doc_files(project);
    let Some(top) = project.root.ancestors().find(|d| d.join(".git").exists()) else { return out };
    let mut seen: std::collections::BTreeSet<std::path::PathBuf> =
        out.iter().map(|(_, a)| a.canonicalize().unwrap_or_else(|_| a.clone())).collect();
    let walker = walkdir::WalkDir::new(top).sort_by_file_name().into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !(e.depth() > 0
            && e.file_type().is_dir()
            && (n == "target"
                || n == ".nodewise"
                || n == ".git"
                || n == "node_modules"
                || n == ".wt"
                || n == ".claude"))
    });
    for e in walker.flatten().filter(|e| e.file_type().is_file()) {
        let p = e.path();
        if !p.extension().and_then(|x| x.to_str()).is_some_and(|x| EXTS.contains(&x))
            || p.file_name().is_some_and(|n| n == "Cargo.lock")
            || p.metadata().is_ok_and(|m| m.len() > 512 * 1024)
        {
            continue;
        }
        let canon = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        if !seen.insert(canon) {
            continue;
        }
        let rel = pathdiff_rel(p, &project.root);
        out.push((rel, p.to_path_buf()));
    }
    out
}

/// `path` as written from `base` (`../README.md`).
fn pathdiff_rel(path: &std::path::Path, base: &std::path::Path) -> String {
    if let Ok(r) = path.strip_prefix(base) {
        return r.to_string_lossy().into_owned();
    }
    let mut up = String::new();
    for anc in base.ancestors().skip(1) {
        up.push_str("../");
        if let Ok(r) = path.strip_prefix(anc) {
            return format!("{up}{}", r.to_string_lossy());
        }
    }
    path.to_string_lossy().into_owned()
}

/// Resolves a doc/non-code file path (like `nodewise.toml`, `crates/nodewise-core/help/flow.md`, `commands/removed.cmd`)
/// among the project's known doc/non-code files. Prefers exact matches before suffix matches.
pub fn resolve_doc_file(
    project: &nodewise_core::config::Project,
    rel: &str,
) -> Option<(String, std::path::PathBuf)> {
    let want = rel.trim().trim_start_matches("./").replace('\\', "/");
    let docs = doc_files(project);
    if let Some(hit) = docs.iter().find(|(drel, _)| drel == &want || drel.trim_start_matches("../") == want) {
        return Some(hit.clone());
    }
    docs.into_iter().find(|(drel, _)| drel.ends_with(&format!("/{want}")))
}

/// Trims a matched line to at most `max` chars around the first occurrence of `needle`.
pub fn snippet_line(line: &str, needle: &str, max: usize) -> String {
    let t = line.trim();
    if t.chars().count() <= max {
        return t.to_string();
    }
    let lower = t.to_lowercase();
    let nl = needle.to_lowercase();
    let byte_pos = lower.find(&nl).unwrap_or(0);
    let char_pos = t[..byte_pos].chars().count();
    let chars: Vec<char> = t.chars().collect();
    let half = max / 2;
    let start = char_pos.saturating_sub(half);
    let end = (start + max).min(chars.len());
    let start = end.saturating_sub(max);
    let body: String = chars[start..end].iter().collect();
    format!("{}{body}{}", if start > 0 { "..." } else { "" }, if end < chars.len() { "..." } else { "" })
}

/// The block around line `line` (1-based) of `file`, when the node holding it is too long to read
/// whole (over 60 lines): the largest arm, statement or block around the line of at most 25 lines
/// and 3 or more, as `(first line, last line, the lines numbered)`.
pub fn block_around(
    root: &std::path::Path,
    db: &Db,
    file: &str,
    line: usize,
) -> Option<(usize, usize, String)> {
    let holder = db
        .nodes
        .iter()
        .filter(|n| n.file == file && n.span.start_line <= line && line <= n.span.end_line)
        .min_by_key(|n| n.span.end_line - n.span.start_line)?;
    if holder.span.end_line - holder.span.start_line < 60 {
        return None;
    }
    let src = std::fs::read_to_string(root.join(file)).ok()?;
    let tree = if crate::ecma::is_code_file(std::path::Path::new(file)) {
        crate::ecma::parse(&src)?
    } else {
        nodewise_core::rust::parser().parse(&src, None)?
    };
    let text = src.lines().nth(line - 1)?;
    let col = text.len() - text.trim_start().len();
    let at = tree_sitter::Point { row: line - 1, column: col };
    let mut x = tree.root_node().descendant_for_point_range(at, at)?;
    let mut best = None;
    while let Some(p) = x.parent() {
        let (a, b) = (p.start_position().row + 1, p.end_position().row + 1);
        if b - a + 1 > 25 || a <= holder.span.start_line {
            break;
        }
        if b - a + 1 >= 3 {
            best = Some((a, b));
        }
        x = p;
    }
    let (a, b) = best?;
    let width = b.to_string().len();
    let body: String = src
        .lines()
        .enumerate()
        .skip(a - 1)
        .take(b - a + 1)
        .map(|(i, l)| format!("{:>width$} | {l}\n", i + 1))
        .collect();
    Some((a, b, body))
}

// contract context_terms
//   example context_terms("Make `then` take several fields: \"then line = 7\" in ui_example") = ["then", "then line = 7", "several", "fields", "ui_example"]
//   example context_terms("add `nodewise.rules_set(key, value)`") = ["nodewise.rules_set(key, value)", "rules_set", "value"]
/// The terms of a task to look for in code: each `code span` and "quoted text" whole (with the
/// names inside a code span, nodewise's own name aside), then the words of four letters or more
/// that are not common English.
pub fn context_terms(task: &str) -> Vec<String> {
    const COMMON: &[&str] = &[
        "make", "makes", "take", "takes", "that", "this", "with", "from", "when", "what", "which", "should",
        "would", "could", "have", "been", "their", "there", "them", "they", "each", "only", "also", "into",
        "than", "does", "done", "keep", "keeps", "like", "same", "most", "more", "some", "such", "other",
        "already", "change", "changes", "work", "works", "working", "where", "while", "these", "those",
        "your", "will", "must", "after", "before", "about", "every", "need", "needs", "it's", "isn't",
        "doesn't", "cannot", "says", "say", "gives", "give", "used", "uses", "using", "just", "very", "here",
        "once", "both", "then", "them", "itself",
    ];
    let mut out: Vec<String> = vec![];
    let push = |t: &str, out: &mut Vec<String>| {
        let t = t.trim();
        if !t.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(t)) {
            out.push(t.to_string());
        }
    };
    let mut rest = String::new();
    let mut words_in_code = vec![];
    let mut chars = task.char_indices().peekable();
    let mut last = 0;
    while let Some((i, c)) = chars.next() {
        if c == '`' || c == '"' {
            if let Some(j) = task[i + 1..].find(c) {
                let inner = &task[i + 1..i + 1 + j];
                rest.push_str(&task[last..i]);
                rest.push(' ');
                push(inner, &mut out);
                if c == '`' {
                    words_in_code.extend(
                        inner
                            .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
                            .filter(|w| (w.len() >= 4 && w.contains('_') || w.len() >= 5) && *w != "nodewise")
                            .map(String::from),
                    );
                }
                last = i + 2 + j;
                while chars.peek().is_some_and(|(k, _)| *k < last) {
                    chars.next();
                }
            }
        }
    }
    rest.push_str(&task[last.min(task.len())..]);
    for w in words_in_code {
        push(&w, &mut out);
    }
    for w in rest.split(|ch: char| !(ch.is_alphanumeric() || ch == '_')) {
        if w.len() >= 4
            && !COMMON.contains(&w.to_lowercase().as_str())
            && !w.chars().all(|c| c.is_ascii_digit())
        {
            push(w, &mut out);
        }
    }
    out
}

/// What a change needs to read, in one call: by default, compact and targeted (short named nodes
/// whole; long named nodes and text-matched nodes as signature + matching lines with a few lines
/// of context, plus matching doc/non-code lines); with `full`, whole bodies up to 8,000 chars.
pub fn context(
    project: &nodewise_core::config::Project,
    db: &Db,
    args: &[String],
    budget: usize,
    full: bool,
) -> anyhow::Result<String> {
    let root = &project.root;
    // Each argument is a term (a node's name, a text); a sentence is cut into its terms.
    let mut terms: Vec<String> = vec![];
    for a in args {
        if a.split_whitespace().count() > 4 {
            terms.extend(context_terms(a));
        } else if !a.trim().is_empty() {
            terms.push(a.trim().to_string());
        }
    }
    let phrase = |t: &str| t.chars().any(|c| !(c.is_alphanumeric() || c == '_'));
    let mut files: std::collections::BTreeMap<String, String> = Default::default();
    // Each node's code, lowercased, once.
    let mut codes: Vec<(&Node, String)> = vec![];
    for n in db.nodes.iter() {
        if matches!(n.kind, Kind::Manifest | Kind::BuildScript | Kind::Test) {
            continue;
        }
        let src = files
            .entry(n.file.clone())
            .or_insert_with(|| std::fs::read_to_string(root.join(&n.file)).unwrap_or_default());
        let Some(code) = src.get(n.span.start_byte..n.span.end_byte) else { continue };
        codes.push((n, code.to_lowercase()));
    }
    // A term held by few nodes says more than one held by many (`ui_example` against `field`).
    let total = codes.len().max(1) as f64;
    let weight: Vec<f64> = terms
        .iter()
        .map(|t| {
            let tl = t.to_lowercase();
            let held = codes.iter().filter(|(_, c)| c.contains(&tl)).count().max(1) as f64;
            (total / held).ln().max(0.1) * if phrase(t) { 2.0 } else { 1.0 }
        })
        .collect();
    let mut scored: Vec<(f64, usize, &Node)> = vec![];
    for (n, lc) in &codes {
        let name = n.name.rsplit('.').next().unwrap_or(&n.name).to_lowercase();
        let mut score = 0.0;
        for (t, w) in terms.iter().zip(&weight) {
            let tl = t.to_lowercase();
            if !phrase(t) && name == tl {
                score += 4.0 * w;
            } else if !phrase(t) && tl.len() >= 5 && name.contains(&tl) {
                score += 1.5 * w;
            }
            if lc.contains(&tl) {
                score += w;
            }
        }
        if score > 0.0 {
            scored.push((score, lc.len(), n));
        }
    }
    // A term that names a node brings it first (`ui_example`, `UiExample.fmt`, `nodewise::query::grep`).
    for (n, _) in &codes {
        let named = terms.iter().any(|t| {
            n.id == *t
                || n.name == *t
                || n.id.ends_with(&format!("::{t}"))
                || n.name.rsplit('.').next() == Some(t.as_str()) && !t.contains('.')
        });
        if named {
            match scored.iter_mut().find(|s| s.2.id == n.id) {
                Some(s) => s.0 += 1000.0,
                None => scored.push((1000.0, 0, *n)),
            }
        }
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let best = scored.iter().map(|s| s.0).filter(|s| *s < 1000.0).fold(0.0, f64::max);
    scored.retain(|s| s.0 >= best / 4.0 || s.0 >= 1000.0);
    // What the best two call and also name a term of: the next place a change goes.
    let top: Vec<String> = scored.iter().take(2).map(|s| s.2.id.clone()).collect();
    let uses = crate::index::around(project, db, &top, crate::index::Around { up: 0, down: 1 })?;
    for id in &top {
        for l in uses.links.iter().filter(|l| &l.from == id) {
            if scored.iter().any(|s| s.2.id == l.to) {
                continue;
            }
            if let Some((n, lc)) = codes.iter().find(|(n, _)| n.id == l.to)
                && terms.iter().any(|t| lc.contains(&t.to_lowercase()))
            {
                let at = 2.min(scored.len());
                scored.insert(at, (best / 4.0, lc.len(), *n));
            }
        }
    }
    let mut out = String::new();
    let mut shown = 0;
    let mut omitted: Vec<String> = vec![];
    for (score, _, n) in &scored {
        let src = &files[&n.file];
        let code = &src[n.span.start_byte..n.span.end_byte];
        let line_count = code.lines().count();
        let named = *score >= 1000.0;
        let body = if full {
            if code.len() <= 8000 {
                code.to_string()
            } else {
                excerpt(code, &terms, 8000, n.span.start_line, 4)
            }
        } else if named && line_count <= 40 && code.len() <= 1800 {
            code.to_string()
        } else if named {
            let cap = 1600;
            let ex = excerpt(code, &terms, cap, n.span.start_line, 2);
            if ex.lines().count() < line_count {
                format!("{ex}    ({line_count} lines total; `nodewise show {} --body` for all)\n", n.id)
            } else {
                ex
            }
        } else {
            // Text-matched node: signature + matching lines with +/-2 context lines.
            let ex = excerpt(code, &terms, 1400, n.span.start_line, 2);
            if !ex.contains(n.signature.trim()) { format!("  {}\n{ex}", n.signature) } else { ex }
        };
        let users = crate::index::around(
            project,
            db,
            std::slice::from_ref(&n.id),
            crate::index::Around { up: 1, down: 0 },
        )?;
        let callers: Vec<String> = users
            .links
            .iter()
            .filter(|l| l.to == n.id)
            .map(|l| l.from.rsplit("::").next().unwrap_or(&l.from).to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let head = format!(
            "== {} ({}, {}:{}-{}){}\n",
            n.id,
            n.kind.as_str(),
            n.file,
            n.span.start_line,
            n.span.end_line,
            if callers.is_empty() { String::new() } else { format!(" called by {}", callers.join(", ")) }
        );
        if out.len() + head.len() + body.len() > budget && shown > 0 {
            if omitted.len() < 12 {
                omitted.push(format!("{} ({}:{})", n.id, n.file, n.span.start_line));
            }
            continue;
        }
        out.push_str(&head);
        out.push_str(&body);
        if !body.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
        shown += 1;
    }
    // Plain Rust files: lines that hold a code span or a quote of the task.
    for t in terms.iter().filter(|t| phrase(t) && t.len() >= 6) {
        for h in grep(root, db, t).into_iter().filter(|h| h["node"].is_null()).take(2) {
            let file = h["file"].as_str().unwrap_or("").to_string();
            let line = h["line"].as_u64().unwrap_or(1) as usize;
            let text = std::fs::read_to_string(root.join(&file)).unwrap_or_default();
            let lines: Vec<&str> = text.lines().collect();
            let (a, b) = (line.saturating_sub(4), (line + 3).min(lines.len()));
            let part = format!("== {file}:{}-{} (a plain file)\n{}\n\n", a + 1, b, lines[a..b].join("\n"));
            if out.len() + part.len() <= budget {
                out.push_str(&part);
            }
        }
    }
    // Docs and non-code files matching rare terms (e.g. `skill/help/*.md`, `nodewise.toml`).
    let mut doc_lines: Vec<String> = vec![];
    for t in terms.iter().filter(|t| t.len() >= 4) {
        for h in grep_docs(project, t).into_iter().take(4) {
            let entry = format!(
                "  {}:{}  {}",
                h["file"].as_str().unwrap_or(""),
                h["line"],
                snippet_line(h["text"].as_str().unwrap_or(""), t, 120)
            );
            if !doc_lines.contains(&entry) {
                doc_lines.push(entry);
            }
        }
    }
    if !doc_lines.is_empty() && out.len() + 600 <= budget {
        out.push_str("== docs/files\n");
        for l in doc_lines.iter().take(8) {
            out.push_str(l);
            out.push('\n');
        }
        out.push('\n');
    }
    if !omitted.is_empty() {
        out.push_str(&format!("also: {}\n", omitted.join(", ")));
    }
    if out.is_empty() {
        return Ok(format!(
            "nothing in the code holds the task's terms ({}): `nodewise find <name>`",
            terms.join(", ")
        ));
    }
    out.push_str(&format!(
        "({} nodes, {} chars, terms: {}; `--full` for whole bodies, `nodewise show <node> --body|--match <t>|--lines A-B`)\n",
        shown,
        out.len(),
        terms.join(", ")
    ));
    Ok(out)
}

/// The lines of a node's code that hold a term, with `radius` lines around each, numbered by file
/// line and cut at `max`.
fn excerpt(code: &str, terms: &[String], max: usize, start_line: usize, radius: usize) -> String {
    let lines: Vec<&str> = code.lines().collect();
    let lower_terms: Vec<String> = terms.iter().map(|t| t.to_lowercase()).collect();
    let hit: Vec<bool> = lines
        .iter()
        .map(|l| {
            let ll = l.to_lowercase();
            lower_terms.iter().any(|t| ll.contains(t))
        })
        .collect();
    let mut keep = vec![false; lines.len()];
    let any_hit = hit.iter().any(|h| *h);
    for (i, h) in hit.iter().enumerate() {
        if *h || i < 2 || (!any_hit && i < 18) {
            for k in i.saturating_sub(radius)..(i + radius + 1).min(lines.len()) {
                keep[k] = true;
            }
        }
    }
    let mut out = String::new();
    let mut gap = false;
    for (i, l) in lines.iter().enumerate() {
        if keep[i] {
            out.push_str(&format!("{:>4} | {l}\n", start_line + i));
            gap = false;
        } else if !gap {
            out.push_str("     | ...\n");
            gap = true;
        }
        if out.len() > max {
            out.push_str("     | ... (cut: `nodewise show <node> --body` or `--lines A-B`)\n");
            break;
        }
    }
    out
}

/// The project at a glance, within `budget` characters: each module with its file, and in it the
/// nodes most called from elsewhere, a line each (`name: signature  [callers]`). Read first, it
/// gives an agent the names to ask for, without searching.
pub fn map(db: &Db, budget: usize) -> String {
    use nodewise_core::db::Kind;
    let mut callers: std::collections::HashMap<&str, std::collections::BTreeSet<&str>> = Default::default();
    for l in db.links.iter() {
        if l.from != l.to {
            callers.entry(l.to.as_str()).or_default().insert(l.from.as_str());
        }
    }
    let count = |id: &str| callers.get(id).map_or(0, |s| s.len());
    // A crate's integration tests too, not the tests among its code.
    let test =
        |n: &Node| n.kind == Kind::Test && !nodewise_core::rust::is_integration_test(&n.file, &n.module);
    let nodes: Vec<&Node> = db
        .nodes
        .iter()
        .filter(|n| !matches!(n.kind, Kind::Manifest | Kind::BuildScript) && !test(n))
        .collect();
    let module_of =
        |n: &Node| if n.module.is_empty() { n.krate.clone() } else { format!("{}::{}", n.krate, n.module) };
    // A node is its name in the module's line (the module gives the rest of its id).
    let line = |n: &Node| format!("{}, ", n.name);
    // Every module named once (its file, how many nodes); then nodes by callers, while there is room.
    let mut modules: std::collections::BTreeMap<String, (String, usize)> = Default::default();
    for n in &nodes {
        let e = modules.entry(module_of(n)).or_insert((n.file.clone(), 0));
        e.1 += 1;
    }
    let mut used: usize =
        modules.iter().map(|(m, (f, k))| m.len() + f.len() + 20 + k.to_string().len()).sum::<usize>() + 120;
    let mut ranked: Vec<&Node> = nodes.clone();
    ranked
        .sort_by(|a, b| count(&b.id).cmp(&count(&a.id)).then(b.public.cmp(&a.public)).then(a.id.cmp(&b.id)));
    let ranked_first = ranked.first().map(|n| n.id.clone()).unwrap_or_default();
    let mut shown: std::collections::BTreeMap<String, Vec<&Node>> = Default::default();
    let mut left = 0;
    for n in ranked {
        let l = line(n).len();
        if used + l > budget {
            left += 1;
            continue;
        }
        used += l;
        shown.entry(module_of(n)).or_default().push(n);
    }
    let mut out = String::new();
    for (m, (file, k)) in &modules {
        let names: Vec<&str> =
            shown.get(m).map(|ns| ns.iter().map(|n| n.name.as_str()).collect()).unwrap_or_default();
        let more = if names.len() < *k { format!(" (+{})", k - names.len()) } else { String::new() };
        out.push_str(&format!("{m} ({file}): {}{more}\n", names.join(", ")));
    }
    out.push_str(&format!(
        "({} of {} nodes named, the most called first in each module; a node's id is its module and name, e.g. `{}`. `nodewise context <ids>` shows them whole.)\n",
        nodes.len() - left,
        nodes.len(),
        ranked_first
    ));
    out
}

/// The nodes the program starts from, never dead though nothing in the index calls them: `main`
/// functions, tests, methods of a trait's impl (called through the trait), and nodes named in a
/// Rust file nodewise does not index (a harness, a build script) or in nodewise.toml.
pub fn roots(root: &std::path::Path, db: &Db) -> std::collections::BTreeSet<String> {
    use nodewise_core::db::Kind;
    let mut out: std::collections::BTreeSet<String> = Default::default();
    let mut plain = std::fs::read_to_string(root.join(nodewise_core::config::RULES_FILE)).unwrap_or_default();
    let indexed: std::collections::BTreeSet<&str> = db.nodes.iter().map(|n| n.file.as_str()).collect();
    let walker = walkdir::WalkDir::new(root).into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !(e.file_type().is_dir() && (n == "target" || n == ".nodewise" || n == ".git" || n == "node_modules"))
    });
    for e in walker.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "rs")) {
        let rel = e.path().strip_prefix(root).unwrap_or(e.path()).to_string_lossy().to_string();
        if !indexed.contains(rel.as_str()) {
            plain.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
        }
    }
    let word = |text: &str, name: &str| {
        text.match_indices(name).any(|(i, _)| {
            let before = text[..i].chars().next_back();
            let after = text[i + name.len()..].chars().next();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
    };
    out.extend(db.roots.iter().cloned());
    for n in db.nodes.iter() {
        let short = n.name.rsplit('.').next().unwrap_or(&n.name);
        // Not tests: what only a test uses is dead code (the compiler says so too).
        let entry = matches!(n.kind, Kind::Manifest | Kind::BuildScript)
            || n.name == "main"
            || n.trait_impl.is_some();
        if entry || word(&plain, short) {
            out.insert(n.id.clone());
        }
    }
    out
}

/// What only the nodes `of` use: each node (not an entry point) whose every user (`users`) is one
/// of them or, in turn, used only by them; the nodes themselves left out.
pub fn only_used_by(
    users: &std::collections::HashMap<String, std::collections::BTreeSet<String>>,
    db: &Db,
    of: &std::collections::BTreeSet<String>,
    roots: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let mut set: std::collections::BTreeSet<String> = of.clone();
    loop {
        let mut grew = false;
        for n in db.nodes.iter() {
            if set.contains(&n.id) || roots.contains(&n.id) {
                continue;
            }
            let by = users.get(&n.id);
            if by.is_some_and(|b| !b.is_empty() && b.iter().all(|c| set.contains(c))) {
                set.insert(n.id.clone());
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    set.into_iter().filter(|id| !of.contains(id)).collect()
}

/// Distinctive protocol/marker strings (e.g. `"NODEWISEDONE"`, `"NODEWISE_BG_CHECK"`, `"hook-block-read"`)
/// inside `removed` nodes that appear in only 1-2 other nodes in the project — likely dead once
/// `removed` goes. Returns `(marker, holder_id, file, line_1based, trimmed_line)`.
pub fn only_markers(
    root: &std::path::Path,
    db: &Db,
    removed: &std::collections::BTreeSet<String>,
) -> Vec<(String, String, String, usize, String)> {
    fn extract_markers(code: &str) -> std::collections::BTreeSet<String> {
        let mut out = std::collections::BTreeSet::new();
        for line in code.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            let bytes = line.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    i += 1;
                    let start = i;
                    while i < bytes.len() && bytes[i] != b'"' {
                        if bytes[i] == b'\\' && i + 1 < bytes.len() {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    let lit = &line[start..i.min(line.len())];
                    // Take the leading marker token before tab/newline/brace/space/colon/equals.
                    let head =
                        lit.split(['\\', '\t', '\n', '\r', '{', '}', ' ', '=', ':']).next().unwrap_or("");
                    let len = head.len();
                    let valid = len >= 5
                        && len <= 48
                        && head.as_bytes()[0].is_ascii_alphabetic()
                        && head.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                    if valid {
                        let upper_letters = head.bytes().filter(|b| b.is_ascii_uppercase()).count();
                        let all_upper = upper_letters >= 4 && head.bytes().all(|b| !b.is_ascii_lowercase());
                        let kebab_or_snake = (head.contains('_') || head.contains('-'))
                            && len >= 8
                            && !head.ends_with(".rs")
                            && !head.ends_with(".md");
                        if all_upper || kebab_or_snake {
                            out.insert(head.to_string());
                        }
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
        }
        out
    }

    let mut files: std::collections::HashMap<String, String> = Default::default();
    let mut read_node = |n: &Node| -> String {
        let src = files
            .entry(n.file.clone())
            .or_insert_with(|| std::fs::read_to_string(root.join(&n.file)).unwrap_or_default());
        src.get(n.span.start_byte..n.span.end_byte.min(src.len())).unwrap_or("").to_string()
    };

    let mut candidates: std::collections::BTreeSet<String> = Default::default();
    for id in removed {
        if let Some(n) = db.node(id) {
            candidates.extend(extract_markers(&read_node(n)));
        }
    }
    if candidates.is_empty() {
        return vec![];
    }

    // Ignore markers that are also node names (covered by the call/use graph already).
    let node_names: std::collections::HashSet<&str> =
        db.nodes.iter().map(|n| n.name.rsplit('.').next().unwrap_or(&n.name)).collect();
    candidates.retain(|m| !node_names.contains(m.as_str()));

    let mut hits_by_marker: std::collections::BTreeMap<String, Vec<(String, String, usize, String)>> =
        Default::default();
    for n in db.nodes.iter() {
        if removed.contains(&n.id) || matches!(n.kind, Kind::Manifest | Kind::BuildScript) {
            continue;
        }
        let code = read_node(n);
        let other_markers = extract_markers(&code);
        for m in &candidates {
            if !other_markers.contains(m) {
                continue;
            }
            // Find the first line in this node that holds the marker inside a quote.
            let quoted_hit =
                code.lines().enumerate().find(|(_, l)| l.contains('"') && l.contains(m.as_str()));
            if let Some((li, l)) = quoted_hit {
                hits_by_marker.entry(m.clone()).or_default().push((
                    n.id.clone(),
                    n.file.clone(),
                    n.span.start_line + li,
                    l.trim().to_string(),
                ));
            }
        }
    }

    let mut out = vec![];
    for (marker, hits) in hits_by_marker {
        // Shared with only 1-2 other nodes -> strong signal of a private protocol/event marker.
        if !hits.is_empty() && hits.len() <= 2 {
            for (holder, file, line, txt) in hits {
                out.push((marker.clone(), holder, file, line, txt));
            }
        }
    }
    out
}

/// `nodewise only <node>`: what only that node uses, which would go with it.
pub fn only_text(
    project: &nodewise_core::config::Project,
    db: &Db,
    names: &[String],
) -> anyhow::Result<String> {
    let root = &project.root;
    let mut of: std::collections::BTreeSet<String> = Default::default();
    for name in names {
        of.insert(db.resolve(name)?.id.clone());
    }
    let roots = roots(root, db);
    let only: Vec<String> = if db.js || (db.scip_ran && db.scip_stale.is_empty()) || crate::lsp::disabled() {
        let current;
        let db = if db.js || (db.scip_ran && db.scip_stale.is_empty()) {
            db
        } else {
            let mut d = db.clone();
            crate::index::exact(project, &mut d)?;
            current = d;
            &current
        };
        let (users, _) = users(root, db);
        only_used_by(&users, db, &of, &roots)
    } else {
        // Asked of rust-analyzer from what they use, level by level.
        crate::links::only_used_by(project, db, &of, &roots)?.0.into_iter().collect()
    };
    let mut all_gone = of.clone();
    all_gone.extend(only.iter().cloned());
    let markers = only_markers(root, db, &all_gone);
    let mut out = String::new();
    let who = of.iter().cloned().collect::<Vec<_>>().join(", ");
    if only.is_empty() {
        out.push_str(&format!("nothing is used only by {who}\n"));
    } else {
        out.push_str(&format!("used only by {who} ({}):\n", only.len()));
        for id in &only {
            if let Some(n) = db.node(id) {
                out.push_str(&format!("  {id}  ({}, {}:{})\n", n.kind.as_str(), n.file, n.span.start_line));
            }
        }
    }
    if !markers.is_empty() {
        out.push_str(&format!("markers/strings shared only with removed nodes ({}):\n", markers.len()));
        for (marker, holder, file, line, txt) in &markers {
            out.push_str(&format!(
                "  \"{marker}\"  {file}:{line}  {holder}  {}\n",
                snippet_line(txt, marker, 100)
            ));
        }
    }
    out.push_str(&format!(
        "(`== node_remove {} with_used=true` removes {} with all of it)\n",
        of.iter().cloned().collect::<Vec<_>>().join(" "),
        if of.len() == 1 { "it" } else { "them" }
    ));
    Ok(out)
}

/// `nodewise unused`: the nodes nothing reaches from the entry points (`roots`), public ones too, in
/// three groups: no user at all, used only by tests, used only by code that is itself unreached.
pub fn unused(root: &std::path::Path, db: &Db) -> String {
    use nodewise_core::db::Kind;
    let roots = roots(root, db);
    let (mut users, unsure) = users(root, db);
    // A call through a base method may run each override: the base's users use them too.
    for n in db.nodes.iter().filter(|n| n.kind == Kind::Method) {
        if let Some(b) = db.overridden(n) {
            let top = db.family_base(b);
            for base in [b, top] {
                if let Some(by) = users.get(&base.id).cloned() {
                    users.entry(n.id.clone()).or_default().extend(by);
                }
            }
        }
    }
    // `new C()` uses C: whoever uses a class uses its constructor too.
    for n in
        db.nodes.iter().filter(|n| n.kind == Kind::Method && n.name.rsplit('.').next() == Some("constructor"))
    {
        let class = n.id.trim_end_matches(".constructor").to_string();
        if let Some(by) = users.get(&class).cloned() {
            users.entry(n.id.clone()).or_default().extend(by);
        }
    }
    let mut uses: std::collections::HashMap<&str, Vec<&str>> = Default::default();
    for (to, froms) in &users {
        for f in froms {
            uses.entry(f.as_str()).or_default().push(to.as_str());
        }
    }
    let mut live: std::collections::BTreeSet<&str> = roots.iter().map(String::as_str).collect();
    let mut todo: Vec<&str> = live.iter().copied().collect();
    while let Some(id) = todo.pop() {
        for to in uses.get(id).cloned().unwrap_or_default() {
            if live.insert(to) {
                todo.push(to);
            }
        }
    }
    let is_test = |id: &str| db.node(id).is_some_and(|n| n.kind == Kind::Test);
    let dead: Vec<&nodewise_core::db::Node> = db
        .nodes
        .iter()
        .filter(|n| {
            !live.contains(n.id.as_str())
                && !matches!(n.kind, Kind::Test | Kind::Manifest | Kind::BuildScript)
        })
        .collect();
    let by = |n: &nodewise_core::db::Node| -> Vec<String> {
        users.get(&n.id).map(|u| u.iter().cloned().collect()).unwrap_or_default()
    };
    let mut groups: [(String, Vec<String>); 3] = [
        ("no user".into(), vec![]),
        ("used only by tests (they go with it: `with_callers=true`)".into(), vec![]),
        ("used only by code nothing reaches".into(), vec![]),
    ];
    let mut unsure_n = 0;
    for n in dead {
        let u = by(n);
        let g = if u.is_empty() {
            0
        } else if u.iter().all(|x| is_test(x)) {
            1
        } else {
            2
        };
        let names: Vec<String> = u.iter().map(|x| db.node(x).map_or(x.clone(), |c| c.name.clone())).collect();
        let mut line = format!("  {}  ({}, {}:{})", n.id, n.kind.as_str(), n.file, n.span.start_line);
        if g > 0 {
            line.push_str(&format!("  by {}", names.join(", ")));
        }
        if unsure.contains(&n.id) {
            line.push_str("  [unsure: by name only]");
            unsure_n += 1;
        }
        groups[g].1.push(line);
    }
    let mut out = String::new();
    for (title, lines) in &groups {
        out.push_str(&format!("{title} ({}):\n", lines.len()));
        for l in lines {
            out.push_str(l);
            out.push('\n');
        }
    }
    if unsure_n > 0 {
        out.push_str(&format!("{unsure_n} unsure: their files changed since rust-analyzer last read them (`nodewise index --wait`)\n"));
    }
    if db.js {
        out.push_str(&format!(
            "(entry points: each mod's default-exported class, its `init` and its `render`. Users: exact links, and calls on a receiver nothing resolved, which may reach every method of that name; {}. `== node_remove <ids> with_used=true` removes them.)\n",
            db.links_note
        ));
        return out;
    }
    out.push_str("(entry points: `main`, methods of a trait's impl, a `#[global_allocator]`, what a public path from a library's root reaches, names in Rust files nodewise does not index and in nodewise.toml. Users: rust-analyzer's links, and constants captured in format strings. `== node_remove <ids> with_used=true with_callers=true` removes them with their tests.)\n");
    out
}

/// The family lines `nodewise show` prints for a method: what it overrides (and whether it calls the
/// base: `super.m(...)`), or what overrides it and, for a trait's method, the implementers that
/// use its default or lack it. Empty for a node outside any family.
pub fn family_lines(db: &Db, n: &nodewise_core::db::Node, src: &str) -> Vec<String> {
    use nodewise_core::db::Kind;
    let mut out = vec![];
    if n.kind != Kind::Method {
        return out;
    }
    let m = n.name.rsplit('.').next().unwrap_or(&n.name);
    if let Some(base) = db.overridden(n) {
        let body = src.get(n.body.start_byte..n.body.end_byte).unwrap_or("");
        let calls = if db.js {
            if body.contains(&format!("super.{m}(")) { "; calls it (super)" } else { "; does not call it" }
        } else {
            ""
        };
        out.push(format!("overrides: {}{calls}", base.id));
    }
    let overs = db.overrides_of(n);
    if !overs.is_empty() {
        let names: Vec<&str> = overs.iter().map(|o| o.name.as_str()).collect();
        out.push(format!("overridden by ({}): {}", overs.len(), names.join(", ")));
    }
    // A trait's method: implementers of the trait that have no method of their own.
    if !db.js
        && n.trait_impl.is_none()
        && db.nodes.iter().any(|t| Some(&t.name) == n.owner.as_ref() && t.signature.contains("trait "))
    {
        let tr = n.owner.clone().unwrap_or_default();
        let implementers: std::collections::BTreeSet<&str> = db
            .nodes
            .iter()
            .filter(|x| x.trait_impl.as_deref().map(crate::rust::base_type).as_deref() == Some(tr.as_str()))
            .filter_map(|x| x.owner.as_deref())
            .collect();
        let lacking: Vec<&str> = implementers
            .iter()
            .copied()
            .filter(|t| !db.nodes.iter().any(|x| x.kind == Kind::Method && x.name == format!("{t}.{m}")))
            .collect();
        if !lacking.is_empty() {
            let has_default = n.body.end_byte > n.body.start_byte;
            out.push(format!(
                "{} ({}): {}",
                if has_default { "uses the default" } else { "lacks it" },
                lacking.len(),
                lacking.join(", ")
            ));
        }
    }
    out
}

/// For `nodewise callers` of an override: the exact callers of what it overrides, up the family (a
/// call through the base may run this override).
pub fn reached_through(db: &Db, n: &nodewise_core::db::Node) -> Vec<String> {
    let mut out = vec![];
    let mut cur = n;
    for _ in 0..32 {
        let Some(base) = db.overridden(cur) else { break };
        // Not the override itself (its `super` call runs the base, not itself).
        let froms: std::collections::BTreeSet<String> = db
            .callers(&base.id)
            .iter()
            .filter(|l| l.from != n.id && !db.callers(&n.id).iter().any(|e| e.from == l.from))
            .map(|l| db.node(&l.from).map_or(l.from.clone(), |x| x.name.clone()))
            .collect();
        if !froms.is_empty() {
            out.push(format!(
                "may be reached through {} from: {}",
                base.name,
                froms.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        cur = base;
    }
    out
}

/// For `nodewise callees`: each callee that has overrides, and the overrides a call through it may reach.
pub fn may_reach(db: &Db, n: &nodewise_core::db::Node) -> Vec<String> {
    let mut out = vec![];
    let exact: std::collections::BTreeSet<&str> = db.callees(&n.id).iter().map(|l| l.to.as_str()).collect();
    for l in db.callees(&n.id) {
        let Some(t) = db.node(&l.to) else { continue };
        // Those the language server already linked exactly are listed above.
        let overs: Vec<&nodewise_core::db::Node> =
            db.overrides_of(t).into_iter().filter(|o| !exact.contains(o.id.as_str())).collect();
        if !overs.is_empty() {
            let names: Vec<&str> = overs.iter().map(|o| o.name.as_str()).collect();
            out.push(format!(
                "through {} it may reach, by the receiver's type: {}",
                t.name,
                names.join(", ")
            ));
        }
    }
    out
}

/// What a removal does to method families, before anything is written: an override removed falls
/// back to what it overrides (refused when that has no body: a trait's required method); a base
/// removed names its overrides (in Rust they must go in the same call: an impl cannot keep a method
/// its trait no longer has). The lines to add to the change's note.
pub fn family_on_remove(db: &Db, names: &[String]) -> anyhow::Result<Vec<String>> {
    use nodewise_core::db::Kind;
    let gone: Vec<&nodewise_core::db::Node> = names.iter().filter_map(|q| db.resolve(q).ok()).collect();
    let ids: std::collections::BTreeSet<&str> = gone.iter().map(|n| n.id.as_str()).collect();
    // A whole type removed takes its methods (and a trait's impls go with it): no family question.
    let types: std::collections::BTreeSet<&str> =
        gone.iter().filter(|n| n.kind != Kind::Method).map(|n| n.name.as_str()).collect();
    let mut out = vec![];
    for n in gone.iter().filter(|n| n.kind == Kind::Method) {
        if let Some(b) = db.overridden(n).filter(|b| {
            !ids.contains(b.id.as_str()) && !b.owner.as_deref().is_some_and(|o| types.contains(o))
        }) {
            if b.body.end_byte <= b.body.start_byte {
                anyhow::bail!(
                    "{} implements {}, which has no default: removing it leaves {} without one. Give {} a default body first, or remove it from the trait in the same call",
                    n.id,
                    b.id,
                    n.owner.clone().unwrap_or_default(),
                    b.name
                );
            }
            out.push(format!(
                "calls of {} on a {} now run {} (what it overrode)",
                n.name,
                n.owner.clone().unwrap_or_default(),
                b.name
            ));
        }
        let left: Vec<&nodewise_core::db::Node> = db
            .overrides_of(n)
            .into_iter()
            .filter(|o| {
                !ids.contains(o.id.as_str()) && !o.owner.as_deref().is_some_and(|t| types.contains(t))
            })
            .collect();
        if !left.is_empty() {
            let names: Vec<&str> = left.iter().map(|o| o.name.as_str()).collect();
            if !db.js {
                anyhow::bail!(
                    "{} is overridden by {}: an impl cannot keep a method its trait no longer has. Remove them in the same call: `== node_remove {} {}`",
                    n.id,
                    names.join(", "),
                    n.id,
                    left.iter().map(|o| o.id.as_str()).collect::<Vec<_>>().join(" ")
                );
            }
            out.push(format!(
                "its overrides stay, now methods of their own classes that override nothing: {}",
                names.join(", ")
            ));
        }
    }
    Ok(out)
}

/// After a change to a trait or a base class: the methods it gained, and for each the implementers
/// (or subclasses) that lack it or take its default. `before` is the database before the change.
pub fn family_gained(before: &Db, after: &Db, ty: &str) -> Vec<String> {
    use nodewise_core::db::Kind;
    let Some(t) = after.node(ty) else { return vec![] };
    let had: std::collections::BTreeSet<&str> =
        before.nodes.iter().filter(|n| n.kind == Kind::Method).map(|n| n.id.as_str()).collect();
    let mut out = vec![];
    for m in after.nodes.iter().filter(|n| {
        n.kind == Kind::Method
            && n.owner.as_deref() == Some(t.name.as_str())
            && n.krate == t.krate
            && n.module == t.module
            && !had.contains(n.id.as_str())
    }) {
        let short = m.name.rsplit('.').next().unwrap_or(&m.name);
        // Rust: the types that implement the trait; JavaScript: the classes that extend the class.
        let kin: std::collections::BTreeSet<&str> = if after.js {
            after
                .nodes
                .iter()
                .filter(|c| c.kind != Kind::Method && c.trait_impl.as_deref() == Some(t.name.as_str()))
                .map(|c| c.name.as_str())
                .collect()
        } else {
            after
                .nodes
                .iter()
                .filter(|x| {
                    x.trait_impl.as_deref().map(crate::rust::base_type).as_deref() == Some(t.name.as_str())
                })
                .filter_map(|x| x.owner.as_deref())
                .collect()
        };
        let lacking: Vec<&str> = kin
            .into_iter()
            .filter(|k| {
                !after.nodes.iter().any(|x| x.kind == Kind::Method && x.name == format!("{k}.{short}"))
            })
            .collect();
        if lacking.is_empty() {
            continue;
        }
        let has_body = m.body.end_byte > m.body.start_byte;
        out.push(if after.js {
            format!("{} is new in {}: its subclasses inherit it ({})", m.name, t.name, lacking.join(", "))
        } else if has_body {
            format!(
                "{} is new in {}, with a default: these implementers take it: {}",
                m.name,
                t.name,
                lacking.join(", ")
            )
        } else {
            format!(
                "{} is new in {}, with no default: these implementers lack it and must have it: {}",
                m.name,
                t.name,
                lacking.join(", ")
            )
        });
    }
    out
}

/// Who uses each node, and the nodes whose users are only guessed. The users are the precise links
/// (rust-analyzer's), and a constant captured by name in a format string (`"{LIMIT}"`, which no
/// link gives). A node in a file rust-analyzer has not read since it changed (or with no
/// rust-analyzer at all) has only the name resolver's links: there, any node whose code holds its
/// name as a word counts as a user too, and the node is unsure.
pub fn users(
    root: &std::path::Path,
    db: &Db,
) -> (std::collections::HashMap<String, std::collections::BTreeSet<String>>, std::collections::BTreeSet<String>)
{
    use nodewise_core::db::Kind;
    let mut out: std::collections::HashMap<String, std::collections::BTreeSet<String>> = Default::default();
    for l in db.links.iter() {
        if l.from != l.to {
            out.entry(l.to.clone()).or_default().insert(l.from.clone());
        }
    }
    let mut files: std::collections::HashMap<&str, String> = Default::default();
    let mut codes: Vec<(&nodewise_core::db::Node, String)> = vec![];
    for n in db.nodes.iter() {
        let src = files
            .entry(n.file.as_str())
            .or_insert_with(|| std::fs::read_to_string(root.join(&n.file)).unwrap_or_default());
        codes.push((n, src.get(n.span.start_byte..n.span.end_byte.min(src.len())).unwrap_or("").to_string()));
    }
    // Format captures: `{NAME}` or `{NAME:..}` with NAME a constant's name, in the same crate.
    let consts: Vec<&nodewise_core::db::Node> =
        db.nodes.iter().filter(|n| n.kind == Kind::Constant).collect();
    for (n, code) in &codes {
        let b = code.as_bytes();
        let mut i = 0;
        while let Some(k) = code[i..].find('{') {
            let s = i + k + 1;
            let e = code[s..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .map_or(code.len(), |x| s + x);
            if e > s && (b[e - 1] != b'{') && e < b.len() && (b[e] == b'}' || b[e] == b':') {
                let name = &code[s..e];
                if name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                    && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                {
                    let mut hit: Vec<&&nodewise_core::db::Node> = consts
                        .iter()
                        .filter(|c| c.name == name && c.krate == n.krate && c.module == n.module)
                        .collect();
                    if hit.is_empty() {
                        hit = consts.iter().filter(|c| c.name == name && c.krate == n.krate).collect();
                    }
                    for c in hit {
                        if c.id != n.id {
                            out.entry(c.id.clone()).or_default().insert(n.id.clone());
                        }
                    }
                }
            }
            i = s;
        }
    }
    // No precise data: the name as a word, and unsure.
    let stale = |n: &nodewise_core::db::Node| !db.scip_ran || db.scip_stale.contains(&n.file);
    let mut unsure: std::collections::BTreeSet<String> = Default::default();
    let mut holders_free: std::collections::HashMap<&str, Vec<&str>> = Default::default();
    let mut holders_method: std::collections::HashMap<&str, Vec<&str>> = Default::default();
    // JavaScript: an unknown receiver may reach the method, so it counts as a user; no name guesses.
    for l in &db.unknown_links {
        out.entry(l.to.clone()).or_default().insert(l.from.clone());
    }
    if !db.js && db.nodes.iter().any(stale) {
        for (n, code) in &codes {
            let mut free_words: std::collections::BTreeSet<&str> = Default::default();
            let mut method_words: std::collections::BTreeSet<&str> = Default::default();
            let bytes = code.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
                    let s = i;
                    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                        i += 1;
                    }
                    let w = &code[s..i];
                    // A name right after `.` (like `.map(`) is a method or field access, not a free function.
                    let after_dot =
                        code[..s].trim_end().ends_with('.') && !code[..s].trim_end().ends_with("..");
                    if after_dot {
                        method_words.insert(w);
                    } else {
                        free_words.insert(w);
                    }
                } else {
                    i += 1;
                }
            }
            for w in free_words {
                holders_free.entry(w).or_default().push(n.id.as_str());
            }
            for w in method_words {
                holders_method.entry(w).or_default().push(n.id.as_str());
            }
        }
    }
    for n in db.nodes.iter().filter(|n| !db.js && stale(n)) {
        unsure.insert(n.id.clone());
        let short = n.name.rsplit('.').next().unwrap_or(&n.name);
        let list: Vec<&str> = if n.kind == Kind::Method {
            holders_method
                .get(short)
                .into_iter()
                .flatten()
                .chain(holders_free.get(short).into_iter().flatten())
                .copied()
                .collect()
        } else {
            holders_free.get(short).cloned().unwrap_or_default()
        };
        for h in list {
            if h != n.id {
                out.entry(n.id.clone()).or_default().insert(h.to_string());
            }
        }
    }
    (out, unsure)
}
