//! Stand-ins: a node with a contract and no body (its body is only `todo!()` or
//! `unimplemented!()`) is replaced, in the generated copies, by code that answers its examples
//! exactly and, for any other input, stops with a message naming the missing example.

use anyhow::Result;
use nodewise_contract::{Expr, parse_contract};

use crate::work::Edit;
use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Node};
use nodewise_core::rustgen::{Gen, replace_word};
use nodewise_core::value::{V, parse_debug};

pub const MARK: &str = "nodewise stand-in:";

/// Whether the node's body is missing (only `todo!()` or `unimplemented!()`).
pub fn has_no_body(src: &str, n: &Node) -> bool {
    if !matches!(n.kind, Kind::Function | Kind::Method | Kind::Component)
        || n.body.end_byte <= n.body.start_byte
    {
        return false;
    }
    let body = src[n.body.start_byte..n.body.end_byte].trim();
    let inner = body.strip_prefix('{').and_then(|b| b.strip_suffix('}')).unwrap_or(body).trim();
    let inner = inner.trim_end_matches(';').trim();
    // `todo!() as View`: the stand-in body of a function that returns `impl Trait`.
    let inner = match inner.split_once(") as ") {
        Some((head, ty)) if !ty.contains(['(', '{', ';']) => &inner[..head.len() + 1],
        _ => inner,
    };
    (inner.starts_with("todo!(") || inner.starts_with("unimplemented!("))
        && inner.ends_with(')')
        && !inner.contains(';')
}

/// The type a `todo!()` stands for in a function that returns `impl Trait` (which `todo!()` alone
/// cannot): for a component's return type, the type the project's registry says components return.
pub fn impl_type(project: &Project, ret: &str) -> Option<String> {
    let ret = ret.trim();
    if !ret.starts_with("impl ") {
        return None;
    }
    let norm = |t: &str| t.split_whitespace().collect::<String>();
    let reg = project.rules.ui.registry.as_ref()?;
    project
        .rules
        .ui
        .component_returns
        .iter()
        .any(|c| norm(c) == norm(ret))
        .then(|| reg.returns.clone())
        .filter(|r| !r.is_empty())
}

/// The nodes without a body, by id.
pub fn missing(project: &Project, db: &Db) -> Vec<String> {
    let mut out = vec![];
    for n in db.nodes.iter() {
        if let Ok(src) = std::fs::read_to_string(project.root.join(&n.file))
            && has_no_body(&src, n)
        {
            out.push(n.id.clone());
        }
    }
    out
}

/// The key of a call's arguments, as the stand-in computes it: each value through Debug when its
/// type has it, `_` when not (a `Formatter`), joined with `, `.
fn key_of(codes: &[String]) -> String {
    key_with(codes, None)
}

/// The same, with the first value (`self`) keyed by `self_key` when given: a state by the values
/// of its fields, not its Debug text (which shows signal ids that never match an example's).
fn key_with(codes: &[String], self_key: Option<&dyn Fn(&str) -> String>) -> String {
    if codes.is_empty() {
        return "String::new()".into();
    }
    let parts: Vec<String> = codes
        .iter()
        .enumerate()
        .map(|(i, c)| match (i, self_key) {
            (0, Some(k)) => k(c),
            _ => format!("(&__W({c})).__k()"),
        })
        .collect();
    format!("[{}].join(\", \")", parts.join(", "))
}

