//! Contract expressions written as Rust, for the generated checks and stand-ins. The code runs in a
//! module at the root of the node's crate, in a copy of the project where every item is
//! `pub(crate)`, so private nodes can be called.

use std::collections::BTreeMap;

use anyhow::{Result, anyhow, bail};
use nodewise_contract::{BinOp, Expr, same_name};

use crate::config::Rules;
use crate::db::{Db, Kind, Node};

/// What the generated code knows: the database, the crate it is in, the contract's own node, the
/// variables of a rule and their Rust types.
pub struct Gen<'a> {
    pub db: &'a Db,
    pub rules: &'a Rules,
    pub krate: String,
    pub owner: Option<String>,
    pub vars: BTreeMap<String, String>,
    /// The types the contract's node is about: its owner, the types in its signature, those it
    /// uses and the owners of the methods it calls. A name several types have (`new`) is the one
    /// of these when only one of them has it.
    pub near: Vec<String>,
    /// The contract's own node and its file: a bare name is that node, else one of its module,
    /// before any other of the crate (as Rust's own scope would have it).
    pub home: (String, String),
}

/// `Result<f64, Error>` -> (`Result`, [`f64`, `Error`]).
pub fn head_args(t: &str) -> (String, Vec<String>) {
    let t = strip_ref(t);
    let Some(open) = t.find('<') else { return (t.to_string(), vec![]) };
    if !t.ends_with('>') {
        return (t.to_string(), vec![]);
    }
    let head = t[..open].trim().rsplit("::").next().unwrap().to_string();
    (head, split_top(&t[open + 1..t.len() - 1]))
}

