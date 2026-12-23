//! `nodewise check`: tests generated from contracts, run against the real code.
//!
//! One check per example, one per rule (run on generated cases), one for the shape. The Rust code
//! only evaluates the calls of nodes and prints their `Debug` text; reading it back, the arithmetic
//! outside calls, and the comparisons happen here. The code is generated into a copy of the project
//! (`.nodewise/check/`), never into the working files.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anyhow::{Context, Result, anyhow, bail};
use nodewise_contract::{BinOp, Cmp, Cond, Contract, Expr, Gen as G, Type, parse_contract, same_name};
use serde::{Deserialize, Serialize};

use crate::work::{self, Edit};
use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Node};
use nodewise_core::rustgen::{self, Gen, head_args, str_lit, strip_ref};
use nodewise_core::value::{self, V, compare, literal, literal_with, parse_debug};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Passed,
    Failed,
    Slow,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckResult {
    pub node: String,
    /// `shape`, `example 4`, `rule 7` (the line in the contract block), `ui 9`.
    pub check: String,
    /// The contract line it comes from.
    pub text: String,
    pub status: Status,
    /// The slowest case, in milliseconds.
    pub ms: f64,
    pub message: Option<String>,
}

/// What `.nodewise/checks.json` keeps per node: the fingerprints it was checked at, and the results.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Record {
    pub fingerprint: String,
    pub contract: String,
    /// What the results depend on: the node, its contract, all it reaches, nodewise and the project's
    /// build files. The same key means the same results.
    #[serde(default)]
    pub key: String,
    /// What the node ran at its last run (its code, its callees', their files): a narrow
    /// `nodewise check` reruns it when this changes.
    #[serde(default)]
    pub reach: String,
    pub results: Vec<CheckResult>,
}

pub type Records = BTreeMap<String, Record>;

pub fn load_records(project: &Project) -> Records {
    std::fs::read(project.state_dir().join("checks.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save_records(project: &Project, r: &Records) -> Result<()> {
    std::fs::create_dir_all(project.state_dir())?;
    std::fs::write(project.state_dir().join("checks.json"), serde_json::to_vec_pretty(r)?)?;
    Ok(())
}

/// Which nodes to check, and why.
#[derive(Debug, Clone, Serialize)]
pub struct Scope {
    pub nodes: Vec<String>,
    /// How many of `nodes` kept their last results: nothing they depend on changed.
    #[serde(default)]
    pub reused: usize,
    /// node -> why: `body changed`, `contract changed`, `calls <x>, whose contract changed`, `asked`.
    pub why: BTreeMap<String, String>,
}

/// The retest scope: a body change checks that node; a contract change, its callers too.
pub fn scope(
    db: &Db,
    records: &Records,
    asked: &[String],
    all: bool,
    reach: &dyn Fn(&str) -> String,
) -> Result<Scope> {
    let mut why: BTreeMap<String, String> = BTreeMap::new();
    // A node with a contract of its own, or an override of a method that has one (it inherits it).
    let contracted = |n: &Node| {
        n.contract.is_some() || {
            let mut cur = n;
            let mut found = false;
            for _ in 0..32 {
                let Some(b) = db.overridden(cur) else { break };
                if b.contract.is_some() {
                    found = true;
                    break;
                }
                cur = b;
            }
            found
        }
    };
    let mut contract_changed = vec![];
    if all {
        for n in db.nodes.iter().filter(|n| contracted(n)) {
            why.insert(n.id.clone(), "all".into());
        }
        return Ok(Scope { nodes: why.keys().cloned().collect(), why, reused: 0 });
    }
    let candidates: Vec<&Node> = if asked.is_empty() {
        db.nodes.iter().filter(|n| contracted(n)).collect()
    } else {
        asked.iter().map(|a| db.resolve(a)).collect::<Result<Vec<_>>>()?
    };
    for n in candidates {
        let c_fp = n.contract.as_ref().map(|c| c.fingerprint.clone()).unwrap_or_default();
        match records.get(&n.id) {
            None => {
                why.insert(
                    n.id.clone(),
                    if asked.is_empty() { "never checked".into() } else { "asked".into() },
                );
                contract_changed.push(n.id.clone());
            }
            Some(r) if r.contract != c_fp => {
                why.insert(n.id.clone(), "contract changed".into());
                contract_changed.push(n.id.clone());
            }
            Some(r) if r.fingerprint != n.fingerprint => {
                why.insert(n.id.clone(), "body changed".into());
            }
            Some(r) if r.reach != reach(&n.id) => {
                why.insert(n.id.clone(), "code it runs changed".into());
            }
            // A node that did not pass at its last run runs until it does: a plain `nodewise check`
            // never says "nothing changed" over failing results.
            Some(r) if r.results.iter().any(|c| c.status != Status::Passed) => {
                why.insert(n.id.clone(), "failed at its last run".into());
            }
            Some(_) if !asked.is_empty() => {
                why.insert(n.id.clone(), "asked".into());
            }
            Some(_) => {}
        }
    }
    for id in contract_changed {
        let short = db.node(&id).map(|n| n.name.clone()).unwrap_or(id.clone());
        // Its overrides inherit the contract: they run again with it.
        if let Some(n) = db.node(&id) {
            for o in db.overrides_of(n) {
                why.entry(o.id.clone())
                    .or_insert_with(|| format!("overrides {short}, whose contract changed"));
            }
        }
        for c in db.callers_transitive(&id) {
            if db.node(&c).is_some_and(contracted) {
                why.entry(c).or_insert_with(|| format!("calls {short}, whose contract changed"));
            }
        }
    }
    Ok(Scope { nodes: why.keys().cloned().collect(), why, reused: 0 })
}

// ---------------------------------------------------------------------------------------------
// Plans: what runs in Rust, and what is computed here.

#[derive(Debug, Clone)]
enum Plan {
    Lit(V),
    Var(String),
    /// A value built from variables without a call (`[[number(x), 0]]`), computed here.
    Val(Expr),
    /// The i-th value the generated code prints.
    Rust(usize),
    Neg(Box<Plan>),
    Bin(BinOp, Box<Plan>, Box<Plan>),
    Abs(Box<Plan>),
    Len(Box<Plan>),
}

enum CondPlan {
    Compare(Plan, Cmp, Plan),
    IsError(Plan, Option<String>),
    IsOk(Plan),
}

struct Planner<'g, 'a> {
    g: &'g Gen<'a>,
    codes: Vec<String>,
}

impl Planner<'_, '_> {
    fn has_node(&self, e: &Expr) -> bool {
        match e {
            Expr::Name { name } => {
                !self.g.vars.contains_key(name)
                    && self.g.resolve_call(name).is_some_and(|n| n.kind == Kind::Constant)
            }
            Expr::Call { name, args } => {
                if name == "error" && !args.is_empty() {
                    return args.iter().any(|a| self.has_node(a));
                }
                if (name == "abs" || name == "len") && !self.g.named_here(name) {
                    return self.has_node(&args[0]);
                }
                name == "text" || self.g.resolve_call(name).is_some() || args.iter().any(|a| self.has_node(a))
            }
            Expr::Method { .. } | Expr::Pipe { .. } | Expr::Field { .. } => true,
            Expr::List { items } | Expr::Tuple { items } => items.iter().any(|i| self.has_node(i)),
            Expr::Record { fields } => fields.iter().any(|(_, v)| self.has_node(v)),
            Expr::Neg { of } => self.has_node(of),
            Expr::Binary { left, right, .. } => self.has_node(left) || self.has_node(right),
            _ => false,
        }
    }

    fn has_var(&self, e: &Expr) -> bool {
        match e {
            Expr::Name { name } => self.g.vars.contains_key(name),
            Expr::Call { args, .. } => args.iter().any(|a| self.has_var(a)),
            Expr::List { items } | Expr::Tuple { items } => items.iter().any(|i| self.has_var(i)),
            Expr::Record { fields } => fields.iter().any(|(_, v)| self.has_var(v)),
            Expr::Neg { of } => self.has_var(of),
            Expr::Binary { left, right, .. } => self.has_var(left) || self.has_var(right),
            Expr::Method { target, args, .. } | Expr::Pipe { target, args, .. } => {
                self.has_var(target) || args.iter().any(|a| self.has_var(a))
            }
            Expr::Field { target, .. } => self.has_var(target),
            _ => false,
        }
    }

    fn plan(&mut self, e: &Expr, want: Option<&str>) -> Result<Plan> {
        Ok(match e {
            Expr::Name { name } if self.g.vars.contains_key(name) => Plan::Var(name.clone()),
            Expr::Neg { of } => Plan::Neg(Box::new(self.plan(of, want)?)),
            Expr::Binary { op, left, right } => {
                Plan::Bin(*op, Box::new(self.plan(left, want)?), Box::new(self.plan(right, want)?))
            }
            Expr::Call { name, args }
                if (name == "abs" || name == "len") && args.len() == 1 && !self.g.named_here(name) =>
            {
                let p = Box::new(self.plan(&args[0], None)?);
                if name == "abs" { Plan::Abs(p) } else { Plan::Len(p) }
            }
            e if !self.has_node(e) && !self.has_var(e) => {
                Plan::Lit(literal(e).ok_or_else(|| anyhow!("`{e}` is not a value"))?)
            }
            e @ (Expr::List { .. } | Expr::Tuple { .. } | Expr::Call { .. } | Expr::Record { .. })
                if !self.has_node(e) =>
            {
                Plan::Val(e.clone())
            }
            e => {
                let (code, ty) = match self.g.expr(e, want) {
                    Ok(x) => x,
                    // `call(f, number(2))` where `call` is both a node and a variant of `Expr`: when
                    // the node does not take these values, the value is meant.
                    Err(_) if self.variant_value(e) => return Ok(Plan::Val(e.clone())),
                    Err(err) => return Err(err),
                };
                self.codes.push(show_code(&code, ty.as_deref(), 0));
                Plan::Rust(self.codes.len() - 1)
            }
        })
    }

    /// A variant call whose payload holds only values and variables (`call(f, number(2))`).
    fn variant_value(&self, e: &Expr) -> bool {
        match e {
            Expr::Name { .. } | Expr::Number { .. } | Expr::Text { .. } | Expr::Bool { .. } | Expr::None => {
                true
            }
            Expr::Neg { of } => self.variant_value(of),
            Expr::List { items } => items.iter().all(|i| self.variant_value(i)),
            Expr::Call { name, args } => {
                self.g
                    .db
                    .nodes
                    .iter()
                    .any(|n| n.kind == Kind::Type && n.members.iter().any(|(m, _)| same_name(m, name)))
                    && args.iter().all(|a| self.variant_value(a))
            }
            _ => false,
        }
    }

    /// The expected side of an example: a value when it reads as one, a variant before a node of
    /// the same name (`binary(add, ...)` is the variant, not the function `binary`).
    fn expected(&mut self, e: &Expr) -> Result<Plan> {
        if let Some(v) = literal(e)
            && (!self.has_node(e) || self.variant_named(e))
        {
            return Ok(Plan::Lit(v));
        }
        self.plan(e, None)
    }

    fn variant_named(&self, e: &Expr) -> bool {
        match e {
            Expr::Call { name, args } => {
                self.g
                    .db
                    .nodes
                    .iter()
                    .any(|n| n.kind == Kind::Type && n.members.iter().any(|(m, _)| same_name(m, name)))
                    && args.iter().all(|a| !self.has_node(a) || self.variant_named(a))
            }
            Expr::Name { .. } => true,
            e => !self.has_node(e),
        }
    }

    fn cond(&mut self, c: &Cond) -> Result<CondPlan> {
        Ok(match c {
            Cond::Compare { left, cmp, right } => {
                CondPlan::Compare(self.plan(left, None)?, *cmp, self.plan(right, None)?)
            }
            Cond::IsError { of, error } => CondPlan::IsError(self.plan(of, None)?, error.clone()),
            Cond::IsOk { of } => CondPlan::IsOk(self.plan(of, None)?),
        })
    }
}

/// The value of a plan, given what the Rust code printed and the case's variables.
fn eval(p: &Plan, out: &[String], vars: &BTreeMap<String, V>) -> Result<V, String> {
    Ok(match p {
        Plan::Lit(v) => v.clone(),
        Plan::Var(n) => vars.get(n).cloned().ok_or_else(|| format!("no value for `{n}`"))?,
        Plan::Val(e) => {
            literal_with(e, &|n| vars.get(n).cloned()).ok_or_else(|| format!("`{e}` is not a value"))?
        }
        Plan::Rust(i) => {
            let s = out.get(*i).ok_or("the generated code printed nothing")?;
            if let Some(msg) = s.strip_prefix("\u{1}PANIC ") {
                return Err(crate::standin::explain(msg).unwrap_or_else(|| format!("panicked: {msg}")));
            }
            parse_debug(s).map_err(|e| format!("cannot read `{s}`: {e}"))?
        }
        Plan::Neg(x) => match value::plain(&eval(x, out, vars)?) {
            V::Num(n) => V::Num(-n),
            v => return Err(format!("`-` of {v}, which is not a number")),
        },
        Plan::Abs(x) => match value::plain(&eval(x, out, vars)?) {
            V::Num(n) => V::Num(n.abs()),
            v => return Err(format!("abs of {v}, which is not a number")),
        },
        Plan::Len(x) => match value::plain(&eval(x, out, vars)?) {
            V::List(xs) | V::Tuple(xs) => V::Num(xs.len() as f64),
            V::Str(s) => V::Num(s.chars().count() as f64),
            v => return Err(format!("len of {v}")),
        },
        Plan::Bin(op, a, b) => {
            let (a, b) = (eval(a, out, vars)?, eval(b, out, vars)?);
            match (value::plain(&a), value::plain(&b), op) {
                (V::Num(x), V::Num(y), _) => V::Num(match op {
                    BinOp::Add => x + y,
                    BinOp::Sub => x - y,
                    BinOp::Mul => x * y,
                    BinOp::Div => x / y,
                }),
                (V::Str(x), V::Str(y), BinOp::Add) => V::Str(format!("{x}{y}")),
                (x, y, _) => return Err(format!("cannot compute {x} and {y} with arithmetic")),
            }
        }
    })
}

fn eval_cond(c: &CondPlan, out: &[String], vars: &BTreeMap<String, V>) -> Result<bool, String> {
    let is_err = |v: &V| matches!(v, V::Variant(n, _) if n == "Err");
    match c {
        CondPlan::Compare(a, cmp, b) => compare(&eval(a, out, vars)?, *cmp, &eval(b, out, vars)?),
        CondPlan::IsError(a, kind) => {
            let v = eval(a, out, vars)?;
            Ok(match kind {
                None => is_err(&v),
                Some(k) => value::matches(&V::Error(k.clone(), vec![]), &v, false),
            })
        }
        CondPlan::IsOk(a) => Ok(!is_err(&eval(a, out, vars)?)),
    }
}

/// Whether a plan needs the Rust code (else it can be computed before building).
fn needs_rust(p: &Plan) -> bool {
    match p {
        Plan::Rust(_) => true,
        Plan::Lit(_) | Plan::Var(_) | Plan::Val(_) => false,
        Plan::Neg(x) | Plan::Abs(x) | Plan::Len(x) => needs_rust(x),
        Plan::Bin(_, a, b) => needs_rust(a) || needs_rust(b),
    }
}

fn cond_needs_rust(c: &CondPlan) -> bool {
    match c {
        CondPlan::Compare(a, _, b) => needs_rust(a) || needs_rust(b),
        CondPlan::IsError(a, _) | CondPlan::IsOk(a) => needs_rust(a),
    }
}

// ---------------------------------------------------------------------------------------------
// Generated cases for rules.

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }
}

