//! Changing code through the toolchain: contracts, examples, bodies, new nodes, renames, rewrites.
//! Every change is checked to parse before it is kept; a change that breaks the file is undone.

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use nodewise_contract::{parse_contract, same_name};
use serde::Serialize;

use crate::{index, log, rust};
use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Node};

/// What a change did.
#[derive(Debug, Clone, Serialize)]
pub struct Change {
    pub op: String,
    pub node: String,
    pub files: Vec<String>,
    /// What to do next, or what the change found.
    pub note: String,
}

pub(crate) fn read(project: &Project, file: &str) -> Result<String> {
    std::fs::read_to_string(project.root.join(file)).with_context(|| format!("reading {file}"))
}

/// Where the first syntax error of a Rust text is, if any.
pub fn syntax_error(src: &str) -> Option<String> {
    syntax_error_near(src, 0)
}

/// The first syntax error at or after byte `from` (where a change starts), else the first one.
pub fn syntax_error_near(src: &str, from: usize) -> Option<String> {
    let tree = rust::parse(src);
    let mut found: Vec<tree_sitter::Node> = vec![];
    let mut stack = vec![tree.root_node()];
    while let Some(n) = stack.pop() {
        if (n.is_error() && n.child_count() <= 3) || n.is_missing() {
            found.push(n);
        }
        if n.has_error() {
            for i in (0..n.child_count()).rev() {
                stack.push(n.child(i).unwrap());
            }
        }
    }
    if found.is_empty() {
        let root = tree.root_node();
        if !root.has_error() {
            return None;
        }
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            if n.is_error() {
                found.push(n);
            }
            for i in (0..n.child_count()).rev() {
                stack.push(n.child(i).unwrap());
            }
        }
    }
    found.sort_by_key(|n| n.start_byte());
    let n = found.iter().find(|n| n.start_byte() >= from).or(found.last()).copied()?;
    {
        {
            let p = n.start_position();
            let line = src.lines().nth(p.row).unwrap_or("").trim();
            Some(format!(
                "line {}, column {}: {} near `{}`",
                p.row + 1,
                p.column + 1,
                if n.is_missing() { format!("missing `{}`", n.kind()) } else { "syntax error".to_string() },
                line.chars().take(60).collect::<String>()
            ))
        }
    }
}

/// Writes a file if the result still parses; else leaves it as it was and says where it breaks.
pub(crate) fn write_checked(project: &Project, file: &str, new: &str, what: &str, from: usize) -> Result<()> {
    let js = file.ends_with(".js") || file.ends_with(".mjs");
    let err = if js { crate::ecma::syntax_error(new) } else { syntax_error_near(new, from) };
    if let Some(e) = err {
        let before = read(project, file).unwrap_or_default();
        let was_bad =
            if js { crate::ecma::syntax_error(&before).is_some() } else { syntax_error(&before).is_some() };
        if !was_bad {
            // In a script, the steps are judged together: a later step may close what this one opened.
            if crate::journal::is_open() {
                DEFERRED
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((file.to_string(), format!("{what} breaks {} ({e})", module_name(project, file))));
            } else {
                bail!("{what} would break {} ({e}); nothing was written", module_name(project, file));
            }
        }
    }
    crate::journal::write(project.root.join(file), new)?;
    Ok(())
}

/// Start of the line holding byte `at`.
pub(crate) fn line_start(src: &str, at: usize) -> usize {
    src[..at].rfind('\n').map(|i| i + 1).unwrap_or(0)
}

pub(crate) fn indent_of(src: &str, at: usize) -> String {
    let ls = line_start(src, at);
    src[ls..].chars().take_while(|c| *c == ' ' || *c == '\t').collect()
}

/// A contract's text as a comment block: `// contract <name>` and its lines.
pub fn render_block(text: &str, name: &str, indent: &str) -> Result<String> {
    let mut lines: Vec<String> =
        text.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    // Comment marks given by the caller are dropped.
    for l in &mut lines {
        if let Some(r) = l.strip_prefix("//") {
            *l = r.trim().to_string();
        }
    }
    lines.retain(|l| !l.is_empty());
    match lines.first() {
        Some(first) if first.starts_with("contract ") || first == "contract" => {
            let given = first.trim_start_matches("contract").trim();
            if !given.is_empty()
                && given != name
                && !same_name(given, name.rsplit('.').next().unwrap_or(name))
            {
                bail!("the contract is named `{given}` but the node is `{name}`");
            }
            lines.remove(0);
        }
        _ => {}
    }
    let mut out = format!("{indent}// contract {name}\n");
    let mut cont = false;
    for l in &lines {
        out.push_str(&format!("{indent}//   {}{l}\n", if cont { "  " } else { "" }));
        cont = l.ends_with('\\');
    }
    let plain = format!("contract {name}\n{}", lines.iter().map(|l| format!("  {l}\n")).collect::<String>());
    if let Err(e) = parse_contract(&plain) {
        bail!("the contract does not parse: {e}\n{plain}");
    }
    Ok(out)
}

/// Takes a node's contract block out.
pub fn contract_remove(project: &Project, db: &Db, node: &str) -> Result<()> {
    let n = db.resolve(node)?;
    let Some(c) = &n.contract else { return Ok(()) };
    if crate::store::sidecar(project) {
        return crate::store::put(project, n, None, "");
    }
    let src = read(project, &n.file)?;
    let mut new = src.clone();
    new.replace_range(c.span.start_byte..c.span.end_byte, "");
    write_checked(project, &n.file, &new, "the contract", c.span.start_byte)?;
    Ok(())
}

/// Adds or replaces the contract of a node.
pub fn contract_set(project: &Project, db: &Db, node: &str, text: &str) -> Result<Change> {
    let n = db.resolve(node)?;
    let src = read(project, &n.file)?;
    let at = line_start(&src, n.span.start_byte);
    let block = render_block(text, &n.name, &indent_of(&src, n.span.start_byte))?;
    // Who calls it, asked before the contract moves its name.
    let callers = {
        let up = crate::index::Around { up: crate::index::Around::ALL, down: 0 };
        let d = crate::index::around(project, db, std::slice::from_ref(&n.id), up)?;
        d.callers_transitive(&n.id).iter().filter(|c| d.node(c).is_some_and(|x| x.contract.is_some())).count()
    };
    let (start, end, verb) = match &n.contract {
        Some(c) => (c.span.start_byte, c.span.end_byte, "changed"),
        None => (at, at, "added"),
    };
    if crate::store::sidecar(project) {
        // Kept beside the code: the file is not touched.
        crate::store::put(project, n, Some(text), &indent_of(&src, n.span.start_byte))?;
    } else {
        let mut new = src.clone();
        new.replace_range(start..end, &block);
        write_checked(project, &n.file, &new, "the contract", start)?;
    }
    Ok(Change {
        op: "contract_set".into(),
        node: n.id.clone(),
        files: vec![n.file.clone()],
        note: format!(
            "contract {verb}. `nodewise check {}` runs its checks{}",
            n.name,
            if callers > 0 {
                format!(" and those of {callers} callers with contracts")
            } else {
                String::new()
            }
        ),
    })
}

/// Adds one example line to a node's contract.
/// `nodewise.example_set` and `nodewise.example_remove`: one line of a contract changed in place, or taken out. `which` is its
/// line number (as a check names it: `example 3` is line 3, the `contract` line being 1) or text
/// only that line holds. The new line may leave out `example`.
pub fn example_set(project: &Project, db: &Db, node: &str, which: &str, new: Option<&str>) -> Result<Change> {
    let n = db.resolve(node)?;
    let Some(c) = &n.contract else { bail!("{} has no contract", n.name) };
    let mut lines: Vec<String> = c.text.lines().map(|l| l.trim().to_string()).collect();
    let listing = || {
        lines
            .iter()
            .enumerate()
            .skip(1)
            .map(|(i, l)| format!("  {} {l}", i + 1))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let at = match which.trim().parse::<usize>() {
        Ok(k) if k >= 2 && k <= lines.len() => k - 1,
        Ok(k) => bail!("{} has no line {k}; its lines:\n{}", n.name, listing()),
        Err(_) => {
            // Runs of spaces count as one: a contract aligns its columns, a check's text does not.
            let squeeze = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
            let want = squeeze(which);
            let hits: Vec<usize> = lines
                .iter()
                .enumerate()
                .skip(1)
                .filter(|(_, l)| squeeze(l).contains(&want))
                .map(|(i, _)| i)
                .collect();
            match hits.as_slice() {
                [i] => *i,
                [] => bail!("no line of {}'s contract holds `{which}`; its lines:\n{}", n.name, listing()),
                _ => bail!(
                    "several lines of {}'s contract hold `{which}`: give the number; its lines:\n{}",
                    n.name,
                    listing()
                ),
            }
        }
    };
    let op = match new {
        Some(t) => {
            let t = t.trim();
            let keyword = t.split_whitespace().next().unwrap_or("");
            let kinds = [
                "example",
                "recorded",
                "rule",
                "gen",
                "when",
                "note",
                "size",
                "error",
                "in",
                "out",
                "calls",
                "emits",
                "type",
                "exception",
            ];
            lines[at] = if kinds.contains(&keyword) { t.to_string() } else { format!("example {t}") };
            "example_set"
        }
        None => {
            lines.remove(at);
            "example_remove"
        }
    };
    let mut ch = contract_set(project, db, &n.id, &lines[1..].join("\n"))?;
    ch.op = op.into();
    Ok(ch)
}

pub fn example_add(project: &Project, db: &Db, node: &str, line: &str) -> Result<Change> {
    let n = db.resolve(node)?;
    let line = line.trim();
    let line = line.strip_prefix("example").map(str::trim).unwrap_or(line);
    let Some(c) = &n.contract else {
        // No contract yet: this example starts one (nothing else to write first).
        let mut ch = contract_set(project, db, &n.id, &format!("example {line}"))?;
        ch.op = "example_add".into();
        ch.note = format!("example added (the contract starts with it). `nodewise check {}` runs it", n.name);
        return Ok(ch);
    };
    let mut lines: Vec<String> = c.text.lines().skip(1).map(|l| l.trim().to_string()).collect();
    let new_line = format!("example {line}");
    if lines
        .iter()
        .any(|l| l.split_whitespace().collect::<Vec<_>>() == new_line.split_whitespace().collect::<Vec<_>>())
    {
        bail!("{} already has this example", n.name);
    }
    let last = lines.iter().rposition(|l| l.starts_with("example"));
    match last {
        Some(i) => {
            // After the example and its continuation lines.
            let mut j = i;
            while lines[j].ends_with('\\') && j + 1 < lines.len() {
                j += 1;
            }
            lines.insert(j + 1, new_line);
        }
        None => lines.push(new_line),
    }
    let mut ch = contract_set(project, db, &n.id, &lines.join("\n"))?;
    ch.op = "example_add".into();
    ch.note = format!("example added. `nodewise check {}` runs it", n.name);
    Ok(ch)
}

/// Replaces a node's body: a function's block in braces, or a type's whole item.
pub fn body_set(project: &Project, db: &Db, node: &str, body: &str) -> Result<Change> {
    let n = db.resolve(node)?;
    // A manifest or a build script is its whole file.
    if matches!(n.kind, Kind::Manifest | Kind::BuildScript) {
        return file_set(project, &n.file, body);
    }
    let src = read(project, &n.file)?;
    let body = body.trim();
    let js = n.file.ends_with(".js") || n.file.ends_with(".mjs");
    // Comments to put above the item (given before a whole Rust fn).
    let mut above: Option<String> = None;
    let class = if js && matches!(n.kind, Kind::Type | Kind::Component) {
        crate::ecma::class_body_set(&src, n, body)?
    } else {
        None
    };
    let (start, end, text) = if let Some((start, end, text)) = class {
        (start, end, reindent(&text, &indent_of(&src, start)))
    } else if n.kind == Kind::Type && body.starts_with('{') {
        // Only the braces: the type's own head (`pub struct X<T>`) stays, and what follows it
        // (its braces, a tuple's fields and `;`) is replaced.
        let item = &src[n.span.start_byte..n.span.end_byte];
        // After the keyword: an attribute before it has parentheses of its own.
        let kw = ["struct ", "enum ", "union "].iter().filter_map(|k| item.find(k)).min().unwrap_or(0);
        let rest = &item[kw..];
        let at = kw
            + rest
                .find('{')
                .or_else(|| rest.find('('))
                .or_else(|| rest.rfind(';'))
                .ok_or_else(|| anyhow::anyhow!("{} has no body to replace", n.name))?;
        let head_end = n.span.start_byte + item[..at].trim_end().len();
        (head_end, n.span.end_byte, format!(" {}", reindent(body, &indent_of(&src, n.span.start_byte))))
    } else if n.kind == Kind::Type || n.kind == Kind::Constant || n.kind == Kind::Macro {
        match whole_rust_item(&src, n, body)? {
            Some(whole) => whole,
            None => (crate::work::head_start(&src, n), n.span.end_byte, body.to_string()),
        }
    } else {
        // Comments the text begins with: before a block they go first inside it, and before a
        // whole JavaScript function too; before a whole Rust fn, above it.
        let (comments, rest) = crate::ecma::leading_comments(body);
        let whole = if js { crate::ecma::whole_js_body(rest, n)? } else { whole_fn_body(rest, n)? };
        let unit = if js { "  " } else { "    " };
        if !js && whole.is_some() && !comments.is_empty() {
            above = Some(comments.to_string());
        }
        let block = whole.as_deref().or(Some(rest).filter(|r| r.starts_with('{')));
        let moved = match block {
            Some(b) if above.is_none() && !comments.is_empty() => {
                Some(crate::ecma::comments_into_block(comments, b, unit))
            }
            _ => None,
        };
        let body = moved.as_deref().or(whole.as_deref()).unwrap_or(body);
        // Statements without their braces: braces around them, the statements one step in when
        // they were given flat.
        let b = if body.starts_with('{') {
            body.to_string()
        } else {
            let unit = if js { "  " } else { "    " };
            let flat = body.lines().filter(|l| !l.trim().is_empty()).all(|l| !l.starts_with([' ', '\t']));
            let inner: Vec<String> = body
                .lines()
                .map(|l| if flat && !l.trim().is_empty() { format!("{unit}{l}") } else { l.to_string() })
                .collect();
            format!("{{\n{}\n}}", inner.join("\n"))
        };
        (n.body.start_byte, n.body.end_byte, reindent(&b, &indent_of(&src, n.body.start_byte)))
    };
    if end <= start {
        bail!("{} has no body to replace", n.name);
    }
    let mut new = src.clone();
    new.replace_range(start..end, &text);
    // Above the item: before the body, so its place stays.
    if let Some(c) = above {
        let (s, e, t) = comments_above(&src, n, &c);
        new.replace_range(s..e, &t);
    }
    write_checked(project, &n.file, &new, "the body", start)?;
    Ok(Change {
        op: "body_set".into(),
        node: n.id.clone(),
        files: vec![n.file.clone()],
        note: format!("body replaced. `nodewise check {}` runs its checks", n.name),
    })
}

/// The lines above a Rust item (from its contract to its own line) with `comments` put in: a doc
/// (`///`, `/**`) in place of the item's doc, the others before its attributes; a line it has
/// already is not put in again.
fn comments_above(src: &str, n: &Node, comments: &str) -> (usize, usize, String) {
    let item = line_start(src, crate::work::head_start(src, n));
    let top = with_head(src, item);
    let indent = indent_of(src, item);
    let is_doc = |l: &str| {
        let t = l.trim_start();
        t.starts_with("///") || t.starts_with("/**")
    };
    let doc_given = comments.lines().any(is_doc);
    let mut kept: Vec<String> =
        src[top..item].lines().filter(|l| !(doc_given && is_doc(l))).map(str::to_string).collect();
    let have: BTreeSet<String> = kept.iter().map(|l| l.trim().to_string()).collect();
    let add: Vec<String> = comments
        .lines()
        .filter(|l| !have.contains(l.trim()))
        .map(|l| if l.trim().is_empty() { String::new() } else { format!("{indent}{}", l.trim_end()) })
        .collect();
    let at = kept.iter().position(|l| l.trim_start().starts_with("#[")).unwrap_or(kept.len());
    kept.splice(at..at, add);
    (top, item, kept.iter().map(|l| format!("{l}\n")).collect())
}

/// A whole Rust item given to `body_set` (a type, a trait, a constant, a macro), as the text that
/// takes the place of the item and the lines above it: its head written once. A given doc takes
/// the place of its doc; a comment or attribute it has already is not put in again; derives are
/// merged; its visibility stays when none is given. Another name is refused. None when the text
/// is not one item.
fn whole_rust_item(src: &str, n: &Node, given: &str) -> Result<Option<(usize, usize, String)>> {
    let head = crate::work::head_start(src, n);
    let tree = nodewise_core::rust::parse(src);
    let mut at = tree.root_node().descendant_for_byte_range(head, head);
    while let Some(x) = at.filter(|x| x.start_byte() != head || x.child_by_field_name("name").is_none()) {
        at = x.parent();
    }
    let Some(item) = at else { return Ok(None) };
    let gtree = nodewise_core::rust::parse(given);
    let groot = gtree.root_node();
    if groot.has_error() {
        return Ok(None);
    }
    let mut c = groot.walk();
    let parts: Vec<tree_sitter::Node> = groot.named_children(&mut c).collect();
    let lead =
        |x: &tree_sitter::Node| matches!(x.kind(), "attribute_item" | "line_comment" | "block_comment");
    let Some(k) = parts.iter().position(|x| !lead(x)) else { return Ok(None) };
    let gitem = parts[k];
    if parts[k + 1..].iter().any(|x| !matches!(x.kind(), "line_comment" | "block_comment")) {
        return Ok(None);
    }
    let name =
        |x: tree_sitter::Node, s: &str| x.child_by_field_name("name").map(|m| s[m.byte_range()].to_string());
    let (had, has) = (name(item, src), name(gitem, given));
    if has.is_none() {
        return Ok(None);
    }
    if had != has {
        bail!(
            "this is `{}`, not {}: `nodewise.body_set` keeps the name; `nodewise.rename(\"{}\", <new name>)` changes it",
            has.unwrap_or_default(),
            n.name,
            n.name
        );
    }
    // What is above the item now: its comments (contract, doc) and attributes, next to it.
    let mut above = vec![];
    let mut prev = item.prev_named_sibling();
    let mut row = item.start_position().row;
    while let Some(p) = prev.filter(|p| lead(p) && p.end_position().row + 1 >= row) {
        row = p.start_position().row;
        above.insert(0, p);
        prev = p.prev_named_sibling();
    }
    let top = line_start(src, above.first().map_or(item.start_byte(), |p| p.start_byte()));
    let indent = indent_of(src, item.start_byte());
    let text = |x: &tree_sitter::Node, s: &str| s[x.byte_range()].trim_end().to_string();
    let is_doc = |t: &str| t.starts_with("///") || t.starts_with("/**");
    let derives = |t: &str| -> Option<Vec<String>> {
        let inner =
            t.strip_prefix("#[")?.trim_start().strip_prefix("derive")?.trim_start().strip_prefix('(')?;
        let inner = inner.trim_end().strip_suffix(']')?.trim_end().strip_suffix(')')?;
        Some(inner.split(',').map(|d| d.trim().to_string()).filter(|d| !d.is_empty()).collect())
    };
    let given_lead = &parts[..k];
    let (gcomments, gattrs): (Vec<_>, Vec<_>) = given_lead.iter().partition(|x| x.kind() != "attribute_item");
    let doc_given = gcomments.iter().any(|x| is_doc(&text(x, given)));
    // Comments: the item's (its doc only when none is given), then the given ones it lacks.
    let mut comments: Vec<String> = above
        .iter()
        .filter(|x| x.kind() != "attribute_item")
        .map(|x| text(x, src))
        .filter(|t| !(doc_given && is_doc(t)))
        .collect();
    for g in &gcomments {
        let t = text(g, given);
        if !comments.iter().any(|c| c.trim() == t.trim()) {
            comments.push(t);
        }
    }
    // Attributes: the item's, the derives merged into its first, then the given ones it lacks.
    let olds: Vec<String> =
        above.iter().filter(|x| x.kind() == "attribute_item").map(|x| text(x, src)).collect();
    let news: Vec<String> = gattrs.iter().map(|x| text(x, given)).collect();
    let mut merged: Vec<String> = vec![];
    for d in olds.iter().chain(&news).filter_map(|a| derives(a)).flatten() {
        if !merged.contains(&d) {
            merged.push(d);
        }
    }
    let derive_line = format!("#[derive({})]", merged.join(", "));
    let one_line = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut attrs: Vec<String> = vec![];
    for a in olds.iter().chain(&news) {
        let a = if derives(a).is_some() { derive_line.clone() } else { a.clone() };
        if !attrs.iter().any(|x| one_line(x) == one_line(&a)) {
            attrs.push(a);
        }
    }
    // The visibility the item has stays when none is given.
    let vis = |x: tree_sitter::Node, s: &str| {
        let mut c = x.walk();
        x.named_children(&mut c)
            .find(|v| v.kind() == "visibility_modifier")
            .map(|v| s[v.byte_range()].to_string())
    };
    let mut body = given[gitem.start_byte()..].trim_end().to_string();
    if vis(gitem, given).is_none()
        && let Some(v) = vis(item, src)
    {
        body = format!("{v} {body}");
    }
    let mut out = String::new();
    for l in comments.iter().chain(&attrs) {
        out.push_str(&format!("{indent}{}\n", reindent(l, &indent)));
    }
    out.push_str(&format!("{indent}{}", reindent(&body, &indent)));
    Ok(Some((top, n.span.end_byte.max(item.end_byte()), out)))
}

// contract matches_loose
//   example matches_loose("fn f() {\n    a(1);\n    b();\n}", "a(1);\nb();") = [(13, 27)]
//   example matches_loose("x  =  1; x = 1;", "x = 1;") = [(0, 8), (9, 15)]
//   example matches_loose("abc", "abd") = []
//   example matches_loose("abc", "  ") = []
//   example matches_loose("test_foo(1) + foo(2)", " foo(") = [(14, 18)]
//   example matches_loose("a(b); a (b)", "a ") = [(6, 7)]
/// Where `needle` is in `hay` (byte ranges), a run of white space in it matching any run in
/// `hay`: code `nodewise show` printed dedented is found in the indented file. White space at its start
/// or end must be there too (or `hay` starts or ends there); the range leaves it out.
pub fn matches_loose(hay: &str, needle: &str) -> Vec<(usize, usize)> {
    let parts: Vec<&str> = needle.split_whitespace().collect();
    if parts.is_empty() {
        return vec![];
    }
    let (lead, tail) = (needle.starts_with(char::is_whitespace), needle.ends_with(char::is_whitespace));
    let mut out = vec![];
    let mut from = 0;
    while let Some(k) = hay[from..].find(parts[0]) {
        let start = from + k;
        let mut at = start + parts[0].len();
        let mut ok = !lead || start == 0 || hay[..start].ends_with(char::is_whitespace);
        for p in &parts[1..] {
            let ws = hay[at..].len() - hay[at..].trim_start().len();
            if ws == 0 || !hay[at + ws..].starts_with(p) {
                ok = false;
                break;
            }
            at += ws + p.len();
        }
        ok = ok && (!tail || at == hay.len() || hay[at..].starts_with(char::is_whitespace));
        if ok {
            out.push((start, at));
            from = at;
        } else {
            from = start + parts[0].chars().next().map_or(1, char::len_utf8);
        }
    }
    out
}

/// Options for `body_replace` when `old` appears more than once in the node.
#[derive(Default, Clone)]
pub struct ReplaceOpts {
    /// 1-based occurrence index (`nth=2`).
    pub nth: Option<usize>,
    /// Pick the occurrence closest to this 1-based file line number (`near=835`).
    pub near: Option<usize>,
    /// Replace every occurrence in the node (`all=true`).
    pub all: bool,
}

/// Strips ` 123 | ` line-number prefixes copied from `nodewise show` / `nodewise context` when every
/// non-empty line carries one.
fn strip_line_prefixes(text: &str) -> Option<String> {
    let mut any = false;
    let mut out = vec![];
    for l in text.lines() {
        if l.trim().is_empty() {
            out.push("");
            continue;
        }
        let t = l.trim_start();
        let digits = t.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        let rest = t[digits..].trim_start_matches(' ');
        let Some(after) = rest.strip_prefix('|') else { return None };
        let after = after.strip_prefix(' ').unwrap_or(after);
        out.push(after);
        any = true;
    }
    any.then(|| out.join("\n"))
}

/// Finds the nearest lines in `src[s0..e0]` to `old`, formatted with exact 1-based file line
/// numbers, so a failed `body_replace` never needs a `nodewise show --body` round trip.
fn nearest_lines(src: &str, s0: usize, e0: usize, old: &str, label: &str) -> String {
    let base_line = src[..s0.min(src.len())].bytes().filter(|&b| b == b'\n').count() + 1;
    let slice = &src[s0.min(src.len())..e0.min(src.len())];
    let lines: Vec<&str> = slice.lines().collect();
    if lines.is_empty() {
        return format!("the text is not in {label}");
    }
    let tokens = |t: &str| -> BTreeSet<String> {
        t.split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|w| w.len() >= 2)
            .map(|w| w.to_lowercase())
            .collect()
    };
    let old_lines: Vec<&str> = old.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let old_toks = tokens(old);
    let win = old_lines.len().clamp(1, 6).min(lines.len());
    let mut best_score = 0usize;
    let mut best_idx = 0usize;
    for i in 0..=lines.len().saturating_sub(win) {
        let block = lines[i..i + win].join("\n");
        let block_toks = tokens(&block);
        let shared = old_toks.intersection(&block_toks).count();
        let mut bonus = 0usize;
        for ol in &old_lines {
            if ol.len() >= 4
                && lines[i..i + win]
                    .iter()
                    .any(|l| l.trim().contains(ol) || ol.contains(l.trim()) && l.trim().len() >= 4)
            {
                bonus += 3;
            }
        }
        let score = shared * 2 + bonus;
        if score > best_score {
            best_score = score;
            best_idx = i;
        }
    }
    let mut msg = format!("the text is not in {label}");
    if best_score > 0 {
        let lo = best_idx.saturating_sub(2);
        let hi = (best_idx + win + 2).min(lines.len()).min(lo + 12);
        msg.push_str(&format!(". Nearest lines in {label}:\n"));
        for (i, l) in lines.iter().enumerate().take(hi).skip(lo) {
            msg.push_str(&format!("{:>4} | {l}\n", base_line + i));
        }
        msg = msg.trim_end().to_string();
    } else if lines.len() <= 10 {
        msg.push_str(&format!(". Lines of {label}:\n"));
        for (i, l) in lines.iter().enumerate() {
            msg.push_str(&format!("{:>4} | {l}\n", base_line + i));
        }
        msg = msg.trim_end().to_string();
    }
    msg
}