/// The body of a stand-in, as Rust.
pub fn body(db: &Db, project: &Project, n: &Node) -> String {
    let params: Vec<&nodewise_core::db::Param> = n.params.iter().collect();
    // Every value by reference: `self` too when the method takes it by value (`&self` is one already).
    let own_args: Vec<String> = params
        .iter()
        .map(|p| {
            if p.name == "self" && p.ty.trim_start().starts_with('&') {
                "self".to_string()
            } else if p.name == "self" {
                "&self".to_string()
            } else {
                format!("&{}", p.name)
            }
        })
        .collect();
    let ret = n.returns.clone().map(|r| match &n.owner {
        Some(o) => replace_word(&r, "Self", o),
        None => r,
    });
    let mut arms = vec![];
    // Examples it cannot answer (their value cannot be written as code): why, for its message.
    let mut unanswered: Vec<String> = vec![];
    // `self` of a type with fields: keyed by its fields' values, each read through `readers`.
    let owner_fields: Vec<(String, String)> =
        match (&n.owner, params.first().is_some_and(|p| p.name == "self")) {
            // A struct with named fields (an enum's members are its variants).
            (Some(o), true) => Gen::new(db, &project.rules, n)
                .type_node(o, None)
                .filter(|t| {
                    t.signature.contains("struct ")
                        && t.members
                            .iter()
                            .all(|(m, ty)| !ty.is_empty() && !m.chars().all(|c| c.is_ascii_digit()))
                })
                .map(|t| t.members.clone())
                .unwrap_or_default(),
            _ => vec![],
        };
    // A field read for the key: through its reader (`Signal` -> `.get()`); a state nested in the
    // state (a struct with named fields and no reader) through its own fields, a few levels down.
    let types = Gen::new(db, &project.rules, n);
    fn reads(types: &Gen, project: &Project, field: String, ty: &str, depth: usize, out: &mut Vec<String>) {
        let head = nodewise_core::rustgen::head_args(ty).0;
        let head = head.rsplit("::").next().unwrap_or(&head).to_string();
        if let Some(r) = project.rules.rust.readers.get(&head) {
            out.push(r.replacen("{}", &field, 1));
            return;
        }
        let nested = types.type_node(&head, None).filter(|t| {
            depth < 4
                && t.signature.contains("struct ")
                && !t.members.is_empty()
                && t.members.iter().all(|(m, ty)| !ty.is_empty() && !m.chars().all(|c| c.is_ascii_digit()))
        });
        match nested {
            Some(t) => {
                for (m, mty) in &t.members {
                    reads(types, project, format!("{field}.{m}"), mty, depth + 1, out);
                }
            }
            None => out.push(field),
        }
    }
    let state_key = |code: &str| -> String {
        let mut all = vec![];
        for (m, ty) in &owner_fields {
            reads(&types, project, format!("(__st).{m}"), ty, 1, &mut all);
        }
        let reads: Vec<String> = all.iter().map(|r| format!("(&__W(&{r})).__k()")).collect();
        // The state is built once.
        format!("{{ let __st = {}; [{}].join(\"; \") }}", code, reads.join(", "))
    };
    let self_key: Option<&dyn Fn(&str) -> String> =
        if owner_fields.is_empty() { None } else { Some(&state_key) };
    if let Some(c) = n.contract.as_ref().and_then(|c| parse_contract(&c.text).ok()) {
        let g = Gen::new(db, &project.rules, n);
        let short = n.name.rsplit('.').next().unwrap_or(&n.name);
        let code_of = |p: &nodewise_core::db::Param, a: &Expr| -> Result<String> {
            let t = if p.name == "self" {
                n.owner.clone().unwrap_or_default()
            } else {
                nodewise_core::rustgen::strip_ref(&p.ty).to_string()
            };
            let t = if t == "str" { "&str".to_string() } else { t };
            Ok(format!("&{}", g.expr(a, Some(&t))?.0))
        };
        let arg_codes = |args: &[&Expr]| -> Result<Vec<String>> {
            params.iter().zip(args).map(|(p, a)| code_of(p, a)).collect()
        };
        let guard = |codes: &[String]| format!("    if __args == {} {{", key_with(codes, self_key));
        // An example whose arguments are built with this very method (`new() |> m |> m`): its key
        // calls the stand-in it is in. While a key is being built, such arms are passed over, so
        // the inner call answers from the others and nothing recurses.
        let guard_rec = |codes: &[String]| {
            format!(
                "    if !__NODEWISE_IN.with(|c| c.get()) && {{ __NODEWISE_IN.with(|c| c.set(true)); let __k = {}; __NODEWISE_IN.with(|c| c.set(false)); __args == __k }} {{",
                key_with(codes, self_key)
            )
        };
        // `Display::fmt`: its examples are `text(x) = "..."`; the stand-in writes that text.
        let formatter = params.iter().position(|p| p.ty.contains("Formatter"));
        if let (Some(fi), true) = (formatter, short == "fmt") {
            for ex in &c.examples {
                if let (Expr::Call { name, args }, Expr::Text { value }) = (&ex.call, &ex.expected)
                    && name == "text"
                    && args.len() == 1
                    && let Ok(sc) = code_of(params[0], &args[0])
                {
                    let mut codes = vec![sc];
                    codes.extend(params.iter().skip(1).map(|p| format!("&{}", p.name)));
                    let f = &params[fi].name;
                    arms.push(format!(
                        "{} return {f}.write_str({}); }}",
                        guard(&codes),
                        nodewise_core::rustgen::str_lit(value)
                    ));
                }
            }
        }
        // Examples through a field (`badge(metre).text = "m"`): when those of one call give every
        // field of the struct it returns, the stand-in builds that value.
        let ret_ty: Option<String> = ret.as_deref().map(|r| match nodewise_core::rustgen::head_args(r) {
            (h, a) if (h == "Option" || h == "Result") && !a.is_empty() => a[0].clone(),
            _ => r.to_string(),
        });
        if let Some(st) = ret_ty
            .as_deref()
            .and_then(|t| g.type_node(t, None))
            .filter(|t| !t.members.is_empty() && t.signature.contains("struct"))
        {
            let mut by_call: std::collections::BTreeMap<String, (Vec<&Expr>, Vec<(String, &Expr)>)> =
                Default::default();
            for ex in c.examples.iter().filter(|e| e.cmp == nodewise_contract::Cmp::Eq) {
                if let Expr::Field { target, name: field } = &ex.call {
                    let call = match target.as_ref() {
                        Expr::Call { name, args }
                            if (name == &n.name || name == short) && args.len() == params.len() =>
                        {
                            Some(args.iter().collect::<Vec<_>>())
                        }
                        Expr::Method { target: t, name, args }
                            if g_is_type(&g, t) && name == short && args.len() == params.len() =>
                        {
                            Some(args.iter().collect())
                        }
                        _ => None,
                    };
                    if let Some(args) = call {
                        let e = by_call.entry(format!("{:?}", args)).or_insert((args, vec![]));
                        e.1.push((field.clone(), &ex.expected));
                    }
                }
            }
            for (args, fields) in by_call.values() {
                let all = st
                    .members
                    .iter()
                    .all(|(m, _)| fields.iter().any(|(f, _)| nodewise_contract::same_name(f, m)));
                if !all {
                    continue;
                }
                let vals: Result<Vec<String>> = st
                    .members
                    .iter()
                    .map(|(m, ty)| {
                        let (_, e) = fields.iter().find(|(f, _)| nodewise_contract::same_name(f, m)).unwrap();
                        Ok(format!("{m}: {}", g.expr(e, Some(ty))?.0))
                    })
                    .collect();
                if let (Ok(codes), Ok(vals)) = (arg_codes(args), vals) {
                    let value = format!("{} {{ {} }}", g.path(st), vals.join(", "));
                    let value = match ret.as_deref().map(nodewise_core::rustgen::head_args) {
                        Some((h, _)) if h == "Option" => format!("Some({value})"),
                        Some((h, _)) if h == "Result" => format!("Ok({value})"),
                        _ => value,
                    };
                    arms.push(format!("{} return {value}; }}", guard(&codes)));
                }
            }
        }
        // A method that changes its state and returns nothing: examples `(<state> |> m(x)).f = v`
        // set the fields, when every example with the same arguments gives the same values.
        let returns_nothing = ret.as_deref().is_none_or(|r| r.trim() == "()");
        let owner_ty =
            n.owner.as_deref().and_then(|o| g.type_node(o, None)).filter(|t| !t.members.is_empty());
        if let (true, Some(st), Some(_)) =
            (returns_nothing, owner_ty, params.first().filter(|p| p.name == "self"))
        {
            // By arguments: (the arguments, [(the state it was called on, field, value)]).
            type Seen<'e> = (Vec<&'e Expr>, Vec<(&'e Expr, String, &'e Expr)>);
            let mut by_args: std::collections::BTreeMap<String, Seen> = Default::default();
            for ex in c.examples.iter().filter(|e| e.cmp == nodewise_contract::Cmp::Eq) {
                // `(<state> |> m(x)).a.b = v`: the path `a.b`, into a state nested in the state.
                let mut path = vec![];
                let mut at = &ex.call;
                while let Expr::Field { target, name } = at {
                    path.insert(0, name.clone());
                    at = target.as_ref();
                }
                if path.is_empty() {
                    continue;
                }
                if let Expr::Pipe { target: state, name, args } | Expr::Method { target: state, name, args } =
                    at
                    && name == short
                    && args.len() + 1 == params.len()
                {
                    let e = by_args.entry(format!("{:?}", args)).or_insert((args.iter().collect(), vec![]));
                    e.1.push((state.as_ref(), path.join("."), &ex.expected));
                }
            }
            // The statements that give the fields their values; none when one cannot be written.
            let sets_for = |fields: &[(&Expr, String, &Expr)]| -> Vec<String> {
                let mut sets = vec![];
                let mut seen = std::collections::BTreeSet::new();
                for (_, f, v) in fields {
                    if !seen.insert(f.clone()) {
                        continue;
                    }
                    // The field, through the nested states on its path.
                    let mut members = st.members.clone();
                    let mut m = String::new();
                    let mut ty = String::new();
                    let mut found = true;
                    for (i, part) in f.split('.').enumerate() {
                        if i > 0 {
                            let head = nodewise_core::rustgen::head_args(&ty).0;
                            let head = head.rsplit("::").next().unwrap_or(&head).to_string();
                            members = g.type_node(&head, None).map(|t| t.members.clone()).unwrap_or_default();
                        }
                        let Some((name, t)) =
                            members.iter().find(|(x, _)| nodewise_contract::same_name(part, x)).cloned()
                        else {
                            found = false;
                            break;
                        };
                        m = if m.is_empty() { name } else { format!("{m}.{name}") };
                        ty = t;
                    }
                    if !found {
                        continue;
                    }
                    let (m, ty) = (&m, &ty);
                    let (head, inner) = nodewise_core::rustgen::head_args(ty);
                    let head = head.rsplit("::").next().unwrap_or(&head).to_string();
                    let set = match project.rules.rust.writers.get(&head) {
                        Some(w) if !inner.is_empty() => g.expr(v, Some(&inner[0])).ok().map(|(code, _)| {
                            w.replacen("{}", &format!("self.{m}"), 1).replacen("{}", &code, 1)
                        }),
                        // A wrapper nodewise reads but has no writer for cannot be set in place.
                        None if project.rules.rust.readers.contains_key(&head) => None,
                        _ => g.expr(v, Some(ty)).ok().map(|(code, _)| format!("self.{m} = {code}")),
                    };
                    match set {
                        Some(s) => sets.push(s),
                        None => return vec![],
                    }
                }
                sets
            };
            let agree = |fields: &[(&Expr, String, &Expr)]| {
                fields
                    .iter()
                    .all(|(_, f, v)| fields.iter().filter(|(_, g2, _)| g2 == f).all(|(_, _, w)| w == v))
            };
            for (args, fields) in by_args.values() {
                if agree(fields) {
                    // The same values whatever the state: keyed by the arguments alone.
                    let sets = sets_for(fields);
                    if sets.is_empty() {
                        continue;
                    }
                    let codes: Result<Vec<String>> =
                        params.iter().skip(1).zip(args).map(|(p, a)| code_of(p, a)).collect();
                    if let Ok(codes) = codes {
                        let own: Vec<String> =
                            params.iter().skip(1).map(|p| format!("&{}", p.name)).collect();
                        arms.push(format!(
                            "    if {} == {} {{ {}; return; }}",
                            key_of(&own),
                            key_of(&codes),
                            sets.join("; ")
                        ));
                    }
                    continue;
                }
                // Values that depend on the state: keyed by the state's values and the arguments.
                let mut by_state: std::collections::BTreeMap<String, Vec<(&Expr, String, &Expr)>> =
                    Default::default();
                for x in fields {
                    by_state.entry(x.0.to_string()).or_default().push((x.0, x.1.clone(), x.2));
                }
                for group in by_state.values().filter(|gr| agree(gr)) {
                    let sets = sets_for(group);
                    if sets.is_empty() {
                        continue;
                    }
                    let all: Vec<&Expr> = std::iter::once(group[0].0).chain(args.iter().copied()).collect();
                    if let Ok(codes) = arg_codes(&all) {
                        let g = if all.iter().any(|a| calls(a, short)) {
                            guard_rec(&codes)
                        } else {
                            guard(&codes)
                        };
                        arms.push(format!("{g} {}; return; }}", sets.join("; ")));
                    }
                }
            }
        }
        for ex in &c.examples {
            let args: Vec<&Expr> = match &ex.call {
                Expr::Call { name, args } if name == &n.name || name == short => args.iter().collect(),
                Expr::Method { target, name, args } if name == short && g_is_type(&g, target) => {
                    args.iter().collect()
                }
                Expr::Method { target, name, args } | Expr::Pipe { target, name, args } if name == short => {
                    std::iter::once(target.as_ref()).chain(args).collect()
                }
                _ => continue,
            };
            if args.len() != params.len() {
                continue;
            }
            let recursive = args.iter().any(|a| calls(a, short));
            let codes = arg_codes(&args);
            // `Ok(...)` around a plain answer of a function that returns a Result.
            let is_err =
                matches!(&ex.expected, Expr::Call { name, args } if name == "error" && !args.is_empty());
            let out = match ret.as_deref().map(nodewise_core::rustgen::head_args) {
                Some((h, a)) if h == "Result" && !is_err && a.len() == 2 => {
                    g.expr(&ex.expected, Some(&a[0])).map(|(c, t)| (format!("Ok({c})"), t))
                }
                Some((h, a)) if h == "Option" && ex.expected != Expr::None && a.len() == 1 => {
                    g.expr(&ex.expected, Some(&a[0])).map(|(c, t)| (format!("Some({c})"), t))
                }
                _ => g.expr(&ex.expected, ret.as_deref()),
            };
            match (codes, out) {
                (Ok(codes), Ok((out, _))) => arms.push(format!(
                    "{} return {out}; }}",
                    if recursive { guard_rec(&codes) } else { guard(&codes) }
                )),
                (Err(e), _) | (_, Err(e)) => unanswered.push(format!(
                    "example {}: {}",
                    ex.line,
                    format!("{e:#}").replace(['"', '\\', '{', '}'], "'")
                )),
            }
        }
    }
    format!(
        "{{\n    struct __W<'a, T: ?Sized>(&'a T);\n    trait __D {{ fn __k(&self) -> String; }}\n    \
         impl<T: std::fmt::Debug + ?Sized> __D for __W<'_, T> {{ fn __k(&self) -> String {{ format!(\"{{:?}}\", self.0) }} }}\n    \
         trait __O {{ fn __k(&self) -> String; }}\n    \
         impl<T: ?Sized> __O for &__W<'_, T> {{ fn __k(&self) -> String {{ String::from(\"_\") }} }}\n    \
         thread_local! {{ static __NODEWISE_IN: std::cell::Cell<bool> = const {{ std::cell::Cell::new(false) }}; }}\n    \
         let __args: String = {};\n{}\n    panic!(\"{MARK} {}{} has no example for ({{}}){}\", __args){}\n}}",
        key_with(&own_args, self_key),
        arms.join("\n"),
        n.name,
        if n.params.first().is_some_and(|p| p.name == "self")
            && ret.as_deref().is_none_or(|r| r.trim() == "()")
        {
            " (state)"
        } else if n.params.first().is_some_and(|p| p.name == "self") {
            " (method)"
        } else {
            ""
        },
        if unanswered.is_empty() { String::new() } else { format!("{UNANSWERED}{}", unanswered.join("; ")) },
        ret.as_deref().and_then(|r| impl_type(project, r)).map(|t| format!(" as {t}")).unwrap_or_default()
    )
}

