//! The contract as data.

use serde::{Deserialize, Serialize};

/// One contract: the parsed text of one block.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Contract {
    pub name: String,
    pub ins: Vec<Param>,
    pub out: Option<Type>,
    pub types: Vec<TypeDecl>,
    pub calls: Vec<String>,
    pub examples: Vec<Example>,
    pub gens: Vec<GenDecl>,
    pub rules: Vec<Rule>,
    pub emits: Vec<EventDecl>,
    pub size: Option<Size>,
    pub ui: Vec<UiExample>,
    pub notes: Vec<String>,
    pub exceptions: Vec<Exception>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Param {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: Type,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypeDecl {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: Type,
    pub line: usize,
}

/// A variant of an enum or an error: its name and the types of its payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Variant {
    pub name: String,
    pub payload: Vec<Type>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Type {
    Number,
    Int,
    Text,
    Bool,
    None,
    List {
        of: Box<Type>,
    },
    Map {
        key: Box<Type>,
        value: Box<Type>,
    },
    Option {
        of: Box<Type>,
    },
    Record {
        fields: Vec<(String, Type)>,
    },
    /// `(T, U)`: a tuple.
    Tuple {
        of: Vec<Type>,
    },
    Enum {
        variants: Vec<Variant>,
    },
    Error {
        variants: Vec<Variant>,
    },
    Named {
        name: String,
    },
    Choice {
        of: Vec<Type>,
    },
}

impl Type {
    /// The error part of an output type, if any.
    pub fn error_variants(&self) -> Option<&[Variant]> {
        match self {
            Type::Error { variants } => Some(variants),
            Type::Choice { of } => of.iter().find_map(|t| t.error_variants()),
            _ => None,
        }
    }
    /// The output type without its error part.
    pub fn ok_type(&self) -> &Type {
        match self {
            Type::Choice { of } => of.iter().find(|t| !matches!(t, Type::Error { .. })).unwrap_or(self),
            _ => self,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
}

/// An expression: a value, a call, a variable. Values are expressions with no call of a node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Expr {
    Number {
        value: f64,
    },
    Text {
        value: String,
    },
    Bool {
        value: bool,
    },
    None,
    List {
        items: Vec<Expr>,
    },
    Record {
        fields: Vec<(String, Expr)>,
    },
    /// `(a, b)`: a tuple.
    Tuple {
        items: Vec<Expr>,
    },
    /// A variable, or an enum variant with no payload: which one is decided when it is run.
    Name {
        name: String,
    },
    /// A call of a node, an enum variant with a payload, `error(...)`, or a built-in.
    Call {
        name: String,
        args: Vec<Expr>,
    },
    /// `x.f(a)`: the same as `f(x, a)` for a node `X.f`.
    Method {
        target: Box<Expr>,
        name: String,
        args: Vec<Expr>,
    },
    /// `x |> f(a)`: `f(x, a)`; when `f` gives none, the result is `x`.
    Pipe {
        target: Box<Expr>,
        name: String,
        args: Vec<Expr>,
    },
    Field {
        target: Box<Expr>,
        name: String,
    },
    Neg {
        of: Box<Expr>,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cmp {
    Eq,
    Approx,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Cmp {
    pub fn as_str(self) -> &'static str {
        match self {
            Cmp::Eq => "=",
            Cmp::Approx => "≈",
            Cmp::Ne => "!=",
            Cmp::Lt => "<",
            Cmp::Le => "<=",
            Cmp::Gt => ">",
            Cmp::Ge => ">=",
        }
    }
}

/// `example <call> = <value>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Example {
    pub call: Expr,
    pub cmp: Cmp,
    pub expected: Expr,
    /// The line in the block, 1 = the `contract` line.
    pub line: usize,
    /// `recorded`: what the code returned when nodewise adopted it, not a statement of what it should.
    #[serde(default)]
    pub recorded: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Cond {
    Compare { left: Expr, cmp: Cmp, right: Expr },
    IsError { of: Expr, error: Option<String> },
    IsOk { of: Expr },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub left: Expr,
    pub cmp: Cmp,
    pub right: Expr,
    pub when: Vec<Cond>,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Gen {
    Number { lo: f64, hi: f64 },
    Int { lo: i64, hi: i64 },
    Text { alphabet: String, max: usize },
    Bool,
    OneOf { values: Vec<Expr> },
    List { of: Box<Gen>, max: usize },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GenDecl {
    pub var: String,
    pub generator: Gen,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventDecl {
    pub name: String,
    pub payload: Vec<Type>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Dim {
    Fill,
    Px { value: f64 },
    Min { value: f64 },
    Range { lo: f64, hi: f64 },
}

impl Dim {
    /// Whether a measured length fits; `Fill` fits anything up to the space given (checked elsewhere).
    pub fn fits(&self, v: f64) -> bool {
        match *self {
            Dim::Fill => true,
            Dim::Px { value } => (v - value).abs() <= 0.5,
            Dim::Min { value } => v + 0.5 >= value,
            Dim::Range { lo, hi } => v + 0.5 >= lo && v - 0.5 <= hi,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Size {
    pub width: Dim,
    pub height: Dim,
}

/// A UI element named by kind and visible label: `button("7")`, `row`, `list(3)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Elem {
    pub kind: String,
    pub arg: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiEvent {
    /// `click`, `type`, `key`.
    pub kind: String,
    pub target: Option<Elem>,
    pub value: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    Shows { elems: Vec<Elem> },
    Hides { elems: Vec<Elem> },
    Emits { event: String, args: Vec<Expr> },
    Then { field: String, value: Expr },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiExample {
    /// `at 400 x 300`: the box it renders in (else the app's window).
    #[serde(default)]
    pub stage: Option<(f64, f64)>,
    pub state: Option<Expr>,
    /// The events, in order (`on click(a), click(b)`); none for a plain render.
    pub events: Vec<UiEvent>,
    pub outcomes: Vec<Outcome>,
    pub line: usize,
    /// `recorded`: what the component showed when nodewise adopted it.
    #[serde(default)]
    pub recorded: bool,
}

/// `exception <check>: <reason> [fingerprint <hex>] [needed <expr>]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Exception {
    pub check: String,
    pub reason: String,
    pub fingerprint: Option<String>,
    pub needed: Option<String>,
    pub line: usize,
}
