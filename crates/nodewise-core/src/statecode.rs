//! The state the harness's components take, written by nodewise into `.nodewise/components.rs` next to the
//! components: its fields as a JSON-like value (`state_get`), set back from one (`state_put`, for
//! pictures), and its methods by name (`call`, nested states by path: `converter.edit`). A harness
//! kept by hand then needs no line for a new method or field. The crate has no serde, so the value
//! is a small enum of its own (`J`); the harness turns it into JSON.
//!
//! Only what the crate root can name goes in: `pub` or `pub(crate)` fields and methods of types it
//! reaches. A field of a type nodewise cannot turn into a value shows as its Debug text, or `_`.

use std::collections::{BTreeMap, BTreeSet};

use crate::config::{Project, Registry};
use crate::db::{Db, Kind, Node};
use crate::rustgen::{head_args, strip_ref};

/// A field's or a parameter's type, as far as the value goes.
#[derive(Debug, Clone)]
enum Ty {
    Prim,
    Str,
    StaticStr,
    Opt(Box<Ty>),
    List(Box<Ty>),
    /// A wrapper with a reader (`Signal<T>`): its head and what it holds.
    Held(String, Box<Ty>),
    /// A type of the crate, by its last name.
    Named(String),
    Other,
}

const PRIMS: &[&str] =
    &["bool", "u8", "u16", "u32", "u64", "usize", "i8", "i16", "i32", "i64", "isize", "f32", "f64"];

/// What nodewise makes of a type of the crate.
#[derive(Debug, Clone, PartialEq)]
enum Shape {
    /// A struct holding wrappers or other states: read, and set field by field.
    State,
    /// A struct of plain values: read, and made from a value when every field is visible.
    Value {
        all_visible: bool,
    },
    /// An enum without data: its variant's name.
    Unit,
    Opaque,
}

struct Model<'a> {
    project: &'a Project,
    db: &'a Db,
    krate: String,
    shapes: BTreeMap<String, Shape>,
}

impl<'a> Model<'a> {
    fn ty(&self, text: &str) -> Ty {
        let t = text.trim();
        if t == "&'static str" || t == "&str" {
            return if t == "&str" { Ty::Str } else { Ty::StaticStr };
        }
        let t = strip_ref(t);
        let (head, args) = head_args(t);
        let last = head.rsplit("::").next().unwrap_or(&head).to_string();
        match (last.as_str(), args.as_slice()) {
            (p, []) if PRIMS.contains(&p) => Ty::Prim,
            ("String", []) => Ty::Str,
            ("Option", [a]) => Ty::Opt(Box::new(self.ty(a))),
            ("Vec", [a]) => Ty::List(Box::new(self.ty(a))),
            (h, [a]) if self.project.rules.rust.readers.contains_key(h) => {
                Ty::Held(h.into(), Box::new(self.ty(a)))
            }
            (n, []) if self.type_node(n).is_some() => Ty::Named(n.into()),
            _ => Ty::Other,
        }
    }