/// Between a stand-in's missing key and the examples it could not answer, in its panic message.
const UNANSWERED: &str = " || it cannot answer ";

/// Whether `e` calls the method or function `name` anywhere.
fn calls(e: &Expr, name: &str) -> bool {
    match e {
        Expr::Call { name: n, args } => n == name || args.iter().any(|a| calls(a, name)),
        Expr::Method { target, name: n, args } | Expr::Pipe { target, name: n, args } => {
            n == name || calls(target, name) || args.iter().any(|a| calls(a, name))
        }
        Expr::Field { target, .. } => calls(target, name),
        other => other.to_string().contains(&format!("{name}(")),
    }
}

/// Whether `e` names a type (`Converter` in `Converter.new()`).
fn g_is_type(g: &Gen, e: &Expr) -> bool {
    matches!(e, Expr::Name { name } if name.starts_with(char::is_uppercase) && g.type_node(name, None).is_some_and(|t| t.name == *name))
}

/// The edits that put stand-ins in a copy.
pub fn edits(project: &Project, db: &Db) -> Result<Vec<Edit>> {
    let mut out = vec![];
    for id in missing(project, db) {
        let n = db.node(&id).unwrap();
        if n.signature.contains("const fn") {
            continue;
        }
        // A state's constructor with no contract: each field from its default, made through its
        // wrapper's maker (`signal(Default::default())`), so the state's examples run on stand-ins.
        if n.contract.is_none() {
            if let Some(text) = constructor(project, db, n) {
                out.push(Edit { file: n.file.clone(), start: n.body.start_byte, end: n.body.end_byte, text });
            }
            continue;
        }
        out.push(Edit {
            file: n.file.clone(),
            start: n.body.start_byte,
            end: n.body.end_byte,
            text: body(db, project, n),
        });
    }
    Ok(out)
}