const TEXT_ALPHABET: &str = "0123456789+-*/(). abcxyz";

fn default_gen(t: &Type) -> Option<G> {
    Some(match t {
        Type::Number => G::Number { lo: -1000.0, hi: 1000.0 },
        Type::Int => G::Int { lo: -1000, hi: 1000 },
        Type::Text => G::Text { alphabet: TEXT_ALPHABET.into(), max: 12 },
        Type::Bool => G::Bool,
        Type::List { of } => G::List { of: Box::new(default_gen(of)?), max: 5 },
        _ => return None,
    })
}

/// One generated value: as a value, as Rust code, and the Rust type.
fn sample(g: &G, rng: &mut Rng, i: usize, gener: &Gen) -> Result<(V, String, String)> {
    Ok(match g {
        G::Number { lo, hi } => {
            let fixed: Vec<f64> =
                [0.0, 1.0, -1.0, 0.5, *lo, *hi].into_iter().filter(|x| x >= lo && x <= hi).collect();
            let x = if i < fixed.len() {
                fixed[i]
            } else {
                // Round to 6 decimals so a failing case reads well and can be written as an example.
                let raw = lo + (hi - lo) * rng.unit();
                (raw * 1e6).round() / 1e6
            };
            (V::Num(x), format!("{x:?}f64"), "f64".into())
        }
        G::Int { lo, hi } => {
            let fixed: Vec<i64> = [0, 1, -1, *lo, *hi].into_iter().filter(|x| x >= lo && x <= hi).collect();
            let x = if i < fixed.len() { fixed[i] } else { lo + rng.below((hi - lo + 1) as usize) as i64 };
            (V::Num(x as f64), format!("{x}i64"), "i64".into())
        }
        G::Bool => {
            let b = if i < 2 { i == 1 } else { rng.next() & 1 == 1 };
            (V::Bool(b), b.to_string(), "bool".into())
        }
        G::Text { alphabet, max } => {
            let chars: Vec<char> = alphabet.chars().collect();
            let len = if i == 0 { 0 } else { rng.below(max + 1) };
            let s: String = (0..len).map(|_| chars[rng.below(chars.len())]).collect();
            (V::Str(s.clone()), format!("String::from({})", str_lit(&s)), "String".into())
        }
        G::OneOf { values } => {
            let e = &values[if i < values.len() { i } else { rng.below(values.len()) }];
            let (code, ty) = gener.expr(e, None)?;
            let v = literal(e).ok_or_else(|| anyhow!("one_of takes values, `{e}` is not one"))?;
            let ty = ty.unwrap_or("f64".into());
            let ty = if strip_ref(&ty) == "str" {
                return Ok((v, format!("String::from({code})"), "String".into()));
            } else {
                ty
            };
            (v, code, ty)
        }
        G::List { of, max } => {
            let len = rng.below(max + 1);
            let mut vs = vec![];
            let mut codes = vec![];
            let mut ty = String::from("f64");
            for k in 0..len {
                let (v, c, t) = sample(of, rng, k + 7, gener)?;
                vs.push(v);
                codes.push(c);
                ty = t;
            }
            if len == 0 {
                ty = sample(of, &mut Rng(1), 7, gener)?.2;
            }
            (V::List(vs), format!("vec![{}]", codes.join(", ")), format!("Vec<{ty}>"))
        }
    })
}

// ---------------------------------------------------------------------------------------------
// Building the checks of one node.

enum Body {
    Example { call: Plan, cmp: Cmp, expected: Plan },
    Rule { left: Plan, cmp: Cmp, right: Plan, when: Vec<CondPlan>, cases: Vec<BTreeMap<String, V>> },
}

struct Built {
    node: String,
    check: String,
    text: String,
    code: String,
    body: Body,
}

/// A check that could not be generated or built: it fails with why.
fn broken(node: &Node, check: &str, text: &str, why: impl std::fmt::Display) -> CheckResult {
    CheckResult {
        node: node.id.clone(),
        check: check.into(),
        text: text.into(),
        status: Status::Failed,
        ms: 0.0,
        message: Some(format!("cannot run: {why}")),
    }
}

fn leaves_code(codes: &[String]) -> String {
    codes.iter().map(|c| format!("__nodewise_try(|| {c})")).collect::<Vec<_>>().join(", ")
}