    fn type_node(&self, name: &str) -> Option<&'a Node> {
        self.db.nodes.iter().find(|n| n.kind == Kind::Type && n.name == name && n.krate == self.krate)
    }

    /// The fields of a struct the crate root can name, with their types.
    fn visible_fields(&self, t: &Node) -> (Vec<(String, String)>, bool) {
        let src = std::fs::read_to_string(self.project.root.join(&t.file)).unwrap_or_default();
        let code = src.get(t.span.start_byte..t.span.end_byte).unwrap_or("");
        let mut out = vec![];
        let mut all = true;
        for (m, ty) in &t.members {
            let visible = field_is_pub(code, m);
            if visible {
                out.push((m.clone(), ty.clone()));
            } else {
                all = false;
            }
        }
        (out, all)
    }

    fn is_struct(t: &Node) -> bool {
        t.signature.contains("struct ")
            && !t.members.is_empty()
            && t.members.iter().all(|(m, ty)| !ty.is_empty() && !m.chars().all(|c| c.is_ascii_digit()))
    }

    /// Decides the shape of every crate type reached from `name`.
    fn learn(&mut self, name: &str) {
        if self.shapes.contains_key(name) {
            return;
        }
        let Some(t) = self.type_node(name) else { return };
        self.shapes.insert(name.into(), Shape::Opaque);
        if !crate::registry::reachable(self.project, t) {
            return;
        }
        if t.signature.contains("enum ") {
            if !t.members.is_empty() && t.members.iter().all(|(_, ty)| ty.is_empty()) {
                self.shapes.insert(name.into(), Shape::Unit);
            }
            return;
        }
        if !Self::is_struct(t) {
            return;
        }
        let mut names = BTreeSet::new();
        let mut held = false;
        for (_, ty) in &t.members {
            let ty = self.ty(ty);
            collect_named(&ty, &mut names);
            held |= matches!(ty, Ty::Held(..));
        }
        for n in &names {
            self.learn(n);
        }
        let state = held
            || t.members.iter().any(
                |(_, ty)| matches!(self.ty(ty), Ty::Named(n) if self.shapes.get(&n) == Some(&Shape::State)),
            );
        let (_, all) = self.visible_fields(t);
        self.shapes.insert(name.into(), if state { Shape::State } else { Shape::Value { all_visible: all } });
    }

    /// Whether a value of this type can be made from a `J`.
    fn makes(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Prim | Ty::Str | Ty::StaticStr => true,
            Ty::Opt(a) | Ty::List(a) => self.makes(a),
            Ty::Named(n) => {
                matches!(self.shapes.get(n), Some(Shape::Unit) | Some(Shape::Value { all_visible: true }))
            }
            Ty::Held(..) | Ty::Other => false,
        }
    }

    /// Whether `Nodewise::get` exists for this type.
    fn gets(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Prim | Ty::Str | Ty::StaticStr => true,
            Ty::Opt(a) | Ty::List(a) => self.gets(a),
            Ty::Named(n) => matches!(
                self.shapes.get(n),
                Some(Shape::Unit) | Some(Shape::Value { .. }) | Some(Shape::State)
            ),
            Ty::Held(..) | Ty::Other => false,
        }
    }

    fn path(&self, name: &str) -> String {
        let t = self.type_node(name).unwrap();
        if t.module.is_empty() { format!("crate::{name}") } else { format!("crate::{}::{name}", t.module) }
    }

    /// The value of the field read by `expr` (of type `ty`).
    fn get_expr(&self, expr: &str, ty: &Ty) -> String {
        match ty {
            Ty::Held(h, inner) => {
                let read = self.project.rules.rust.readers[h].replacen("{}", expr, 1);
                if self.gets(inner) {
                    format!("Nodewise::get(&{read})")
                } else {
                    format!("(&__W(&{read})).__j()")
                }
            }
            t if self.gets(t) => format!("Nodewise::get(&{expr})"),
            _ => format!("(&__W(&{expr})).__j()"),
        }
    }

    /// Statements that set the field `expr` (of type `ty`) from `v: &J`; none when it cannot be set.
    fn put_stmt(&self, expr: &str, ty: &Ty) -> Option<String> {
        match ty {
            Ty::Held(h, inner) if self.makes(inner) => {
                let w = self.project.rules.rust.writers.get(h)?;
                Some(format!("{};", w.replacen("{}", expr, 1).replacen("{}", "Nodewise::make(v)?", 1)))
            }
            Ty::Named(n) if self.shapes.get(n) == Some(&Shape::State) => {
                Some(format!("Nodewise::put(&{expr}, v)?;"))
            }
            _ => None,
        }
    }
}

fn collect_named(ty: &Ty, out: &mut BTreeSet<String>) {
    match ty {
        Ty::Named(n) => {
            out.insert(n.clone());
        }
        Ty::Opt(a) | Ty::List(a) | Ty::Held(_, a) => collect_named(a, out),
        _ => {}
    }
}