/// Applies `old -> new` to `src` within `s0..e0` according to `opts`, returning `(new_src, first_byte, count)`.
fn apply_replace(
    src: &str,
    s0: usize,
    e0: usize,
    old: &str,
    new: &str,
    opts: &ReplaceOpts,
    label: &str,
) -> Result<(String, usize, usize)> {
    let mut old_owned = None;
    let mut new_owned = None;
    let mut found = matches_loose(&src[s0..e0], old);
    if found.is_empty()
        && let Some(stripped) = strip_line_prefixes(old)
    {
        let retry = matches_loose(&src[s0..e0], &stripped);
        if !retry.is_empty() {
            found = retry;
            old_owned = Some(stripped);
            if let Some(sn) = strip_line_prefixes(new) {
                new_owned = Some(sn);
            }
        }
    }
    let old = old_owned.as_deref().unwrap_or(old);
    let new = new_owned.as_deref().unwrap_or(new);
    if found.is_empty() {
        bail!("{}", nearest_lines(src, s0, e0, old, label));
    }
    let line_of = |byte: usize| src[..byte.min(src.len())].bytes().filter(|&b| b == b'\n').count() + 1;
    let ranges: Vec<(usize, usize)> = if opts.all {
        found.iter().map(|(a, b)| (s0 + a, s0 + b)).collect()
    } else if let Some(k) = opts.nth {
        if k == 0 || k > found.len() {
            bail!("`nth={k}` is out of range: {label} has {} matches", found.len());
        }
        let (a, b) = found[k - 1];
        vec![(s0 + a, s0 + b)]
    } else if let Some(near) = opts.near {
        let best = found.iter().min_by_key(|(a, _)| line_of(s0 + *a).abs_diff(near)).unwrap();
        vec![(s0 + best.0, s0 + best.1)]
    } else if found.len() == 1 {
        vec![(s0 + found[0].0, s0 + found[0].1)]
    } else {
        let mut msg = format!(
            "the text is {} times in {label} (pass nth=K, near=LINE, all=true, or give more context):\n",
            found.len()
        );
        for (i, (a, _)) in found.iter().enumerate() {
            let ln = line_of(s0 + *a);
            let txt = src.lines().nth(ln.saturating_sub(1)).unwrap_or("").trim();
            msg.push_str(&format!(
                "  {} (line {ln}): {}\n",
                i + 1,
                txt.chars().take(100).collect::<String>()
            ));
        }
        bail!("{}", msg.trim_end());
    };
    let count = ranges.len();
    let first = ranges[0].0;
    let mut out = src.to_string();
    // White space the old text starts or ends with and the new one does not goes with the match; a
    // line's indentation and its end stay.
    let edges = |out: &str, a: usize, b: usize| {
        let gone = |f: fn(&str) -> bool| f(old) && !f(new);
        let before = out[..a].trim_end_matches([' ', '\t']);
        let a = if gone(|t| t.starts_with(char::is_whitespace))
            && !before.is_empty()
            && !before.ends_with('\n')
        {
            before.len()
        } else {
            a
        };
        let b = if gone(|t| t.ends_with(char::is_whitespace)) {
            out.len() - out[b..].trim_start_matches([' ', '\t']).len()
        } else {
            b
        };
        (a, b)
    };
    for (a, b) in ranges.into_iter().rev() {
        if new.trim().is_empty() {
            // Deleting whole line(s): consume leading indent and trailing newline cleanly.
            let ls = line_start(&out, a);
            let le = out[b..].find('\n').map(|i| b + i + 1).unwrap_or(out.len());
            if out[ls..a].trim().is_empty() && out[b..le].trim().is_empty() {
                out.replace_range(ls..le, "");
            } else {
                let (a, b) = edges(&out, a, b);
                out.replace_range(a..b, "");
            }
        } else {
            let indent = indent_of(&out, a);
            let text = place_lines(new, old, &out[a..b], &indent);
            let (a, b) = edges(&out, a, b);
            out.replace_range(a..b, &text);
        }
    }
    Ok((out, first, count))
}

/// `nodewise.body_replace(node, old, new)`: the one place of `old` in the node's code (white space
/// loose) becomes `new`, its lines after the first indented as the line it starts on. Also works
/// on docs and non-code files (`nodewise.toml`, `crates/nodewise-core/help/flow.md`, `commands/*.cmd`).
#[allow(dead_code)]
pub fn body_replace(project: &Project, db: &Db, node: &str, old: &str, new: &str) -> Result<Change> {
    match body_replace_with(project, db, node, old, new, &ReplaceOpts::default()) {
        Err(e) => match crate::remove::gone_with_arm(old) {
            Some(note) => {
                Ok(Change { op: "body_replace".into(), node: node.to_string(), files: vec![], note })
            }
            None => Err(e),
        },
        ok => ok,
    }
}

/// `body_replace` with occurrence options (`nth`, `near`, `all`).
pub fn body_replace_with(
    project: &Project,
    db: &Db,
    node: &str,
    old: &str,
    new: &str,
    opts: &ReplaceOpts,
) -> Result<Change> {
    let n = match db.resolve(node) {
        Ok(n) => n,
        Err(e) => {
            if let Some((rel, abs)) = crate::query::resolve_doc_file(project, node) {
                let src = std::fs::read_to_string(&abs).with_context(|| format!("reading {rel}"))?;
                let (out, _, count) = apply_replace(&src, 0, src.len(), old, new, opts, &rel)?;
                if rel.ends_with(".toml")
                    && let Err(te) = out.parse::<toml::Table>()
                {
                    bail!("{rel} would not be TOML ({te}); nothing was written");
                }
                crate::journal::write(&abs, &out)?;
                let plural = if count > 1 { format!(" ({count} places)") } else { String::new() };
                return Ok(Change {
                    op: "body_replace".into(),
                    node: rel.clone(),
                    files: vec![rel.clone()],
                    note: format!("replaced in {rel}{plural}"),
                });
            }
            // Fall back to a module (`nodewise::main`, `nodewise`) or Rust source file path so top-level
            // declarations (`mod`, `use`, `#![...]`) can be edited with `body_replace` too.
            let mod_file = match crate::ecma::module_file(project, node)
                .map(Ok)
                .unwrap_or_else(|| crate::modules::file_of(project, node))
            {
                Ok(f) => Some(f),
                Err(_) => {
                    // A file path: the one file it names, never the first of several (`main.rs`).
                    let want = node.trim().trim_start_matches("./");
                    let of: Vec<&str> = db
                        .files
                        .iter()
                        .filter(|f| f.path == want || f.path.ends_with(&format!("/{want}")))
                        .map(|f| f.path.as_str())
                        .collect();
                    match of.as_slice() {
                        // A Rust file of no crate the project builds (a file nodewise ships and writes
                        // out, such as a harness's): its text, as any file.
                        [] if want.ends_with(".rs") && project.root.join(want).is_file() => {
                            Some(want.to_string())
                        }
                        [] => None,
                        [one] => Some(one.to_string()),
                        many => bail!(
                            "`{node}` names {} files; give the path of one: {}",
                            many.len(),
                            many.join(", ")
                        ),
                    }
                }
            };
            if let Some(file) = mod_file {
                let src = read(project, &file)?;
                let (out, a, count) = apply_replace(&src, 0, src.len(), old, new, opts, &file)?;
                write_checked(project, &file, &out, "the change", a)?;
                let plural = if count > 1 { format!(" ({count} places)") } else { String::new() };
                return Ok(Change {
                    op: "body_replace".into(),
                    node: file.clone(),
                    files: vec![file.clone()],
                    note: format!("replaced in {file}{plural}"),
                });
            }
            let q = node.replace("::", ".");
            let holds: Vec<&Node> = db
                .nodes
                .iter()
                .filter(|m| m.name == q || m.id.replace("::", ".").ends_with(&format!(".{q}")))
                .filter(|m| {
                    read(project, &m.file).is_ok_and(|s| {
                        !matches_loose(&s[m.span.start_byte..m.span.end_byte.min(s.len())], old).is_empty()
                    })
                })
                .collect();
            // A change goes only to the node named: one that holds the text is offered, not taken.
            match holds.as_slice() {
                [one] => {
                    bail!("{e}. The text is in {} ({}:{}): name it", one.id, one.file, one.span.start_line)
                }
                _ => return Err(e),
            }
        }
    };
    let src = read(project, &n.file)?;
    let (s0, e0) = (n.span.start_byte, n.span.end_byte);
    let (out, a, count) = match apply_replace(&src, s0, e0, old, new, opts, &n.name) {
        Ok(r) => r,
        Err(e) => {
            if let Some(c) = &n.contract
                && !matches_loose(&src[c.span.start_byte..c.span.end_byte.min(src.len())], old).is_empty()
            {
                bail!(
                    "the text is in {}'s contract block, not its code; use `example_set`, `example_remove`, or `contract_set`",
                    n.name
                );
            }
            if let Some(other) = db.nodes.iter().find(|m| {
                m.file == n.file
                    && m.id != n.id
                    && !matches_loose(&src[m.span.start_byte..m.span.end_byte.min(src.len())], old).is_empty()
            }) {
                bail!(
                    "{e:#}\n(hint: that text is in {} at {}:{})",
                    other.id,
                    other.file,
                    other.span.start_line
                );
            }
            return Err(e);
        }
    };
    if matches!(n.kind, Kind::Manifest | Kind::BuildScript) {
        file_set(project, &n.file, &out)?;
    } else {
        write_checked(project, &n.file, &out, "the change", a)?;
    }
    let plural = if count > 1 { format!(" ({count} places)") } else { String::new() };
    Ok(Change {
        op: "body_replace".into(),
        node: n.id.clone(),
        files: vec![n.file.clone()],
        note: format!("replaced in {}{plural}. `nodewise check {}` runs its checks", n.name, n.name),
    })
}