/// Code that prints a value of type `ty` as Debug does. Options, Results and lists are taken
/// apart, so a value inside without Debug (a UI `View`) prints as `__Opaque` and the rest can still
/// be compared (`none`, the length of a list).
fn show_code(code: &str, ty: Option<&str>, depth: usize) -> String {
    let v = format!("__v{depth}");
    let (h, a) = ty.map(|t| head_args(strip_ref(t))).unwrap_or_default();
    match (h.as_str(), a.as_slice()) {
        ("Option", [t]) => format!(
            "match &({code}) {{ Some({v}) => format!(\"Some({{}})\", {}), None => String::from(\"None\") }}",
            show_code(&v, Some(t), depth + 1)
        ),
        ("Result", [t, e]) => format!(
            "match &({code}) {{ Ok({v}) => format!(\"Ok({{}})\", {}), Err({v}) => format!(\"Err({{}})\", {}) }}",
            show_code(&v, Some(t), depth + 1),
            show_code(&v, Some(e), depth + 1)
        ),
        ("Vec", [t]) => format!(
            "format!(\"[{{}}]\", ({code}).iter().map(|{v}| {}).collect::<Vec<_>>().join(\", \"))",
            show_code(&v, Some(t), depth + 1)
        ),
        _ => format!("(&__NodewiseW(&({code}))).__nodewise_s()"),
    }
}

fn build_checks(
    project: &Project,
    db: &Db,
    n: &Node,
    c: &Contract,
    out: &mut Vec<Built>,
    done: &mut Vec<CheckResult>,
) {
    let rules = &project.rules;
    for ex in &c.examples {
        let check = format!("example {}", ex.line);
        let text = format!("{} {ex}", if ex.recorded { "recorded" } else { "example" });
        let g = Gen::new(db, rules, n);
        let mut p = Planner { g: &g, codes: vec![] };
        let built = (|| -> Result<Built> {
            let call = p.plan(&ex.call, None)?;
            let expected = p.expected(&ex.expected)?;
            let id = format!("{}|{check}", n.id);
            let code = format!("__nodewise_run({}, &|| vec![{}]);", str_lit(&id), leaves_code(&p.codes));
            Ok(Built {
                node: n.id.clone(),
                check: check.clone(),
                text: text.clone(),
                code,
                body: Body::Example { call, cmp: ex.cmp, expected },
            })
        })();
        match built {
            Ok(b) => out.push(b),
            Err(e) => done.push(broken(n, &check, &text, e)),
        }
    }
    // A node with no body yet: its stand-in answers its examples only, so its rules wait.
    let no_body = std::fs::read_to_string(project.root.join(&n.file))
        .is_ok_and(|src| crate::standin::has_no_body(&src, n));
    if no_body {
        if !c.rules.is_empty() {
            done.push(CheckResult {
                node: n.id.clone(),
                check: "body".into(),
                text: "the node has a body".into(),
                status: Status::Failed,
                ms: 0.0,
                message: Some(format!(
                    "no body yet (todo!()): a stand-in answers its examples; its {} rule(s) run once `nodewise.body_set(\"{}\", ...)` writes it",
                    c.rules.len(),
                    n.name
                )),
            });
        }
        return;
    }
    for (ri, r) in c.rules.iter().enumerate() {
        let check = format!("rule {}", r.line);
        let text = format!("rule {r}");
        let built = (|| -> Result<Built> {
            // The rule's variables: names that are no node, no variant, no input of a call.
            let mut names = BTreeSet::new();
            collect_names(&r.left, &mut names);
            collect_names(&r.right, &mut names);
            for w in &r.when {
                match w {
                    Cond::Compare { left, right, .. } => {
                        collect_names(left, &mut names);
                        collect_names(right, &mut names);
                    }
                    Cond::IsError { of, .. } | Cond::IsOk { of } => collect_names(of, &mut names),
                }
            }
            let mut g = Gen::new(db, rules, n);
            let mut gens: Vec<(String, G)> = vec![];
            for name in names {
                let declared = c.gens.iter().find(|d| d.var == name).map(|d| d.generator.clone());
                let from_type = c.ins.iter().find(|p| p.name == name).and_then(|p| default_gen(&p.ty));
                let is_thing = g.resolve_call(&name).is_some()
                    || db
                        .nodes
                        .iter()
                        .any(|t| t.kind == Kind::Type && t.members.iter().any(|(m, _)| same_name(m, &name)));
                match declared.or(from_type) {
                    Some(gener) => gens.push((name, gener)),
                    None if !is_thing && name.len() <= 2 => {
                        gens.push((name, G::Number { lo: -1000.0, hi: 1000.0 }))
                    }
                    None => {}
                }
            }
            let mut rng = Rng(project.rules.checks.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15)
                ^ (ri as u64 + 1)
                ^ fp_seed(&n.id));
            for (name, gener) in &gens {
                let (_, _, ty) = sample(gener, &mut Rng(3), 9, &g)?;
                g.vars.insert(name.clone(), ty);
            }
            let mut p = Planner { g: &g, codes: vec![] };
            let left = p.plan(&r.left, None)?;
            let right = p.plan(&r.right, None)?;
            let when = r.when.iter().map(|w| p.cond(w)).collect::<Result<Vec<_>>>()?;
            // Cases: as many as the rules file asks, skipping those a `when` without code refuses.
            let want = project.rules.checks.rule_cases.max(1) as usize;
            let mut cases = vec![];
            let mut rows = vec![];
            let mut tries = 0;
            while cases.len() < if gens.is_empty() { 1 } else { want } && tries < want * 20 {
                let i = tries;
                tries += 1;
                let mut vars = BTreeMap::new();
                let mut codes = vec![];
                for (name, gener) in &gens {
                    let (v, code, _) = sample(gener, &mut rng, i, &g)?;
                    vars.insert(name.clone(), v);
                    codes.push(code);
                }
                let refused = when
                    .iter()
                    .filter(|w| !cond_needs_rust(w))
                    .any(|w| eval_cond(w, &[], &vars) == Ok(false));
                if refused {
                    continue;
                }
                cases.push(vars);
                rows.push(format!("({},)", codes.join(", ")));
            }
            if cases.is_empty() {
                bail!("no generated case meets its `when`; give its variables a `gen` line");
            }
            let id = format!("{}|{check}", n.id);
            let leaves = leaves_code(&p.codes);
            let code = if gens.is_empty() {
                format!("__nodewise_run(&format!(\"{{}}#0\", {}), &|| vec![{leaves}]);", str_lit(&id))
            } else {
                let names: Vec<&str> = gens.iter().map(|(n, _)| n.as_str()).collect();
                let types: Vec<String> = names.iter().map(|n| g.qualify(&g.vars[*n])).collect();
                format!(
                    "{{ let __data: Vec<({},)> = vec![{}];\n    for (__i, __row) in __data.iter().enumerate() {{ let ({},) = __row.clone(); __nodewise_run(&format!(\"{{}}#{{}}\", {}, __i), &|| vec![{leaves}]); }} }}",
                    types.join(", "),
                    rows.join(", "),
                    names.join(", "),
                    str_lit(&id)
                )
            };
            Ok(Built {
                node: n.id.clone(),
                check: check.clone(),
                text: text.clone(),
                code,
                body: Body::Rule { left, cmp: r.cmp, right, when, cases },
            })
        })();
        match built {
            Ok(b) => out.push(b),
            Err(e) => done.push(broken(n, &check, &text, e)),
        }
    }
}

/// Contracts inherit: a base method's examples and rules, run for each implementer of its family.
/// `self` in them is a value of the implementer (`{}`: a type with no fields; one with fields cannot
/// be made here and is said so). An override's checks carry its own id (a change to it runs them for
/// it alone); a type that takes the default carries the base's id.
fn inherited_checks(
    project: &Project,
    db: &Db,
    base: &Node,
    out: &mut Vec<Built>,
    done: &mut Vec<CheckResult>,
) {
    let Some(cref) = &base.contract else { return };
    let short = base.name.rsplit('.').next().unwrap_or(&base.name).to_string();
    let Some(owner) = base.owner.clone() else { return };
    let overs = db.overrides_of(base);
    // The implementers: those with an override, and (a trait's method with a default) those without.
    let mut kinds: BTreeMap<String, Option<&Node>> = BTreeMap::new();
    for o in &overs {
        kinds.insert(o.owner.clone().unwrap_or_default(), Some(*o));
    }
    if !db.js && base.body.end_byte > base.body.start_byte {
        for x in db.nodes.iter().filter(|x| {
            x.trait_impl.as_deref().map(crate::rust::base_type).as_deref() == Some(owner.as_str())
        }) {
            if let Some(t) = &x.owner {
                kinds.entry(t.clone()).or_insert(None);
            }
        }
    }
    for (ty, over) in kinds {
        let ty_node = db.nodes.iter().find(|t| t.name == ty && t.kind == Kind::Type && t.krate == base.krate);
        let label = |check: &str| format!("{check} (inherited from {}, for {ty})", base.name);
        if ty_node.is_some_and(|t| !t.members.is_empty()) && cref.text.contains("self") {
            done.push(CheckResult {
                node: over.map_or(base.id.clone(), |o| o.id.clone()),
                check: label("self"),
                text: format!("a {ty} for `self`"),
                status: Status::Failed,
                ms: 0.0,
                message: Some(format!("cannot run: {ty} has fields, and nodewise makes `self` only for a type without them; write {ty}'s own examples in {ty}.{short}'s contract")),
            });
            continue;
        }
        // The base's lines, as the implementer's: its name, and `self` its value.
        let text = cref.text.replacen(&base.name, &format!("{ty}.{short}"), 1);
        let text: String = text
            .lines()
            .map(|l| {
                let mut s = String::new();
                let mut rest = l;
                while let Some(i) = rest.find("self") {
                    let before = rest[..i].chars().next_back();
                    let after = rest[i + 4..].chars().next();
                    let word = !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                        && !after.is_some_and(|c| c.is_alphanumeric() || c == '_');
                    s.push_str(&rest[..i]);
                    s.push_str(if word { "{}" } else { "self" });
                    rest = &rest[i + 4..];
                }
                s.push_str(rest);
                s
            })
            .collect::<Vec<_>>()
            .join("\n");
        let Ok(mut c) = parse_contract(&text) else { continue };
        let mut target = match over {
            Some(o) => o.clone(),
            None => base.clone(),
        };
        target.owner = Some(ty.clone());
        target.name = format!("{ty}.{short}");
        derive(&mut c, &target);
        let (mut b, mut r) = (vec![], vec![]);
        build_checks(project, db, &target, &c, &mut b, &mut r);
        for mut x in b {
            let old_id = format!("{}|{}", x.node, x.check);
            x.check = label(&x.check);
            x.code = x.code.replace(&str_lit(&old_id), &str_lit(&format!("{}|{}", x.node, x.check)));
            out.push(x);
        }
        for mut x in r {
            x.check = label(&x.check);
            done.push(x);
        }
    }
}