/// Splits at commas outside brackets.
pub fn split_top(s: &str) -> Vec<String> {
    let mut out = vec![];
    let mut depth = 0i32;
    let mut cur = String::new();
    for c in s.chars() {
        match c {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_string());
                }
                cur.clear();
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// `&'a mut T` -> `T`.
pub fn strip_ref(t: &str) -> &str {
    let mut t = t.trim();
    loop {
        if let Some(r) = t.strip_prefix('&') {
            t = r.trim_start();
            if t.starts_with('\'') {
                t = t.split_once(char::is_whitespace).map(|x| x.1).unwrap_or("").trim_start();
            }
            if let Some(r) = t.strip_prefix("mut ") {
                t = r.trim_start();
            }
            continue;
        }
        return t;
    }
}

const INTS: &[&str] =
    &["i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize"];

pub fn is_int(t: &str) -> bool {
    INTS.contains(&strip_ref(t))
}
pub fn is_float(t: &str) -> bool {
    matches!(strip_ref(t), "f64" | "f32")
}
fn is_str(t: &str) -> bool {
    matches!(strip_ref(t), "str") && t.trim().starts_with('&')
}

/// A Rust string literal.
pub fn str_lit(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn num_lit(n: f64, want: Option<&str>) -> String {
    match want.map(strip_ref) {
        Some(t) if INTS.contains(&t) => format!("{}{t}", n as i64),
        Some("f32") if !n.is_finite() => num_lit(n, None).replace("f64", "f32"),
        Some("f32") => format!("{n:?}f32"),
        _ if n.is_nan() => "f64::NAN".into(),
        _ if n.is_infinite() => (if n > 0.0 { "f64::INFINITY" } else { "f64::NEG_INFINITY" }).into(),
        _ => format!("{n:?}f64"),
    }
}

/// A Rust enum's variant or a struct's field, read from a type node's members.
pub struct Member {
    pub name: String,
    /// Tuple payload types, or struct fields (name, type).
    pub tuple: Vec<String>,
    pub fields: Vec<(String, String)>,
}

pub fn members(n: &Node) -> Vec<Member> {
    n.members
        .iter()
        .map(|(name, t)| {
            let t = t.trim();
            let mut m = Member { name: name.clone(), tuple: vec![], fields: vec![] };
            if let Some(inner) = t.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
                m.tuple = split_top(inner);
            } else if let Some(inner) = t.strip_prefix('{').and_then(|x| x.strip_suffix('}')) {
                m.fields = split_top(inner)
                    .into_iter()
                    .filter_map(|f| {
                        f.split_once(':').map(|(a, b)| (a.trim().to_string(), b.trim().to_string()))
                    })
                    .collect();
            }
            m
        })
        .collect()
}

impl<'a> Gen<'a> {
    pub fn new(db: &'a Db, rules: &'a Rules, node: &Node) -> Gen<'a> {
        let owner = match node.kind {
            Kind::Method | Kind::Constant => node.owner.clone(),
            Kind::Type => Some(node.name.clone()),
            _ => None,
        };
        let mut near: Vec<String> = owner.iter().cloned().collect();
        let words = |t: &str| -> Vec<String> {
            t.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .filter(|w| w.starts_with(char::is_uppercase))
                .map(String::from)
                .collect()
        };
        for p in &node.params {
            near.extend(words(&p.ty));
        }
        if let Some(r) = &node.returns {
            near.extend(words(r));
        }
        for l in db.callees(&node.id) {
            if let Some(t) = db.node(&l.to) {
                match t.kind {
                    Kind::Type => near.push(t.name.clone()),
                    _ => near.extend(t.owner.clone()),
                }
            }
        }
        near.dedup();
        Gen {
            db,
            rules,
            krate: node.krate.clone(),
            owner,
            vars: BTreeMap::new(),
            near,
            home: (node.id.clone(), node.file.clone()),
        }
    }

    /// The Rust path of a node, from the root of `self.krate`.
    pub fn path(&self, n: &Node) -> String {
        let (base, last) = match n.kind {
            Kind::Method | Kind::Constant if n.owner.is_some() => {
                let owner = n.owner.as_deref().unwrap();
                let (_, m) = n.name.split_once('.').unwrap_or(("", &n.name));
                let t = self.type_node(owner, Some(&n.krate));
                let tp = t.map(|t| self.path(t)).unwrap_or_else(|| owner.to_string());
                return format!("{tp}::{m}");
            }
            _ => (n.module.clone(), n.name.clone()),
        };
        if n.krate == self.krate {
            if base.is_empty() { format!("crate::{last}") } else { format!("crate::{base}::{last}") }
        } else if !base.is_empty() && self.public_module(n) {
            format!("{}::{base}::{last}", n.krate)
        } else {
            // A private module: the crate re-exports the item at its root, or nothing reaches it.
            format!("{}::{last}", n.krate)
        }
    }

    /// Whether every module on the way to `n` is declared `pub mod` (another crate reaches it by
    /// its full path).
    fn public_module(&self, n: &Node) -> bool {
        let Some(at) =
            n.file.find("/src/").map(|i| i + 5).or_else(|| n.file.starts_with("src/").then_some(4))
        else {
            return false;
        };
        let src = std::path::Path::new(&self.db.root).join(&n.file[..at]);
        let mut parent = ["lib.rs", "main.rs"].iter().map(|f| src.join(f)).find(|p| p.is_file());
        let mut dir = src.clone();
        for m in n.module.split("::") {
            let Some(file) = parent else { return false };
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            if !text.lines().any(|l| {
                l.trim() == format!("pub mod {m};") || l.trim().starts_with(&format!("pub mod {m} "))
            }) {
                return false;
            }
            parent =
                [dir.join(format!("{m}.rs")), dir.join(m).join("mod.rs")].into_iter().find(|p| p.is_file());
            dir = dir.join(m);
        }
        true
    }

    pub fn type_node(&self, name: &str, krate: Option<&str>) -> Option<&'a Node> {
        // `crate::modes::Modes` is `Modes`.
        let head = head_args(name).0;
        let name = head.rsplit("::").next().unwrap_or(&head).to_string();
        let all: Vec<&Node> =
            self.db.nodes.iter().filter(|n| n.kind == Kind::Type && n.name == name).collect();
        let k = krate.unwrap_or(&self.krate);
        all.iter().find(|n| n.krate == k).or_else(|| all.first()).copied()
    }

    /// A node called by name: an exact name first (in this crate first), then a method of the
    /// contract's own type, then the only method with that name.
    pub fn resolve_call(&self, name: &str) -> Option<&'a Node> {
        let callable =
            |n: &&Node| matches!(n.kind, Kind::Function | Kind::Method | Kind::Constant | Kind::Component);
        // A path: `look::error`, `calc_app::parts::display`, `parser::Expr.eval`; its last part
        // may be a method written `Type::method`.
        if name.contains("::") {
            let dotted = match name.rsplit_once("::") {
                Some((head, last))
                    if head.rsplit("::").next().is_some_and(|t| t.starts_with(char::is_uppercase)) =>
                {
                    format!("{}.{last}", head)
                }
                _ => name.to_string(),
            };
            let ends = |n: &&Node, p: &str| n.id == p || n.id.ends_with(&format!("::{p}"));
            let hits: Vec<&Node> =
                self.db.nodes.iter().filter(callable).filter(|n| ends(n, name) || ends(n, &dotted)).collect();
            return hits.iter().find(|n| n.krate == self.krate).or(hits.first()).copied();
        }
        let exact: Vec<&Node> = self.db.nodes.iter().filter(callable).filter(|n| n.name == name).collect();
        let mine = exact
            .iter()
            .find(|n| n.id == self.home.0)
            .or_else(|| exact.iter().find(|n| n.file == self.home.1));
        if let Some(n) = mine.or_else(|| exact.iter().find(|n| n.krate == self.krate)).or(exact.first()) {
            return Some(n);
        }
        if let Some(o) = &self.owner {
            let full = format!("{o}.{name}");
            if let Some(n) = self.db.nodes.iter().filter(callable).find(|n| n.name == full) {
                return Some(n);
            }
        }
        let suffix = format!(".{name}");
        let ms: Vec<&Node> =
            self.db.nodes.iter().filter(callable).filter(|n| n.name.ends_with(&suffix)).collect();
        if let Some(n) = ms
            .iter()
            .find(|n| n.krate == self.krate)
            .or(ms.first())
            .copied()
            .filter(|_| ms.len() == 1 || ms.iter().filter(|n| n.krate == self.krate).count() == 1)
        {
            return Some(n);
        }
        // Several types have it: the one of the types this contract is about, when only one is.
        let near: Vec<&&Node> =
            ms.iter().filter(|n| n.owner.as_ref().is_some_and(|o| self.near.contains(o))).collect();
        (near.len() == 1).then(|| *near[0])
    }

    /// Whether `name` is a node seen from here: a function with exactly that name, or a method of
    /// the contract's own type. A method of another type found by its last part (`Token.text`,
    /// `Parser.unexpected`) is not: it hides neither a built-in (`text`, `abs`, `len`) nor a
    /// variant of the contract's own type (`unexpected("/", 4)` in a contract of `Error`).
    pub fn named_here(&self, name: &str) -> bool {
        let callable =
            |n: &&Node| matches!(n.kind, Kind::Function | Kind::Method | Kind::Constant | Kind::Component);
        if name.contains("::") {
            return self.resolve_call(name).is_some();
        }
        let own = self.owner.as_ref().map(|o| format!("{o}.{name}"));
        self.db.nodes.iter().filter(callable).any(|n| n.name == name || Some(&n.name) == own.as_ref())
    }

    /// A Rust type written with full paths, so generated code can name it: `Token` ->
    /// `crate::token::Token`, `Vec<Token>` -> `Vec<crate::token::Token>`.
    pub fn qualify(&self, ty: &str) -> String {
        let mut out = String::new();
        let mut word = String::new();
        let flush = |word: &mut String, out: &mut String, prev: Option<char>| {
            if !word.is_empty() {
                let t = (prev != Some(':'))
                    .then(|| self.type_node(word, None))
                    .flatten()
                    .filter(|t| t.name == *word);
                out.push_str(&t.map(|t| self.path(t)).unwrap_or_else(|| word.clone()));
                word.clear();
            }
        };
        let mut prev = None;
        for c in ty.chars() {
            if c.is_alphanumeric() || c == '_' {
                if word.is_empty() {
                    prev = out.chars().last();
                }
                word.push(c);
            } else {
                flush(&mut word, &mut out, prev);
                out.push(c);
            }
        }
        flush(&mut word, &mut out, prev);
        out
    }

    fn method_of(&self, ty: Option<&str>, name: &str) -> Option<&'a Node> {
        if let Some(t) = ty {
            let mut t = t.to_string();
            loop {
                let (h, a) = head_args(&t);
                if matches!(h.as_str(), "Result" | "Option" | "Box") && !a.is_empty() {
                    t = a[0].clone();
                    continue;
                }
                let full = format!("{h}.{name}");
                if let Some(n) = self.db.nodes.iter().find(|n| n.kind == Kind::Method && n.name == full) {
                    return Some(n);
                }
                // Through a trait the type implements: the trait's method (its default runs).
                let traits: Vec<String> = self
                    .db
                    .nodes
                    .iter()
                    .filter(|x| x.owner.as_deref() == Some(h.as_str()))
                    .filter_map(|x| x.trait_impl.as_deref().map(crate::rust::base_type))
                    .collect();
                if let Some(n) = self.db.nodes.iter().find(|n| {
                    n.kind == Kind::Method && traits.iter().any(|tr| n.name == format!("{tr}.{name}"))
                }) {
                    return Some(n);
                }
                break;
            }
        }
        let suffix = format!(".{name}");
        let ms: Vec<&Node> =
            self.db.nodes.iter().filter(|n| n.kind == Kind::Method && n.name.ends_with(&suffix)).collect();
        if ms.len() == 1 { Some(ms[0]) } else { None }
    }

    /// The return type of a node, `Self` replaced by its owner.
    fn returns(&self, n: &Node) -> Option<String> {
        let r = n.returns.clone()?;
        Some(match &n.owner {
            Some(o) if n.kind == Kind::Method => replace_word(&r, "Self", o),
            _ => r,
        })
    }

    /// The expression as Rust code, and its Rust type when known. `want` is the type the place
    /// expects; the code is made to fit it (`&`, `Box::new`, `Some`, `.unwrap()` of a `Result`).
    pub fn expr(&self, e: &Expr, want: Option<&str>) -> Result<(String, Option<String>)> {
        let want = want.map(|w| self.expand_aliases(w, 0));
        let want = want.as_deref();
        let (code, ty) = self.expr_raw(e, want)?;
        Ok(self.coerce(code, ty, want, e))
    }

    /// `ty` with the project's type aliases written out (`Vec<Spanned>` as `Vec<(Token, usize)>`), so
    /// the values in it are known by their real types. Aliases with parameters stay.
    pub fn expand_aliases(&self, ty: &str, depth: usize) -> String {
        if depth > 8 {
            return ty.to_string();
        }
        let mut out = String::new();
        let mut word = String::new();
        let flush = |out: &mut String, word: &mut String| {
            if word.is_empty() {
                return;
            }
            let alias = if word.starts_with(char::is_uppercase) {
                self.type_node(word, None)
                    .filter(|t| {
                        t.owner.as_deref() == Some("alias") && !t.signature.contains(&format!("{word}<"))
                    })
                    .and_then(|t| t.members.iter().find(|(k, _)| k == "=").map(|(_, v)| v.clone()))
            } else {
                None
            };
            match alias {
                Some(rhs) => {
                    // A path before it (`crate::token::Spanned`) goes with it.
                    while out.ends_with("::") {
                        out.truncate(out.len() - 2);
                        while out.ends_with(|c: char| c.is_alphanumeric() || c == '_') {
                            out.pop();
                        }
                    }
                    out.push_str(&self.expand_aliases(&rhs, depth + 1));
                }
                None => out.push_str(word),
            }
            word.clear();
        };
        for ch in ty.chars() {
            if ch.is_alphanumeric() || ch == '_' {
                word.push(ch);
            } else {
                flush(&mut out, &mut word);
                out.push(ch);
            }
        }
        flush(&mut out, &mut word);
        out
    }

    fn coerce(
        &self,
        code: String,
        ty: Option<String>,
        want: Option<&str>,
        e: &Expr,
    ) -> (String, Option<String>) {
        let Some(w) = want else { return (code, ty) };
        let Some(t) = ty.clone() else { return (code, ty) };
        let (wh, wa) = head_args(w);
        let (th, ta) = head_args(&t);
        // A Result where a plain value goes: unwrap it.
        if th == "Result" && wh != "Result" && !ta.is_empty() {
            return self.coerce(format!("({code}).unwrap()"), Some(ta[0].clone()), want, e);
        }
        if let Some(m) = self.rules.rust.makers.get(&wh).filter(|_| th != wh && wa.len() == 1) {
            let (c, _) = self.coerce(code, ty, Some(&wa[0]), e);
            return (m.replace("{}", &c), Some(w.to_string()));
        }
        if wh == "Box" && th != "Box" && !wa.is_empty() {
            let (c, _) = self.coerce(code, ty, Some(&wa[0]), e);
            return (format!("Box::new({c})"), Some(w.to_string()));
        }
        if wh == "Option" && th != "Option" && !wa.is_empty() {
            let (c, _) = self.coerce(code, ty, Some(&wa[0]), e);
            return (format!("Some({c})"), Some(w.to_string()));
        }
        let literal_str = matches!(e, Expr::Text { .. });
        if w.trim().starts_with('&') && !t.trim().starts_with('&') && !literal_str {
            let mutable = w.contains("&mut ");
            return (format!("&{}({code})", if mutable { "mut " } else { "" }), Some(w.to_string()));
        }
        if is_float(w) && is_int(&t)
            || is_int(w) && (is_float(&t) || is_int(&t)) && strip_ref(w) != strip_ref(&t)
        {
            return (format!("(({code}) as {})", strip_ref(w)), Some(strip_ref(w).to_string()));
        }
        if strip_ref(w) == "String" && is_str(&t) {
            return (format!("String::from({code})"), Some("String".into()));
        }
        (code, ty)
    }

    fn expr_raw(&self, e: &Expr, want: Option<&str>) -> Result<(String, Option<String>)> {
        Ok(match e {
            Expr::Number { value } => {
                let w = want.filter(|w| is_int(w) || is_float(w));
                (num_lit(*value, w), Some(w.map(|w| strip_ref(w).to_string()).unwrap_or("f64".into())))
            }
            Expr::Text { value } => match want.map(strip_ref) {
                Some("char") if value.chars().count() == 1 => {
                    (format!("{:?}", value.chars().next().unwrap()), Some("char".into()))
                }
                Some("String") => (format!("String::from({})", str_lit(value)), Some("String".into())),
                _ => (str_lit(value), Some("&str".into())),
            },
            Expr::Bool { value } => (value.to_string(), Some("bool".into())),
            Expr::None => {
                // Through a wrapper a maker builds (`Signal<Option<T>>`) or a Box: the Option in it.
                let mut w = want.map(|w| strip_ref(w).to_string());
                while let Some((h, args)) = w.as_deref().map(head_args) {
                    if (h == "Box" || self.rules.rust.makers.contains_key(&h)) && args.len() == 1 {
                        w = Some(args[0].clone());
                    } else {
                        break;
                    }
                }
                match w.as_deref().map(|w| head_args(w).0) {
                    Some(h) if h == "Option" => ("None".into(), w),
                    _ => ("()".into(), Some("()".into())),
                }
            }
            // `[a, b]` where a tuple goes (`(Token, usize)`): the tuple.
            Expr::List { items }
                if want.map(strip_ref).is_some_and(|w| {
                    w.trim_start().starts_with('(')
                        && split_top(&w.trim()[1..w.trim().len() - 1]).len() == items.len()
                }) =>
            {
                return self.expr_raw(&Expr::Tuple { items: items.clone() }, want);
            }
            Expr::List { items } => {
                let (wh, wa) = want.map(head_args).unwrap_or_default();
                let item_t = if wh == "Vec" { wa.first().cloned() } else { want.and_then(slice_item) };
                let codes = items
                    .iter()
                    .map(|i| self.expr(i, item_t.as_deref()).map(|x| x.0))
                    .collect::<Result<Vec<_>>>()?;
                if want.is_some_and(|w| w.trim().starts_with('&')) {
                    (format!("&[{}]", codes.join(", ")), want.map(String::from))
                } else if want.is_some_and(|w| w.trim().starts_with('[')) {
                    // A fixed-size array (`[f64; 4]`): an array, not a Vec.
                    (format!("[{}]", codes.join(", ")), want.map(String::from))
                } else {
                    (
                        format!("vec![{}]", codes.join(", ")),
                        Some(format!("Vec<{}>", item_t.unwrap_or("_".into()))),
                    )
                }
            }
            Expr::Tuple { items } => {
                let parts: Vec<String> = match want
                    .map(strip_ref)
                    .and_then(|w| w.strip_prefix('('))
                    .and_then(|w| w.strip_suffix(')'))
                {
                    Some(inner) => split_top(inner),
                    None => vec![],
                };
                let mut codes = vec![];
                let mut types = vec![];
                for (i, item) in items.iter().enumerate() {
                    let (c, t) = self.expr(item, parts.get(i).map(String::as_str))?;
                    codes.push(c);
                    types.push(t.unwrap_or("_".into()));
                }
                let one = if codes.len() == 1 { "," } else { "" };
                (format!("({}{one})", codes.join(", ")), Some(format!("({}{one})", types.join(", "))))
            }
            Expr::Record { fields } => {
                let w = want.ok_or_else(|| anyhow!("a record `{e}` needs a place whose type is known"))?;
                let t =
                    self.type_node(w, None).ok_or_else(|| anyhow!("no type `{w}` for the record `{e}`"))?;
                let ms = members(t);
                let mut parts = vec![];
                for m in &ms {
                    let (_, v) = fields.iter().find(|(k, _)| same_name(k, &m.name)).ok_or_else(|| {
                        anyhow!("the record `{e}` has no field `{}` (all of {} are needed)", m.name, t.name)
                    })?;
                    let ft = t.members.iter().find(|x| x.0 == m.name).map(|x| x.1.clone());
                    parts.push(format!("{}: {}", m.name, self.expr(v, ft.as_deref())?.0));
                }
                (format!("{} {{ {} }}", self.path(t), parts.join(", ")), Some(t.name.clone()))
            }
            Expr::Name { name } => {
                if let Some(vt) = self.vars.get(name) {
                    return Ok(self.var(name, vt, want));
                }
                if let Some(n) = self.resolve_call(name).filter(|n| n.kind == Kind::Constant) {
                    return Ok((self.path(n), n.returns.clone()));
                }
                self.variant(name, &[], want, e)?
            }
            Expr::Call { name, args } if name == "error" && !args.is_empty() => {
                let inner = args.first().ok_or_else(|| anyhow!("`error()` names a kind: `error(empty)`"))?;
                let (err_t, wrap) = match want.map(head_args) {
                    Some((h, a)) if h == "Result" && a.len() == 2 => (Some(a[1].clone()), true),
                    Some((h, _)) if self.type_node(&h, None).is_some() => (Some(h), false),
                    _ => (self.type_node("Error", None).map(|t| t.name.clone()), true),
                };
                let (c, _) = match inner {
                    Expr::Name { name } => self.variant(name, &[], err_t.as_deref(), e)?,
                    Expr::Call { name, args } => self.variant(name, args, err_t.as_deref(), e)?,
                    _ => bail!("`error(...)` names a kind: `error(empty)` or `error(unknown_name(\"x\"))`"),
                };
                match (wrap, want) {
                    (true, Some(w)) => (format!("Err({c})"), Some(w.to_string())),
                    // No place says the Result's other side (a rule's right side): any will do,
                    // the error is what is compared.
                    (true, None) => {
                        let et = err_t.as_deref().map(|t| self.qualify(t)).unwrap_or("_".into());
                        (
                            format!("Err::<(), {et}>({c})"),
                            Some(format!("Result<(), {}>", err_t.unwrap_or_default())),
                        )
                    }
                    (false, _) => (c, err_t),
                }
            }
            Expr::Call { name, args } if name == "text" && args.len() == 1 && !self.named_here("text") => {
                let (c, _) = self.expr(&args[0], None)?;
                (format!("format!(\"{{}}\", {c})"), Some("String".into()))
            }
            Expr::Call { name, args }
                if (name == "abs" || name == "len") && args.len() == 1 && !self.named_here(name) =>
            {
                let (c, t) = self.expr(&args[0], if name == "abs" { Some("f64") } else { None })?;
                if name == "abs" {
                    (format!("({c}).abs()"), t)
                } else {
                    (format!("({c}).len()"), Some("usize".into()))
                }
            }
            Expr::Call { name, args } => {
                // A variant of the expected type goes before a node of the same name.
                if let Some(w) = want {
                    // Through `Box<T>` and `Option<T>`: a payload `Box<Expr>` takes a variant of `Expr`.
                    let inner = self.through_wrappers(strip_ref(w));
                    if let Some(t) = self.type_node(&inner, None) {
                        if t.members.iter().any(|(m, _)| same_name(m, name)) {
                            return self.variant(name, args, want, e);
                        }
                    }
                }
                if !self.named_here(name) {
                    if let Some(t) = self.owner.as_deref().and_then(|o| self.type_node(o, None)) {
                        if t.members.iter().any(|(m, _)| same_name(m, name)) {
                            return self.variant(name, args, want, e);
                        }
                    }
                }
                if self.resolve_call(name).is_none() {
                    let suffix = format!(".{name}");
                    let ms: Vec<&Node> = self
                        .db
                        .nodes
                        .iter()
                        .filter(|n| n.kind == Kind::Method && n.name.ends_with(&suffix))
                        .collect();
                    // The one of the expected type.
                    let wanted = want.map(|w| self.through_wrappers(strip_ref(w)));
                    if let Some(n) = ms.iter().find(|n| {
                        wanted
                            .as_deref()
                            .is_some_and(|w| n.owner.as_deref() == Some(w.rsplit("::").next().unwrap_or(w)))
                    }) {
                        return self.call(n, None, args);
                    }
                    if ms.len() > 1 {
                        bail!(
                            "`{name}` is a function of several types; write it with its type: {}",
                            ms.iter()
                                .map(|n| format!("{}({})", n.name, if args.is_empty() { "" } else { "..." }))
                                .collect::<Vec<_>>()
                                .join(" or ")
                        );
                    }
                }
                match self.resolve_call(name) {
                    Some(n) => self.call(n, None, args)?,
                    None => self.variant(name, args, want, e).map_err(|err| {
                        anyhow!("`{name}` is neither a node nor a variant of the expected type ({err})")
                    })?,
                }
            }
            Expr::Method { target, name, args }
                if self
                    .type_named(target)
                    .is_some_and(|t| t.members.iter().any(|(m, _)| same_name(m, name))) =>
            {
                // `Expr.binary(add, ...)`: a variant written with its type.
                let t = self.type_named(target).unwrap();
                self.variant(name, args, Some(&t.name), e)?
            }
            Expr::Method { target, name, args } if self.type_named(target).is_some() => {
                // `Converter.new()`: a function of the type, written with its type.
                let t = self.type_named(target).unwrap();
                let full = format!("{}.{name}", t.name);
                let n = self
                    .db
                    .nodes
                    .iter()
                    .find(|n| n.kind == Kind::Method && n.name == full && n.krate == t.krate)
                    .or_else(|| self.db.nodes.iter().find(|n| n.kind == Kind::Method && n.name == full))
                    .ok_or_else(|| {
                        anyhow!(
                            "{} has no variant and no function `{name}`; its functions: {}",
                            t.name,
                            self.db
                                .nodes
                                .iter()
                                .filter(|n| n.owner.as_deref() == Some(&t.name) && n.kind == Kind::Method)
                                .map(|n| format!("{}()", n.name))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })?;
                self.call(n, None, args)?
            }
            Expr::Method { target, name, args } => {
                let (tc, tt) = self.receiver(target, name)?;
                let n = self.method_of(tt.as_deref(), name).ok_or_else(|| {
                    anyhow!("no method `{name}` for `{target}` (type {})", tt.as_deref().unwrap_or("unknown"))
                })?;
                self.call(n, Some((tc, tt)), args)?
            }
            Expr::Pipe { target, name, args } => {
                let (tc, tt) = self.receiver(target, name)?;
                let n = self.method_of(tt.as_deref(), name).or_else(|| self.resolve_call(name)).ok_or_else(
                    || {
                        anyhow!(
                            "no node `{name}` for `{target} |> {name}` (type {})",
                            tt.as_deref().unwrap_or("unknown")
                        )
                    },
                )?;
                let unit = self.returns(n).is_none_or(|r| r.trim() == "()");
                // A free function: the value is its first argument (`x |> f(a)` is `f(x, a)`).
                if n.owner.is_none() || !n.params.first().is_some_and(|p| p.name == "self") {
                    if unit {
                        // It returns nothing: the pipe gives the value, as the function left it.
                        let Some(first) = n.params.first() else {
                            bail!("`{target} |> {name}`: {name} takes no value")
                        };
                        let rest: Vec<&crate::db::Param> = n.params.iter().skip(1).collect();
                        if rest.len() != args.len() {
                            bail!(
                                "{name} takes {} value(s) after the piped one, the contract gives {}",
                                rest.len(),
                                args.len()
                            );
                        }
                        let (tc, tt) = self.expr(target, Some(strip_ref(&first.ty)))?;
                        let arg0 = if first.ty.trim_start().starts_with("&mut") {
                            "&mut __s".to_string()
                        } else if first.ty.trim_start().starts_with('&') {
                            "&__s".to_string()
                        } else {
                            "__s.clone()".to_string()
                        };
                        let mut codes = vec![arg0];
                        for (p, a) in rest.iter().zip(args) {
                            codes.push(self.expr(a, Some(&p.ty))?.0);
                        }
                        return Ok((
                            format!(
                                "{{ #[allow(unused_mut)] let mut __s = {tc}; {}({}); __s }}",
                                self.path(n),
                                codes.join(", ")
                            ),
                            tt.or_else(|| Some(strip_ref(&first.ty).to_string())),
                        ));
                    }
                    let all: Vec<Expr> =
                        std::iter::once(target.as_ref().clone()).chain(args.iter().cloned()).collect();
                    return self.call(n, None, &all);
                }
                if unit {
                    let (call, _) = self.call(n, Some(("__s".into(), tt.clone())), args)?;
                    (format!("{{ let mut __s = {tc}; {call}; __s }}"), tt)
                } else {
                    self.call(n, Some((tc, tt)), args)?
                }
            }
            Expr::Field { target, name } => {
                // `new().line` with several `new`s: the one whose type has the field.
                if let Expr::Call { name: f, args } = target.as_ref() {
                    if self.resolve_call(f).is_none() {
                        let suffix = format!(".{f}");
                        let with_field: Vec<&Node> = self
                            .db
                            .nodes
                            .iter()
                            .filter(|n| n.kind == Kind::Method && n.name.ends_with(&suffix))
                            .filter(|n| {
                                n.owner
                                    .as_deref()
                                    .and_then(|o| self.type_node(o, None))
                                    .is_some_and(|t| t.members.iter().any(|(m, _)| same_name(m, name)))
                            })
                            .collect();
                        if let [one] = with_field.as_slice() {
                            let typed = Expr::Method {
                                target: Box::new(Expr::Name { name: one.owner.clone().unwrap() }),
                                name: f.clone(),
                                args: args.clone(),
                            };
                            return self
                                .expr(&Expr::Field { target: Box::new(typed), name: name.clone() }, want);
                        }
                    }
                }
                let (tc, tt) = self.expr(target, None)?;
                let t = tt.as_deref().and_then(|t| self.type_node(t, None));
                let ft = t.and_then(|t| t.members.iter().find(|m| same_name(&m.0, name)).cloned());
                let fname = ft.as_ref().map(|f| f.0.clone()).unwrap_or(name.clone());
                let mut code = format!("({tc}).{fname}");
                let mut ty = ft.map(|f| f.1);
                if let Some(t) = ty.clone() {
                    let (h, a) = head_args(&t);
                    if let Some(r) = self.rules.rust.readers.get(&h) {
                        code = r.replace("{}", &code);
                        ty = a.first().cloned();
                    }
                }
                (code, ty)
            }
            Expr::Neg { of } => {
                let (c, t) = self.expr(of, Some("f64"))?;
                (format!("(-{c})"), t)
            }
            Expr::Binary { op, left, right } => {
                let w = want.filter(|w| is_float(w) || is_int(w)).unwrap_or("f64");
                let (l, lt) = self.expr(left, Some(w))?;
                let (r, _) = self.expr(right, Some(w))?;
                let o = match op {
                    BinOp::Add => "+",
                    BinOp::Sub => "-",
                    BinOp::Mul => "*",
                    BinOp::Div => "/",
                };
                if *op == BinOp::Add && lt.as_deref().is_some_and(|t| strip_ref(t) == "str" || t == "String")
                {
                    (format!("format!(\"{{}}{{}}\", {l}, {r})"), Some("String".into()))
                } else {
                    (format!("({l} {o} {r})"), lt)
                }
            }
        })
    }

    /// The type inside `Box`, `Option` and the wrappers the rules file names (`Signal<Mode>` -> `Mode`).
    fn through_wrappers(&self, w: &str) -> String {
        let mut t = strip_ref(w).to_string();
        loop {
            let (h, a) = head_args(&t);
            let wrapper = matches!(h.as_str(), "Box" | "Option")
                || self.rules.rust.makers.contains_key(&h)
                || self.rules.rust.readers.contains_key(&h);
            if wrapper && a.len() == 1 {
                t = a[0].clone();
            } else {
                return t;
            }
        }
    }

    /// A type written by name in a contract (`Expr` in `Expr.binary(...)`), when no variable has it.
    fn type_named(&self, e: &Expr) -> Option<&'a Node> {
        match e {
            Expr::Name { name } if !self.vars.contains_key(name) && name.starts_with(char::is_uppercase) => {
                self.type_node(name, None).filter(|t| t.name == *name)
            }
            _ => None,
        }
    }

    /// The receiver of `x.m(...)` or `x |> m`. A value that says nothing of its type (a record,
    /// a variant) takes the type of the method `m`, when one type has a method by that name.
    fn receiver(&self, target: &Expr, method: &str) -> Result<(String, Option<String>)> {
        let typeless =
            match target {
                Expr::Record { .. } | Expr::Tuple { .. } => true,
                Expr::Name { name } => !self.vars.contains_key(name) && self.resolve_call(name).is_none(),
                Expr::Call { name, .. } => {
                    name != "error"
                        && self.db.nodes.iter().any(|n| {
                            n.kind == Kind::Type && n.members.iter().any(|(m, _)| same_name(m, name))
                        })
                }
                _ => false,
            };
        if let Expr::Call { name, args } = target {
            if self.resolve_call(name).is_none() {
                let suffix = format!(".{name}");
                let next = format!(".{method}");
                let fits: Vec<&Node> = self
                    .db
                    .nodes
                    .iter()
                    .filter(|n| n.kind == Kind::Method && n.name.ends_with(&suffix))
                    .filter(|n| {
                        n.owner.as_deref().is_some_and(|o| {
                            self.db
                                .nodes
                                .iter()
                                .any(|m| m.kind == Kind::Method && m.name == format!("{o}{next}"))
                        })
                    })
                    .collect();
                if let [n] = fits.as_slice() {
                    return self.call(n, None, args);
                }
            }
        }
        if typeless {
            let suffix = format!(".{method}");
            let owners: Vec<&str> = self
                .db
                .nodes
                .iter()
                .filter(|n| n.kind == Kind::Method && n.name.ends_with(&suffix))
                .filter_map(|n| n.owner.as_deref())
                .collect();
            let fits = |o: &str| match (target, self.type_node(o, None)) {
                (Expr::Record { fields }, Some(t)) => {
                    fields.iter().all(|(k, _)| t.members.iter().any(|(m, _)| same_name(m, k)))
                }
                (Expr::Call { name, .. } | Expr::Name { name }, Some(t)) => {
                    t.members.iter().any(|(m, _)| same_name(m, name))
                }
                _ => true,
            };
            let cands: Vec<&str> = owners.into_iter().filter(|o| fits(o)).collect();
            if let [one] = cands.as_slice() {
                return self.expr(target, Some(one));
            }
            // The type of the method checked, also when it has the method through a trait it implements.
            let inherits = |o: &str| {
                self.db.nodes.iter().any(|x| {
                    x.owner.as_deref() == Some(o)
                        && x.trait_impl.as_deref().map(crate::rust::base_type).is_some_and(|tr| {
                            self.db
                                .nodes
                                .iter()
                                .any(|m| m.kind == Kind::Method && m.name == format!("{tr}{suffix}"))
                        })
                })
            };
            if let Some(own) = self.owner.as_deref().filter(|o| cands.contains(o) || inherits(o)) {
                return self.expr(target, Some(own));
            }
        }
        self.expr(target, None)
    }

    fn var(&self, name: &str, vt: &str, want: Option<&str>) -> (String, Option<String>) {
        match want {
            // A `&'static str` input given a generated text: the case's text lives for the run.
            Some(w) if is_str(w) && w.contains("'static") && vt == "String" => {
                (format!("&*Box::leak({name}.clone().into_boxed_str())"), Some(w.into()))
            }
            Some(w) if is_str(w) && vt == "String" => (format!("{name}.as_str()"), Some("&str".into())),
            Some(w) if strip_ref(w) == "String" && vt == "String" => {
                (format!("{name}.clone()"), Some("String".into()))
            }
            Some(w) if (is_int(w) || is_float(w)) && strip_ref(w) != vt && (is_int(vt) || is_float(vt)) => {
                (format!("({name} as {})", strip_ref(w)), Some(strip_ref(w).into()))
            }
            _ => (format!("{name}.clone()"), Some(vt.into())),
        }
    }

    /// An enum variant (or a struct variant) of the type `want`, or of the contract's own type, or
    /// of the only enum that has a variant with that name.
    fn variant(
        &self,
        name: &str,
        args: &[Expr],
        want: Option<&str>,
        e: &Expr,
    ) -> Result<(String, Option<String>)> {
        let mut cands: Vec<&Node> = vec![];
        if let Some(w) = want {
            let inner = self.through_wrappers(w);
            if let Some(t) = self.type_node(&inner, None) {
                cands.push(t);
            }
        }
        if cands.is_empty() {
            if let Some(o) = &self.owner {
                if let Some(t) = self.type_node(o, None) {
                    if t.members.iter().any(|(m, _)| same_name(m, name)) {
                        cands.push(t);
                    }
                }
            }
        }
        if cands.is_empty() {
            let all: Vec<&Node> = self
                .db
                .nodes
                .iter()
                .filter(|n| {
                    n.kind == Kind::Type
                        && n.owner.as_deref() == Some("enum")
                        && n.members.iter().any(|(m, _)| same_name(m, name))
                })
                .collect();
            if all.len() > 1 {
                bail!(
                    "`{name}` is a variant of several types ({}); the place it goes in does not say which",
                    all.iter().map(|n| n.name.as_str()).collect::<Vec<_>>().join(", ")
                );
            }
            cands = all;
        }
        let t = cands.first().ok_or_else(|| anyhow!("`{e}`: no type with a variant `{name}`"))?;
        let ms = members(t);
        let m = ms.iter().find(|m| same_name(&m.name, name)).ok_or_else(|| {
            anyhow!(
                "{} has no variant `{name}`; its variants: {}",
                t.name,
                ms.iter().map(|m| crate::value::snake(&m.name)).collect::<Vec<_>>().join(", ")
            )
        })?;
        let path = format!("{}::{}", self.path(t), m.name);
        let code = if !m.fields.is_empty() {
            if args.len() != m.fields.len() {
                bail!(
                    "`{e}`: {}::{} takes {} values ({})",
                    t.name,
                    m.name,
                    m.fields.len(),
                    m.fields.iter().map(|f| f.0.as_str()).collect::<Vec<_>>().join(", ")
                );
            }
            let parts = m
                .fields
                .iter()
                .zip(args)
                .map(|((k, ft), a)| Ok(format!("{k}: {}", self.expr(a, Some(ft))?.0)))
                .collect::<Result<Vec<_>>>()?;
            format!("{path} {{ {} }}", parts.join(", "))
        } else if !m.tuple.is_empty() {
            if args.len() != m.tuple.len() {
                bail!("`{e}`: {}::{} takes {} values", t.name, m.name, m.tuple.len());
            }
            let parts = m
                .tuple
                .iter()
                .zip(args)
                .map(|(ft, a)| Ok(self.expr(a, Some(ft))?.0))
                .collect::<Result<Vec<_>>>()?;
            format!("{path}({})", parts.join(", "))
        } else {
            if !args.is_empty() {
                bail!("`{e}`: {}::{} takes no values", t.name, m.name);
            }
            path
        };
        Ok((code, Some(t.name.clone())))
    }

    /// A call of a node; `recv` is the receiver of a method call written `x.f()` or `x |> f`.
    fn call(
        &self,
        n: &Node,
        recv: Option<(String, Option<String>)>,
        args: &[Expr],
    ) -> Result<(String, Option<String>)> {
        let ret = self.returns(n);
        if n.kind == Kind::Constant {
            return Ok((self.path(n), ret));
        }
        let has_self = n.params.first().is_some_and(|p| p.name == "self");
        let params: Vec<&crate::db::Param> = n.params.iter().skip(usize::from(has_self)).collect();
        let (recv, args) = match recv {
            Some(r) => (Some(r), args),
            None if has_self => {
                let Some((first, rest)) = args.split_first() else {
                    bail!(
                        "{} is a method: write `x.{}(...)` or give the value first",
                        n.name,
                        n.name.rsplit('.').next().unwrap()
                    )
                };
                (Some(self.expr(first, n.owner.as_deref())?), rest)
            }
            None => (None, args),
        };
        if args.len() != params.len() {
            bail!(
                "{} takes {} value{} ({}), the contract gives {}",
                n.name,
                params.len(),
                if params.len() == 1 { "" } else { "s" },
                params.iter().map(|p| format!("{}: {}", p.name, p.ty)).collect::<Vec<_>>().join(", "),
                args.len()
            );
        }
        let codes = params
            .iter()
            .zip(args)
            .map(|(p, a)| Ok(self.expr(a, Some(&p.ty))?.0))
            .collect::<Result<Vec<_>>>()?;
        let code = match recv {
            Some((rc, rt)) => {
                let rc = if rt.as_deref().is_some_and(|t| head_args(t).0 == "Result") {
                    format!("({rc}).unwrap()")
                } else {
                    rc
                };
                let m = n.name.rsplit('.').next().unwrap();
                format!("({rc}).{m}({})", codes.join(", "))
            }
            None => format!("{}({})", self.path(n), codes.join(", ")),
        };
        Ok((code, ret))
    }
}

// contract slice_item
//   example slice_item("&[[f64; 4]]") = "[f64; 4]"
//   example slice_item("[u8; 3]") = "u8"
//   example slice_item("&[String]") = "String"
fn slice_item(t: &str) -> Option<String> {
    let s = strip_ref(t);
    let inner = s.strip_prefix('[')?.strip_suffix(']')?;
    // `[T; N]`: the `;` outside any brackets of `T` (`[[f64; 4]; 2]` holds `[f64; 4]`).
    let mut depth = 0;
    let mut cut = inner.len();
    for (i, c) in inner.char_indices() {
        match c {
            '[' | '(' | '<' => depth += 1,
            ']' | ')' | '>' => depth -= 1,
            ';' if depth == 0 => {
                cut = i;
                break;
            }
            _ => {}
        }
    }
    Some(inner[..cut].trim().to_string())
}

pub fn replace_word(s: &str, word: &str, with: &str) -> String {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with(word)
            && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
            && s[i + word.len()..].chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
        {
            out.push_str(with);
            i += word.len();
        } else {
            let c = s[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}