/// `fn new() -> Self` (or `default`) of a struct with named fields: its fields from their defaults.
fn constructor(project: &Project, db: &Db, n: &Node) -> Option<String> {
    let owner = n.owner.as_deref()?;
    let short = n.name.rsplit('.').next()?;
    if !n.params.is_empty() || !["new", "default"].contains(&short) {
        return None;
    }
    let ret = n.returns.as_deref()?.trim();
    if ret != "Self" && ret != owner {
        return None;
    }
    let t = db
        .nodes
        .iter()
        .find(|t| t.kind == nodewise_core::db::Kind::Type && t.name == owner && t.krate == n.krate)?;
    if t.members.is_empty() || t.owner.as_deref() != Some("struct") {
        return None;
    }
    let fields: Vec<String> = t
        .members
        .iter()
        .map(|(f, ty)| {
            let head = nodewise_core::rustgen::head_args(ty).0;
            let head = head.rsplit("::").next().unwrap_or(&head).to_string();
            match project.rules.rust.makers.get(&head) {
                Some(m) => format!("{f}: {}", m.replacen("{}", "Default::default()", 1)),
                None => format!("{f}: Default::default()"),
            }
        })
        .collect();
    Some(format!(
        "{{\n        // nodewise: a stand-in until the body is written (every field from its default).\n        Self {{ {} }}\n    }}",
        fields.join(", ")
    ))
}