fn fp_seed(s: &str) -> u64 {
    s.bytes().fold(1469598103934665603u64, |h, b| (h ^ b as u64).wrapping_mul(1099511628211))
}

fn collect_names(e: &Expr, out: &mut BTreeSet<String>) {
    match e {
        Expr::Name { name } => {
            out.insert(name.clone());
        }
        Expr::Call { name, args } => {
            if name != "error" {
                for a in args {
                    collect_names(a, out);
                }
            }
        }
        Expr::List { items } => items.iter().for_each(|i| collect_names(i, out)),
        Expr::Record { fields } => fields.iter().for_each(|(_, v)| collect_names(v, out)),
        Expr::Neg { of } => collect_names(of, out),
        Expr::Binary { left, right, .. } => {
            collect_names(left, out);
            collect_names(right, out);
        }
        Expr::Method { target, args, .. } | Expr::Pipe { target, args, .. } => {
            collect_names(target, out);
            args.iter().for_each(|a| collect_names(a, out));
        }
        Expr::Field { target, .. } => collect_names(target, out),
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// The shape check: the contract's `in` and `out` against the signature.

/// `wrappers`: the types the rules file names a reader for (`Signal`): a value in one fits as the
/// value itself.
fn fits(t: &Type, rust: &str, db: &Db, wrappers: &[&str]) -> Result<(), String> {
    let r = strip_ref(rust);
    // std's Result aliases: `fmt::Result` is `Result<(), fmt::Error>`, `io::Result<T>` is
    // `Result<T, io::Error>`.
    let alias = match head_args(r) {
        (h, a) if (h == "fmt::Result" || h == "std::fmt::Result") && a.is_empty() => {
            Some("Result<(), fmt::Error>".to_string())
        }
        (h, a) if (h == "io::Result" || h == "std::io::Result") && a.len() == 1 => {
            Some(format!("Result<{}, io::Error>", a[0]))
        }
        _ => None,
    };
    if let Some(a) = alias {
        return fits(t, &a, db, wrappers);
    }
    // A type alias of the project (`type Spanned = (Token, usize)`) is what it stands for.
    if let Some(rhs) =
        db.nodes.iter().find(|n| n.kind == Kind::Type && n.name == head_args(r).0).and_then(alias_of)
        && !matches!(t, Type::Named { name } if same_name(name, &head_args(r).0))
    {
        return fits(t, &rhs, db, wrappers);
    }
    // `impl Termination` fits the named type `Termination`.
    let r = r.strip_prefix("impl ").map(|x| x.rsplit("::").next().unwrap_or(x).trim()).unwrap_or(r);
    let (h, a) = head_args(r);
    if wrappers.contains(&h.as_str()) && a.len() == 1 && fits(t, &a[0], db, wrappers).is_ok() {
        return Ok(());
    }
    let ok = match t {
        Type::Number => rustgen::is_float(r) || rustgen::is_int(r),
        Type::Int => rustgen::is_int(r),
        Type::Text => matches!(r, "str" | "String" | "char") || r.ends_with("str"),
        Type::Bool => r == "bool",
        Type::None => r == "()" || r.is_empty(),
        Type::List { of } => {
            if matches!(h.as_str(), "Vec" | "VecDeque") && !a.is_empty() {
                return fits(of, &a[0], db, wrappers);
            }
            // A tuple `(f32, f32)` is a list of values that all fit.
            if let Some(inner) = r.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
                let items = rustgen::split_top(inner);
                return if !items.is_empty() && items.iter().all(|i| fits(of, i, db, wrappers).is_ok()) {
                    Ok(())
                } else {
                    Err(format!("`{t}` does not fit `{rust}`"))
                };
            }
            r.starts_with('[')
        }
        Type::Option { of } => {
            if h == "Option" && !a.is_empty() {
                return fits(of, &a[0], db, wrappers);
            }
            false
        }
        Type::Map { .. } => h.ends_with("Map"),
        Type::Named { name } => {
            let inner = if h == "Box" && !a.is_empty() { head_args(&a[0]).0 } else { h.clone() };
            // `fmt::Formatter` is the type `Formatter`.
            let inner = inner.rsplit("::").next().unwrap_or(&inner).to_string();
            same_name(&inner, name)
                || db
                    .nodes
                    .iter()
                    .any(|n| n.kind == Kind::Type && n.name == inner && same_name(&n.name, name))
        }
        Type::Tuple { of } => match r.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
            Some(inner) => {
                let items = rustgen::split_top(inner);
                if items.len() != of.len() {
                    return Err(format!("`{t}` has {} values, `{rust}` {}", of.len(), items.len()));
                }
                for (ty, item) in of.iter().zip(&items) {
                    fits(ty, item, db, wrappers)?;
                }
                return Ok(());
            }
            None => false,
        },
        Type::Record { fields } => {
            let plain = rustgen::is_int(r)
                || rustgen::is_float(r)
                || matches!(r, "bool" | "str" | "String" | "char" | "()");
            let seq =
                r.starts_with('(') || r.starts_with('[') || matches!(h.as_str(), "Vec" | "Option" | "Result");
            match db.nodes.iter().find(|n| n.kind == Kind::Type && n.name == h) {
                // A struct of the project: every field of the record is one of its fields.
                Some(st) if alias_of(st).is_none() => {
                    for (k, _) in fields {
                        if !st.members.iter().any(|(m, _)| same_name(m, k)) {
                            return Err(format!(
                                "`{t}`: {} has no field `{k}`; it has {}",
                                st.name,
                                st.members.iter().map(|m| m.0.as_str()).collect::<Vec<_>>().join(", ")
                            ));
                        }
                    }
                    true
                }
                _ => !plain && !seq,
            }
        }
        Type::Enum { variants } => {
            let plain = rustgen::is_int(r)
                || rustgen::is_float(r)
                || matches!(r, "bool" | "str" | "String" | "char" | "()");
            let seq =
                r.starts_with('(') || r.starts_with('[') || matches!(h.as_str(), "Vec" | "Option" | "Result");
            match db.nodes.iter().find(|n| n.kind == Kind::Type && n.name == h) {
                Some(et) if alias_of(et).is_none() => {
                    for v in variants {
                        if !et.members.iter().any(|(m, _)| same_name(m, &v.name)) {
                            return Err(format!("`{}` is not a variant of {}", v.name, et.name));
                        }
                    }
                    true
                }
                _ => !plain && !seq,
            }
        }
        Type::Error { variants } => {
            let et = db.nodes.iter().find(|n| n.kind == Kind::Type && n.name == h);
            if let Some(et) = et {
                for v in variants {
                    if !et.members.iter().any(|(m, _)| same_name(m, &v.name)) {
                        return Err(format!(
                            "error `{}` is not a variant of {}; it has {}",
                            v.name,
                            et.name,
                            et.members.iter().map(|m| value::snake(&m.0)).collect::<Vec<_>>().join(", ")
                        ));
                    }
                }
            }
            true
        }
        Type::Choice { of } => {
            let errs: Vec<&Type> = of.iter().filter(|t| matches!(t, Type::Error { .. })).collect();
            let oks: Vec<&Type> = of.iter().filter(|t| !matches!(t, Type::Error { .. })).collect();
            if !errs.is_empty() {
                if h != "Result" || a.len() != 2 {
                    return Err(format!(
                        "the contract says it can fail, the code returns `{rust}`, not a Result with two types"
                    ));
                }
                for e in errs {
                    fits(e, &a[1], db, wrappers)?;
                }
                if let [one] = oks.as_slice() {
                    return fits(one, &a[0], db, wrappers);
                }
                return Ok(());
            }
            of.iter().any(|t| fits(t, rust, db, wrappers).is_ok())
        }
    };
    if ok { Ok(()) } else { Err(format!("`{t}` does not fit `{rust}`")) }
}

/// A Rust type as a contract type: what a contract says when it says nothing.
pub fn rust_type(t: &str) -> Type {
    let r = strip_ref(t);
    let (h, a) = head_args(r);
    if rustgen::is_float(r) {
        return Type::Number;
    }
    if rustgen::is_int(r) {
        return Type::Int;
    }
    match (h.as_str(), a.as_slice()) {
        ("str" | "String" | "char", _) => Type::Text,
        ("bool", _) => Type::Bool,
        ("()", _) => Type::None,
        ("Vec" | "VecDeque", [x]) => Type::List { of: Box::new(rust_type(x)) },
        ("Option", [x]) => Type::Option { of: Box::new(rust_type(x)) },
        ("Box", [x]) => rust_type(x),
        _ if r.starts_with('[') => Type::List {
            of: Box::new(rust_type(
                r.trim_start_matches('[').split(';').next().unwrap_or("").trim_end_matches(']'),
            )),
        },
        _ if r.starts_with('(') && r.ends_with(')') && r.len() > 2 => {
            Type::Tuple { of: rustgen::split_top(&r[1..r.len() - 1]).iter().map(|x| rust_type(x)).collect() }
        }
        _ => Type::Named { name: h.rsplit("::").next().unwrap_or(&h).to_string() },
    }
}