const PRELUDE: &str = r#"
/// A value of the state, as JSON has them (the crate has no serde).
#[derive(Debug, Clone, PartialEq)]
pub enum J { Null, Bool(bool), Num(f64), Str(String), List(Vec<J>), Obj(Vec<(String, J)>) }

impl J {
    /// The member `k` of an object.
    pub fn at(&self, k: &str) -> Option<&J> {
        match self { J::Obj(m) => m.iter().find(|(x, _)| x == k).map(|(_, v)| v), _ => None }
    }
}

/// Read a value of the state, make one, or set a state from one.
pub trait Nodewise: Sized {
    fn get(&self) -> J;
    fn make(_: &J) -> Result<Self, String> { Err(format!("nodewise cannot make a {} from a value", std::any::type_name::<Self>())) }
    fn put(&self, _: &J) -> Result<(), String> { Ok(()) }
}

impl Nodewise for bool {
    fn get(&self) -> J { J::Bool(*self) }
    fn make(j: &J) -> Result<Self, String> { match j { J::Bool(b) => Ok(*b), J::Str(s) => s.parse().map_err(|_| format!("`{s}` is not true or false")), o => Err(format!("{o:?} is not true or false")) } }
}

macro_rules! nodewise_num { ($($t:ty),*) => { $(
    impl Nodewise for $t {
        fn get(&self) -> J { J::Num(*self as f64) }
        fn make(j: &J) -> Result<Self, String> { match j { J::Num(n) => Ok(*n as $t), J::Str(s) => s.trim().parse().or_else(|_| s.trim().parse::<f64>().ok().filter(|f| f.fract() == 0.0).map(|f| f as $t).ok_or(())).map_err(|_| format!("`{s}` is not a number")), o => Err(format!("{o:?} is not a number")) } }
    }
)* } }
nodewise_num!(u8, u16, u32, u64, usize, i8, i16, i32, i64, isize, f32, f64);

impl Nodewise for String {
    fn get(&self) -> J { J::Str(self.clone()) }
    fn make(j: &J) -> Result<Self, String> { match j { J::Str(s) => Ok(s.clone()), J::Num(n) => Ok(n.to_string()), o => Err(format!("{o:?} is not a text")) } }
}

impl Nodewise for &'static str {
    fn get(&self) -> J { J::Str((*self).to_owned()) }
    fn make(j: &J) -> Result<Self, String> { String::make(j).map(|s| &*Box::leak(s.into_boxed_str())) }
}

impl<T: Nodewise> Nodewise for Option<T> {
    fn get(&self) -> J { match self { None => J::Null, Some(v) => v.get() } }
    fn make(j: &J) -> Result<Self, String> { match j { J::Null => Ok(None), j => T::make(j).map(Some) } }
}

impl<T: Nodewise> Nodewise for Vec<T> {
    fn get(&self) -> J { J::List(self.iter().map(Nodewise::get).collect()) }
    fn make(j: &J) -> Result<Self, String> { match j { J::List(xs) => xs.iter().map(T::make).collect(), o => Err(format!("{o:?} is not a list")) } }
}

struct __W<'a, T: ?Sized>(&'a T);
trait __D { fn __j(&self) -> J; }
impl<T: std::fmt::Debug + ?Sized> __D for __W<'_, T> { fn __j(&self) -> J { J::Str(format!("{:?}", self.0)) } }
trait __O { fn __j(&self) -> J; }
impl<T: ?Sized> __O for &__W<'_, T> { fn __j(&self) -> J { J::Str("_".into()) } }

/// A variant's name as a contract writes it: `Converter`, `converter`, `ConVerter` are one.
fn __norm(s: &str) -> String { s.chars().filter(|c| *c != '_').flat_map(char::to_lowercase).collect() }
"#;