/// A stand-in's panic, written as the example to add: `nodewise.example_add("convert", "convert(5, m, m) = ?")`.
pub fn explain(msg: &str) -> Option<String> {
    let rest = msg.split(MARK).nth(1)?.trim();
    let (rest, unanswered) = match rest.split_once(UNANSWERED) {
        Some((r, u)) => (r, format!(" (its stand-in cannot answer {}: they wait for the body)", u.trim())),
        None => (rest, String::new()),
    };
    let (name, args) = rest.split_once(" has no example for ")?;
    let (name, kind) = match name.split_once(" (") {
        Some((n, k)) => (n, k.trim_end_matches(')')),
        None => (name, ""),
    };
    // The key is the values joined with `, `: read back as one tuple.
    let v = parse_debug(&format!("({})", args.trim().trim_start_matches('(').trim_end_matches(')'))).ok()?;
    let mut items = match v {
        V::Tuple(xs) => xs,
        V::Unit => vec![],
        x => vec![x],
    };
    let short = name.rsplit('.').next().unwrap_or(name);
    if kind == "state" || kind == "method" {
        // The state it was called on is not something to write out: the call on a state.
        if !items.is_empty() {
            items.remove(0);
        }
        let call = format!("{short}({})", items.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", "));
        let ex = if kind == "state" {
            format!("(<state> |> {call}).<field> = <value>")
        } else {
            format!("<state> |> {call} = <value>")
        };
        return Some(format!(
            "the stand-in for {name} has no example for {call}{unanswered}. Add one: nodewise.example_add({name:?}, {ex:?})"
        ));
    }
    let call = format!("{short}({})", items.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", "));
    Some(format!(
        "the stand-in for {name} has no example for {call}{unanswered}. Add one: nodewise.example_add({name:?}, {:?})",
        format!("{call} = <value>")
    ))
}