/// `nodewise.replace_in(targets, old, new)`: replace `old` with `new` across many nodes/files in one
/// step (like a safe sed). `targets` can be `"callers:<node>"`, a module (`"nodewise::query"`),
/// `"all"`, or a list/comma-separated list of node names/ids.
pub fn replace_in(project: &Project, db: &Db, targets: &[String], old: &str, new: &str) -> Result<Change> {
    let mut files: Vec<String> = vec![];
    let mut scopes: std::collections::BTreeMap<String, Vec<(usize, usize)>> = Default::default();
    let mut doc_targets: Vec<(String, std::path::PathBuf)> = vec![];
    // Where the text is looked for, for the error when it is nowhere.
    let mut searched: Vec<String> = vec![];
    for raw in targets {
        for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if part == "all" {
                searched.extend(db.files.iter().map(|f| f.path.clone()));
                for f in &db.files {
                    let len = read(project, &f.path).map(|s| s.len()).unwrap_or(0);
                    scopes.insert(f.path.clone(), vec![(0, len)]);
                }
            } else if part == "docs" {
                doc_targets.extend(crate::query::doc_files(project));
            } else if let Some(callee) = part.strip_prefix("callers:") {
                let n = db.resolve(callee)?;
                let up = crate::index::Around { up: 1, down: 0 };
                let d = crate::index::around(project, db, std::slice::from_ref(&n.id), up)?;
                for l in d.callers(&n.id) {
                    if let Some(c) = db.node(&l.from) {
                        searched.push(c.id.clone());
                        scopes.entry(c.file.clone()).or_default().push((c.span.start_byte, c.span.end_byte));
                    }
                }
            } else if let Ok(n) = db.resolve(part) {
                searched.push(n.id.clone());
                scopes.entry(n.file.clone()).or_default().push((n.span.start_byte, n.span.end_byte));
            } else if let Some(f) = crate::ecma::module_file(project, part)
                .or_else(|| crate::modules::file_of(project, part).ok())
            {
                let len = read(project, &f).map(|s| s.len()).unwrap_or(0);
                searched.push(format!("{part} ({f})"));
                scopes.insert(f, vec![(0, len)]);
            } else if let Some(f) = {
                let of: Vec<&nodewise_core::db::FileInfo> = db
                    .files
                    .iter()
                    .filter(|f| f.path == part || f.path.ends_with(&format!("/{part}")))
                    .collect();
                if of.len() > 1 {
                    bail!(
                        "`{part}` names {} files; give the path of one: {}",
                        of.len(),
                        of.iter().map(|f| f.path.as_str()).collect::<Vec<_>>().join(", ")
                    );
                }
                of.first().copied()
            } {
                let len = read(project, &f.path).map(|s| s.len()).unwrap_or(0);
                searched.push(f.path.clone());
                scopes.insert(f.path.clone(), vec![(0, len)]);
            } else if let Some(doc) = crate::query::resolve_doc_file(project, part) {
                doc_targets.push(doc);
            } else if let Some(f) = broken_home(project, part) {
                // A node whose file an earlier step of the script left unparsable (so it has no
                // nodes now): its text is looked for in the whole file, which must parse by the end.
                let len = read(project, &f).map(|s| s.len()).unwrap_or(0);
                searched.push(f.clone());
                scopes.insert(f, vec![(0, len)]);
            } else {
                bail!("`{part}` is not a node, module, file, doc, `callers:<node>`, `docs`, or `all`");
            }
        }
    }
    let opts = ReplaceOpts { all: true, ..Default::default() };
    let mut total_places = 0;
    for (file, mut ranges) in scopes {
        ranges.sort();
        // Merge overlapping/nested spans so each match is replaced once.
        let mut merged: Vec<(usize, usize)> = vec![];
        for (s, e) in ranges {
            match merged.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => merged.push((s, e)),
            }
        }
        let src = read(project, &file)?;
        let mut cur = src.clone();
        let mut file_places = 0;
        let mut first_byte = 0;
        for (s, e) in merged.into_iter().rev() {
            let e = e.min(cur.len());
            if s >= e || matches_loose(&cur[s..e], old).is_empty() {
                continue;
            }
            let (next, at, n) = apply_replace(&cur, s, e, old, new, &opts, &file)?;
            cur = next;
            file_places += n;
            first_byte = at;
        }
        if file_places > 0 {
            write_checked(project, &file, &cur, "replace_in", first_byte)?;
            files.push(file);
            total_places += file_places;
        }
    }
    searched.extend(doc_targets.iter().map(|(rel, _)| rel.clone()));
    for (rel, abs) in doc_targets {
        let Ok(src) = std::fs::read_to_string(&abs) else { continue };
        if matches_loose(&src, old).is_empty() {
            continue;
        }
        let (next, _, n) = apply_replace(&src, 0, src.len(), old, new, &opts, &rel)?;
        if rel.ends_with(".toml")
            && let Err(te) = next.parse::<toml::Table>()
        {
            bail!("{rel} would not be TOML ({te}); nothing was written");
        }
        crate::journal::write(&abs, &next)?;
        files.push(rel);
        total_places += n;
    }
    if total_places == 0 {
        if let Some(note) = crate::remove::gone_with_arm(old) {
            return Ok(Change { op: "replace_in".into(), node: targets.join(","), files: vec![], note });
        }
        let mut seen = BTreeSet::new();
        searched.retain(|s| seen.insert(s.clone()));
        bail!(
            "the text was not found in {}",
            match searched.as_slice() {
                [] => format!(
                    "`{}`, which names no code (nothing calls it, or there are no docs)",
                    targets.join(",")
                ),
                all if all.len() <= 5 => all.join(", "),
                all => format!(
                    "any of the {} places searched: {} and {} more",
                    all.len(),
                    all[..5].join(", "),
                    all.len() - 5
                ),
            }
        );
    }
    Ok(Change {
        op: "replace_in".into(),
        node: targets.join(","),
        files: files.clone(),
        note: format!("replaced {total_places} places in {} file(s): {}", files.len(), files.join(", ")),
    })
}

/// In a script, the file of a node (`krate::module::name`) whose module's file does not parse now
/// (an earlier step left it so): None outside a script, or when the file parses.
fn broken_home(project: &Project, node: &str) -> Option<String> {
    if !crate::journal::is_open() {
        return None;
    }
    let (module, _) = node.rsplit_once("::")?;
    let f = crate::ecma::module_file(project, module)
        .or_else(|| crate::modules::file_of(project, module).ok())?;
    let src = read(project, &f).ok()?;
    let broken = if f.ends_with(".js") || f.ends_with(".mjs") {
        crate::ecma::syntax_error(&src).is_some()
    } else {
        syntax_error(&src).is_some()
    };
    broken.then_some(f)
}