/// The same functions for a list with no state nodewise can read: no fields, no methods.
fn stubs(reg: &Registry) -> String {
    let args = reg
        .args
        .split(',')
        .next()
        .unwrap_or("")
        .split_once(':')
        .map(|(_, t)| t.trim().to_string())
        .unwrap_or_else(|| "()".into());
    format!(
        "\n#[derive(Debug, Clone, PartialEq)]\npub enum J {{ Null, Bool(bool), Num(f64), Str(String), List(Vec<J>), Obj(Vec<(String, J)>) }}\n\
         pub fn state_get(_: {args}) -> J {{ J::Null }}\n\
         pub fn state_put(_: {args}, _: &J) -> Result<(), String> {{ Ok(()) }}\n\
         pub const METHODS: &[&str] = &[];\n\
         pub fn call(_: {args}, _: &str, _: &[J]) -> Option<Result<(), String>> {{ None }}\n"
    )
}

/// The text for `.nodewise/components.rs` after `render`: empty when the registry names no state.
pub fn code(project: &Project, db: &Db, reg: &Registry) -> String {
    let mut m = Model { project, db, krate: reg.krate.clone(), shapes: BTreeMap::new() };
    // The state: the type of the list's parameter (`calc: crate::Calculator`).
    let Some((var, root)) = reg
        .values
        .iter()
        .find_map(|(t, v)| m.type_node(t).filter(|n| Model::is_struct(n)).map(|_| (v.clone(), t.clone())))
    else {
        return stubs(reg);
    };
    m.learn(&root);
    if m.shapes.get(&root) != Some(&Shape::State) {
        return stubs(reg);
    }
    // The types the state's methods take (an enum given only as an argument).
    let states: Vec<String> =
        m.shapes.iter().filter(|(_, s)| **s == Shape::State).map(|(n, _)| n.clone()).collect();
    let krate = m.krate.clone();
    for n in db.nodes.iter().filter(|n| {
        n.kind == Kind::Method && n.krate == krate && n.owner.as_ref().is_some_and(|o| states.contains(o))
    }) {
        for p in n.params.iter().skip(1) {
            let mut names = BTreeSet::new();
            collect_named(&m.ty(&p.ty), &mut names);
            for t in names {
                m.learn(&t);
            }
        }
    }
    let mut out = String::from(PRELUDE);
    // The impls, one per type of the crate it reached.
    for (name, shape) in m.shapes.clone() {
        let t = m.type_node(&name).unwrap();
        let path = m.path(&name);
        match shape {
            Shape::Unit => {
                let vars: Vec<&String> = t.members.iter().map(|(v, _)| v).collect();
                let gets: Vec<String> = vars.iter().map(|v| format!("Self::{v} => \"{v}\"")).collect();
                let makes: Vec<String> = vars
                    .iter()
                    .map(|v| format!("\"{}\" => Ok(Self::{v})", v.replace('_', "").to_lowercase()))
                    .collect();
                out.push_str(&format!(
                    "\nimpl Nodewise for {path} {{\n    fn get(&self) -> J {{ J::Str(match self {{ {} }}.into()) }}\n    fn make(j: &J) -> Result<Self, String> {{\n        let s = String::make(j)?;\n        match __norm(&s).as_str() {{ {}, _ => Err(format!(\"`{{s}}` is not a {name}: {}\")) }}\n    }}\n}}\n",
                    gets.join(", "),
                    makes.join(", "),
                    vars.iter().map(|v| v.as_str()).collect::<Vec<_>>().join(", ")
                ));
            }
            Shape::State | Shape::Value { .. } => {
                let (fields, _) = m.visible_fields(t);
                let gets: Vec<String> = fields
                    .iter()
                    .map(|(f, ty)| {
                        format!("(\"{f}\".into(), {})", m.get_expr(&format!("self.{f}"), &m.ty(ty)))
                    })
                    .collect();
                out.push_str(&format!(
                    "\nimpl Nodewise for {path} {{\n    fn get(&self) -> J {{ J::Obj(vec![{}]) }}\n",
                    gets.join(", ")
                ));
                if shape == Shape::State {
                    let puts: Vec<String> = fields
                        .iter()
                        .map(|(f, ty)| {
                            let t = m.ty(ty);
                            match m.put_stmt(&format!("self.{f}"), &t) {
                                Some(s) => format!("        if let Some(v) = j.at(\"{f}\") {{ {s} }}\n"),
                                // A field nodewise cannot set: a state that differs there cannot be put
                                // back, and saying so beats a picture of another state.
                                None => format!(
                                    "        if let Some(v) = j.at(\"{f}\") {{ if *v != {} {{ return Err(\"nodewise cannot set the field `{f}` ({}): a wrapper needs a line in [rust] writers, a plain field a state whose fields are wrapped\".into()); }} }}\n",
                                    m.get_expr(&format!("self.{f}"), &t),
                                    ty.replace('"', "'")
                                ),
                            }
                        })
                        .collect();
                    out.push_str(&format!(
                        "    fn put(&self, j: &J) -> Result<(), String> {{\n{}        Ok(())\n    }}\n",
                        puts.concat()
                    ));
                } else if shape == (Shape::Value { all_visible: true })
                    && fields.iter().all(|(_, ty)| m.makes(&m.ty(ty)))
                {
                    let makes: Vec<String> = fields
                        .iter()
                        .map(|(f, _)| format!("{f}: Nodewise::make(j.at(\"{f}\").unwrap_or(&J::Null))?"))
                        .collect();
                    out.push_str(&format!(
                        "    fn make(j: &J) -> Result<Self, String> {{ Ok(Self {{ {} }}) }}\n",
                        makes.join(", ")
                    ));
                }
                out.push_str("}\n");
            }
            Shape::Opaque => {}
        }
    }
    // The methods, by path: the state's own, then those of the states in its visible fields.
    let mut arms = vec![];
    let mut names = vec![];
    let mut todo = vec![(String::new(), root.clone())];
    let mut seen = BTreeSet::new();
    while let Some((prefix, ty)) = todo.pop() {
        if !seen.insert(ty.clone()) {
            continue;
        }
        let Some(t) = m.type_node(&ty) else { continue };
        let mut methods: Vec<&Node> = db
            .nodes
            .iter()
            .filter(|n| {
                n.kind == Kind::Method && n.krate == m.krate && n.owner.as_deref() == Some(ty.as_str())
            })
            .filter(|n| n.params.first().is_some_and(|p| p.name == "self"))
            .filter(|n| {
                let s = n.signature.trim_start();
                s.starts_with("pub ") || s.starts_with("pub(crate)")
            })
            .collect();
        methods.sort_by(|a, b| a.name.cmp(&b.name));
        for n in methods {
            let short = n.name.rsplit('.').next().unwrap_or(&n.name);
            let mut args = vec![];
            let mut shown = vec![];
            let mut ok = true;
            for (i, p) in n.params.iter().skip(1).enumerate() {
                let pty = p.ty.trim();
                let ty = m.ty(pty);
                if !m.makes(&ty) {
                    ok = false;
                    break;
                }
                let a = format!("__a(args, {i})");
                args.push(match ty {
                    Ty::Str if pty.starts_with('&') => format!("&<String as Nodewise>::make({a})?"),
                    _ if pty.starts_with('&') && pty != "&'static str" => format!("&Nodewise::make({a})?"),
                    _ => format!("Nodewise::make({a})?"),
                });
                shown.push(p.name.clone());
            }
            if !ok {
                continue;
            }
            let path = format!("{prefix}{short}");
            let target = if prefix.is_empty() {
                var.clone()
            } else {
                format!("{var}.{}", prefix.trim_end_matches('.'))
            };
            arms.push(format!("        \"{path}\" => {{ let _ = {target}.{short}({}); }}", args.join(", ")));
            names.push(if shown.is_empty() { path } else { format!("{path}({})", shown.join(", ")) });
        }
        let (fields, _) = m.visible_fields(t);
        for (f, fty) in fields {
            if let Ty::Named(n) = m.ty(&fty) {
                if m.shapes.get(&n) == Some(&Shape::State) {
                    todo.push((format!("{prefix}{f}."), n));
                }
            }
        }
    }
    let state_ty = m.path(&root);
    out.push_str(&format!(
        "\n/// The state as a value: its visible fields, nested states included.\npub fn state_get({var}: {state_ty}) -> J {{ Nodewise::get(&{var}) }}\n\
         \n/// Sets the state's visible fields from a value (those it has).\npub fn state_put({var}: {state_ty}, j: &J) -> Result<(), String> {{ Nodewise::put(&{var}, j) }}\n\
         \n/// The methods `call` knows, as an example names them.\npub const METHODS: &[&str] = &[{}];\n\
         \n/// Calls the state's method `path` (`toggle_menu`, `converter.edit`) with `args`; `None` when there is no such method.\n\
         #[allow(unused_variables, clippy::let_unit_value)]\n\
         pub fn call({var}: {state_ty}, path: &str, args: &[J]) -> Option<Result<(), String>> {{\n    \
         fn __a(args: &[J], i: usize) -> &J {{ args.get(i).unwrap_or(&J::Null) }}\n    \
         let run = || -> Result<bool, String> {{\n        match path {{\n{}\n            _ => return Ok(false),\n        }}\n        Ok(true)\n    }};\n    \
         match run() {{ Ok(true) => Some(Ok(())), Ok(false) => None, Err(e) => Some(Err(e)) }}\n}}\n",
        names.iter().map(|n| format!("{n:?}")).collect::<Vec<_>>().join(", "),
        arms.iter().map(|a| format!("    {a}")).collect::<Vec<_>>().join("\n")
    ));
    out
}

