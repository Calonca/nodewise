//! The parser: one block of text into a `Contract`.

use crate::ParseError;
use crate::ast::*;
use crate::lex::{Tok, lex};

const KEYWORDS: &[&str] = &[
    "in",
    "out",
    "type",
    "calls",
    "example",
    "recorded",
    "gen",
    "rule",
    "emits",
    "size",
    "note",
    "exception",
];

// contract parse_contract
//   recorded parse_contract("contract f\n  example f(1) = [[number(x), 0], t]") = {name: "f", ins: [], out: none, types: [], calls: [], examples: [{call: {name: "f", args: [{value: 1}]}, cmp: eq, expected: {items: [{items: [{name: "number", args: [{name: "x"}]}, {value: 0}]}, {name: "t"}]}, line: 2, recorded: false}], gens: [], rules: [], emits: [], size: none, ui: [], notes: [], exceptions: []}
/// Parses a block's text: a first line `contract <name>`, then one line per item. Comment marks must
/// already be gone (see `extract_blocks`); a line ending in `\` goes on on the next one.
pub fn parse_contract(text: &str) -> Result<Contract, ParseError> {
    let mut c = Contract::default();
    let mut lines = logical_lines(text).into_iter();
    let Some((first_at, first)) = lines.next() else {
        return Err(ParseError::at(1, "empty contract"));
    };
    let name = first
        .trim()
        .strip_prefix("contract")
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .ok_or_else(|| ParseError::at(first_at, "the first line must be `contract <name>`"))?;
    if !name.chars().all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '.') {
        return Err(ParseError::at(first_at, format!("`{name}` is not a node name (`parse`, `Expr.eval`)")));
    }
    c.name = name.to_string();
    let (mut seen_in, mut seen_out) = (false, false);
    for (at, line) in lines {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (kw, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let rest = rest.trim();
        match kw {
            "note" => c.notes.push(rest.to_string()),
            "exception" => c.exceptions.push(exception(rest, at)?),
            _ => {
                let toks = lex(rest, at)?;
                let mut p = P { toks, i: 0, at };
                match kw {
                    "in" => {
                        if seen_in {
                            return Err(ParseError::at(at, "a second `in` line: put all inputs on one"));
                        }
                        seen_in = true;
                        if !p.done() {
                            loop {
                                let name = p.ident("an input's name")?;
                                p.expect(":")?;
                                c.ins.push(Param { name: name.clone(), ty: p.ty()? });
                                if p.is("|") {
                                    return Err(ParseError::at(
                                        at,
                                        format!(
                                            "a choice `A | B` is for `out` only; an input that is a Result is written by its type's name: `in {name}: Result`"
                                        ),
                                    ));
                                }
                                if !p.eat(",") {
                                    break;
                                }
                            }
                        }
                    }
                    "out" => {
                        if seen_out {
                            return Err(ParseError::at(at, "a second `out` line"));
                        }
                        seen_out = true;
                        let t = p.choice_ty()?;
                        c.out = if t == Type::None { None } else { Some(t) };
                    }
                    "type" => {
                        let name = p.ident("a type's name")?;
                        p.expect("=")?;
                        c.types.push(TypeDecl { name, ty: p.choice_ty()?, line: at });
                    }
                    "calls" => loop {
                        let mut n = p.ident("a node's name")?;
                        if p.eat(".") {
                            n = format!("{n}.{}", p.ident("a method's name")?);
                        }
                        c.calls.push(n);
                        if !p.eat(",") {
                            break;
                        }
                    },
                    "example" | "recorded" => {
                        let recorded = kw == "recorded";
                        // `at 400 x 300` (the box a UI example renders in) starts one too.
                        let at_box =
                            p.peek_ident() == Some("at") && matches!(p.toks.get(p.i + 1), Some(Tok::Num(_)));
                        if at_box
                            || p.peek_ident()
                                .is_some_and(|w| ["state", "on", "shows", "hides", "emits"].contains(&w))
                        {
                            let mut u = ui_example(&mut p, recorded)?;
                            u.recorded = recorded;
                            c.ui.push(u);
                        } else {
                            let call = p.expr()?;
                            let cmp = p.cmp()?;
                            if !matches!(cmp, Cmp::Eq | Cmp::Approx) {
                                return Err(ParseError::at(at, "an example uses `=` or `≈`"));
                            }
                            let expected = p.expr()?;
                            c.examples.push(Example { call, cmp, expected, line: at, recorded });
                        }
                    }
                    "gen" => loop {
                        // `gen x: number(0..9), u: one_of(a, b)` and `gen a, b: number(0..9)`.
                        let mut vars = vec![p.ident("a variable")?];
                        while p.eat(",") {
                            vars.push(p.ident("a variable")?);
                        }
                        p.expect(":")?;
                        let generator = p.generator()?;
                        for var in vars {
                            c.gens.push(GenDecl { var, generator: generator.clone(), line: at });
                        }
                        if !p.eat(",") {
                            break;
                        }
                    },
                    "rule" => {
                        let left = p.expr()?;
                        let cmp = p.cmp()?;
                        let right = p.expr()?;
                        let mut when = vec![];
                        if p.eat_word("when") {
                            loop {
                                when.push(p.cond()?);
                                if !p.eat_word("and") {
                                    break;
                                }
                            }
                        }
                        c.rules.push(Rule { left, cmp, right, when, line: at });
                    }
                    "emits" => loop {
                        let name = p.ident("an event's name")?;
                        let mut payload = vec![];
                        if p.eat("(") && !p.eat(")") {
                            loop {
                                payload.push(p.ty()?);
                                if !p.eat(",") {
                                    break;
                                }
                            }
                            p.expect(")")?;
                        }
                        c.emits.push(EventDecl { name, payload });
                        if !p.eat(",") {
                            break;
                        }
                    },
                    "size" => {
                        if c.size.is_some() {
                            return Err(ParseError::at(at, "a second `size` line"));
                        }
                        let width = p.dim()?;
                        if !p.eat_word("x") {
                            return Err(p.err("expected `x` between width and height (`size fill x 110`)"));
                        }
                        c.size = Some(Size { width, height: p.dim()? });
                    }
                    other => {
                        return Err(ParseError::at(
                            at,
                            format!(
                                "unknown line `{other}`; a line starts with one of: {}",
                                KEYWORDS.join(", ")
                            ),
                        ));
                    }
                }
                if !p.done() {
                    return Err(p.err(format!("unexpected `{}` here", p.toks[p.i])));
                }
            }
        }
    }
    Ok(c)
}