// contract place_lines
//   example place_lines("if x {\n    y\n}", "z", "z", "    ") = "if x {\n        y\n    }"
//   example place_lines("if x {\n        y\n    }", "z", "z", "    ") = "if x {\n        y\n    }"
//   example place_lines("a {\n        b\n    }", "a {\n        c\n    }", "a {\n        c\n    }", "    ") = "a {\n        b\n    }"
//   example place_lines("a {\n          b\n      }", "a {\n          c\n      }", "a {\n        c\n    }", "    ") = "a {\n        b\n    }"
//   example place_lines("a {\n    b\n}", "a {\n    c\n}", "a {\n        c\n    }", "    ") = "a {\n        b\n    }"
/// The replacement text as it goes into the file, its first line at the place of the match. The
/// lines after it move by as much as the given old text's lines are off from the file's: written
/// flush left, copied from the file, or copied from `nodewise show` with its margin, the new text comes
/// out at the file's indentation. When the old text is one line, new lines written flush left take
/// the place's indentation, and lines already at least that deep are kept.
fn place_lines(new: &str, old: &str, matched: &str, indent: &str) -> String {
    let lead = |l: &str| l.len() - l.trim_start().len();
    let rest = |t: &str| t.lines().skip(1).filter(|l| !l.trim().is_empty()).map(lead).min();
    let new = new.trim();
    let shift: isize = match (rest(old.trim()), rest(matched)) {
        (Some(o), Some(s)) => s as isize - o as isize,
        _ => match rest(new) {
            Some(n) if n >= indent.len() => 0,
            _ => indent.len() as isize,
        },
    };
    new.lines()
        .enumerate()
        .map(|(i, l)| {
            if i == 0 || l.trim().is_empty() {
                return l.trim_end().to_string();
            }
            let k = (lead(l) as isize + shift).max(0) as usize;
            format!("{}{}", " ".repeat(k), l.trim()).trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `nodewise.file_set(path, text)`: makes or replaces a file nodewise keeps whole: a Cargo.toml (the
/// workspace's or a crate's), a crate's build script, or a program root (`src/main.rs`,
/// `src/bin/<name>.rs`). Refused when the TOML or the Rust would not parse.
pub fn file_set(project: &Project, path: &str, text: &str) -> Result<Change> {
    let rel = path.trim_start_matches("./").replace('\\', "/");
    let p = std::path::Path::new(&rel);
    if p.is_absolute() || rel.starts_with("..") {
        bail!("`{rel}` is outside the project: give its path from the project's root");
    }
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let in_bin = p.parent().and_then(|d| d.file_name()).is_some_and(|d| d == "bin") && name.ends_with(".rs");
    // A project of mods: a JavaScript file outside the mods (a script, a tool) is outside nodewise and
    // is written whole; one in a mod goes in through its nodes.
    if crate::ecma::is_js(project) {
        let at = project.root.join(&rel);
        if !crate::ecma::is_code_file(&at) {
            bail!("`{rel}` is not JavaScript: nodewise.file_set writes a JavaScript file outside the mods");
        }
        if crate::ecma::in_mods(project, &at) {
            bail!(
                "`{rel}` is in a mod: its code goes in with `nodewise.node_add(module, code)` (and is changed with body_set, replace_in...)"
            );
        }
        if let Some(e) = crate::ecma::syntax_error(text) {
            bail!("{rel} would not parse as JavaScript ({e}); nothing was written");
        }
        let existed = at.is_file();
        if let Some(d) = at.parent() {
            std::fs::create_dir_all(d)?;
        }
        crate::journal::write(at, text)?;
        return Ok(Change {
            op: "file_set".into(),
            node: rel.clone(),
            files: vec![rel.clone()],
            note: format!(
                "{rel} {} (outside the mods: nodewise does not index it)",
                if existed { "replaced" } else { "made" }
            ),
        });
    }
    let kind = if name == "Cargo.toml" {
        "manifest"
    } else if name == "build.rs" {
        "build script"
    } else if name == "main.rs" || in_bin {
        "program root"
    } else {
        bail!(
            "`{rel}` is not a manifest (Cargo.toml), a build script (build.rs) or a program root (src/main.rs, src/bin/<name>.rs): other code goes in with `nodewise.node_add(module, code)`"
        )
    };
    if kind == "manifest" {
        if let Err(e) = text.parse::<toml::Table>() {
            bail!("{rel} would not be TOML ({e}); nothing was written");
        }
    } else if let Some(e) = syntax_error(text) {
        bail!("{rel} would not parse as Rust ({e}); nothing was written");
    }
    let at = project.root.join(&rel);
    let existed = at.is_file();
    if let Some(d) = at.parent() {
        std::fs::create_dir_all(d)?;
    }
    crate::journal::write(at, text)?;
    Ok(Change {
        op: "file_set".into(),
        node: rel.clone(),
        files: vec![rel.clone()],
        note: format!("{kind} {}", if existed { "replaced" } else { "made" }),
    })
}

/// A whole fn given to `body set` (doc, attributes and signature too): its body when the
/// signature is the node's, an error naming the command that changes a signature otherwise.
fn whole_fn_body(text: &str, n: &Node) -> Result<Option<String>> {
    let lines: Vec<&str> = text
        .lines()
        .skip_while(|l| {
            let t = l.trim_start();
            t.starts_with("///") || t.starts_with("//") || t.starts_with("#[") || t.is_empty()
        })
        .collect();
    let first = lines.first().map(|l| l.trim_start()).unwrap_or("");
    let is_fn = [
        "fn ",
        "pub fn ",
        "pub(crate) fn ",
        "pub(super) fn ",
        "async fn ",
        "pub async fn ",
        "const fn ",
        "pub const fn ",
        "unsafe fn ",
        "pub unsafe fn ",
    ]
    .iter()
    .any(|k| first.starts_with(k));
    if !is_fn {
        return Ok(None);
    }
    let code = lines.join("\n");
    let tree = nodewise_core::rust::parse(&code);
    let mut stack = vec![tree.root_node()];
    while let Some(t) = stack.pop() {
        if t.kind() == "function_item" {
            let Some(b) = t.child_by_field_name("body") else { break };
            let sig = code[t.start_byte()..b.start_byte()].split_whitespace().collect::<Vec<_>>().join(" ");
            let want = n.signature.split_whitespace().collect::<Vec<_>>().join(" ");
            if sig.trim_end_matches(" where") != want && sig != want {
                bail!(
                    "this is a whole fn, and its signature `{sig}` is not {}'s `{want}`. `nodewise.body_set` takes the body (`{{ ... }}`); `nodewise.signature_set(\"{}\", \"<signature>\")` changes the signature",
                    n.name,
                    n.name
                );
            }
            return Ok(Some(code[b.start_byte()..b.end_byte()].to_string()));
        }
        for i in 0..t.child_count() {
            stack.push(t.child(i).unwrap());
        }
    }
    bail!("this starts like a fn but does not parse as one: `nodewise.body_set` takes the body (`{{ ... }}`)")
}

/// Indents every line but the first by `indent` more, when the text is not indented already.
/// `text` with its common indent taken off and `indent` put on every line that is not empty.
fn indent_block(text: &str, indent: &str) -> String {
    let lines: Vec<&str> = text.trim_matches('\n').lines().collect();
    let common = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                String::new()
            } else {
                format!("{indent}{}", &l[common.min(l.len() - l.trim_start().len())..])
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn reindent(text: &str, indent: &str) -> String {
    if indent.is_empty() {
        return text.to_string();
    }
    // Text already indented as in the file (its closing line at the block's depth): that depth
    // comes off first, so it lands at the file's indentation once, at any indentation given.
    let lines: Vec<&str> = text.lines().collect();
    let depth = |l: &str| l.len() - l.trim_start().len();
    let base = match lines.last() {
        Some(last) if lines.len() > 1 && last.trim_start().starts_with(['}', ')', ']']) => {
            let d = depth(last);
            if lines[1..].iter().filter(|l| !l.trim().is_empty()).all(|l| depth(l) >= d) { d } else { 0 }
        }
        _ => 0,
    };
    let text: String = lines
        .iter()
        .enumerate()
        .map(|(i, l)| if i > 0 && l.len() >= base { &l[base..] } else { *l })
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = String::new();
    for (i, l) in text.lines().enumerate() {
        if i > 0 {
            out.push('\n');
            if !l.is_empty() {
                out.push_str(indent);
            }
        }
        out.push_str(l);
    }
    out
}

/// Set by `nodewise spec add`: nodes come with signatures and contracts, and no bodies.
pub static SPEC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The functions of `code` whose body is written (not `todo!()`): their names.
fn written_bodies(code: &str) -> Vec<String> {
    let tree = nodewise_core::rust::parse(code);
    let mut out = vec![];
    let mut stack = vec![tree.root_node()];
    while let Some(x) = stack.pop() {
        if x.kind() == "function_item" {
            // A `const fn` is data (a table's entries): a spec gives it whole.
            let is_const = code[x.byte_range()]
                .split('(')
                .next()
                .is_some_and(|h| h.split_whitespace().any(|w| w == "const"));
            if let (Some(b), Some(nm), false) =
                (x.child_by_field_name("body"), x.child_by_field_name("name"), is_const)
            {
                let norm = code[b.byte_range()].split_whitespace().collect::<String>();
                if norm != "{todo!()}" && !norm.starts_with("{todo!()as") {
                    out.push(code[nm.byte_range()].to_string());
                }
            }
            continue;
        }
        for i in 0..x.child_count() {
            stack.push(x.child(i).unwrap());
        }
    }
    out
}

/// How `node_add` adds: after a node, `pub mod` lines for new modules, the doc of a new module.
#[derive(Default)]
pub struct AddOptions {
    pub after: Option<String>,
    pub public: bool,
    pub doc: Option<String>,
}

/// The names of the items in a piece of code (for messages): `convert, Unit`.
pub fn item_names(code: &str) -> String {
    let read =
        nodewise_core::rust::read_file(code, "new.rs", "new", "", &nodewise_core::config::Rules::default());
    let names: Vec<String> = read
        .nodes
        .iter()
        .filter(|n| n.owner.is_none() || n.kind == Kind::Type)
        .map(|n| n.name.clone())
        .collect();
    if names.is_empty() { "the code".into() } else { names.join(", ") }
}

/// `nodewise.node_add(module, code)`: the code's items in the module, which is made (with its crate
/// and parents) when it is new. It is refused, with no file changed, when the module has one of the
/// items already (same name; a method by its type): replacing a node is for body_set and the other
/// calls that change one.
pub fn node_add(project: &Project, db: &Db, module: &str, code: &str, opts: &AddOptions) -> Result<Change> {
    node_add_inner(project, db, module, code, opts)
        .map_err(|e| e.context(format!("node add {} in {module}", item_names(code))))
}

/// `fn f(x: f64) -> f64;` (a signature with no body, outside a trait) as `fn f(x: f64) -> f64 { todo!() }`:
/// a spec gives no bodies.
pub fn with_stand_in_bodies(project: &Project, code: &str) -> String {
    let tree = nodewise_core::rust::parse(code);
    // (end of a signature, or a `todo!()` body to rewrite: its range) and the `as` type.
    let mut ends: Vec<(usize, Option<String>)> = vec![];
    let mut todo_bodies: Vec<(std::ops::Range<usize>, String)> = vec![];
    let mut stack = vec![tree.root_node()];
    let ret_of = |x: tree_sitter::Node| {
        x.child_by_field_name("return_type")
            .map(|r| code[r.byte_range()].to_string())
            .and_then(|r| crate::standin::impl_type(project, &r))
    };
    while let Some(x) = stack.pop() {
        if x.kind() == "function_signature_item"
            && !x.parent().is_some_and(|p| p.parent().is_some_and(|t| t.kind() == "trait_item"))
        {
            ends.push((x.end_byte(), ret_of(x)));
        }
        if x.kind() == "function_item"
            && let (Some(b), Some(t)) = (x.child_by_field_name("body"), ret_of(x))
            && code[b.byte_range()].split_whitespace().collect::<String>() == "{todo!()}"
        {
            todo_bodies.push((b.byte_range(), t));
        }
        if x.kind() == "trait_item" || x.kind() == "extern_block" {
            continue;
        }
        for i in 0..x.child_count() {
            stack.push(x.child(i).unwrap());
        }
    }
    let mut edits: Vec<(std::ops::Range<usize>, String)> = vec![];
    for (e, t) in ends {
        if code[..e].ends_with(';') {
            let indent = indent_of(code, e - 1);
            let todo = t.map_or("todo!()".to_string(), |t| format!("todo!() as {t}"));
            edits.push((e - 1..e, format!(" {{\n{indent}    {todo}\n{indent}}}")));
        }
    }
    for (r, t) in todo_bodies {
        let indent = indent_of(code, r.start);
        edits.push((r, format!("{{\n{indent}    todo!() as {t}\n{indent}}}")));
    }
    edits.sort_by(|a, b| b.0.start.cmp(&a.0.start));
    let mut out = code.to_string();
    for (r, t) in edits {
        out.replace_range(r, &t);
    }
    out
}

fn node_add_inner(project: &Project, db: &Db, module: &str, code: &str, opts: &AddOptions) -> Result<Change> {
    let code = &with_stand_in_bodies(project, code);
    if SPEC.load(std::sync::atomic::Ordering::Relaxed) {
        let bodies = written_bodies(code);
        if !bodies.is_empty() {
            bail!(
                "a spec gives no bodies, and {} has one: write `fn ...;` (nodewise puts in `todo!()`); the bodies come in the next call, `nodewise run`",
                bodies.join(", ")
            );
        }
    }
    // A type named as the place: the code is its methods, in its own `impl` block (made when it
    // has none), never a module of that name.
    if let Some(t) = db.nodes.iter().find(|n| {
        n.kind == Kind::Type
            && (n.id == module || n.id == format!("{}::{module}", n.krate))
            && matches!(n.owner.as_deref(), Some("struct" | "enum"))
    }) {
        let have = inherent_methods(db, &t.krate, &t.name);
        let found: Vec<String> = items_of(code)
            .iter()
            .filter_map(|it| have.iter().find(|(m, _)| *m == it.key))
            .map(|(m, at)| format!("{}.{m} ({at})", t.name))
            .collect();
        refuse_duplicates(&t.name, found)?;
        let (file, close) = inherent_impl_close(project, t)?;
        return add_inline(project, db, &file, close, "    ", code);
    }
    let krate = module.trim_start_matches("crate::").split("::").next().unwrap_or("").to_string();
    let methods = |ty: &str| inherent_methods(db, &krate, ty);
    // A module written inside its parent's file (`mod tests { }`): the code goes in there.
    if let Some((file, close, indent)) = crate::modules::inline_module(project, module) {
        let src = read(project, &file)?;
        let tree = nodewise_core::rust::parse(&src);
        let body = tree.root_node().descendant_for_byte_range(close, close + 1).and_then(|b| b.parent());
        let items = body.map(|b| items_in(&src, b)).unwrap_or_default();
        refuse_duplicates(module, duplicates(code, &items, &file, &methods))?;
        return add_inline(project, db, &file, close, &indent, code);
    }
    let (file, made) = crate::modules::file_for(project, module, opts.public)?;
    if made.is_empty() {
        let items = items_of(&read(project, &file)?);
        refuse_duplicates(module, duplicates(code, &items, &file, &methods))?;
    }
    let after = opts.after.as_deref();
    if let Some(doc) = opts.doc.as_ref().filter(|d| !d.trim().is_empty()) {
        let mut cur = std::fs::read_to_string(project.root.join(&file)).unwrap_or_default();
        // A crate made just now has a stand-in doc: the one given takes its place.
        for stand_in in ["//! The library.\n", "//! The program.\n"] {
            if cur.starts_with(stand_in) {
                cur = cur[stand_in.len()..].trim_start_matches('\n').to_string();
            }
        }
        if !cur.trim_start().starts_with("//!") {
            let lines: String = doc
                .lines()
                .map(|l| if l.trim().is_empty() { "//!\n".to_string() } else { format!("//! {l}\n") })
                .collect();
            crate::journal::write(
                project.root.join(&file),
                format!("{lines}{}{cur}", if cur.is_empty() { "" } else { "\n" }),
            )?;
        }
    }
    // Workspace crates the code uses: dependencies of this one.
    let own = module.trim_start_matches("crate::").split("::").next().unwrap_or("").to_string();
    let crates = crate::modules::crates(project);
    let own_pkg = crates.iter().find(|(n, _)| *n == own).map(|(_, c)| (c.package.clone(), c.dir.clone()));
    if let Some((own_pkg, own_dir)) = &own_pkg {
        let manifest =
            std::fs::read_to_string(project.root.join(own_dir).join("Cargo.toml")).unwrap_or_default();
        for l in code.lines().map(str::trim) {
            let Some(rest) = l.strip_prefix("use ").or_else(|| l.strip_prefix("pub use ")) else { continue };
            let first = rest.split("::").next().unwrap_or("").trim_start_matches('{').trim();
            if first == own {
                continue;
            }
            if let Some((_, c)) = crates.iter().find(|(n, _)| n == first) {
                let has = manifest.lines().any(|m| {
                    m.trim_start().starts_with(&format!("{} ", c.package))
                        || m.trim_start().starts_with(&format!("{}=", c.package))
                        || m.trim_start().starts_with(&format!("{} =", c.package))
                });
                if !has {
                    crate::cratecmd::dep(project, own_pkg, &c.package)?;
                }
            }
        }
    }
    let db_now;
    let db = if made.is_empty() && opts.doc.is_none() {
        db
    } else {
        db_now = index::open_after(project, "written by nodewise")?;
        &db_now
    };
    // `impl` blocks the module has already: their new members go in there.
    let (code, merged) = merge_into_impls(project, &file, code)?;
    let has_items = code.lines().any(|l| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with("//") && !t.starts_with("use ") && !t.starts_with("pub use ")
    });
    if !has_items && !merged.is_empty() {
        // Only members of impl blocks there are, and maybe `use` lines.
        let mut new = read(project, &file)?;
        for l in code.lines().map(str::trim_end).filter(|l| {
            l.starts_with("use ") || l.starts_with("pub use ") || l.starts_with("pub(crate) use ")
        }) {
            if let Some((with, _)) = insert_use(&new, l) {
                new = with;
            }
        }
        write_checked(project, &file, &new, "the use lines", 0)?;
        return Ok(Change {
            op: "node_add".into(),
            node: String::new(),
            files: vec![file],
            note: format!("added: {}", merged.join(", ")),
        });
    }
    let code = code.as_str();
    let src = read(project, &file)?;
    let at = match after {
        Some(a) => {
            // A short name is read in the module first: `after: "build"` in `nodewise::index`.
            let n = match db
                .nodes
                .iter()
                .filter(|m| m.file == file && (m.name == a || m.name.ends_with(&format!(".{a}"))))
                .collect::<Vec<_>>()
                .as_slice()
            {
                [one] => *one,
                _ => db.resolve(a)?,
            };
            if n.file != file {
                bail!("{} is in {}, not in {module}", n.name, module_name(project, &n.file));
            }
            let mut e = n.span.end_byte;
            // A method of a trait impl: a new item can't go in there (only the trait's methods
            // can), so after the whole impl.
            if n.trait_impl.is_some() {
                let tree = nodewise_core::rust::parse(&src);
                let mut t = tree.root_node().descendant_for_byte_range(n.span.start_byte, n.span.start_byte);
                while let Some(x) = t {
                    if x.kind() == "impl_item" {
                        e = x.end_byte();
                        break;
                    }
                    t = x.parent();
                }
            }
            src[e..].find('\n').map(|i| e + i + 1).unwrap_or(src.len())
        }
        None => src.len(),
    };
    let given = code;
    // `use` lines in the new code go with the file's own, not where the code goes.
    let mut uses = vec![];
    let mut body = vec![];
    for l in code.lines() {
        let t = l.trim_end();
        let is_use = !l.starts_with(char::is_whitespace)
            && (t.starts_with("use ") || t.starts_with("pub use ") || t.starts_with("pub(crate) use "))
            && t.ends_with(';');
        if is_use { uses.push(t.to_string()) } else { body.push(l) }
    }
    let code = body.join("\n");
    let mut new = src.clone();
    let mut text = String::new();
    if at > 0 && !new[..at].ends_with('\n') {
        text.push('\n');
    }
    if at > 0 {
        text.push('\n');
    }
    text.push_str(code.trim_start_matches(['\n', '\r']).trim_end());
    text.push('\n');
    new.insert_str(at, &text);
    for u in &uses {
        if let Some((with, _)) = insert_use(&new, u) {
            new = with;
        }
    }
    // A new file (nothing in it, or only its `//!` doc) is the code as given: its header comments
    // on top, then its `use` lines in their order, then its items.
    if src.lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with("//!")) {
        let given = given.trim_matches(['\n', '\r']).trim_end();
        new = if src.trim().is_empty() || given.starts_with("//!") {
            format!("{given}\n")
        } else {
            format!("{}\n\n{given}\n", src.trim_end())
        };
    }
    write_checked(project, &file, &new, "the new code", at)?;
    let before: BTreeSet<&str> = db.nodes.iter().map(|n| n.id.as_str()).collect();
    let fresh = index::open_after(project, "written by nodewise")?;
    let added: Vec<String> =
        fresh.nodes.iter().filter(|n| !before.contains(n.id.as_str())).map(|n| n.name.clone()).collect();
    let no_contract: Vec<String> = fresh
        .nodes
        .iter()
        .filter(|n| !before.contains(n.id.as_str()) && n.contract.is_none() && n.kind.needs_contract())
        .map(|n| n.name.clone())
        .collect();
    let mut note =
        format!("added: {}", if added.is_empty() { "no new node".into() } else { added.join(", ") });
    if !no_contract.is_empty() {
        note.push_str(&format!(". Without a contract: {}", no_contract.join(", ")));
    }
    Ok(Change {
        op: "node_add".into(),
        node: added.first().cloned().unwrap_or_default(),
        files: vec![file],
        note,
    })
}

/// `node_add` into a module written inside its parent's file: the code goes at the module's end,
/// indented as its items, with the `use` lines the file does not have already.
fn add_inline(
    project: &Project,
    db: &Db,
    file: &str,
    close: usize,
    indent: &str,
    code: &str,
) -> Result<Change> {
    let src = read(project, file)?;
    let mut lines = vec![];
    for l in code.lines() {
        let t = l.trim();
        let is_use = (t.starts_with("use ") || t.starts_with("pub use ")) && t.ends_with(';');
        if is_use && src.lines().any(|s| s.trim() == t) {
            continue;
        }
        lines.push(l);
    }
    let code = lines.join("\n");
    let at = line_start(&src, close);
    let lead = if src[..at].trim_end().ends_with('{') || src[..at].ends_with("\n\n") { "" } else { "\n" };
    let text = format!("{lead}{}\n", indent_block(code.trim_matches(['\n', '\r']), indent).trim_end());
    let mut new = src.clone();
    new.insert_str(at, &text);
    write_checked(project, file, &new, "the new code", at)?;
    let before: BTreeSet<&str> = db.nodes.iter().map(|n| n.id.as_str()).collect();
    let fresh = index::open_after(project, "written by nodewise")?;
    let added: Vec<String> =
        fresh.nodes.iter().filter(|n| !before.contains(n.id.as_str())).map(|n| n.name.clone()).collect();
    Ok(Change {
        op: "node_add".into(),
        node: added.first().cloned().unwrap_or_default(),
        files: vec![file.to_string()],
        note: format!("added: {}", if added.is_empty() { "no new node".into() } else { added.join(", ") }),
    })
}

/// Where code goes at the end of a type's own `impl` block (not a trait's): the byte of its closing
/// brace. A type with none gets an empty one after it first.
fn inherent_impl_close(project: &Project, t: &Node) -> Result<(String, usize)> {
    let find = |src: &str| -> Option<usize> {
        let tree = nodewise_core::rust::parse(src);
        let root = tree.root_node();
        let mut last = None;
        for i in 0..root.named_child_count() {
            let x = root.named_child(i)?;
            if x.kind() != "impl_item" || x.child_by_field_name("trait").is_some() {
                continue;
            }
            let Some(ty) = x.child_by_field_name("type") else { continue };
            if nodewise_core::rustgen::head_args(&src[ty.byte_range()]).0.rsplit("::").next()
                == Some(t.name.as_str())
            {
                last = x.child_by_field_name("body").map(|b| b.end_byte() - 1);
            }
        }
        last
    };
    let src = read(project, &t.file)?;
    if let Some(close) = find(&src) {
        return Ok((t.file.clone(), close));
    }
    let end = t.span.end_byte.min(src.len());
    let mut new = src.clone();
    new.insert_str(end, &format!("\n\nimpl {} {{\n}}", t.name));
    crate::journal::write(project.root.join(&t.file), &new)?;
    let close = find(&new).ok_or_else(|| anyhow::anyhow!("could not make an impl block for {}", t.name))?;
    Ok((t.file.clone(), close))
}

/// The start of an item with the comments and attributes right above it (its contract, its doc).
pub(crate) fn with_head(src: &str, start: usize) -> usize {
    let mut at = line_start(src, start);
    while at > 0 {
        let prev = line_start(src, at - 1);
        let t = src[prev..at].trim();
        if t.starts_with("//") || t.starts_with("#[") {
            at = prev;
        } else {
            break;
        }
    }
    at
}

/// A top-level item: its kind, its key (the name; for an impl, `trait for type`), where it starts
/// (with the comments and attributes above it) and ends, and for an impl its members.
struct Item {
    kind: String,
    key: String,
    start: usize,
    end: usize,
    /// The line of the item itself (1-based, after its comments and attributes).
    line: usize,
    /// (key, start with head, end, line) of each member; the byte just inside the closing brace.
    members: Vec<(String, usize, usize, usize)>,
    close: usize,
}

fn items_of(code: &str) -> Vec<Item> {
    let tree = nodewise_core::rust::parse(code);
    items_in(code, tree.root_node())
}

/// The items of a list of them: a file's root, or the body (`{ ... }`) of a module written inline.
fn items_in(code: &str, root: tree_sitter::Node) -> Vec<Item> {
    let line_of = |b: usize| code[..b].matches('\n').count() + 1;
    let text = |n: tree_sitter::Node| code[n.byte_range()].split_whitespace().collect::<String>();
    let mut out = vec![];
    for i in 0..root.named_child_count() {
        let x = root.named_child(i).unwrap();
        let kind = x.kind().to_string();
        if matches!(
            kind.as_str(),
            "line_comment" | "block_comment" | "attribute_item" | "inner_attribute_item"
        ) {
            continue;
        }
        let mut members = vec![];
        let mut close = x.end_byte();
        let key = if kind == "impl_item" {
            if let Some(body) = x.child_by_field_name("body") {
                close = body.end_byte().saturating_sub(1);
                for j in 0..body.named_child_count() {
                    let m = body.named_child(j).unwrap();
                    if let Some(nm) = m.child_by_field_name("name") {
                        members.push((
                            format!("{}:{}", m.kind(), &code[nm.byte_range()]),
                            with_head(code, m.start_byte()),
                            m.end_byte(),
                            line_of(m.start_byte()),
                        ));
                    }
                }
            }
            let tr = x.child_by_field_name("trait").map(text).unwrap_or_default();
            format!("{tr} for {}", x.child_by_field_name("type").map(text).unwrap_or_default())
        } else if kind == "use_declaration" {
            text(x)
        } else {
            x.child_by_field_name("name").map(|n| code[n.byte_range()].to_string()).unwrap_or_default()
        };
        out.push(Item {
            kind,
            key,
            start: with_head(code, x.start_byte()),
            end: x.end_byte(),
            line: line_of(x.start_byte()),
            members,
            close,
        });
    }
    out
}

/// The nodes `code` would add that `items` (a module's, in `file`) has already, each named with its
/// place: `struct Texts (crates/a/src/m.rs:3)`, `Texts.len (crates/a/src/m.rs:8)`. A method is
/// one already when its type has it in any of its own `impl` blocks (`methods`: name and place),
/// or when the same trait's `impl` has it.
fn duplicates(
    code: &str,
    items: &[Item],
    file: &str,
    methods: &dyn Fn(&str) -> Vec<(String, String)>,
) -> Vec<String> {
    let short = |k: &str| k.split_once(':').map_or(k, |(_, n)| n).to_string();
    let word = |k: &str| k.trim_end_matches("_item").replace('_', " ");
    let mut out = vec![];
    for it in items_of(code) {
        if it.kind == "use_declaration" || it.key.is_empty() {
            continue;
        }
        if it.kind != "impl_item" {
            // A node is named by its module and name whatever its kind (`enum Mode` and `fn Mode`
            // would be one node); a module is no node.
            let named = |k: &str| !matches!(k, "impl_item" | "mod_item" | "use_declaration");
            if let Some(old) = items.iter().find(|o| named(&o.kind) && named(&it.kind) && o.key == it.key) {
                out.push(format!("{} {} ({file}:{})", word(&old.kind), old.key, old.line));
            }
            continue;
        }
        let (tr, ty) = it.key.split_once(" for ").unwrap_or(("", &it.key));
        let ty = ty.split('<').next().unwrap_or("").rsplit("::").next().unwrap_or("").to_string();
        let same = items.iter().find(|o| o.kind == "impl_item" && o.key == it.key);
        for (k, ..) in &it.members {
            let name = short(k);
            if let Some((.., line)) = same.and_then(|o| o.members.iter().find(|m| m.0 == *k)) {
                out.push(format!("{ty}.{name} ({file}:{line})"));
            } else if tr.is_empty()
                && let Some((_, at)) = methods(&ty).into_iter().find(|(m, _)| *m == name)
            {
                out.push(format!("{ty}.{name} ({at})"));
            }
        }
    }
    out
}

/// The inherent methods (not a trait's) a crate's type has: (name, `file:line`).
fn inherent_methods(db: &Db, krate: &str, ty: &str) -> Vec<(String, String)> {
    db.nodes
        .iter()
        .filter(|n| {
            n.kind == Kind::Method
                && n.krate == krate
                && n.trait_impl.is_none()
                && n.owner.as_deref() == Some(ty)
        })
        .map(|n| {
            (n.name.rsplit('.').next().unwrap_or("").to_string(), format!("{}:{}", n.file, n.span.start_line))
        })
        .collect()
}

/// The refusal of a `node_add` of nodes the module has already: replacing is for the calls that
/// change a node.
fn refuse_duplicates(module: &str, found: Vec<String>) -> Result<()> {
    if found.is_empty() {
        return Ok(());
    }
    bail!(
        "{module} has {} already: {}. node_add adds only new nodes, and changed no file; change an existing one with body_set (a function's body, or a type's whole item), signature_set, contract_set or rename, or take it away first with node_remove",
        if found.len() == 1 { "it" } else { "them" },
        found.join(", ")
    )
}

/// Puts the members of each `impl` block of `code` that `file` has already (same trait and type)
/// into that block, and returns the rest of the code and the names added. The code adds no member
/// the file has (`duplicates` refused it before).
fn merge_into_impls(project: &Project, file: &str, code: &str) -> Result<(String, Vec<String>)> {
    let src = read(project, file)?;
    let old_items = items_of(&src);
    // Where to put members (the closing brace of an impl) and the text; parts of `code` taken.
    let mut inserts: Vec<(usize, String)> = vec![];
    let mut taken: Vec<(usize, usize)> = vec![];
    let mut names = vec![];
    let short = |k: &str| k.split_once(':').map_or(k, |(_, n)| n).to_string();
    for it in items_of(code) {
        if it.kind != "impl_item" {
            continue;
        }
        let Some(old) = old_items.iter().find(|o| o.kind == it.kind && o.key == it.key) else { continue };
        let ty = it.key.rsplit(" for ").next().unwrap_or("").split('<').next().unwrap_or("").to_string();
        let mut added = String::new();
        for (k, ms, me, _) in &it.members {
            added.push_str(&format!("\n{}\n", &code[*ms..*me]));
            names.push(format!("{ty}.{}", short(k)));
        }
        if !added.is_empty() {
            inserts.push((old.close, added));
        }
        taken.push((it.start, it.end));
    }
    if taken.is_empty() {
        return Ok((code.to_string(), names));
    }
    // The file, last first so earlier places stay right.
    inserts.sort_by_key(|s| std::cmp::Reverse(s.0));
    let mut new = src.clone();
    for (at0, text) in &inserts {
        // Members into an impl: indented one step more than the impl's own line.
        let indent = format!("{}    ", indent_of(&src, *at0));
        let block = indent_block(text, &indent);
        let at = line_start(&new, *at0);
        let lead = if new[..at].trim_end().ends_with('{') { "" } else { "\n" };
        new.insert_str(at, &format!("{lead}{}\n", block.trim_end()));
    }
    if let Some((at, _)) = inserts.last() {
        write_checked(project, file, &new, "the new members", *at)?;
    }
    taken.sort();
    let mut rest = String::new();
    let mut at = 0;
    for (s0, e0) in &taken {
        rest.push_str(&code[at..*s0]);
        at = *e0;
    }
    rest.push_str(&code[at..]);
    Ok((rest, names))
}

/// Renames a node where it is defined, where its callers name it, in `use` lines, and in contracts.
pub fn rename(project: &Project, db: &Db, node: &str, new_name: &str) -> Result<Change> {
    // `Type.field`: a field of a struct.
    if db.resolve(node).is_err()
        && let Some((t, f)) = node.rsplit_once('.')
        && let Ok(tn) = db.resolve(t)
        && tn.kind == Kind::Type
        && tn.members.iter().any(|(m, _)| m == f)
    {
        return rename_field(project, db, tn, f, new_name);
    }
    let n = db.resolve(node)?;
    let old = n.name.rsplit('.').next().unwrap().to_string();
    let new_short = new_name.rsplit('.').next().unwrap().trim().to_string();
    if new_short.is_empty() || !new_short.chars().all(|c| c.is_alphanumeric() || c == '_') {
        bail!("`{new_name}` is not a name");
    }
    let full = match &n.owner {
        Some(o) if n.kind == Kind::Method => format!("{o}.{new_short}"),
        _ => new_short.clone(),
    };
    if let Ok(clash) = db.resolve(&full)
        && clash.krate == n.krate
    {
        bail!("{} already exists", clash.id);
    }
    // The code: every reference rust-analyzer resolves to this node's symbol, nothing else (not
    // `String::new` for a `new`, not a parameter or a word in a doc comment of the same name).
    // A method's family (what it overrides, up to the top, and every override of that): one name,
    // renamed together, with every call through any of them.
    let top = db.family_base(n);
    let mut family: Vec<&Node> = vec![top];
    family.extend(db.overrides_of(top));
    if !family.iter().any(|f| f.id == n.id) {
        family.push(n);
    }
    let family_ids: std::collections::BTreeSet<&str> = family.iter().map(|f| f.id.as_str()).collect();
    let family_owners: Vec<&str> = family.iter().filter_map(|f| f.owner.as_deref()).collect();
    let mut occ = vec![];
    for f in &family {
        occ.extend(crate::index::symbol_occurrences(project, f).map_err(|e| {
            anyhow::anyhow!("a rename follows rust-analyzer's references, and it could not give them: {e:#}. Nothing was changed")
        })?);
    }
    occ.sort();
    occ.dedup();
    let mut by_file: std::collections::BTreeMap<String, Vec<(usize, usize)>> = Default::default();
    let mut in_code = 0;
    for (file, s, e) in occ {
        let src = read(project, &file)?;
        if src.get(s..e) == Some(old.as_str()) {
            by_file.entry(file).or_default().push((s, e));
            in_code += 1;
        }
    }
    // The contracts: the node's own header, and names in contract lines that resolve to it (in
    // the contract's own place), never inside a text.
    let same_short: Vec<&Node> = db
        .nodes
        .iter()
        .filter(|m| {
            m.id != n.id
                && m.name.rsplit('.').next() == Some(old.as_str())
                && matches!(
                    m.kind,
                    Kind::Function | Kind::Method | Kind::Constant | Kind::Component | Kind::Type
                )
        })
        .collect();
    let mut in_contracts = 0;
    // Contracts kept beside the code: their blocks are changed there, by the same rule.
    let kept = crate::store::sidecar(project).then(|| crate::store::load(project));
    let mut kept_edits: std::collections::BTreeMap<String, Vec<(usize, usize)>> = Default::default();
    for c in db.nodes.iter().filter(|c| c.contract.is_some()) {
        let block = c.contract.as_ref().unwrap();
        let raw = kept.as_ref().and_then(|s| s.entries.get(&c.id)).map(|e| e.raw.clone());
        let src = match &raw {
            Some(r) => r.clone(),
            None => read(project, &c.file)?,
        };
        let text = if raw.is_some() { &src[..] } else { &src[block.span.start_byte..block.span.end_byte] };
        let g = nodewise_core::rustgen::Gen::new(db, &project.rules, c);
        // Line by line: the first names the node the block belongs to; in the others, a word
        // outside quotes that resolves to this node.
        let mut at = 0;
        // A `type` line and its continuation lines describe shapes: a word there is a variant.
        let mut type_cont = false;
        for (li, line) in text.split_inclusive('\n').enumerate() {
            let bare = line.trim_start().trim_start_matches('/').trim_start();
            let type_line = li > 0 && (bare.starts_with("type ") || type_cont);
            type_cont = type_line && line.trim_end().ends_with('\\');
            for (i, j) in words_outside_quotes(line) {
                if line[i..j] != old {
                    continue;
                }
                let before = line[..i].trim_end();
                let refers = if li == 0 {
                    family_ids.contains(c.id.as_str())
                } else {
                    let qualified_by = before
                        .strip_suffix('.')
                        .map(|b| b.rsplit(|c: char| !(c.is_alphanumeric() || c == '_')).next().unwrap_or(""));
                    match n.kind {
                        Kind::Method => match qualified_by {
                            // `Type.f`: this node when the type is its owner.
                            Some(t) if t.starts_with(char::is_uppercase) => family_owners.contains(&t),
                            // `x.f(...)` or `x |> f`: this node, unless another type has an `f` too
                            // and the contract is not on this node's type.
                            _ => same_short.iter().all(|m| m.kind != Kind::Method) || c.owner == n.owner,
                        },
                        // Right of an example's ` = ` a word is a value: `call(sqrt, x)` there is the
                        // variant `Call` when a type has one, never the function `call`.
                        _ if variant_here(db, &g, line, i, &old, type_line) => false,
                        _ => {
                            qualified_by.is_none()
                                && (g.resolve_call(&old).is_some_and(|r| r.id == n.id)
                                    || n.kind == Kind::Type
                                        && g.type_node(&old, Some(&c.krate)).is_some_and(|t| t.id == n.id))
                        }
                    }
                };
                if refers {
                    if raw.is_some() {
                        kept_edits.entry(c.id.clone()).or_default().push((at + i, at + j));
                    } else {
                        by_file
                            .entry(c.file.clone())
                            .or_default()
                            .push((block.span.start_byte + at + i, block.span.start_byte + at + j));
                    }
                    in_contracts += 1;
                }
            }
            at += line.len();
        }
    }
    if let Some(s) = &kept {
        let mut raws = std::collections::BTreeMap::new();
        for (id, mut ranges) in kept_edits {
            ranges.sort();
            ranges.dedup();
            let mut raw = s.entries[&id].raw.clone();
            for (a, b) in ranges.iter().rev() {
                raw.replace_range(*a..*b, &new_short);
            }
            raws.insert(id, raw);
        }
        crate::store::set_raw(project, &raws)?;
        for f in &family {
            if let Some(stem) = f.id.strip_suffix(old.as_str()) {
                crate::store::rekey(project, &f.id, &format!("{stem}{new_short}"))?;
            }
        }
    }
    let mut changed = vec![];
    for (file, mut ranges) in by_file {
        ranges.sort();
        ranges.dedup();
        let src = read(project, &file)?;
        let mut new = src.clone();
        for (s, e) in ranges.iter().rev() {
            new.replace_range(*s..*e, &new_short);
        }
        write_checked(project, &file, &new, "the rename", ranges[0].0)?;
        changed.push(file);
    }
    // Strings equal to the old name (a table of names, a harness): listed, not changed.
    let quoted = format!("\"{old}\"");
    let mut strings = vec![];
    for f in &db.files {
        let src = read(project, &f.path)?;
        for (i, l) in src.lines().enumerate() {
            if l.contains(&quoted) && !l.trim_start().starts_with("//") {
                strings.push(format!("{}:{}", f.path, i + 1));
            }
        }
    }
    let mut note = format!("renamed {old} to {new_short}: {in_code} in code, {in_contracts} in contracts");
    if family.len() > 1 {
        let others: Vec<&str> = family.iter().filter(|f| f.id != n.id).map(|f| f.name.as_str()).collect();
        note.push_str(&format!(
            "; with its family (one name for a method and what it overrides or overrides it): {}",
            others.join(", ")
        ));
    }
    if !changed.is_empty() {
        let shown: Vec<&str> = changed.iter().take(5).map(String::as_str).collect();
        let more = if changed.len() > 5 { format!(" +{} more", changed.len() - 5) } else { String::new() };
        note.push_str(&format!(" ({} files: {}{more})", changed.len(), shown.join(", ")));
    }
    // The old name left in comments and Markdown files: a rename does not change prose.
    let mut prose = vec![];
    let walker = walkdir::WalkDir::new(&project.root).into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !(e.file_type().is_dir() && (n == "target" || n == ".nodewise" || n == ".git" || n == "node_modules"))
    });
    for e in walker.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "rs")) {
        let md = false;
        let text = std::fs::read_to_string(e.path()).unwrap_or_default();
        for (i, l) in text.lines().enumerate() {
            let in_prose = md || l.trim_start().starts_with("//");
            let word = l.match_indices(old.as_str()).any(|(k, _)| {
                !l[..k].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_')
                    && !l[k + old.len()..].chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_')
            });
            if in_prose && word {
                prose.push(format!(
                    "{}:{}",
                    e.path().strip_prefix(&project.root).unwrap_or(e.path()).display(),
                    i + 1
                ));
            }
        }
    }
    // Docs, the skill and other text files, wherever nodewise.toml's prose paths put them.
    prose.extend(crate::query::word_in_docs(project, &old));
    if !prose.is_empty() {
        let more = if prose.len() > 6 { format!(" +{} more", prose.len() - 6) } else { String::new() };
        note.push_str(&format!(
            "\ncomments/docs still mention \"{old}\": {}{more}",
            prose.iter().take(6).cloned().collect::<Vec<_>>().join(", ")
        ));
    } else {
        // Said outright, so nobody greps the docs again to be sure.
        note.push_str(&format!("\nno comment, doc, skill or other text file of the repository names \"{old}\" ({} files searched)", crate::query::text_files(project).len()));
    }
    if !strings.is_empty() {
        let more = if strings.len() > 6 { format!(" +{} more", strings.len() - 6) } else { String::new() };
        note.push_str(&format!(
            "\nstrings \"{old}\" unchanged: {}{more}",
            strings.iter().take(6).cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(Change { op: "rename".into(), node: n.id.clone(), files: changed, note })
}

// contract value_side
//   example value_side("example f(1) = call(2)", 15) = true
//   example value_side("example call(1) = 2", 8) = false
//   example value_side("example f(\"a = b\", call) = 1", 23) = false
/// Whether byte `at` of a contract line is right of its first ` = ` outside quotes.
fn value_side(line: &str, at: usize) -> bool {
    let mut quoted = false;
    for (k, c) in line.char_indices() {
        if k >= at {
            break;
        }
        if c == '"' {
            quoted = !quoted;
        } else if !quoted && line[k..].starts_with(" = ") && k + 3 <= at {
            return true;
        }
    }
    false
}

/// The type with a variant a contract writes as `word` (`Call` as `call`, `BadNumber` as
/// `bad_number`).
fn variant_owner<'a>(db: &'a Db, word: &str) -> Option<&'a Node> {
    let snake = |s: &str| {
        let mut o = String::new();
        for (i, c) in s.chars().enumerate() {
            if c.is_uppercase() {
                if i > 0 {
                    o.push('_');
                }
                o.extend(c.to_lowercase());
            } else {
                o.push(c);
            }
        }
        o
    };
    db.nodes.iter().find(|t| {
        t.kind == Kind::Type
            && t.members.iter().any(|(m, _)| m.starts_with(char::is_uppercase) && snake(m) == word)
    })
}