/// Fills what a contract leaves to the code: its inputs and output from the signature.
pub fn derive(c: &mut Contract, n: &Node) {
    if c.ins.is_empty() && matches!(n.kind, Kind::Function | Kind::Method) {
        c.ins = n
            .params
            .iter()
            .map(|p| nodewise_contract::Param {
                name: p.name.clone(),
                ty: if p.name == "self" {
                    Type::Named { name: n.owner.clone().unwrap_or_default() }
                } else {
                    rust_type(&p.ty)
                },
            })
            .collect();
    }
    if c.out.is_none() {
        c.out = n.returns.as_deref().map(rust_type);
    }
}

/// What a type alias stands for: `(Token, usize)` for `type Spanned = (Token, usize);`.
fn alias_of(n: &Node) -> Option<String> {
    let sig = n.signature.trim();
    let at = sig.find("type ")?;
    let (_, rhs) = sig[at..].split_once('=')?;
    Some(rhs.trim().trim_end_matches(';').trim().to_string())
}

/// Whether the shape a contract writes fits the code.
pub fn shape_ok(n: &Node, c: &Contract, db: &Db, wrappers: &[&str]) -> bool {
    shape_check(n, c, db, wrappers).status == Status::Passed
}

fn shape_check(n: &Node, c: &Contract, db: &Db, wrappers: &[&str]) -> CheckResult {
    let mut problems = vec![];
    let expect_name = n.name.clone();
    if !same_name(&c.name, &expect_name) && !same_name(&c.name, n.name.rsplit('.').next().unwrap_or("")) {
        problems.push(format!("the contract is named `{}`, the node `{}`", c.name, n.name));
    }
    match n.kind {
        Kind::Function | Kind::Method | Kind::Component => {
            let params: Vec<&nodewise_core::db::Param> = n.params.iter().collect();
            // No `in` line: the inputs are the code's.
            if !c.ins.is_empty() {
                if c.ins.len() != params.len() && !(n.kind == Kind::Component && c.ins.is_empty()) {
                    problems.push(format!(
                        "`in` has {} inputs, the code takes {} ({})",
                        c.ins.len(),
                        params.len(),
                        params.iter().map(|p| format!("{}: {}", p.name, p.ty)).collect::<Vec<_>>().join(", ")
                    ));
                } else {
                    for (ci, p) in c.ins.iter().zip(&params) {
                        let rt =
                            if p.name == "self" { n.owner.clone().unwrap_or_default() } else { p.ty.clone() };
                        if let Err(e) = fits(&ci.ty, &rt, db, wrappers) {
                            problems.push(format!("input `{}`: {e}", ci.name));
                        }
                    }
                }
            }
            let ret = n
                .returns
                .clone()
                .map(|r| rustgen::replace_word(&r, "Self", n.owner.as_deref().unwrap_or("Self")));
            if n.kind != Kind::Component {
                match (&c.out, ret.as_deref()) {
                    (None, None) => {}
                    (None, Some(r)) if r.trim() == "()" => {}
                    // No `out` line: the output is the code's.
                    (None, Some(_)) => {}
                    (Some(t), None) if *t != Type::None => {
                        problems.push(format!("`out {t}`, the code returns nothing"))
                    }
                    (Some(t), Some(r)) => {
                        if let Err(e) = fits(t, r, db, wrappers) {
                            problems.push(format!("output: {e}"));
                        }
                    }
                    _ => {}
                }
            }
        }
        Kind::Type => {
            let alias = alias_of(n);
            if let (Some(decl), Some(rhs)) =
                (c.types.iter().find(|d| same_name(&d.name, &n.name)), alias.as_deref())
            {
                if let Err(e) = fits(&decl.ty, rhs, db, wrappers) {
                    problems.push(format!("type {}: {e}", n.name));
                }
            } else if let Some(decl) = c.types.iter().find(|d| same_name(&d.name, &n.name)) {
                let have: Vec<&str> = n.members.iter().map(|m| m.0.as_str()).collect();
                let declared: Vec<String> = match &decl.ty {
                    Type::Enum { variants } | Type::Error { variants } => {
                        variants.iter().map(|v| v.name.clone()).collect()
                    }
                    Type::Record { fields } => fields.iter().map(|f| f.0.clone()).collect(),
                    _ => vec![],
                };
                for d in &declared {
                    if !have.iter().any(|h| same_name(h, d)) {
                        problems.push(format!("`{d}` is in the contract, not in the code"));
                    }
                }
                let public_members = n.owner.as_deref() == Some("enum") || declared.len() == have.len();
                if public_members {
                    for h in &have {
                        if !declared.iter().any(|d| same_name(h, d)) {
                            problems
                                .push(format!("`{}` is in the code, not in the contract", value::snake(h)));
                        }
                    }
                }
            }
        }
        Kind::Constant | Kind::Manifest | Kind::BuildScript | Kind::Test | Kind::Macro => {}
    }
    CheckResult {
        node: n.id.clone(),
        check: "shape".into(),
        text: "in/out against the signature".into(),
        status: if problems.is_empty() { Status::Passed } else { Status::Failed },
        ms: 0.0,
        message: (!problems.is_empty()).then(|| problems.join("; ")),
    }
}

// ---------------------------------------------------------------------------------------------
// Running.

const RUNTIME: &str = r#"
use std::panic::{AssertUnwindSafe, catch_unwind};

fn __nodewise_msg(e: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = e.downcast_ref::<&str>() { s.to_string() }
    else if let Some(s) = e.downcast_ref::<String>() { s.clone() }
    else { "a panic".to_string() }
}

// Debug when the type has it, else `__Opaque` (autoref specialisation: the first impl is found
// first when it applies).
struct __NodewiseW<'a, T>(&'a T);
trait __NodewiseDbg { fn __nodewise_s(&self) -> String; }
impl<T: std::fmt::Debug> __NodewiseDbg for __NodewiseW<'_, T> { fn __nodewise_s(&self) -> String { format!("{:?}", self.0) } }
trait __NodewiseOpaque { fn __nodewise_s(&self) -> String; }
impl<T> __NodewiseOpaque for &__NodewiseW<'_, T> { fn __nodewise_s(&self) -> String { String::from("__Opaque") } }

fn __nodewise_try(f: impl FnOnce() -> String) -> String {
    match catch_unwind(AssertUnwindSafe(f)) { Ok(s) => s, Err(e) => format!("\u{1}PANIC {}", __nodewise_msg(&e)) }
}

fn __nodewise_json(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""), '\\' => o.push_str("\\\\"), '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"), '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn __nodewise_run(id: &str, f: &dyn Fn() -> Vec<String>) {
    let t = std::time::Instant::now();
    let out = __nodewise_try(|| { let v = f(); let items: Vec<String> = v.iter().map(|s| __nodewise_json(s)).collect(); format!("[{}]", items.join(",")) });
    let us = t.elapsed().as_micros();
    let out = if out.starts_with('\u{1}') { format!("[{}]", __nodewise_json(&out)) } else { out };
    println!("NODEWISE\t{}\t{}\t{}", id, us, out);
}
"#;

/// How a run differs from a plain `nodewise check`: the copy it builds in, edits on top (wrappers),
/// nodes replaced by stand-ins (an isolated build).
#[derive(Default)]
pub struct RunOpts {
    pub work: String,
    pub extra_edits: Vec<Edit>,
    pub extra_files: BTreeMap<String, String>,
    pub standins: Vec<String>,
    /// Lines the run printed that are not check results (traces), collected here.
    pub keep_lines_with: Option<String>,
}

/// Generates, builds and runs the checks of `nodes`. Returns the results, per node.
pub fn run(project: &Project, db: &Db, nodes: &[String]) -> Result<Vec<CheckResult>> {
    Ok(run_with(project, db, nodes, &RunOpts { work: "check".into(), ..Default::default() })?.0)
}