/// The block's lines with their line numbers (1-based), continuation lines joined.
fn logical_lines(text: &str) -> Vec<(usize, String)> {
    let mut out: Vec<(usize, String)> = vec![];
    let mut open = false;
    for (i, l) in text.lines().enumerate() {
        let t = l.trim_end();
        let (body, cont) = match t.strip_suffix('\\') {
            Some(b) => (b, true),
            None => (t, false),
        };
        if open {
            let last = out.last_mut().unwrap();
            last.1.push(' ');
            last.1.push_str(body.trim());
        } else {
            out.push((i + 1, body.to_string()));
        }
        open = cont;
    }
    out
}

fn exception(rest: &str, at: usize) -> Result<Exception, ParseError> {
    let (check, tail) =
        rest.split_once(':').ok_or_else(|| ParseError::at(at, "expected `exception <check>: <reason>`"))?;
    let check = check.trim().to_string();
    if check.is_empty() {
        return Err(ParseError::at(at, "an exception names the check it excuses (`slow`, `size`, ...)"));
    }
    let mut reason = tail.trim().to_string();
    let mut needed = None;
    let mut fingerprint = None;
    if let Some(i) = reason.find(" needed ") {
        needed = Some(reason[i + 8..].trim().to_string());
        reason.truncate(i);
    }
    if let Some(i) = reason.find(" fingerprint ") {
        let fp = reason[i + 13..].trim().to_string();
        if !fp.chars().all(|c| c.is_ascii_hexdigit()) || fp.is_empty() {
            return Err(ParseError::at(at, format!("`{fp}` is not a hex fingerprint")));
        }
        fingerprint = Some(fp);
        reason.truncate(i);
    }
    let reason = reason.trim().to_string();
    if reason.is_empty() {
        return Err(ParseError::at(at, "an exception gives a reason"));
    }
    Ok(Exception { check, reason, fingerprint, needed, line: at })
}