/// Whether `word` at byte `at` of a contract line is a variant (`call(sqrt, number(4))` for
/// `Expr::Call`) rather than the function of that name: in a `type` line; right of ` = ` when the
/// function the line is about returns the variant's type; in its arguments when it takes that type.
fn variant_here(
    db: &Db,
    g: &nodewise_core::rustgen::Gen,
    line: &str,
    at: usize,
    word: &str,
    type_line: bool,
) -> bool {
    let Some(owner) = variant_owner(db, word) else { return false };
    if type_line {
        return true;
    }
    let ty = owner.name.rsplit('.').next().unwrap_or(&owner.name);
    let mentions = |s: &str| s.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|w| w == ty);
    // The line's own function: the first name after its keyword.
    let bare_at = line.len() - line.trim_start().trim_start_matches('/').trim_start().len();
    let rest = &line[bare_at..];
    let after_kw = rest.find(char::is_whitespace).map_or(rest.len(), |k| k);
    let from = bare_at
        + after_kw
        + (line[bare_at + after_kw..].len() - line[bare_at + after_kw..].trim_start().len());
    let head_end = line[from..]
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .map_or(line.len(), |k| from + k);
    if at < head_end {
        return false;
    }
    let head = line[from..head_end].rsplit('.').next().unwrap_or("");
    let Some(f) = g.resolve_call(head) else { return value_side(line, at) };
    let (ins, out) = f.signature.split_once("->").unwrap_or((&f.signature, ""));
    if value_side(line, at) { mentions(out) } else { mentions(ins) || f.owner.as_deref() == Some(ty) }
}

