//! Code compared by what it does, whatever its name, its form and its local names: the unit the
//! duplicate notes and the copies compare. A function declaration, a function or arrow held in a
//! constant and a method are one kind of unit (in Rust: a fn, a closure in a `const` or `static`,
//! a method): its parameters and its body. Parameters and locals become their position (the same
//! name the same placeholder throughout), literals keep only their type, and spacing, comments,
//! semicolons and trailing commas go. An arrow's expression body is the block that returns it.

const KEYWORDS: &[&str] = &[
    "this",
    "self",
    "Self",
    "true",
    "false",
    "null",
    "undefined",
    "return",
    "if",
    "else",
    "for",
    "while",
    "let",
    "const",
    "var",
    "mut",
    "fn",
    "function",
    "new",
    "typeof",
    "in",
    "of",
    "match",
    "loop",
    "break",
    "continue",
    "as",
    "ref",
    "move",
    "async",
    "await",
    "yield",
    "impl",
    "pub",
    "where",
    "static",
    "struct",
    "enum",
    "use",
    "crate",
    "super",
    "mod",
    "trait",
    "type",
    "dyn",
    "unsafe",
    "extern",
    "class",
    "extends",
    "export",
    "import",
    "default",
    "try",
    "catch",
    "finally",
    "throw",
    "switch",
    "case",
    "delete",
    "instanceof",
    "void",
    "do",
    "get",
    "set",
];

fn is_ident(t: &str) -> bool {
    t.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$') && !KEYWORDS.contains(&t)
}