/// `run`, with options; also returns the printed lines that start with `keep_lines_with`.
pub fn run_with(
    project: &Project,
    db: &Db,
    nodes: &[String],
    opts: &RunOpts,
) -> Result<(Vec<CheckResult>, Vec<String>)> {
    let mut kept: Vec<String> = vec![];
    let mut results: Vec<CheckResult> = vec![];
    let mut built: Vec<Built> = vec![];
    let wrappers: Vec<&str> = project.rules.rust.readers.keys().map(String::as_str).collect();
    // Every check of the packages the nodes are in goes into the generated file, and the run picks
    // the nodes asked for (`NODEWISE_NODES`): the file, and so the test program, stays the same whichever
    // nodes are checked, and a program built for these sources is kept and run again.
    let wanted: BTreeSet<String> = nodes.iter().cloned().collect();
    let pkgs: BTreeSet<String> = nodes
        .iter()
        .filter_map(|id| db.node(id))
        .filter_map(|n| work::package_of(project, &n.file).ok().map(|p| p.0))
        .collect();
    let mut universe: Vec<String> = nodes.to_vec();
    for n in db.nodes.iter() {
        if n.contract.is_some()
            && !wanted.contains(&n.id)
            && work::package_of(project, &n.file).is_ok_and(|p| pkgs.contains(&p.0))
        {
            universe.push(n.id.clone());
        }
    }
    for id in &universe {
        let n = db.node(id).ok_or_else(|| anyhow!("no node {id}"))?;
        let Some(cref) = &n.contract else {
            // No contract block: the shape is the code's, and there is nothing more to run.
            if n.kind.needs_contract() {
                results.push(CheckResult {
                    node: n.id.clone(),
                    check: "shape".into(),
                    text: "in/out from the signature".into(),
                    status: Status::Passed,
                    ms: 0.0,
                    message: Some("no contract block: its shape is the code's".into()),
                });
            }
            continue;
        };
        let mut c = match parse_contract(&cref.text) {
            Ok(c) => c,
            Err(e) => {
                results.push(broken(n, "contract", "the contract block", format!("it does not parse: {e}")));
                continue;
            }
        };
        results.push(shape_check(n, &c, db, &wrappers));
        // A method others override or inherit: its contract runs for each of them too. A trait's
        // method runs only through its implementers (a trait has no value of its own).
        let trait_method = !db.js
            && n.kind == Kind::Method
            && db.nodes.iter().any(|t| {
                Some(&t.name) == n.owner.as_ref() && t.kind == Kind::Type && t.signature.contains("trait ")
            });
        if n.kind == Kind::Method {
            inherited_checks(project, db, n, &mut built, &mut results);
        }
        if trait_method {
            continue;
        }
        derive(&mut c, n);
        build_checks(project, db, n, &c, &mut built, &mut results);
    }
    if built.is_empty() {
        return Ok((results, kept));
    }
    let mut by_pkg: BTreeMap<(String, String, bool, String), Vec<Built>> = BTreeMap::new();
    for b in built {
        let n = db.node(&b.node).unwrap();
        let (pkg, dir, lib) = work::package_of(project, &n.file)?;
        by_pkg.entry((pkg, dir, lib, n.krate.clone())).or_default().push(b);
    }
    let base = work::base_edits(project, db)?;
    let mut stand = crate::standin::edits(project, db)?;
    let mut edits = base;
    edits.append(&mut stand);
    for id in &opts.standins {
        let n = db.node(id).ok_or_else(|| anyhow!("no node {id}"))?;
        if !edits.iter().any(|e| e.file == n.file && e.start == n.body.start_byte) {
            edits.push(Edit {
                file: n.file.clone(),
                start: n.body.start_byte,
                end: n.body.end_byte,
                text: crate::standin::body(db, project, n),
            });
        }
    }
    edits.extend(opts.extra_edits.iter().cloned());
    for ((pkg, dir, lib, _krate), mut checks) in by_pkg {
        let root_file = format!("{dir}/src/{}", if lib { "lib.rs" } else { "main.rs" });
        let root_len = std::fs::metadata(project.root.join(&root_file))
            .with_context(|| format!("reading {root_file}"))?
            .len() as usize;
        let mut my_edits = edits.clone();
        my_edits.push(Edit {
            file: root_file.clone(),
            start: root_len,
            end: root_len,
            text: "\n#[cfg(test)]\nmod __nodewise_checks;\n".into(),
        });
        let gen_file = format!("{dir}/src/__nodewise_checks.rs");
        for round in 0..5 {
            // The file, and which lines hold which check.
            let mut text = String::from(
                "// Generated by nodewise from the contracts. Not committed; rewritten on every `nodewise check`.\n#![allow(unused, clippy::all, non_snake_case, unused_parens)]\n",
            );
            for l in &project.rules.rust.test_prelude {
                text.push_str(l);
                text.push('\n');
            }
            text.push_str(RUNTIME);
            // The crate's traits in scope (as `_`), so a method of one is called as `x.m()`.
            for t in db.nodes.iter().filter(|t| {
                t.krate == _krate
                    && t.kind == Kind::Type
                    && t.signature.contains("trait ")
                    && (t.public || t.module.is_empty())
                    && !nodewise_core::rust::is_integration_test(&t.file, &t.module)
            }) {
                let path = if t.module.is_empty() {
                    format!("crate::{}", t.name)
                } else {
                    format!("crate::{}::{}", t.module, t.name)
                };
                text.push_str(&format!("#[allow(unused_imports)]\nuse {path} as _;\n"));
            }
            // One function per node; `run` calls those `NODEWISE_NODES` names (all when unset).
            let mut lines: Vec<(usize, usize)> = vec![(0, 0); checks.len()];
            let mut at = text.lines().count() + 1;
            let mut by_node: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
            for (i, c) in checks.iter().enumerate() {
                by_node.entry(c.node.as_str()).or_default().push(i);
            }
            let mut dispatch = String::new();
            for (k, (node, idxs)) in by_node.into_iter().enumerate() {
                text.push_str(&format!("fn __nodewise_n{k}() {{\n"));
                at += 1;
                for i in idxs {
                    let n = checks[i].code.lines().count().max(1);
                    lines[i] = (at, at + n - 1);
                    at += n;
                    text.push_str(&checks[i].code);
                    text.push('\n');
                }
                text.push_str("}\n");
                at += 1;
                dispatch.push_str(&format!("    if __want({node:?}) {{ __nodewise_n{k}(); }}\n"));
            }
            text.push_str("\n#[test]\nfn run() {\n    std::panic::set_hook(Box::new(|_| {}));\n    let __only: Option<Vec<String>> = std::env::var(\"NODEWISE_NODES\").ok().map(|s| s.lines().map(String::from).collect());\n    let __want = |id: &str| __only.as_ref().is_none_or(|o| o.iter().any(|x| x == id));\n");
            match project.rules.rust.wrapper(&pkg) {
                Some(w) => text.push_str(&w.replace("{}", &dispatch)),
                None => text.push_str(&dispatch),
            }
            text.push_str("}\n");
            let mut extra = opts.extra_files.clone();
            extra.insert(gen_file.clone(), text);
            let w = work::prepare(project, &opts.work, &my_edits, &extra)?;
            let mut args = vec!["test", "-p", pkg.as_str(), "--message-format=json"];
            if let Some(prof) = &project.rules.build.profile {
                args.push("--profile");
                args.push(prof.as_str());
            }
            if lib {
                args.push("--lib");
            }
            // (`cargo test` with no target option builds what `--tests` does.)
            let features = crate::modules::feature_args(
                project,
                &pkg,
                &[if lib { "--lib" } else { "--tests" }.to_string()],
            );
            args.extend(features.iter().map(String::as_str));
            args.push("--no-run");
            let kind = format!("check-{pkg}");
            // The test program for exactly these sources, flags and environment: kept, and run
            // again without cargo when they come back (a revert, another subset of nodes).
            let key = {
                let mut h = blake3::Hasher::new();
                h.update(w.hash.as_bytes());
                h.update(
                    crate::work::rootless(
                        project,
                        &format!("{args:?}{:?}{root_file}{}", w.env, nodewise_core::builddir::compiler()),
                    )
                    .as_bytes(),
                );
                h.finalize().to_hex()[..32].to_string()
            };
            let cached = bin_cache(project).join(format!("{pkg}-{key}"));
            let (build_stdout, build_ms) = if cached.is_file() {
                crate::checking::kept_program(&format!("the test program of {pkg}"));
                let _ = std::fs::File::options()
                    .append(true)
                    .open(&cached)
                    .and_then(|f| f.set_modified(std::time::SystemTime::now()));
                (String::new(), 0.0)
            } else {
                crate::checking::built_program(&format!("the test program of {pkg}"));
                let (mut out, mut ms, _) =
                    work::run_queued(project, "build checks", !work::is_warm(project, &kind), |big| {
                        work::cargo(&w, &args, big)
                    })?;
                // A unit that no longer fits those it was built with (units mixed between build
                // folders, or some deleted): rustc says it cannot find the crate. Its units are built
                // again, once.
                if !out.status.success() {
                    let missing = work::missing_crates(&String::from_utf8_lossy(&out.stdout));
                    if !missing.is_empty() && work::forget_units(&w, &missing) > 0 {
                        let (again, more, _) = work::run_queued(project, "build checks", true, |big| {
                            work::cargo(&w, &args, big)
                        })?;
                        out = again;
                        ms += more;
                    }
                }
                let text = String::from_utf8_lossy(&out.stdout).to_string();
                let exe = text
                    .lines()
                    .filter(|l| l.starts_with('{'))
                    .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                    .filter(|v| {
                        v["reason"] == "compiler-artifact"
                            && v["profile"]["test"] == true
                            && v["target"]["src_path"].as_str().is_some_and(|p| p.ends_with(&root_file))
                    })
                    .find_map(|v| v["executable"].as_str().map(std::path::PathBuf::from));
                if let Some(exe) = exe.filter(|_| out.status.success()) {
                    std::fs::create_dir_all(bin_cache(project))?;
                    let tmp = cached.with_extension("new");
                    let _ = std::fs::remove_file(&tmp);
                    if std::fs::hard_link(&exe, &tmp).is_err() {
                        std::fs::copy(&exe, &tmp)?;
                    }
                    std::fs::rename(&tmp, &cached)?;
                    prune_bin_cache(project);
                } else if work::read_cargo_output(&text).0.is_empty() {
                    let err = format!("{text}\n{}", String::from_utf8_lossy(&out.stderr));
                    let lines: Vec<&str> =
                        err.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('{')).collect();
                    let tail: Vec<&str> =
                        lines.iter().rev().take(15).copied().collect::<Vec<_>>().into_iter().rev().collect();
                    bail!("the checks did not build ({}):\n{}", out.status, tail.join("\n"));
                }
                (text, ms)
            };
            nodewise_core::builddir::after(project, &opts.work);
            let ran = if cached.is_file() && work::read_cargo_output(&build_stdout).0.is_empty() {
                let mut cmd = std::process::Command::new(&cached);
                cmd.args(["__nodewise_checks::run", "--exact", "--nocapture", "--test-threads=1"])
                    .current_dir(w.dir.join(&dir))
                    .env(
                        "NODEWISE_NODES",
                        checks
                            .iter()
                            .filter(|c| wanted.contains(&c.node))
                            .map(|c| c.node.as_str())
                            .collect::<BTreeSet<_>>()
                            .into_iter()
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                for (k, v) in &w.env {
                    cmd.env(k, v);
                    if k == "LIBRARY_PATH" {
                        cmd.env("LD_LIBRARY_PATH", v);
                    }
                }
                Some(
                    crate::timing::part("checks", || cmd.output())
                        .with_context(|| format!("running {}", cached.display()))?,
                )
            } else {
                None
            };
            let stdout = match &ran {
                Some(r) => format!("{build_stdout}\n{}", String::from_utf8_lossy(&r.stdout)),
                None => build_stdout.clone(),
            };
            let (mut errors, other) = work::read_cargo_output(&stdout);
            // `cargo test` stops at the first crate that fails. When that is one this package uses,
            // others it uses may hold errors too: a build that keeps going tells them.
            let own = if dir.is_empty() { "src/".to_string() } else { format!("{dir}/") };
            if errors.iter().any(|e| !e.file.trim_start_matches("./").starts_with(&own)) {
                let mut all: Vec<&str> =
                    args.iter().copied().filter(|a| *a != "test" && *a != "--no-run").collect();
                all.splice(0..0, ["build", "--keep-going"]);
                let (o, _, _) =
                    work::run_queued(project, "build checks", false, |big| work::cargo(&w, &all, big))?;
                for e in work::read_cargo_output(&String::from_utf8_lossy(&o.stdout)).0 {
                    if !errors.iter().any(|x| x.rendered == e.rendered) {
                        errors.push(e);
                    }
                }
            }
            if !errors.is_empty() {
                let in_gen: Vec<&work::CompileError> =
                    errors.iter().filter(|e| e.file.ends_with("__nodewise_checks.rs")).collect();
                if in_gen.len() < errors.len() {
                    // The project itself does not build (a caller that no longer fits a changed
                    // signature): a failed `build` check on each node holding an error, and the
                    // package's checks not run.
                    let mut blamed: BTreeMap<String, Vec<String>> = BTreeMap::new();
                    for e in errors.iter().filter(|e| !e.file.ends_with("__nodewise_checks.rs")) {
                        let file = e.file.trim_start_matches("./");
                        let holder = db
                            .nodes
                            .iter()
                            .filter(|n| {
                                (n.file == file
                                    || file.ends_with(&format!("/{}", n.file))
                                    || n.file.ends_with(file))
                                    && n.span.start_line <= e.line
                                    && e.line <= n.span.end_line
                            })
                            .min_by_key(|n| n.span.end_line - n.span.start_line);
                        let key = holder.map(|n| n.id.clone()).unwrap_or_else(|| checks[0].node.clone());
                        let full = e.rendered.trim_end().to_string();
                        blamed.entry(key).or_default().push(full);
                    }
                    for (id, errs) in &blamed {
                        // Said for another package that uses the same crate.
                        if results.iter().any(|r| {
                            &r.node == id
                                && r.check == "build"
                                && r.message
                                    .as_deref()
                                    .is_some_and(|m| errs.iter().all(|e| m.contains(e.as_str())))
                        }) {
                            continue;
                        }
                        let mut r = broken(
                            db.node(id).unwrap(),
                            "build",
                            "the node compiles",
                            format!("it does not compile:\n{}", errs.join("\n")),
                        );
                        r.status = Status::Failed;
                        results.push(r);
                    }
                    let names = blamed
                        .keys()
                        .map(|i| db.node(i).map(|n| n.name.clone()).unwrap_or(i.clone()))
                        .collect::<Vec<_>>()
                        .join(", ");
                    for c in &checks {
                        let mut r = broken(
                            db.node(&c.node).unwrap(),
                            &c.check,
                            &c.text,
                            format!("not run: {pkg} does not build ({names})"),
                        );
                        r.status = Status::Failed;
                        results.push(r);
                    }
                    break;
                }
                // Drop the checks whose code does not compile, and say why.
                let mut drop = BTreeSet::new();
                for e in &in_gen {
                    if let Some(i) = lines.iter().position(|(a, b)| e.line >= *a && e.line <= *b)
                        && drop.insert(i)
                    {
                        let c = &checks[i];
                        let n = db.node(&c.node).unwrap();
                        results.push(broken(
                            n,
                            &c.check,
                            &c.text,
                            format!("the generated Rust does not compile: {}", e.message),
                        ));
                    }
                }
                if drop.is_empty() {
                    bail!(
                        "the generated checks do not compile:\n{}",
                        in_gen.iter().map(|e| e.rendered.as_str()).collect::<Vec<_>>().join("\n")
                    );
                }
                checks = checks
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| !drop.contains(i))
                    .map(|(_, c)| c)
                    .collect();
                if checks.is_empty() || round == 4 {
                    break;
                }
                continue;
            }
            nodewise_core::log::record(
                project,
                "check-build",
                serde_json::json!({"package": pkg, "ms": build_ms, "checks": checks.len()}),
            )?;
            let mut got: BTreeMap<String, (f64, Vec<String>)> = BTreeMap::new();
            for l in &other {
                if let Some(k) = &opts.keep_lines_with
                    && let Some(at) = l.find(k.as_str())
                {
                    kept.push(l[at..].to_string());
                    continue;
                }
                let Some(at) = l.find("NODEWISE\t") else { continue };
                let mut parts = l[at..].splitn(4, '\t');
                if parts.next() != Some("NODEWISE") {
                    continue;
                }
                let (Some(id), Some(us), Some(json)) = (parts.next(), parts.next(), parts.next()) else {
                    continue;
                };
                let vals: Vec<String> = serde_json::from_str(json).unwrap_or_default();
                // Where a check ended, among the kept lines: what came before it is its own.
                if opts.keep_lines_with.is_some() {
                    kept.push(format!("NODEWISEDONE\t{id}"));
                }
                got.insert(id.to_string(), (us.parse::<f64>().unwrap_or(0.0) / 1000.0, vals));
            }
            if let Some(r) = ran.as_ref().filter(|r| got.is_empty() && !r.status.success()) {
                let err =
                    format!("{}\n{}", String::from_utf8_lossy(&r.stdout), String::from_utf8_lossy(&r.stderr));
                let lines: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
                let tail: Vec<&str> =
                    lines.iter().rev().take(15).copied().collect::<Vec<_>>().into_iter().rev().collect();
                bail!("the checks did not run ({}):\n{}", r.status, tail.join("\n"));
            }
            let before = results.len();
            for c in checks.iter().filter(|c| wanted.contains(&c.node)) {
                results.push(judge(project, db, c, &got));
            }
            // The rebuild: the build alone (a kept program: none).
            let rebuild = build_ms;
            work::mark_warm(project, &kind);
            if let Some(first) = results.get(before).map(|r| r.node.clone()) {
                results.push(rebuild_result(
                    project,
                    &first,
                    &format!("rebuild {pkg}"),
                    rebuild,
                    work::deps_built(&stdout),
                ));
            }
            break;
        }
    }
    // The other nodes of the packages were built along, not asked for; a compile error is kept
    // wherever it is (a node no contract has), since it is why the checks did not run.
    results.retain(|r| wanted.contains(&r.node) || r.check == "build");
    Ok((results, kept))
}