fn ui_example(p: &mut P, recorded: bool) -> Result<UiExample, ParseError> {
    let line = p.at;
    // `at 400 x 300`: the box it renders in, in pixels (else the app's window).
    let stage = if p.eat_word("at") {
        let w = p.number()?;
        if !p.eat_word("x") {
            return Err(p.err("write the box as `at <width> x <height>`, e.g. `at 400 x 300`"));
        }
        Some((w, p.number()?))
    } else {
        None
    };
    let state = if p.eat_word("state") {
        Some(p.expr_until(&["on", "shows", "hides", "emits", "then"])?)
    } else {
        None
    };
    // `on e1, e2` or `on e1 on e2`: events in order.
    let mut events = vec![];
    let mut more = p.eat_word("on");
    while more {
        let kind = p.ident("an event (`click`, `type`, `focus`, `key`)")?;
        p.expect("(")?;
        let (target, value) = if kind == "key" {
            (None, Some(p.expr()?))
        } else {
            let t = p.elem()?;
            let v = if p.eat(",") { Some(p.expr()?) } else { None };
            (Some(t), v)
        };
        p.expect(")")?;
        events.push(UiEvent { kind, target, value });
        // `, click(...)`: a comma then an event's name and `(`.
        let next_event = p.is(",")
            && matches!(p.toks.get(p.i + 1), Some(Tok::Ident(w)) if !["shows", "hides", "emits", "then"].contains(&w.as_str()))
            && matches!(p.toks.get(p.i + 2), Some(Tok::P("(")));
        more = p.eat_word("on") || (next_event && p.eat(","));
    }
    let mut outcomes = vec![];
    while !p.done() {
        if p.eat_word("shows") {
            outcomes.push(Outcome::Shows { elems: p.elems()? });
        } else if p.eat_word("hides") {
            outcomes.push(Outcome::Hides { elems: p.elems()? });
        } else if p.eat_word("emits") {
            let event = p.ident("an event's name")?;
            let args = if p.eat("(") { p.args()? } else { vec![] };
            outcomes.push(Outcome::Emits { event, args });
        } else if p.eat_word("then") {
            let mut field = p.ident("a field of the state")?;
            while p.eat(".") {
                field = format!("{field}.{}", p.ident("a field")?);
            }
            p.expect("=")?;
            outcomes.push(Outcome::Then { field, value: p.expr()? });
        } else {
            return Err(p.err("expected `shows`, `hides`, `emits` or `then`"));
        }
        p.eat(",");
    }
    // A recorded one may say nothing more: its picture is what it records.
    if outcomes.is_empty() && !recorded {
        return Err(ParseError::at(line, "a UI example ends with `shows`, `hides`, `emits` or `then`"));
    }
    Ok(UiExample { stage, state, events, outcomes, line, recorded: false })
}

struct P {
    toks: Vec<Tok>,
    i: usize,
    at: usize,
}