/// The index of the token that closes the one at `open` (`(`, `{`, `[`, `<`, or the next `|`).
fn close_of(t: &[&str], open: usize) -> Option<usize> {
    let (o, c) = match t.get(open)? {
        &"(" => ("(", ")"),
        &"{" => ("{", "}"),
        &"[" => ("[", "]"),
        &"<" => ("<", ">"),
        &"|" => return t[open + 1..].iter().position(|x| *x == "|").map(|p| open + 1 + p),
        _ => return None,
    };
    let mut d = 0i32;
    for i in open..t.len() {
        // `->` is two tokens: its `>` closes nothing.
        if t[i] == o {
            d += 1;
        } else if t[i] == c && !(c == ">" && i > 0 && t[i - 1] == "-") {
            d -= 1;
            if d == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// The parameters and the body of a unit, or None for anything that is not one (a type, a value).
fn split<'a>(t: &'a [&'a str], js: bool) -> Option<(&'a [&'a str], Vec<&'a str>)> {
    let mods = ["pub", "export", "default", "async", "unsafe", "extern", "static", "get", "set", "*"];
    let mut i = 0;
    while i < t.len() {
        // Attributes (`#[inline]`) say nothing of what it does.
        if t[i] == "#" && t.get(i + 1) == Some(&"[") {
            i = close_of(t, i + 1)? + 1;
            continue;
        }
        if t[i] == "pub" && t.get(i + 1) == Some(&"(") {
            i = close_of(t, i + 1)? + 1;
            continue;
        }
        // A Rust `static` holds a value; a JavaScript `static` marks a method.
        if t[i] == "static" && !js {
            break;
        }
        if t[i].starts_with('"') || mods.contains(&t[i]) {
            i += 1;
            continue;
        }
        break;
    }
    let head = *t.get(i)?;
    let value = matches!(head, "let" | "var")
        || ((head == "const" || head == "static") && t.get(i + 1) != Some(&"fn"));
    if value {
        let eq = i + t[i..].iter().position(|x| *x == "=")?;
        let mut r = eq + 1;
        let end = t.len() - t.iter().rev().take_while(|x| **x == ";").count();
        while r < end && matches!(t[r], "async" | "move") {
            r += 1;
        }
        let (params, after) = if js {
            match *t.get(r)? {
                "function" => {
                    let p = r + t[r..].iter().position(|x| *x == "(")?;
                    let c = close_of(t, p)?;
                    (&t[p + 1..c], c + 1)
                }
                "(" => {
                    let c = close_of(t, r)?;
                    (t.get(c + 1) == Some(&"=") && t.get(c + 2) == Some(&">")).then_some(())?;
                    (&t[r + 1..c], c + 3)
                }
                x if is_ident(x) && t.get(r + 1) == Some(&"=") && t.get(r + 2) == Some(&">") => {
                    (&t[r..r + 1], r + 3)
                }
                _ => return None,
            }
        } else {
            match *t.get(r)? {
                "|" if t.get(r + 1) == Some(&"|") => (&t[r..r], r + 2),
                "|" => {
                    let c = close_of(t, r)?;
                    (&t[r + 1..c], c + 1)
                }
                _ => return None,
            }
        };
        let mut b = after;
        // A closure's return type: its body is the block after it.
        if !js && t.get(b) == Some(&"-") && t.get(b + 1) == Some(&">") {
            b += t[b..].iter().position(|x| *x == "{")?;
        }
        return Some((params, t.get(b..end)?.to_vec()));
    }
    // A function or a method: the parameters after its name (and its generics).
    let mut n = i;
    if matches!(head, "fn" | "function" | "const") {
        n += if head == "const" { 2 } else { 1 };
        if t.get(n) == Some(&"*") {
            n += 1;
        }
    }
    if !t.get(n).is_some_and(|x| is_ident(x) || matches!(*x, "constructor" | "get" | "set" | "static")) {
        return None;
    }
    let mut p = n + 1;
    if t.get(p) == Some(&"<") {
        p = close_of(t, p)? + 1;
    }
    if t.get(p) != Some(&"(") {
        return None;
    }
    let c = close_of(t, p)?;
    let b = c + 1 + t[c + 1..].iter().position(|x| *x == "{")?;
    let e = close_of(t, b)?;
    Some((&t[p + 1..c], t[b..=e].to_vec()))
}

/// The names a list of parameters (or a pattern) binds.
fn bound(t: &[&str], js: bool, out: &mut Vec<String>) {
    let mut d = 0i32;
    for (k, x) in t.iter().enumerate() {
        let prev = if k > 0 { t[k - 1] } else { "(" };
        let next = t.get(k + 1).copied().unwrap_or(")");
        if matches!(*x, "(" | "[" | "{" | "<") {
            d += 1;
        } else if matches!(*x, ")" | "]" | "}" | ">") {
            d -= 1;
        }
        if !is_ident(x) || prev == "." || prev == ":" || prev == "&" || prev == "'" || (prev == "=" && js) {
            continue;
        }
        let names = if js {
            matches!(next, "," | "=" | "}" | "]" | ")")
        } else {
            matches!(next, ":" | "," | ")" | "|" | "@") || (d > 0 && matches!(next, "}" | "]"))
        };
        if names && !out.iter().any(|o| o == x) {
            out.push(x.to_string());
        }
    }
}

/// A unit's text normalised to tokens, or None when the text is not a unit.
#[cfg(test)]
pub fn unit(text: &str, js: bool) -> Option<Vec<String>> {
    unit_with(text, js, true)
}

/// `unit`, with literal values kept or erased.
pub fn unit_with(text: &str, js: bool, erase: bool) -> Option<Vec<String>> {
    let toks: Vec<&str> = crate::notes::tokens(text, js).into_iter().map(|(_, t)| t).collect();
    let (params, mut body) = split(&toks, js)?;
    if body.first() != Some(&"{") {
        let mut b = vec!["{"];
        if js {
            b.push("return");
        }
        b.extend(body);
        b.push("}");
        body = b;
    }
    let mut locals: Vec<String> = vec![];
    bound(params, js, &mut locals);
    let nparams = locals.len();
    // The names the body binds: `let`, `const`, `var`, `for`, `catch`, and the parameters of the
    // closures and arrows inside it.
    for k in 0..body.len() {
        let x = body[k];
        let starts = |j: usize| -> &[&str] { &body[j.min(body.len())..] };
        if matches!(x, "let" | "const" | "var" | "for" | "catch") {
            let mut j = k + 1;
            while matches!(body.get(j), Some(&"mut") | Some(&"(") | Some(&"await")) {
                j += 1;
            }
            match body.get(j) {
                Some(&o) if matches!(o, "{" | "[" | "(") => {
                    if let Some(c) = close_of(&body, j) {
                        bound(&body[j + 1..c], js, &mut locals);
                    }
                }
                Some(&n) if is_ident(n) && !locals.iter().any(|l| l == n) => locals.push(n.to_string()),
                _ => {}
            }
            let _ = starts;
        } else if js && x == "=" && body.get(k + 1) == Some(&">") && k > 0 {
            if body[k - 1] == ")" {
                // Back to the `(` that opens the arrow's parameters.
                let mut d = 0i32;
                let mut j = k - 1;
                loop {
                    if body[j] == ")" {
                        d += 1;
                    } else if body[j] == "(" {
                        d -= 1;
                        if d == 0 {
                            break;
                        }
                    }
                    if j == 0 {
                        break;
                    }
                    j -= 1;
                }
                bound(&body[j + 1..k - 1], js, &mut locals);
            } else if is_ident(body[k - 1]) && !locals.iter().any(|l| l == body[k - 1]) {
                locals.push(body[k - 1].to_string());
            }
        } else if !js
            && x == "|"
            && k > 0
            && matches!(body[k - 1], "(" | "," | "=" | "move" | "{" | ";" | "return")
        {
            if let Some(c) = close_of(&body, k) {
                bound(&body[k + 1..c], js, &mut locals);
            }
        } else if js && x == "function" {
            if let Some(p) = body[k..].iter().position(|t| *t == "(").map(|p| k + p)
                && let Some(c) = close_of(&body, p)
            {
                bound(&body[p + 1..c], js, &mut locals);
            }
        }
    }
    let mut out: Vec<String> = vec![format!("({nparams})")];
    for k in 0..body.len() {
        let x = body[k];
        let prev = if k > 0 { body[k - 1] } else { "" };
        let next = body.get(k + 1).copied().unwrap_or("");
        if x == ";" || (x == "," && matches!(next, ")" | "]" | "}")) {
            continue;
        }
        if erase && (x.starts_with('"') || x.starts_with('\'') || x.starts_with('`')) {
            out.push("\"\"".into());
            continue;
        }
        if erase && x.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            out.push("0".into());
            continue;
        }
        let key = next == ":" && matches!(prev, "{" | ",") && js;
        if prev != "."
            && !key
            && let Some(p) = locals.iter().position(|l| l == x)
        {
            out.push(format!("${p}"));
            continue;
        }
        out.push(x.to_string());
    }
    Some(out)
}

#[cfg(test)]
mod tests;