/// Where the test programs are kept: the shared target folder, so worktrees share them.
fn bin_cache(project: &Project) -> std::path::PathBuf {
    project.target_dir().join("nodewise-check-programs")
}

/// Keeps the kept test programs under 1 GB: the least recently used go first.
fn prune_bin_cache(project: &Project) {
    let Ok(rd) = std::fs::read_dir(bin_cache(project)) else { return };
    let mut all: Vec<(std::time::SystemTime, u64, std::path::PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            e.metadata().ok().map(|m| (m.modified().unwrap_or(std::time::UNIX_EPOCH), m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = all.iter().map(|a| a.1).sum();
    all.sort();
    for (_, len, p) in all {
        if total <= 1 << 30 {
            break;
        }
        if std::fs::remove_file(&p).is_ok() {
            total -= len;
        }
    }
}

/// A timed rebuild against `[limits] rebuild_ms`. A cold build (it compiled dependencies into the
/// shared target folder, once per project) is reported but not held to the limit.
pub fn rebuild_result(project: &Project, node: &str, check: &str, ms: f64, deps: usize) -> CheckResult {
    let limit = project.rules.limits.rebuild_ms as f64;
    // The first build of this checkout's own crates (a new worktree or copy) is not a rebuild.
    let marker = project.state_dir().join("built").join(check.replace(' ', "-"));
    // A new nodewise generates the checks anew, which rebuilds them all once: also a first build.
    let me = std::env::current_exe().ok().and_then(|e| e.metadata().ok()).and_then(|m| m.modified().ok());
    let stamp = format!("{} {:?}", env!("CARGO_PKG_VERSION"), me);
    let first = std::fs::read_to_string(&marker).map_or(true, |s| s != stamp);
    let _ = std::fs::create_dir_all(marker.parent().unwrap()).and_then(|_| std::fs::write(&marker, &stamp));
    let (status, message) = if deps > 0 {
        (
            Status::Passed,
            format!(
                "{:.1} s, a cold build: {deps} dependencies built into the shared target folder, once",
                ms / 1000.0
            ),
        )
    } else if first {
        (
            Status::Passed,
            format!(
                "{:.1} s, the first build of this checkout's own crates, or the first since nodewise changed (the dependencies were shared)",
                ms / 1000.0
            ),
        )
    } else if ms > limit {
        // One rebuild over the limit can be the machine (other builds on it): slow only when the
        // last one was over it too.
        let over = marker.with_extension("over");
        if over.exists() {
            (
                Status::Slow,
                format!(
                    "{:.1} s, the limit is {:.1} s, and the rebuild before was over it too (the build itself; the queue's wait is left out)",
                    ms / 1000.0,
                    limit / 1000.0
                ),
            )
        } else {
            let _ = std::fs::write(&over, format!("{ms}"));
            (
                Status::Passed,
                format!(
                    "{:.1} s, over the limit of {:.1} s once (a busy machine?): slow if the next rebuild is over it too",
                    ms / 1000.0,
                    limit / 1000.0
                ),
            )
        }
    } else {
        let _ = std::fs::remove_file(marker.with_extension("over"));
        (Status::Passed, format!("{:.1} s", ms / 1000.0))
    };
    CheckResult {
        node: node.to_string(),
        check: check.to_string(),
        text: "it rebuilds in time".into(),
        status,
        ms,
        message: Some(message),
    }
}

fn judge(project: &Project, db: &Db, c: &Built, got: &BTreeMap<String, (f64, Vec<String>)>) -> CheckResult {
    let id = format!("{}|{}", c.node, c.check);
    let limit = project.rules.limits.logic_test_ms as f64;
    let mut r = CheckResult {
        node: c.node.clone(),
        check: c.check.clone(),
        text: c.text.clone(),
        status: Status::Passed,
        ms: 0.0,
        message: None,
    };
    let stopped = || Some("the run stopped before this check (a crash or an abort in the code)".to_string());
    match &c.body {
        Body::Example { call, cmp, expected } => {
            let Some((ms, out)) = got.get(&id) else {
                r.status = Status::Failed;
                r.message = stopped();
                return r;
            };
            r.ms = *ms;
            if let Some(p) = out.first().and_then(|s| s.strip_prefix("\u{1}PANIC ")) {
                r.status = Status::Failed;
                r.message = Some(crate::standin::explain(p).unwrap_or_else(|| format!("panicked: {p}")));
                return r;
            }
            let vars = BTreeMap::new();
            match (eval(call, out, &vars), eval(expected, out, &vars)) {
                (Ok(g), Ok(w)) => match compare(&g, *cmp, &w) {
                    Ok(true) => {}
                    Ok(false) => {
                        r.status = Status::Failed;
                        r.message = Some(format!("got {}, expected {w}", as_example(&g.to_string())));
                    }
                    Err(e) => {
                        r.status = Status::Failed;
                        r.message = Some(e);
                    }
                },
                (Err(e), _) | (_, Err(e)) => {
                    r.status = Status::Failed;
                    r.message = Some(e);
                }
            }
        }
        Body::Rule { left, cmp, right, when, cases } => {
            let mut ran = 0;
            for (i, vars) in cases.iter().enumerate() {
                let Some((ms, out)) = got.get(&format!("{id}#{i}")) else {
                    r.status = Status::Failed;
                    r.message = stopped();
                    return r;
                };
                r.ms = r.ms.max(*ms);
                let show = || vars.iter().map(|(k, v)| format!("{k} = {v}")).collect::<Vec<_>>().join(", ");
                let mut skip = false;
                for w in when {
                    match eval_cond(w, out, vars) {
                        Ok(true) => {}
                        Ok(false) => skip = true,
                        Err(e) => {
                            r.status = Status::Failed;
                            r.message = Some(format!("for {}: the `when` cannot be computed: {e}", show()));
                            return r;
                        }
                    }
                }
                if skip {
                    continue;
                }
                ran += 1;
                let verdict = (|| -> Result<(bool, V, V), String> {
                    let (a, b) = (eval(left, out, vars)?, eval(right, out, vars)?);
                    Ok((compare(&a, *cmp, &b)?, a, b))
                })();
                match verdict {
                    Ok((true, _, _)) => {}
                    Ok((false, a, b)) => {
                        r.status = Status::Failed;
                        r.message = Some(format!("fails for {}: left is {a}, right is {b}", show()));
                        return r;
                    }
                    Err(e) => {
                        r.status = Status::Failed;
                        r.message = Some(format!("for {}: {e}", show()));
                        return r;
                    }
                }
            }
            if ran == 0 {
                r.status = Status::Failed;
                r.message = Some("no generated case met the `when`; give the variables a `gen` line".into());
                return r;
            }
            // A `when` that throws away most cases tests almost nothing: say so as a failure.
            if !when.is_empty() && ran * 4 < cases.len() && ran < 20 {
                r.status = Status::Failed;
                r.message = Some(format!(
                    "only {ran} of {} generated cases met the `when`: give the variables a `gen` line whose values meet it (`one_of(...)`)",
                    cases.len()
                ));
                return r;
            }
            r.message = Some(format!("{ran} cases"));
        }
    }
    if r.status == Status::Passed && r.ms > limit {
        let _ = db;
        r.status = Status::Slow;
        r.message = Some(format!("{:.1} ms, the limit is {limit} ms", r.ms));
    }
    r
}

// contract as_example
//   example as_example("call {name: \"new\", args: []}") = "{name: \"new\", args: []}"
//   example as_example("[1, 2]") = "[1, 2]"
/// A value as the verdict prints what a call returned: without the type names of its records when
/// the example language reads it that way, so the text can be copied into an example as it is.
fn as_example(v: &str) -> String {
    let u = crate::adopt::unnamed_records(v);
    if u != v && nodewise_contract::parse_contract(&format!("contract x\n  example x() = {u}\n")).is_ok() {
        u
    } else {
        v.to_string()
    }
}

/// A short report: one line per check that did not pass, and the counts.
pub fn report_text(results: &[CheckResult], verbose: bool) -> String {
    let mut s = String::new();
    let mut by_node: BTreeMap<&str, Vec<&CheckResult>> = BTreeMap::new();
    for r in results {
        by_node.entry(&r.node).or_default().push(r);
    }
    // A message many checks share (the package does not build, the harness does not): once, first,
    // with the nodes it stopped; the cause is not lost among its copies.
    let has_build_err =
        results.iter().any(|r| r.status != Status::Passed && (r.check == "build" || r.check == "compile"));
    let is_cascading_not_run = |r: &CheckResult| {
        has_build_err
            && !verbose
            && r.status != Status::Passed
            && r.message
                .as_deref()
                .is_some_and(|m| m.starts_with("cannot run: not run:") && m.contains("does not build"))
    };
    let cascading_count = results.iter().filter(|r| is_cascading_not_run(r)).count();
    let mut seen: Vec<(&str, Vec<&str>, usize)> = vec![];
    for r in results.iter().filter(|r| r.status != Status::Passed && !is_cascading_not_run(r)) {
        let Some(m) = r.message.as_deref() else { continue };
        let short = r.node.split("::").last().unwrap_or(&r.node);
        match seen.iter_mut().find(|(x, _, _)| *x == m) {
            Some((_, nodes, n)) => {
                *n += 1;
                if !nodes.contains(&short) {
                    nodes.push(short);
                }
            }
            None => seen.push((m, vec![short], 1)),
        }
    }
    let shared: Vec<&(&str, Vec<&str>, usize)> =
        seen.iter().filter(|(_, _, n)| *n >= 2 && !verbose).collect();
    for (m, nodes, n) in &shared {
        let names = if nodes.len() > 8 {
            format!("{} and {} more", nodes[..8].join(", "), nodes.len() - 8)
        } else {
            nodes.join(", ")
        };
        let _ = writeln!(s, "FAIL {n} checks of {} nodes ({names}), all with:", nodes.len());
        let _ = writeln!(s, "            {m}");
    }
    let is_shared = |r: &CheckResult| {
        is_cascading_not_run(r)
            || r.message.as_deref().is_some_and(|m| shared.iter().any(|(x, _, _)| *x == m))
    };
    for (node, rs) in &by_node {
        let short = node.split("::").last().unwrap_or(node);
        let bad: Vec<&&CheckResult> = rs.iter().filter(|r| r.status != Status::Passed).collect();
        if bad.is_empty() && !verbose {
            continue;
        }
        // Only the shared message: said above.
        if !verbose && bad.iter().all(|r| is_shared(r)) {
            continue;
        }
        let _ = writeln!(
            s,
            "{} {short}: {}/{} passed",
            if bad.is_empty() { "ok  " } else { "FAIL" },
            rs.len() - bad.len(),
            rs.len()
        );
        for r in rs.iter().filter(|r| verbose || !is_shared(r)) {
            if r.status != Status::Passed || verbose {
                let st = match r.status {
                    Status::Passed => "passed",
                    Status::Failed => "failed",
                    Status::Slow => "slow",
                };
                let _ = writeln!(s, "     {st:<6} {:<11} {}", r.check, r.text);
                if let Some(m) = &r.message
                    && (r.status != Status::Passed || verbose)
                {
                    let _ = writeln!(s, "            {m}");
                }
            }
        }
    }
    if cascading_count > 0 {
        let _ = writeln!(s, "({cascading_count} checks not run because the package did not build)");
    }
    let count = |st: Status| results.iter().filter(|r| r.status == st).count();
    let _ = writeln!(
        s,
        "{} checks: {} passed, {} failed, {} slow",
        results.len(),
        count(Status::Passed),
        count(Status::Failed),
        count(Status::Slow)
    );
    // The code does not compile: said last too, where a reader of the tail looks.
    if let Some(e) = results
        .iter()
        .filter(|r| r.status != Status::Passed)
        .filter_map(|r| r.message.as_deref())
        .find_map(first_compile_error)
    {
        let all: BTreeSet<&str> = results
            .iter()
            .filter_map(|r| r.message.as_deref())
            .flat_map(|m| m.split("\nerror").skip(1))
            .filter(|e| first_compile_error(&format!("error{e}")).is_some())
            .collect();
        let more = if all.len() > 1 {
            format!("and {} more, all", all.len() - 1)
        } else {
            "the whole error is".into()
        };
        let _ = writeln!(s, "the code does not compile: {e} ({more} above)");
    }
    s
}

// contract first_compile_error
//   example first_compile_error("cannot run: it does not compile:\nerror[E0308]: mismatched types\n   --> crates/nodewise/src/hook.rs:603:32\n    |") = "error[E0308]: mismatched types at crates/nodewise/src/hook.rs:603:32"
//   example first_compile_error("the harness does not build:\nerror[E0432]: unresolved import `nsh_core::KeyOptions`\n --> src/keypad.rs:4:5") = "error[E0432]: unresolved import `nsh_core::KeyOptions` at src/keypad.rs:4:5"
//   example first_compile_error("got 3, expected 4") = none
//   example first_compile_error("error: could not compile `nodewise` (bin \"nodewise\") due to 1 previous error") = none
/// The first compiler error in a check's message, with where it is: what the last line of a
/// failed verdict names, so a reader of its tail sees why the code does not build.
pub fn first_compile_error(message: &str) -> Option<String> {
    let mut lines = message.lines();
    let first = lines.by_ref().find(|l| {
        l.starts_with("error[") || (l.starts_with("error: ") && !l.starts_with("error: could not compile"))
    })?;
    let at = lines
        .take(3)
        .find_map(|l| l.trim_start().strip_prefix("--> "))
        .map(|a| format!(" at {}", a.trim()))
        .unwrap_or_default();
    Some(format!("{}{at}", first.trim()))
}