/// `nodewise.rename("Type.field", "new")`: the field where it is declared and everywhere rust-analyzer sees it
/// used; in contracts about the type, `.field`, `field:` in a record and `then field =`.
fn rename_field(project: &Project, db: &Db, t: &Node, old: &str, new_name: &str) -> Result<Change> {
    let new_short = new_name.rsplit('.').next().unwrap().trim().to_string();
    if new_short.is_empty() || !new_short.chars().all(|c| c.is_alphanumeric() || c == '_') {
        bail!("`{new_name}` is not a name");
    }
    if t.members.iter().any(|(m, _)| *m == new_short) {
        bail!("{} has a field {new_short} already", t.name);
    }
    // Where the field's name is declared.
    let src = read(project, &t.file)?;
    let tree = nodewise_core::rust::parse(&src);
    let mut at = None;
    let mut stack = vec![tree.root_node()];
    while let Some(x) = stack.pop() {
        if x.start_byte() >= t.span.start_byte
            && x.end_byte() <= t.span.end_byte
            && x.kind() == "field_declaration"
            && let Some(nm) = x.child_by_field_name("name").filter(|nm| &src[nm.byte_range()] == old)
        {
            at = Some((nm.start_position().row + 1, nm.start_position().column));
        }
        for i in 0..x.child_count() {
            stack.push(x.child(i).unwrap());
        }
    }
    let Some((line, col)) = at else { bail!("{} has no named field `{old}` in its code", t.name) };
    let occ = crate::index::symbol_occurrences_at(project, &t.file, line, col, &format!("{}.{old}", t.name)).map_err(|e| {
        anyhow::anyhow!("a rename follows rust-analyzer's references, and it could not give them: {e:#}. Nothing was changed")
    })?;
    let mut by_file: std::collections::BTreeMap<String, Vec<(usize, usize)>> = Default::default();
    let mut in_code = 0;
    for (file, s, e) in occ {
        if read(project, &file)?.get(s..e) == Some(old) {
            by_file.entry(file).or_default().push((s, e));
            in_code += 1;
        }
    }
    let mut in_contracts = 0;
    let kept = crate::store::sidecar(project).then(|| crate::store::load(project));
    let mut kept_edits: std::collections::BTreeMap<String, Vec<(usize, usize)>> = Default::default();
    for c in db.nodes.iter().filter(|c| c.contract.is_some()) {
        let g = nodewise_core::rustgen::Gen::new(db, &project.rules, c);
        if c.id != t.id && !g.near.contains(&t.name) {
            continue;
        }
        let block = c.contract.as_ref().unwrap();
        let raw = kept.as_ref().and_then(|s| s.entries.get(&c.id)).map(|e| e.raw.clone());
        let src = match &raw {
            Some(r) => r.clone(),
            None => read(project, &c.file)?,
        };
        let text = if raw.is_some() { &src[..] } else { &src[block.span.start_byte..block.span.end_byte] };
        let mut off = 0;
        for (li, l) in text.split_inclusive('\n').enumerate() {
            for (i, j) in words_outside_quotes(l) {
                if li == 0 || &l[i..j] != old {
                    continue;
                }
                let before = l[..i].trim_end();
                let after = l[j..].trim_start();
                let field_access = l[..i].ends_with('.');
                let record_key = after.starts_with(':') && !after.starts_with("::");
                let then = (before.ends_with(" then") || before.ends_with(" and"))
                    && after.starts_with('=')
                    && !after.starts_with("==");
                if field_access || record_key || then {
                    if raw.is_some() {
                        kept_edits.entry(c.id.clone()).or_default().push((off + i, off + j));
                    } else {
                        by_file
                            .entry(c.file.clone())
                            .or_default()
                            .push((block.span.start_byte + off + i, block.span.start_byte + off + j));
                    }
                    in_contracts += 1;
                }
            }
            off += l.len();
        }
    }
    if let Some(s) = &kept {
        let mut raws = std::collections::BTreeMap::new();
        for (id, mut ranges) in kept_edits {
            ranges.sort();
            ranges.dedup();
            let mut raw = s.entries[&id].raw.clone();
            for (a, b) in ranges.iter().rev() {
                raw.replace_range(*a..*b, &new_short);
            }
            raws.insert(id, raw);
        }
        crate::store::set_raw(project, &raws)?;
    }
    let mut changed = vec![];
    for (file, mut ranges) in by_file {
        ranges.sort();
        ranges.dedup();
        let src = read(project, &file)?;
        let mut new = src.clone();
        for (s, e) in ranges.iter().rev() {
            new.replace_range(*s..*e, &new_short);
        }
        write_checked(project, &file, &new, "the rename", ranges[0].0)?;
        changed.push(file);
    }
    Ok(Change {
        op: "rename".into(),
        node: t.id.clone(),
        files: changed,
        note: format!(
            "renamed the field {}.{old} to {new_short}: {in_code} places in the code (rust-analyzer's references), {in_contracts} in contracts{}",
            t.name,
            strings_named(project, db, old)?
        ),
    })
}

/// Strings equal to a name (a table of names, a harness): listed for the note, not changed.
fn strings_named(project: &Project, db: &Db, old: &str) -> Result<String> {
    let quoted = format!("\"{old}\"");
    let mut at = vec![];
    for f in &db.files {
        for (i, l) in read(project, &f.path)?.lines().enumerate() {
            if l.contains(&quoted) && !l.trim_start().starts_with("//") {
                at.push(format!("{}:{}", f.path, i + 1));
            }
        }
    }
    Ok(if at.is_empty() {
        String::new()
    } else {
        format!("\nstrings \"{old}\" left as they are (change them if they name it): {}", at.join(", "))
    })
}

/// The words (identifiers) of a line that are outside double quotes: (start, end) bytes.
fn words_outside_quotes(line: &str) -> Vec<(usize, usize)> {
    let b = line.as_bytes();
    let (mut out, mut i, mut in_str) = (vec![], 0, false);
    while i < b.len() {
        let c = b[i];
        if c == b'"' && (i == 0 || b[i - 1] != b'\\') {
            in_str = !in_str;
            i += 1;
        } else if !in_str && (c.is_ascii_alphabetic() || c == b'_') {
            let s = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push((s, i));
        } else if !in_str && c.is_ascii_digit() {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

/// What a rewrite hands the model: the node's contract and shape, with its body taken out.
#[derive(Debug, Clone, Serialize)]
pub struct Rewrite {
    pub node: String,
    pub language: String,
    pub signature: String,
    pub contract: String,
    pub callers: Vec<String>,
    pub callees: Vec<String>,
    /// The old body, kept under `.nodewise/rewrite/`.
    pub old_body: String,
    pub next: String,
}

/// `rewrite(name)`: the body is replaced by a stand-in (`todo!()`), the old one kept aside, and
/// the brief to write it again is returned. The same contract checks the new body.
pub fn rewrite(project: &Project, db: &Db, node: &str, language: Option<&str>) -> Result<Rewrite> {
    let id = db.resolve(node)?.id.clone();
    let db = &*crate::index::around(project, db, std::slice::from_ref(&id), crate::index::Around::NEAR)?;
    let n = db.resolve(&id)?;
    let Some(c) = &n.contract else {
        bail!("{} has no contract: a rewrite is checked by its contract, so write one first", n.name)
    };
    if !matches!(n.kind, Kind::Function | Kind::Method | Kind::Component) {
        bail!("only functions, methods and components are rewritten; {} is a {}", n.name, n.kind.as_str());
    }
    let lang = language.unwrap_or("rust").to_lowercase();
    let src = read(project, &n.file)?;
    let old = src[n.body.start_byte..n.body.end_byte].to_string();
    let keep = project.state_dir().join("rewrite");
    std::fs::create_dir_all(&keep)?;
    let keep_file = keep.join(format!("{}.rs", n.id.replace("::", "__")));
    std::fs::write(&keep_file, &old)?;
    let next = if lang == "rust" {
        body_set(project, db, &n.id, "{\n    todo!()\n}")?;
        format!(
            "the body is now a stand-in (todo!()); callers are checked against its examples. Write it: `nodewise run -e 'nodewise.body_set(\"{}\", \"<body>\")'`. The old body is in {}",
            n.name,
            keep_file.display()
        )
    } else {
        format!(
            "nodewise checks Rust only: the contract above is the brief for a {lang} version, but nothing here can check it. The Rust body is unchanged."
        )
    };
    Ok(Rewrite {
        node: n.id.clone(),
        language: lang,
        signature: n.signature.clone(),
        contract: c.text.clone(),
        callers: db.callers(&n.id).iter().map(|l| l.from.clone()).collect(),
        callees: db.callees(&n.id).iter().map(|l| l.to.clone()).collect(),
        old_body: old,
        next,
    })
}

/// Logs a change and brings the database up to date.
pub fn finish(project: &Project, ch: &Change) -> Result<Db> {
    log::record(project, &ch.op, serde_json::json!({"node": ch.node, "files": ch.files}))?;
    index::open_after(project, "written by nodewise")
}

/// The callers of a node that is about to change shape, by id, with their names for the note.
fn callers_of(db: &Db, n: &Node) -> Vec<String> {
    let mut out: Vec<String> = db.callers(&n.id).iter().map(|l| l.from.clone()).collect();
    out.sort();
    out.dedup();
    out
}

fn names(db: &Db, ids: &[String]) -> String {
    if ids.is_empty() {
        return "no callers".into();
    }
    ids.iter().map(|i| db.node(i).map(|n| n.name.clone()).unwrap_or(i.clone())).collect::<Vec<_>>().join(", ")
}

/// Changes a node's signature: a function's head (`pub fn f(x: f64) -> f64`, everything before its
/// body), or a constant's (`pub const X: u32`). A type's signature is its whole item: `body_set`.
/// Returns the change and the callers, which the caller of this rechecks.
pub fn signature_set(project: &Project, db: &Db, node: &str, sig: &str) -> Result<(Change, Vec<String>)> {
    let n = db.resolve(node)?;
    let sig = sig.trim().trim_end_matches(['{', ';', '=']).trim();
    // Where a node's signature is: (head, end, text to put there).
    let place = |m: &Node, sig: &str| -> Result<(usize, usize, String)> {
        let src = read(project, &m.file)?;
        let head = crate::work::head_start(&src, m);
        Ok(match m.kind {
            Kind::Function | Kind::Method | Kind::Component if m.body.end_byte > m.body.start_byte => {
                (head, m.body.start_byte, format!("{sig} "))
            }
            // A trait's required method: `fn f(&self) -> T;`.
            Kind::Method if src[head..m.span.end_byte].trim_end().ends_with(';') => {
                (head, head + src[head..m.span.end_byte].trim_end().len() - 1, sig.to_string())
            }
            Kind::Constant => (
                head,
                head + src[head..m.span.end_byte]
                    .find('=')
                    .ok_or_else(|| anyhow::anyhow!("{} has no `=`", m.name))?,
                format!("{sig} "),
            ),
            Kind::Type => bail!(
                "a type's signature is its whole item: `nodewise.body_set(\"{}\", \"<the item>\")` replaces it",
                m.name
            ),
            _ => bail!("{} has no signature to change", m.name),
        })
    };
    // A base method's overrides take the same signature (an impl's method has no `pub`).
    let overs: Vec<&Node> = if n.kind == Kind::Method { db.overrides_of(n) } else { vec![] };
    // Their callers, asked before the change moves their names.
    let callers = {
        let ids: Vec<String> =
            std::iter::once(n).chain(overs.iter().copied()).map(|m| m.id.clone()).collect();
        let d = crate::index::around(project, db, &ids, crate::index::Around { up: 1, down: 0 })?;
        let mut callers = callers_of(&d, n);
        for o in &overs {
            for c in callers_of(&d, o) {
                if !callers.contains(&c) {
                    callers.push(c);
                }
            }
        }
        callers
    };
    let mut by_file: std::collections::BTreeMap<String, Vec<(usize, usize, String)>> = Default::default();
    let (h, e, t) = place(n, sig)?;
    by_file.entry(n.file.clone()).or_default().push((h, e, t));
    let impl_sig = sig.trim_start_matches("pub(crate) ").trim_start_matches("pub ").to_string();
    for o in &overs {
        let (h, e, t) = place(o, &impl_sig)?;
        by_file.entry(o.file.clone()).or_default().push((h, e, t));
    }
    let mut files = vec![];
    for (file, mut edits) in by_file {
        let src = read(project, &file)?;
        let mut new = src.clone();
        edits.sort_by(|a, b| b.0.cmp(&a.0));
        let first = edits.last().map(|x| x.0).unwrap_or(0);
        for (h, e, t) in edits {
            new.replace_range(h..e, &t);
        }
        write_checked(project, &file, &new, "the signature", first)?;
        files.push(file);
    }
    let mut note = format!(
        "signature changed. Callers: {}. They are rechecked now; a caller that no longer fits fails to build, with its line",
        names(db, &callers)
    );
    if !overs.is_empty() {
        let on: Vec<&str> = overs.iter().map(|o| o.name.as_str()).collect();
        note.push_str(&format!(
            "\nits overrides take the same signature: {}. Look at their bodies, written for the old one: {}",
            on.join(", "),
            overs.iter().map(|o| format!("{}:{}", o.file, o.span.start_line)).collect::<Vec<_>>().join(", ")
        ));
    }
    Ok((Change { op: "signature_set".into(), node: n.id.clone(), files, note }, callers))
}

/// Changes a node's visibility: `pub`, `crate` (`pub(crate)`), `super` (`pub(super)`) or `private`.
pub fn visibility_set(project: &Project, db: &Db, node: &str, vis: &str) -> Result<(Change, Vec<String>)> {
    let n = db.resolve(node)?;
    if n.trait_impl.is_some() {
        bail!("{} implements a trait: its visibility is the trait's", n.name);
    }
    let word = match vis.trim() {
        "pub" | "public" => "pub ",
        "crate" | "pub(crate)" => "pub(crate) ",
        "super" | "pub(super)" => "pub(super) ",
        "private" | "" => "",
        v => bail!("`{v}` is not a visibility: pub, crate, super or private"),
    };
    // Its callers, asked before the change moves its name.
    let callers = callers_of(
        &*crate::index::around(
            project,
            db,
            std::slice::from_ref(&n.id),
            crate::index::Around { up: 1, down: 0 },
        )?,
        n,
    );
    let src = read(project, &n.file)?;
    let head = crate::work::head_start(&src, n);
    let rest = &src[head..];
    let old_len = if rest.starts_with("pub(") {
        rest.find(')').map(|i| i + 1).unwrap_or(0)
    } else if rest.starts_with("pub ") {
        3
    } else {
        0
    };
    let skip = rest[old_len..].len() - rest[old_len..].trim_start().len();
    let mut new = src.clone();
    new.replace_range(head..head + old_len + skip, word);
    write_checked(project, &n.file, &new, "the visibility", head)?;
    let note = format!(
        "visibility is now `{}`. Callers: {}. They are rechecked now",
        if word.is_empty() { "private" } else { word.trim() },
        names(db, &callers)
    );
    Ok((
        Change { op: "visibility_set".into(), node: n.id.clone(), files: vec![n.file.clone()], note },
        callers,
    ))
}

/// `nodewise.contract_trim`: drops from contracts the lines the code already says, so a contract holds
/// only what the shape does not: `calls` (the links say it), `in` and `type` lines whose shape
/// check passes, and an `out` without an error list. A block left with nothing but notes keeps
/// its notes; one left with nothing goes. Returns the change and (characters before, after).
pub fn contract_trim(project: &Project, db: &Db, only: &[String]) -> Result<(Change, usize, usize)> {
    let wrappers: Vec<&str> = project.rules.rust.readers.keys().map(String::as_str).collect();
    let mut by_file: std::collections::BTreeMap<String, Vec<(usize, usize, String)>> = Default::default();
    let (mut before, mut after) = (0, 0);
    let mut touched = vec![];
    for n in db.nodes.iter() {
        if !only.is_empty() && !only.iter().any(|o| db.resolve(o).is_ok_and(|x| x.id == n.id)) {
            continue;
        }
        let Some(c) = &n.contract else { continue };
        before += c.text.len();
        let Ok(parsed) = nodewise_contract::parse_contract(&c.text) else {
            after += c.text.len();
            continue;
        };
        // Only when the shape as written is right: then the code says the same.
        let ok = crate::check::shape_ok(n, &parsed, db, &wrappers);
        let mut kept = vec![];
        for (i, line) in c.text.lines().enumerate() {
            let t = line.trim();
            let kw = t.split_whitespace().next().unwrap_or("");
            let drop = i > 0
                && !t.ends_with('\\')
                && match kw {
                    "calls" => true,
                    "in" | "type" => ok,
                    "out" => ok && parsed.out.as_ref().is_some_and(|o| o.error_variants().is_none()),
                    _ => false,
                };
            if !drop {
                kept.push(line.to_string());
            }
        }
        let text = kept.join("\n");
        if text == c.text {
            after += c.text.len();
            continue;
        }
        let src = read(project, &n.file)?;
        let start = line_start(&src, c.span.start_byte);
        if crate::store::sidecar(project) {
            let body = kept[1..].join("\n");
            crate::store::put(
                project,
                n,
                (kept.len() > 1).then_some(body.as_str()),
                &indent_of(&src, n.span.start_byte),
            )?;
            after += if kept.len() > 1 { text.len() } else { 0 };
            touched.push(n.name.clone());
            continue;
        }
        if kept.len() <= 1 {
            let mut end = c.span.end_byte;
            if src[end..].starts_with('\n') {
                end += 1;
            }
            by_file.entry(n.file.clone()).or_default().push((start, end, String::new()));
        } else {
            after += text.len();
            let block = render_block(&text, &n.name, &indent_of(&src, n.span.start_byte))?;
            by_file.entry(n.file.clone()).or_default().push((c.span.start_byte, c.span.end_byte, block));
        }
        touched.push(n.name.clone());
    }
    let mut files = vec![];
    for (file, mut edits) in by_file {
        edits.sort_by(|a, b| b.0.cmp(&a.0));
        let mut new = read(project, &file)?;
        let first = edits.last().map(|e| e.0).unwrap_or(0);
        for (s, e, t) in edits {
            new.replace_range(s..e, &t);
        }
        write_checked(project, &file, &new, "the contracts", first)?;
        files.push(file);
    }
    Ok((
        Change {
            op: "contract_trim".into(),
            node: String::new(),
            files,
            note: format!(
                "{} contracts trimmed, {before} characters of contract text became {after}",
                touched.len()
            ),
        },
        before,
        after,
    ))
}

fn as_doc(text: &str, indent: &str, mark: &str) -> String {
    text.trim()
        .lines()
        .map(|l| {
            let l =
                l.trim_start().trim_start_matches(mark).trim_start_matches("///").trim_start_matches("//!");
            let l = l.strip_prefix(' ').unwrap_or(l).trim_end();
            if l.is_empty() { format!("{indent}{mark}\n") } else { format!("{indent}{mark} {l}\n") }
        })
        .collect()
}

/// `nodewise.doc_set`: a node's doc comment (`///`), or a module's doc (`//!`) when given a module.
/// Empty text takes it away.
pub fn doc_set(project: &Project, db: &Db, target: &str, text: &str) -> Result<Change> {
    // A module (`calc_core::convert`, `calc_core`): its `//!` doc. A node first, when one has the name.
    let module_file = if db.resolve(target).is_err() {
        match crate::modules::file_of(project, target) {
            Ok(f) => Some(f),
            Err(e) => bail!("`{target}` is neither a node nor a module: {e:#}"),
        }
    } else {
        None
    };
    if let Some(path) = module_file {
        let src = read(project, &path)?;
        let old_end: usize =
            src.split_inclusive('\n').take_while(|l| l.trim_start().starts_with("//!")).map(str::len).sum();
        let mut new = as_doc(text, "", "//!");
        let rest = &src[old_end..];
        if !new.is_empty() && !rest.starts_with('\n') {
            new.push('\n');
        }
        let new = format!("{new}{}", if new.is_empty() { rest.trim_start_matches('\n') } else { rest });
        write_checked(project, &path, &new, "the module doc", 0)?;
        return Ok(Change {
            op: "doc_set".into(),
            node: String::new(),
            files: vec![path.clone()],
            note: format!("module doc of {target} set"),
        });
    }
    let n = db.resolve(target)?;
    let src = read(project, &n.file)?;
    let head = crate::work::head_start(&src, n);
    let start = line_start(&src, n.span.start_byte);
    let indent = indent_of(&src, n.span.start_byte);
    let lead = &src[start..line_start(&src, head)];
    let kept: String = lead.split_inclusive('\n').filter(|l| !l.trim_start().starts_with("///")).collect();
    let new_lead = format!("{}{kept}", as_doc(text, &indent, "///"));
    let mut new = src.clone();
    new.replace_range(start..line_start(&src, head), &new_lead);
    write_checked(project, &n.file, &new, "the doc comment", start)?;
    Ok(Change {
        op: "doc_set".into(),
        node: n.id.clone(),
        files: vec![n.file.clone()],
        note: format!("doc of {} set", n.name),
    })
}

/// The top-level `use` lines of a file: (start, end with its newline, text).
pub(crate) fn use_lines(src: &str) -> Vec<(usize, usize, String)> {
    let tree = nodewise_core::rust::parse(src);
    let root = tree.root_node();
    let mut out = vec![];
    for i in 0..root.named_child_count() {
        let c = root.named_child(i).unwrap();
        if c.kind() == "use_declaration" {
            let s = line_start(src, c.start_byte());
            let e = src[c.end_byte()..].find('\n').map(|i| c.end_byte() + i + 1).unwrap_or(src.len());
            out.push((s, e, src[c.start_byte()..c.end_byte()].to_string()));
        }
    }
    out
}

fn source_file(db: &Db, file: &str) -> Result<String> {
    db.files
        .iter()
        .find(|f| f.path == file || f.path.ends_with(&format!("/{file}")))
        .map(|f| f.path.clone())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no source file `{file}`; files: {}",
                db.files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>().join(", ")
            )
        })
}