impl P {
    fn done(&self) -> bool {
        self.i >= self.toks.len()
    }
    fn err(&self, m: impl Into<String>) -> ParseError {
        ParseError::at(self.at, m)
    }
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.i)
    }
    fn peek_ident(&self) -> Option<&str> {
        match self.peek() {
            Some(Tok::Ident(s)) => Some(s),
            _ => None,
        }
    }
    fn is(&self, p: &str) -> bool {
        matches!(self.peek(), Some(Tok::P(q)) if *q == p)
    }
    fn eat(&mut self, p: &str) -> bool {
        if self.is(p) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn eat_word(&mut self, w: &str) -> bool {
        if self.peek_ident() == Some(w) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn expect(&mut self, p: &str) -> Result<(), ParseError> {
        if self.eat(p) {
            Ok(())
        } else {
            Err(self.err(match self.peek() {
                Some(t) => format!("expected `{p}`, found `{t}`"),
                None => format!("expected `{p}` at the end of the line"),
            }))
        }
    }
    fn ident(&mut self, what: &str) -> Result<String, ParseError> {
        match self.peek() {
            Some(Tok::Ident(s)) => {
                let s = s.clone();
                self.i += 1;
                Ok(s)
            }
            Some(t) => Err(self.err(format!("expected {what}, found `{t}`"))),
            None => Err(self.err(format!("expected {what} at the end of the line"))),
        }
    }
    fn number(&mut self) -> Result<f64, ParseError> {
        let neg = self.eat("-");
        match self.peek() {
            Some(Tok::Num(n)) => {
                let n = *n;
                self.i += 1;
                Ok(if neg { -n } else { n })
            }
            _ => Err(self.err("expected a number")),
        }
    }

    // Types.

    fn choice_ty(&mut self) -> Result<Type, ParseError> {
        let first = self.ty()?;
        if !self.is("|") {
            return Ok(first);
        }
        let mut of = vec![first];
        while self.eat("|") {
            of.push(self.ty()?);
        }
        Ok(Type::Choice { of })
    }

    fn ty(&mut self) -> Result<Type, ParseError> {
        if self.eat("{") {
            let mut fields = vec![];
            if !self.eat("}") {
                loop {
                    let n = self.ident("a field's name")?;
                    self.expect(":")?;
                    fields.push((n, self.ty()?));
                    if !self.eat(",") {
                        break;
                    }
                }
                self.expect("}")?;
            }
            return Ok(Type::Record { fields });
        }
        if self.eat("(") {
            let mut of = vec![];
            loop {
                of.push(self.ty()?);
                if !self.eat(",") || self.is(")") {
                    break;
                }
            }
            self.expect(")")?;
            return Ok(Type::Tuple { of });
        }
        let mut name = self.ident("a type")?;
        // A path: `fmt::Result`, `nsh_core::View`.
        while self.eat("::") {
            name = format!("{name}::{}", self.ident("a type after `::`")?);
        }
        Ok(match name.as_str() {
            "number" => Type::Number,
            "int" => Type::Int,
            "text" => Type::Text,
            "bool" => Type::Bool,
            "none" => Type::None,
            "list" | "option" => {
                self.expect("<")?;
                let of = Box::new(self.ty()?);
                self.expect(">")?;
                if name == "list" { Type::List { of } } else { Type::Option { of } }
            }
            "map" => {
                self.expect("<")?;
                let key = Box::new(self.ty()?);
                self.expect(",")?;
                let value = Box::new(self.ty()?);
                self.expect(">")?;
                Type::Map { key, value }
            }
            "enum" | "error" => {
                self.expect("(")?;
                let mut variants = vec![];
                loop {
                    let n = self.ident("a variant's name")?;
                    let mut payload = vec![];
                    if self.eat("(") {
                        loop {
                            payload.push(self.ty()?);
                            if !self.eat(",") {
                                break;
                            }
                        }
                        self.expect(")")?;
                    }
                    variants.push(Variant { name: n, payload });
                    if !self.eat(",") {
                        break;
                    }
                }
                self.expect(")")?;
                if name == "enum" { Type::Enum { variants } } else { Type::Error { variants } }
            }
            _ => Type::Named { name },
        })
    }

    // Expressions.

    fn cmp(&mut self) -> Result<Cmp, ParseError> {
        let c = match self.peek() {
            Some(Tok::P("=")) => Cmp::Eq,
            Some(Tok::P("≈")) => Cmp::Approx,
            Some(Tok::P("!=")) => Cmp::Ne,
            Some(Tok::P("<")) => Cmp::Lt,
            Some(Tok::P("<=")) => Cmp::Le,
            Some(Tok::P(">")) => Cmp::Gt,
            Some(Tok::P(">=")) => Cmp::Ge,
            Some(t) => {
                return Err(self.err(format!("expected a comparison (`=`, `≈`, `<`, ...), found `{t}`")));
            }
            None => return Err(self.err("expected a comparison (`=`, `≈`, `<`, ...) and a value")),
        };
        self.i += 1;
        Ok(c)
    }

    fn cond(&mut self) -> Result<Cond, ParseError> {
        let left = self.expr()?;
        if self.eat_word("is") {
            if self.eat_word("ok") {
                return Ok(Cond::IsOk { of: left });
            }
            if !self.eat_word("error") {
                return Err(self.err("expected `is error`, `is error(kind)` or `is ok`"));
            }
            let error = if self.eat("(") {
                let k = self.ident("an error's name")?;
                self.expect(")")?;
                Some(k)
            } else {
                None
            };
            return Ok(Cond::IsError { of: left, error });
        }
        let cmp = self.cmp()?;
        Ok(Cond::Compare { left, cmp, right: self.expr()? })
    }

    /// An expression that stops before one of `words` (used for `state <expr> on ...`).
    fn expr_until(&mut self, words: &[&str]) -> Result<Expr, ParseError> {
        let end = (self.i..self.toks.len())
            .find(|&j| matches!(&self.toks[j], Tok::Ident(w) if words.contains(&w.as_str())))
            .unwrap_or(self.toks.len());
        let rest = self.toks.split_off(end);
        let e = self.expr();
        let done = self.done();
        let tok = self.peek().cloned();
        self.toks.extend(rest);
        let e = e?;
        if !done {
            return Err(self.err(format!("unexpected `{}` in the state", tok.unwrap())));
        }
        Ok(e)
    }

    fn expr(&mut self) -> Result<Expr, ParseError> {
        let mut e = self.sum()?;
        while self.eat("|>") {
            let mut name = self.ident("a node after `|>`")?;
            // `|> converter.edit("1")`: a method of a state held in a field.
            while self.is(".") && matches!(self.toks.get(self.i + 1), Some(Tok::Ident(_))) {
                self.i += 1;
                name = format!("{name}.{}", self.ident("a method")?);
            }
            let args = if self.eat("(") { self.args()? } else { vec![] };
            e = Expr::Pipe { target: Box::new(e), name, args };
        }
        Ok(e)
    }

    fn sum(&mut self) -> Result<Expr, ParseError> {
        let mut e = self.product()?;
        loop {
            let op = if self.eat("+") {
                BinOp::Add
            } else if self.eat("-") {
                BinOp::Sub
            } else {
                return Ok(e);
            };
            e = Expr::Binary { op, left: Box::new(e), right: Box::new(self.product()?) };
        }
    }

    fn product(&mut self) -> Result<Expr, ParseError> {
        let mut e = self.unary()?;
        loop {
            let op = if self.eat("*") {
                BinOp::Mul
            } else if self.eat("/") {
                BinOp::Div
            } else {
                return Ok(e);
            };
            e = Expr::Binary { op, left: Box::new(e), right: Box::new(self.unary()?) };
        }
    }

    fn unary(&mut self) -> Result<Expr, ParseError> {
        if self.eat("-") {
            return Ok(match self.unary()? {
                Expr::Number { value } => Expr::Number { value: -value },
                e => Expr::Neg { of: Box::new(e) },
            });
        }
        self.postfix()
    }

    fn postfix(&mut self) -> Result<Expr, ParseError> {
        let mut e = self.atom()?;
        while self.eat(".") {
            let name = self.ident("a field or method after `.`")?;
            e = if self.eat("(") {
                Expr::Method { target: Box::new(e), name, args: self.args()? }
            } else {
                Expr::Field { target: Box::new(e), name }
            };
        }
        Ok(e)
    }

    /// The arguments after `(`, and the `)`.
    fn args(&mut self) -> Result<Vec<Expr>, ParseError> {
        let mut args = vec![];
        if self.eat(")") {
            return Ok(args);
        }
        loop {
            args.push(self.expr()?);
            if !self.eat(",") {
                break;
            }
        }
        self.expect(")")?;
        Ok(args)
    }

    fn atom(&mut self) -> Result<Expr, ParseError> {
        let Some(t) = self.peek().cloned() else {
            return Err(self.err("expected a value at the end of the line"));
        };
        self.i += 1;
        Ok(match t {
            Tok::Num(value) => Expr::Number { value },
            Tok::Str(value) => Expr::Text { value },
            Tok::Ident(name) => match name.as_str() {
                "true" => Expr::Bool { value: true },
                "false" => Expr::Bool { value: false },
                "none" => Expr::None,
                "inf" | "infinity" => Expr::Number { value: f64::INFINITY },
                "nan" => Expr::Number { value: f64::NAN },
                _ => {
                    // A path names a node in full: `look::error()`, `calc_app::parts::display`.
                    let mut name = name;
                    while self.eat("::") {
                        name = format!("{name}::{}", self.ident("a name after `::`")?);
                    }
                    if self.eat("(") { Expr::Call { name, args: self.args()? } } else { Expr::Name { name } }
                }
            },
            Tok::P("(") => {
                let e = self.expr()?;
                if self.eat(",") {
                    // A tuple: `(number(2), 0)`, `(1,)`.
                    let mut items = vec![e];
                    while !self.is(")") {
                        items.push(self.expr()?);
                        if !self.eat(",") {
                            break;
                        }
                    }
                    self.expect(")")?;
                    return Ok(Expr::Tuple { items });
                }
                self.expect(")")?;
                e
            }
            Tok::P("[") => {
                let mut items = vec![];
                if !self.eat("]") {
                    loop {
                        items.push(self.expr()?);
                        if !self.eat(",") {
                            break;
                        }
                    }
                    self.expect("]")?;
                }
                Expr::List { items }
            }
            Tok::P("{") => {
                let mut fields = vec![];
                if !self.eat("}") {
                    loop {
                        let n = self.ident("a field's name")?;
                        self.expect(":")?;
                        fields.push((n, self.expr()?));
                        if !self.eat(",") {
                            break;
                        }
                    }
                    self.expect("}")?;
                }
                Expr::Record { fields }
            }
            t => return Err(self.err(format!("expected a value, found `{t}`"))),
        })
    }

    // Generators, sizes, elements.

    fn generator(&mut self) -> Result<Gen, ParseError> {
        let name = self.ident(
            "a generator (`number(a..b)`, `int(a..b)`, `text(...)`, `bool`, `one_of(...)`, `list(...)`)",
        )?;
        Ok(match name.as_str() {
            "bool" => Gen::Bool,
            "number" | "int" => {
                self.expect("(")?;
                let lo = self.number()?;
                self.expect("..")?;
                let hi = self.number()?;
                self.expect(")")?;
                if lo > hi {
                    return Err(self.err("a range goes from low to high"));
                }
                if name == "int" { Gen::Int { lo: lo as i64, hi: hi as i64 } } else { Gen::Number { lo, hi } }
            }
            "text" => {
                self.expect("(")?;
                let alphabet = match self.peek().cloned() {
                    Some(Tok::Str(s)) => {
                        self.i += 1;
                        s
                    }
                    _ => {
                        return Err(
                            self.err("expected the alphabet as a text: `text(\"0123456789+\", max 8)`")
                        );
                    }
                };
                let max = self.max()?;
                self.expect(")")?;
                Gen::Text { alphabet, max }
            }
            "one_of" => {
                self.expect("(")?;
                Gen::OneOf { values: self.args()? }
            }
            "list" => {
                self.expect("(")?;
                let of = Box::new(self.generator()?);
                let max = self.max()?;
                self.expect(")")?;
                Gen::List { of, max }
            }
            other => return Err(self.err(format!("unknown generator `{other}`"))),
        })
    }

    fn max(&mut self) -> Result<usize, ParseError> {
        self.expect(",")?;
        if !self.eat_word("max") {
            return Err(self.err("expected `max <n>`"));
        }
        let n = self.number()?;
        if n < 0.0 {
            return Err(self.err("`max` is not negative"));
        }
        Ok(n as usize)
    }

    fn dim(&mut self) -> Result<Dim, ParseError> {
        if self.eat_word("fill") {
            return Ok(Dim::Fill);
        }
        if self.eat_word("min") {
            return Ok(Dim::Min { value: self.number()? });
        }
        let lo = self.number()?;
        if self.eat("..") {
            return Ok(Dim::Range { lo, hi: self.number()? });
        }
        Ok(Dim::Px { value: lo })
    }

    fn elems(&mut self) -> Result<Vec<Elem>, ParseError> {
        let mut out = vec![self.elem()?];
        // Elements go on after commas, until the next outcome word.
        while self.is(",")
            && matches!(self.toks.get(self.i + 1), Some(Tok::Ident(w)) if !["shows", "hides", "emits", "then"].contains(&w.as_str()))
        {
            self.i += 1;
            out.push(self.elem()?);
        }
        Ok(out)
    }

    fn elem(&mut self) -> Result<Elem, ParseError> {
        let kind = self.ident("an element (`button(\"7\")`, `text(\"= 5\")`, `row`)")?;
        let arg = if self.eat("(") {
            let e = self.expr()?;
            self.expect(")")?;
            Some(e)
        } else {
            None
        };
        Ok(Elem { kind, arg })
    }
}