/// Whether the struct's code declares the field `m` `pub` or `pub(crate)`, on a line of its own
/// or not (`pub struct S { pub a: u32 }`).
fn field_is_pub(code: &str, m: &str) -> bool {
    let body = code.find('{').map_or("", |i| &code[i..]);
    for vis in ["pub ", "pub(crate) "] {
        let mut from = 0;
        while let Some(at) = body[from..].find(vis).map(|i| i + from) {
            from = at + vis.len();
            // At the start of a line, or after `{`, `,` or an attribute's `]` on the same line.
            let line = &body[body[..at].rfind('\n').map_or(0, |i| i + 1)..at];
            let before = if line.trim().is_empty() {
                Some('{')
            } else {
                body[..at].chars().rev().find(|c| !c.is_whitespace())
            };
            let rest = body[from..].trim_start();
            let after = rest.strip_prefix(m).map(str::trim_start);
            if matches!(before, Some('{' | ',' | ']'))
                && after.is_some_and(|a| a.starts_with(':') && !a.starts_with("::"))
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod field_tests {
    use super::field_is_pub;

    #[test]
    fn a_field_is_pub_on_one_line_too() {
        assert!(field_is_pub("pub struct W { pub typed: Signal<String> }", "typed"));
        assert!(field_is_pub("pub struct W {\n    /// doc\n    pub(crate) a: u32,\n    b: u32,\n}", "a"));
        assert!(!field_is_pub("pub struct W {\n    pub a: u32,\n    b: u32,\n}", "b"));
        assert!(!field_is_pub("pub struct W { a: u32, pub ab: u32 }", "a"));
        assert!(field_is_pub("pub struct W {\n    #[serde(skip)]\n    pub a: u32,\n}", "a"));
        assert!(field_is_pub("pub struct W {\n    #[serde(skip)] pub a: u32,\n}", "a"));
    }
}