/// `nodewise.use_add(module, use_line)`: after the module's last top-level `use` line (after its module
/// doc when it has none).
pub fn use_add(project: &Project, db: &Db, file: &str, line: &str) -> Result<Change> {
    let file = source_file(db, file)?;
    let src = read(project, &file)?;
    let mut line = line.trim().to_string();
    if !line.starts_with("use ") && !line.starts_with("pub use ") && !line.starts_with("pub(crate) use ") {
        line = format!("use {line}");
    }
    if !line.ends_with(';') {
        line.push(';');
    }
    let Some((new, at)) = insert_use(&src, &line) else {
        return Ok(Change {
            op: "use_add".into(),
            node: String::new(),
            files: vec![],
            note: format!("`{line}` already in {}", module_name(project, &file)),
        });
    };
    write_checked(project, &file, &new, "the use line", at)?;
    Ok(Change {
        op: "use_add".into(),
        node: String::new(),
        files: vec![file.clone()],
        note: format!("`{line}` added to {}", module_name(project, &file)),
    })
}

/// `src` with the `use` line put after its last top-level one (after the module doc when there is
/// none), and where; `None` when it has the line already.
pub(crate) fn insert_use(src: &str, line: &str) -> Option<(String, usize)> {
    let norm = |t: &str| t.split_whitespace().collect::<String>();
    let uses = use_lines(src);
    if uses.iter().any(|(_, _, t)| norm(t) == norm(line)) {
        return None;
    }
    // Groups, as rustfmt-minded code keeps them: std, other crates, this crate; a blank line between.
    // Re-exports (`pub use`) in a block of their own after the rest.
    let group = |t: &str| {
        let public = t.starts_with("pub");
        let p = t
            .trim_start_matches("pub(crate) ")
            .trim_start_matches("pub ")
            .trim_start_matches("use ")
            .trim_start_matches("::");
        let g = if ["std::", "core::", "alloc::"].iter().any(|g| p.starts_with(g)) {
            0
        } else if ["crate::", "super::", "self::"].iter().any(|g| p.starts_with(g)) {
            2
        } else {
            1
        };
        (public, g)
    };
    let mine = group(line);
    if !uses.is_empty() {
        let mut new = src.to_string();
        if let Some((_, e, _)) = uses.iter().rfind(|u| group(&u.2) == mine) {
            new.insert_str(*e, &format!("{line}\n"));
            return Some((new, *e));
        }
        // A group of its own: after the groups before it, or before those after it.
        if let Some((_, e, _)) = uses.iter().rfind(|u| group(&u.2) < mine) {
            new.insert_str(*e, &format!("\n{line}\n"));
            return Some((new, *e));
        }
        let (s0, _, _) = uses.iter().find(|u| group(&u.2) > mine).unwrap();
        new.insert_str(*s0, &format!("{line}\n\n"));
        return Some((new, *s0));
    }
    let at = match uses.last() {
        Some((_, e, _)) => *e,
        None => {
            // After the doc, and after the `mod` lines that follow it.
            let mut at = 0;
            for l in src.split_inclusive('\n') {
                let t = l.trim();
                let bare = t.trim_start_matches("pub(crate) ").trim_start_matches("pub ");
                if t.starts_with("//!")
                    || t.starts_with("#![")
                    || t.is_empty()
                    || (bare.starts_with("mod ") && bare.ends_with(';'))
                {
                    at += l.len();
                } else {
                    break;
                }
            }
            at
        }
    };
    let text = if uses.is_empty() { format!("{line}\n\n") } else { format!("{line}\n") };
    // Right after the module doc: a blank line between them.
    let last = src[..at].trim_end_matches('\n').rsplit('\n').next().unwrap_or("");
    let text = if uses.is_empty()
        && at > 0
        && !src[..at].ends_with("\n\n")
        && (last.starts_with("//!") || last.starts_with("#!["))
    {
        format!("\n{text}")
    } else {
        text
    };
    let mut new = src.to_string();
    new.insert_str(at, &text);
    Some((new, at))
}

/// A file as the agent knows it: its module (`calc_core::convert`).
pub fn module_name(project: &Project, file: &str) -> String {
    crate::modules::of_file(project, file).unwrap_or_else(|| file.to_string())
}

/// `nodewise.use_remove(module, path)`: the top-level `use` line that is, or names, it.
pub fn use_remove(project: &Project, db: &Db, file: &str, what: &str) -> Result<Change> {
    let file = source_file(db, file)?;
    let src = read(project, &file)?;
    let norm = |t: &str| {
        t.split_whitespace()
            .collect::<String>()
            .trim_end_matches(';')
            .trim_start_matches("pub")
            .trim_start_matches("use")
            .to_string()
    };
    let want = norm(what.trim());
    let uses = use_lines(&src);
    let hits: Vec<&(usize, usize, String)> = uses.iter().filter(|(_, _, t)| norm(t) == want).collect();
    // One name out of a `use a::{b, c}` group: the line stays, without it.
    if hits.is_empty() {
        let grouped: Vec<(usize, usize, String, String)> = uses
            .iter()
            .filter_map(|(s, e, t)| use_without(t, what).map(|n| (*s, *e, t.clone(), n)))
            .collect();
        if let [(s, e, t, n)] = grouped.as_slice() {
            let mut new = src.clone();
            new.replace_range(*s..*e, n);
            write_checked(project, &file, &new, "the use line", *s)?;
            return Ok(Change {
                op: "use_remove".into(),
                node: String::new(),
                files: vec![file.clone()],
                note: format!("`{t}` is now `{n}` in {}", module_name(project, &file)),
            });
        }
    }
    let hits = if hits.is_empty() {
        uses.iter().filter(|(_, _, t)| norm(t).contains(&want)).collect()
    } else {
        hits
    };
    match hits.as_slice() {
        [(s, e, t)] => {
            let mut new = src.clone();
            // The last use line: the blank line that set the block apart goes with it.
            let e =
                if uses.len() == 1 && src[*e..].starts_with('\n') && (*s == 0 || src[..*s].ends_with("\n\n"))
                {
                    e + 1
                } else {
                    *e
                };
            new.replace_range(*s..e, "");
            write_checked(project, &file, &new, "the use line", *s)?;
            Ok(Change {
                op: "use_remove".into(),
                node: String::new(),
                files: vec![file.clone()],
                note: format!("`{t}` removed from {}", module_name(project, &file)),
            })
        }
        [] => bail!(
            "no `use` line of {} names `{what}`; its use lines: {}",
            module_name(project, &file),
            uses.iter().map(|u| u.2.as_str()).collect::<Vec<_>>().join(" | ")
        ),
        many => bail!(
            "several `use` lines of {} name `{what}`: {}; give the whole line",
            module_name(project, &file),
            many.iter().map(|u| u.2.as_str()).collect::<Vec<_>>().join(" | ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A module named by its path is made with its crate, its parents and their `mod` lines; given
    /// again it is refused; a failed change leaves every file as it was.
    #[test]
    fn white_space_at_the_ends_of_the_search_text_counts() {
        let all = ReplaceOpts { all: true, ..Default::default() };
        let put = |src: &str, old: &str, new: &str| {
            apply_replace(src, 0, src.len(), old, new, &all, "f").map(|r| r.0)
        };
        assert_eq!(put("test_foo(1) + foo(2)", " foo(", " bar(").unwrap(), "test_foo(1) + bar(2)");
        assert!(put("test_foo(1)", " foo(", " bar(").is_err());
        assert_eq!(put("x.len() + 1;", " + 1", "").unwrap(), "x.len();");
        assert_eq!(put("a = foo (b)", "foo ", "bar").unwrap(), "a = bar(b)");
        // A line's indentation is white space before it, and stays.
        assert_eq!(put("{\n    foo(1);\n}", "  foo(1);", "bar(1);").unwrap(), "{\n    bar(1);\n}");
    }

    #[test]
    fn a_node_added_to_a_new_module_makes_it_and_a_failure_undoes_everything() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-fixtures/node-add-module");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let ws = "[workspace]\nresolver = \"3\"\nmembers = []\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n";
        std::fs::write(root.join("Cargo.toml"), ws).unwrap();
        std::fs::write(root.join("nodewise.toml"), "exclude = [\"target\", \".nodewise\"]\n").unwrap();
        let p = Project::open(&root).unwrap();
        let db = index::open(&p).unwrap();
        let opts = AddOptions::default();
        node_add(&p, &db, "b_c::m::n", "pub fn f() -> u8 {\n    1\n}\n", &opts).unwrap();
        let read = |f: &str| std::fs::read_to_string(root.join(f)).unwrap();
        assert!(read("crates/b-c/src/lib.rs").contains("mod m;"));
        assert!(read("crates/b-c/src/m.rs").contains("mod n;"));
        assert!(read("Cargo.toml").contains("crates/b-c"));
        let db = index::open(&p).unwrap();
        // Given again, it is refused: replacing is for body_set and the calls that change a node.
        assert!(node_add(&p, &db, "b_c::m::n", "pub fn f() -> u8;", &opts).is_err());
        assert_eq!(read("crates/b-c/src/m/n.rs"), "pub fn f() -> u8 {\n    1\n}\n");

        let before = read("Cargo.toml");
        crate::journal::begin();
        let db = index::open(&p).unwrap();
        node_add(&p, &db, "d::x", "pub fn g() {}", &opts).unwrap();
        let db = index::open(&p).unwrap();
        // In a script (a journal open), a step that breaks its file is judged at the script's end.
        node_add(&p, &db, "d::y", "pub fn h( {", &opts).unwrap();
        let err = deferred_check(&p.root).unwrap_err();
        assert!(format!("{err:#}").contains("d::y"), "{err:#}");
        crate::journal::rollback();
        assert!(!root.join("crates/d").exists());
        assert_eq!(read("Cargo.toml"), before);
    }

    /// An add of a name the module has already (any kind, a method by its type) is refused with
    /// where the node is, and changes no file; new members of an `impl` block there is go in it.
    #[test]
    fn a_node_added_with_a_name_the_module_has_is_refused_and_changes_nothing() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-fixtures/node-add-duplicate");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("crates/a/src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nresolver = \"3\"\nmembers = [\"crates/a\"]\n")
            .unwrap();
        std::fs::write(root.join("nodewise.toml"), "exclude = [\"target\", \".nodewise\"]\n").unwrap();
        std::fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(root.join("crates/a/src/lib.rs"), "//! The library.\n\npub mod m;\n").unwrap();
        let m = "//! A module.\n\npub struct Texts {\n    pub a: u8,\n}\n\nimpl Texts {\n    pub fn len(&self) -> usize {\n        1\n    }\n}\n\npub enum Mode {\n    A,\n}\n\npub trait Show {\n    fn show(&self);\n}\n\npub const LIMIT: u8 = 3;\n\npub fn f() -> u8 {\n    1\n}\n\nmod inner {\n    pub fn g() {}\n}\n";
        std::fs::write(root.join("crates/a/src/m.rs"), m).unwrap();
        let p = Project::open(&root).unwrap();
        let read = || std::fs::read_to_string(root.join("crates/a/src/m.rs")).unwrap();
        let opts = AddOptions::default();
        for (module, code, names) in [
            ("a::m", "pub struct Texts {\n    pub b: String,\n}\n", "struct Texts (crates/a/src/m.rs:3)"),
            ("a::m", "pub enum Mode {\n    B,\n}\n", "enum Mode (crates/a/src/m.rs:13)"),
            ("a::m", "pub trait Show {\n    fn other(&self);\n}\n", "trait Show (crates/a/src/m.rs:17)"),
            ("a::m", "pub const LIMIT: u8 = 4;\n", "const LIMIT (crates/a/src/m.rs:21)"),
            ("a::m", "pub fn f() -> u8 {\n    2\n}\n", "function f (crates/a/src/m.rs:23)"),
            // Another kind with the same name would be the same node.
            ("a::m", "pub enum Texts {\n    X,\n}\n", "struct Texts (crates/a/src/m.rs:3)"),
            ("a::m", "pub fn Mode() {}\n", "enum Mode (crates/a/src/m.rs:13)"),
            // With a new node beside it: nothing is added.
            ("a::m", "pub fn h() {}\n\npub fn f() -> u8;\n", "function f (crates/a/src/m.rs:23)"),
            (
                "a::m",
                "impl Texts {\n    pub fn len(&self) -> usize {\n        2\n    }\n}\n",
                "Texts.len (crates/a/src/m.rs:8)",
            ),
            ("a::m::Texts", "pub fn len(&self) -> usize {\n    3\n}\n", "Texts.len (crates/a/src/m.rs:8)"),
            ("a::m::inner", "pub fn g() {}\n", "function g (crates/a/src/m.rs:28)"),
        ] {
            let db = index::open(&p).unwrap();
            let err = format!("{:#}", node_add(&p, &db, module, code, &opts).unwrap_err());
            assert!(err.contains(names) && err.contains("changed no file"), "{code}: {err}");
            assert_eq!(read(), m, "{code}");
        }
        let db = index::open(&p).unwrap();
        let code = "impl Texts {\n    pub fn width(&self) -> usize {\n        2\n    }\n}\n";
        node_add(&p, &db, "a::m", code, &opts).unwrap();
        assert!(read().contains("        1\n    }\n\n    pub fn width(&self) -> usize {"), "{}", read());
    }

    #[test]
    fn body_replace_prints_nearest_lines_and_strips_line_prefixes() {
        let src =
            "fn demo(x: i32) -> i32 {\n    let alpha = x + 1;\n    let beta = alpha * 2;\n    beta - 3\n}\n";
        // Missing match prints nearest lines with 1-based line numbers.
        let err = apply_replace(
            src,
            0,
            src.len(),
            "let beta = alpha * 99;",
            "let beta = 0;",
            &ReplaceOpts::default(),
            "demo",
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Nearest lines in demo"), "{msg}");
        assert!(msg.contains("3 |     let beta = alpha * 2;"), "{msg}");
        // Pasted numbered lines from `nodewise show` / `nodewise context` succeed cleanly.
        let (out, _, n) = apply_replace(
            src,
            0,
            src.len(),
            "   2 |     let alpha = x + 1;\n   3 |     let beta = alpha * 2;",
            "   2 |     let alpha = x + 10;\n   3 |     let beta = alpha * 2;",
            &ReplaceOpts::default(),
            "demo",
        )
        .unwrap();
        assert_eq!(n, 1);
        assert!(out.contains("let alpha = x + 10;"), "{out}");
    }

    #[test]
    fn plain_script_normalizes_ops_and_inline_headers() {
        // Hyphenated op names normalize to underscores; inline text ops keep full tail.
        let s = crate::js::plain_script(
            "== use-add nodewise::edit use std::path::Path;\n== example_add f f(1) = 2\n",
        )
        .unwrap();
        assert!(s.contains("nodewise.use_add(\"nodewise::edit\", \"use std::path::Path;\");"), "{s}");
        assert!(s.contains("nodewise.example_add(\"f\", \"f(1) = 2\");"), "{s}");
        // Unknown op suggests nearest valid ops.
        let err = crate::js::plain_script("== remove foo\n").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Did you mean") && msg.contains("node_remove"), "{msg}");
    }

    /// A Rust project of one crate \`a\` with the module \`shapes\` (a \`Point\`), in a fresh folder.
    fn rust_fixture(name: &str) -> (std::path::PathBuf, Project) {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-fixtures").join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("crates/a/src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nresolver = \"3\"\nmembers = [\"crates/a\"]\n")
            .unwrap();
        std::fs::write(root.join("nodewise.toml"), "exclude = [\"target\", \".nodewise\"]\n").unwrap();
        std::fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(root.join("crates/a/src/lib.rs"), "//! The library.\n\npub mod shapes;\n").unwrap();
        std::fs::write(root.join("crates/a/src/shapes.rs"), SHAPES).unwrap();
        let p = Project::open(&root).unwrap();
        (root, p)
    }

    const SHAPES: &str = "//! Shapes.\n\n// contract Point\n//   example Point::new(1).x = 1\n/// A point.\n#[derive(Debug, Clone)]\npub struct Point {\n    pub x: i32,\n}\n\npub(crate) enum Kind {\n    A,\n    B,\n}\n\n/// Has an area.\npub trait Area {\n    fn area(&self) -> i32;\n}\n\nimpl Point {\n    /// Makes one.\n    pub fn new(x: i32) -> Self {\n        Point { x }\n    }\n}\n\n/// Adds one.\npub fn inc(x: i32) -> i32 {\n    x + 1\n}\n\npub fn uses() -> i32 {\n    let _ = Kind::A;\n    let _ = Kind::B;\n    inc(Point::new(1).x)\n}\n";

    /// A new file is the code as given, also once formatted: its header comments on top (\`//!\` and
    /// \`//\`), then its \`use\` lines in their order, then its items.
    #[test]
    fn a_new_rust_file_keeps_its_header_and_use_lines_as_given() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (root, p) = rust_fixture("node-add-new-rust-file");
        let read = |f: &str| std::fs::read_to_string(root.join(f)).unwrap();
        for code in [
            "//! Fresh things.\n// A plain header line.\n\nuse std::fmt::Write;\nuse crate::shapes::Point;\nuse std::collections::BTreeMap;\n\n/// Builds a map.\npub fn fresh() -> BTreeMap<i32, String> {\n    let mut s = String::new();\n    let _ = write!(s, \"{}\", Point::new(1).x);\n    let mut m = BTreeMap::new();\n    m.insert(1, s);\n    m\n}\n",
            "// Header, plain.\n// Second line.\n\nuse std::fmt::Write;\nuse crate::shapes::Point;\n\npub fn fresh() -> String {\n    let mut s = String::new();\n    let _ = write!(s, \"{}\", Point::new(1).x);\n    s\n}\n",
        ] {
            std::fs::write(root.join("crates/a/src/lib.rs"), "//! The library.\n\npub mod shapes;\n")
                .unwrap();
            let _ = std::fs::remove_file(root.join("crates/a/src/fresh.rs"));
            crate::journal::begin();
            let db = index::open(&p).unwrap();
            node_add(&p, &db, "a::fresh", code, &AddOptions::default()).unwrap();
            crate::format::written(&p).unwrap();
            crate::journal::commit();
            assert_eq!(read("crates/a/src/fresh.rs"), code);
        }
    }

    /// Comments a Rust body or whole fn is given with stay: before its braces they go first inside
    /// them (no second pair of braces); before a whole fn they go above it, once, a doc in place of
    /// its doc; a fn is never put inside itself.
    #[test]
    fn body_set_keeps_the_comments_a_rust_body_or_fn_is_given_with() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (root, p) = rust_fixture("body-set-rust-comments");
        let read = || std::fs::read_to_string(root.join("crates/a/src/shapes.rs")).unwrap();
        let inc = |c: &str| format!("/// Adds one.\npub fn inc(x: i32) -> i32 {{\n{c}    x + 2\n}}\n");
        let cases = [
            ("a::shapes::inc", "// Keep.\n{\n    x + 2\n}", inc("    // Keep.\n"), None),
            ("a::shapes::inc", "/* Keep. */\n{\n    x + 2\n}", inc("    /* Keep. */\n"), None),
            ("a::shapes::inc", "// Keep.\n{ x + 2 }", inc("    // Keep.\n"), None),
            (
                "a::shapes::inc",
                "// Keep.\npub fn inc(x: i32) -> i32 {\n    x + 2\n}",
                "/// Adds one.\n// Keep.\npub fn inc(x: i32) -> i32 {\n    x + 2\n}\n".to_string(),
                None,
            ),
            (
                "a::shapes::inc",
                "/* Keep. */\npub fn inc(x: i32) -> i32 {\n    x + 2\n}",
                "/// Adds one.\n/* Keep. */\npub fn inc(x: i32) -> i32 {\n    x + 2\n}\n".to_string(),
                None,
            ),
            (
                "a::shapes::inc",
                "/// Adds two.\npub fn inc(x: i32) -> i32 {\n    x + 2\n}",
                "\n/// Adds two.\npub fn inc(x: i32) -> i32 {\n    x + 2\n}\n".to_string(),
                Some("Adds one"),
            ),
            (
                "a::shapes::Point.new",
                "// Keep.\n{\n    Point { x: x + 1 }\n}",
                "    /// Makes one.\n    pub fn new(x: i32) -> Self {\n        // Keep.\n        Point { x: x + 1 }\n    }\n"
                    .to_string(),
                None,
            ),
            (
                "a::shapes::Point.new",
                "/// Makes two.\npub fn new(x: i32) -> Self {\n    Point { x: x + 2 }\n}",
                "    /// Makes two.\n    pub fn new(x: i32) -> Self {\n        Point { x: x + 2 }\n    }\n".to_string(),
                Some("Makes one"),
            ),
        ];
        for (node, code, want, gone) in cases {
            std::fs::write(root.join("crates/a/src/shapes.rs"), SHAPES).unwrap();
            let db = index::open(&p).unwrap();
            body_set(&p, &db, node, code).unwrap_or_else(|e| panic!("{node} `{code}`: {e:#}"));
            assert!(read().contains(&want), "{node} `{code}`:\n{}", read());
            assert!(gone.is_none_or(|g| !read().contains(g)), "{node} `{code}`:\n{}", read());
        }
        // Given twice, a comment above the fn is there once.
        std::fs::write(root.join("crates/a/src/shapes.rs"), SHAPES).unwrap();
        for _ in 0..2 {
            let db = index::open(&p).unwrap();
            body_set(&p, &db, "a::shapes::inc", "// Keep.\npub fn inc(x: i32) -> i32 {\n    x + 2\n}")
                .unwrap();
        }
        assert_eq!(read().matches("// Keep.").count(), 1, "{}", read());
    }

    /// A whole Rust item given to body_set writes its head once: a given doc in place of the old
    /// one, a comment or attribute it has already not again, derives merged; its visibility stays
    /// when none is given; another name is refused.
    #[test]
    fn body_set_of_a_whole_rust_item_writes_its_head_once() {
        let _one = crate::journal::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (root, p) = rust_fixture("body-set-rust-item");
        let read = || std::fs::read_to_string(root.join("crates/a/src/shapes.rs")).unwrap();
        let point = "// contract Point\n//   example Point::new(1).x = 1\n/// A point.\n";
        let cases = [
            (
                "a::shapes::Point",
                "/// A point.\n#[derive(Debug, Clone)]\npub struct Point {\n    pub x: i32,\n    pub y: i32,\n}",
                format!(
                    "{point}#[derive(Debug, Clone)]\npub struct Point {{\n    pub x: i32,\n    pub y: i32,\n}}\n"
                ),
            ),
            (
                "a::shapes::Point",
                "// contract Point\n//   example Point::new(1).x = 1\n/// A point.\n#[derive(Debug, Clone)]\npub struct Point {\n    pub x: i32,\n}",
                format!("{point}#[derive(Debug, Clone)]\npub struct Point {{\n    pub x: i32,\n}}\n"),
            ),
            (
                "a::shapes::Point",
                "#[derive(Debug, Clone, Copy)]\npub struct Point {\n    pub x: i32,\n}",
                format!("{point}#[derive(Debug, Clone, Copy)]\npub struct Point {{\n"),
            ),
            (
                "a::shapes::Point",
                "#[derive(PartialEq)]\n#[must_use]\npub struct Point {\n    pub x: i32,\n}",
                format!("{point}#[derive(Debug, Clone, PartialEq)]\n#[must_use]\npub struct Point {{\n"),
            ),
            (
                "a::shapes::Point",
                "struct Point {\n    pub x: i32,\n    pub y: i32,\n}",
                format!(
                    "{point}#[derive(Debug, Clone)]\npub struct Point {{\n    pub x: i32,\n    pub y: i32,\n}}\n"
                ),
            ),
            (
                "a::shapes::Kind",
                "enum Kind {\n    A,\n    B,\n    C,\n}",
                "\npub(crate) enum Kind {\n    A,\n    B,\n    C,\n}\n".into(),
            ),
            (
                "a::shapes::Kind",
                "pub enum Kind {\n    A,\n    B,\n}",
                "\npub enum Kind {\n    A,\n    B,\n}\n".into(),
            ),
            (
                "a::shapes::Area",
                "/// Something with an area.\npub trait Area {\n    fn area(&self) -> i32;\n}",
                "\n/// Something with an area.\npub trait Area {\n".into(),
            ),
        ];
        for (node, code, want) in cases {
            std::fs::write(root.join("crates/a/src/shapes.rs"), SHAPES).unwrap();
            let db = index::open(&p).unwrap();
            body_set(&p, &db, node, code).unwrap_or_else(|e| panic!("{node} `{code}`: {e:#}"));
            let now = read();
            assert!(now.contains(&want), "{node} `{code}`:\n{now}");
            for once in ["/// A point.", "#[derive", "// contract Point", "area.\n"] {
                assert_eq!(now.matches(once).count(), 1, "{once} in {node} `{code}`:\n{now}");
            }
        }
        // Another name is refused, and nothing changes.
        std::fs::write(root.join("crates/a/src/shapes.rs"), SHAPES).unwrap();
        let db = index::open(&p).unwrap();
        let err =
            body_set(&p, &db, "a::shapes::Point", "pub struct Other {\n    pub x: i32,\n}").unwrap_err();
        assert!(format!("{err:#}").contains("rename"), "{err:#}");
        assert_eq!(read(), SHAPES);
    }
}

// contract use_without
//   example use_without("use a::{b, c};", "a::b") = "use a::c;"
//   example use_without("pub use a::{b, c, d};", "c") = "pub use a::{b, d};"
//   example use_without("use a::{b, c};", "x::b") = none
//   example use_without("use a::b;", "b") = none
/// A `use` line with one name taken out of its `{...}` group (`a::b` or just `b`), the group
/// dropped when one name is left; none when the line has no group holding that name.
pub fn use_without(line: &str, what: &str) -> Option<String> {
    let line = line.trim();
    let open = line.find('{')?;
    let close = line.rfind('}')?;
    let inner = &line[open + 1..close];
    if inner.contains('{') {
        return None;
    }
    let head = &line[..open];
    let prefix = head
        .trim_start_matches("pub ")
        .trim_start_matches("use ")
        .trim()
        .trim_end_matches("::")
        .replace(' ', "");
    let what = what.trim().trim_end_matches(';').trim_start_matches("use ").replace(' ', "");
    let (want_prefix, name) = match what.rsplit_once("::") {
        Some((p, n)) => (Some(p.to_string()), n.to_string()),
        None => (None, what.clone()),
    };
    if want_prefix.as_ref().is_some_and(|p| *p != prefix) {
        return None;
    }
    let items: Vec<&str> = inner.split(',').map(str::trim).filter(|i| !i.is_empty()).collect();
    let kept: Vec<&str> =
        items.iter().copied().filter(|i| i.split_whitespace().next() != Some(name.as_str())).collect();
    if kept.len() == items.len() || kept.is_empty() {
        return None;
    }
    let lead = &head[..head.len() - head.trim_start_matches("pub ").len()];
    Some(match kept.as_slice() {
        [one] => format!("{lead}use {prefix}::{one};"),
        _ => format!("{lead}use {prefix}::{{{}}};", kept.join(", ")),
    })
}

/// Files a script's step left not parsing, with what that step would break: the steps of a script
/// are judged together, so a later step may mend them (`deferred_check` at the script's end).
static DEFERRED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// At a script's end: a file a step left broken must parse again now, or the script fails (and is
/// undone) with what the first such step would break.
pub fn deferred_check(root: &std::path::Path) -> Result<()> {
    let left: Vec<(String, String)> =
        std::mem::take(&mut *DEFERRED.lock().unwrap_or_else(|e| e.into_inner()));
    for (file, msg) in left {
        let text = std::fs::read_to_string(root.join(&file)).unwrap_or_default();
        let js = file.ends_with(".js") || file.ends_with(".mjs");
        if let Some(e) = if js { crate::ecma::syntax_error(&text) } else { syntax_error(&text) } {
            bail!("{msg}, and the script's later steps did not mend it ({e})");
        }
    }
    Ok(())
}

// contract cross_paths
//   example cross_paths("let v = calc_core::eval::evaluate_with(x);", ["calc_core"]) = [["calc_core", "eval", "evaluate_with"]]
//   example cross_paths("use calc_core::{a, b}; my_calc_core::x::y()", ["calc_core"]) = []
/// The paths of a text that start at one of the crates given (`calc_core::eval::f`), cut into
/// their names; a path that goes on into a `{...}` group is left out.
pub fn cross_paths(text: &str, crates: Vec<String>) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = vec![];
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    for k in &crates {
        let pat = format!("{k}::");
        let mut from = 0;
        while let Some(i) = text[from..].find(&pat) {
            let at = from + i;
            from = at + pat.len();
            if text[..at].chars().next_back().is_some_and(|c| ident(c) || c == ':') {
                continue;
            }
            let rest = &text[at..];
            let end = rest.find(|c: char| !(ident(c) || c == ':')).unwrap_or(rest.len());
            let path = rest[..end].trim_end_matches(':');
            if rest[end..].starts_with('{') || rest[..end].ends_with("::") {
                continue;
            }
            let parts: Vec<String> = path.split("::").map(str::to_string).collect();
            if parts.len() >= 3 && !out.contains(&parts) {
                out.push(parts);
            }
        }
    }
    out
}

/// Before a script's files are kept: a path from one crate of the project into a module of
/// another that is not `pub` would only fail at the build, so it fails here, with the way out.
pub fn private_check(project: &Project, changes: &[Change]) -> Result<()> {
    let db = crate::index::open(project)?;
    let crates: Vec<String> = crate::modules::crates(project).into_iter().map(|(n, _)| n).collect();
    let mut seen: Vec<String> = vec![];
    let mut problems: Vec<String> = vec![];
    for f in changes.iter().flat_map(|c| c.files.iter()) {
        if seen.contains(f) || !f.ends_with(".rs") {
            continue;
        }
        seen.push(f.clone());
        let own = db.files.iter().find(|x| &x.path == f).map(|x| x.krate.clone()).unwrap_or_default();
        let Ok(text) = read(project, f) else { continue };
        let others: Vec<String> = crates.iter().filter(|c| **c != own).cloned().collect();
        for parts in cross_paths(&text, others) {
            // Each module on the way (not the last name): declared `pub mod` in its parent's file.
            for i in 1..parts.len() - 1 {
                // A file's module is named within its crate (the root is "").
                let parent = parts[1..i].join("::");
                let name = &parts[i];
                let Some(pf) = db.files.iter().find(|x| x.krate == parts[0] && x.module == parent) else {
                    break;
                };
                let Ok(ptext) = read(project, &pf.path) else { break };
                let declared = ptext.lines().map(str::trim).find(|l| {
                    let l = l.trim_start_matches("pub(crate) ").trim_start_matches("pub(super) ");
                    let l = l.strip_prefix("pub ").unwrap_or(l);
                    l.strip_prefix("mod ").is_some_and(|r| {
                        r.trim_start().starts_with(name.as_str())
                            && r.trim_start()[name.len()..].trim_start().starts_with([';', '{'])
                    })
                });
                let Some(line) = declared else { break };
                if !line.starts_with("pub mod ") && !line.starts_with("pub mod\t") {
                    let module = parts[..=i].join("::");
                    let item = parts.last().cloned().unwrap_or_default();
                    let p = format!(
                        "`{module}` is private, so {} cannot name `{}`: add `pub use {}::{item};` to {} and name it `{}::{item}` (or make it `pub mod {name}`)",
                        crate::edit::module_name(project, f),
                        parts.join("::"),
                        parts[1..parts.len() - 1].join("::"),
                        parts[0],
                        parts[0]
                    );
                    if !problems.contains(&p) {
                        problems.push(p);
                    }
                    break;
                }
            }
        }
    }
    if !problems.is_empty() {
        bail!("{}", problems.join("\n"));
    }
    Ok(())
}
