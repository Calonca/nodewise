//! Writing expressions and types back as contract text.

use std::fmt::{self, Display, Formatter, Write};

use crate::ast::*;

fn list<T: Display>(f: &mut Formatter<'_>, items: &[T]) -> fmt::Result {
    for (i, x) in items.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write!(f, "{x}")?;
    }
    Ok(())
}

// contract number
//   recorded number(2) = "2"
pub fn number(n: f64) -> String {
    if n.is_nan() {
        "nan".into()
    } else if n.is_infinite() {
        (if n > 0.0 { "inf" } else { "-inf" }).into()
    } else if n == 0.0 && n.is_sign_negative() {
        // `-0` is a value of its own (`format_number(-0)`); printed as `0` the line reads wrong.
        "-0".into()
    } else if n.is_finite() && n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else if n != 0.0 && (n.abs() < 1e-6 || n.abs() >= 1e15) {
        format!("{n:e}")
    } else {
        format!("{n}")
    }
}

impl Display for Expr {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Expr::Number { value } => f.write_str(&number(*value)),
            Expr::Text { value } => write!(f, "{value:?}"),
            Expr::Bool { value } => write!(f, "{value}"),
            Expr::None => f.write_str("none"),
            Expr::List { items } => {
                f.write_char('[')?;
                list(f, items)?;
                f.write_char(']')
            }
            Expr::Record { fields } => {
                f.write_char('{')?;
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                f.write_char('}')
            }
            Expr::Tuple { items } => {
                f.write_char('(')?;
                list(f, items)?;
                if items.len() == 1 {
                    f.write_char(',')?;
                }
                f.write_char(')')
            }
            Expr::Name { name } => f.write_str(name),
            Expr::Call { name, args } => {
                write!(f, "{name}(")?;
                list(f, args)?;
                f.write_char(')')
            }
            Expr::Method { target, name, args } => {
                write!(f, "{target}.{name}(")?;
                list(f, args)?;
                f.write_char(')')
            }
            Expr::Pipe { target, name, args } => {
                write!(f, "{target} |> {name}")?;
                if !args.is_empty() {
                    f.write_char('(')?;
                    list(f, args)?;
                    f.write_char(')')?;
                }
                Ok(())
            }
            Expr::Field { target, name } => match target.as_ref() {
                Expr::Pipe { .. } | Expr::Binary { .. } | Expr::Neg { .. } => write!(f, "({target}).{name}"),
                _ => write!(f, "{target}.{name}"),
            },
            Expr::Neg { of } => write!(f, "-{of}"),
            Expr::Binary { op, left, right } => {
                let o = match op {
                    BinOp::Add => "+",
                    BinOp::Sub => "-",
                    BinOp::Mul => "*",
                    BinOp::Div => "/",
                };
                let prec = |o: &BinOp| if matches!(o, BinOp::Add | BinOp::Sub) { 1 } else { 2 };
                let me = prec(op);
                let wrap = |e: &Expr, right: bool| match e {
                    Expr::Pipe { .. } => true,
                    Expr::Binary { op: o, .. } => prec(o) < me || (right && prec(o) == me),
                    _ => false,
                };
                if wrap(left, false) {
                    write!(f, "({left})")?
                } else {
                    write!(f, "{left}")?
                }
                write!(f, " {o} ")?;
                if wrap(right, true) { write!(f, "({right})") } else { write!(f, "{right}") }
            }
        }
    }
}

impl Display for Variant {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)?;
        if !self.payload.is_empty() {
            f.write_char('(')?;
            list(f, &self.payload)?;
            f.write_char(')')?;
        }
        Ok(())
    }
}

impl Display for Type {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Type::Number => f.write_str("number"),
            Type::Int => f.write_str("int"),
            Type::Text => f.write_str("text"),
            Type::Bool => f.write_str("bool"),
            Type::None => f.write_str("none"),
            Type::List { of } => write!(f, "list<{of}>"),
            Type::Option { of } => write!(f, "option<{of}>"),
            Type::Map { key, value } => write!(f, "map<{key}, {value}>"),
            Type::Record { fields } => {
                f.write_char('{')?;
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                f.write_char('}')
            }
            Type::Enum { variants } => {
                f.write_str("enum(")?;
                list(f, variants)?;
                f.write_char(')')
            }
            Type::Error { variants } => {
                f.write_str("error(")?;
                list(f, variants)?;
                f.write_char(')')
            }
            Type::Tuple { of } => {
                f.write_char('(')?;
                list(f, of)?;
                f.write_char(')')
            }
            Type::Named { name } => f.write_str(name),
            Type::Choice { of } => {
                for (i, t) in of.iter().enumerate() {
                    if i > 0 {
                        f.write_str(" | ")?;
                    }
                    write!(f, "{t}")?;
                }
                Ok(())
            }
        }
    }
}

impl Display for Elem {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match &self.arg {
            Some(a) => write!(f, "{}({a})", self.kind),
            None => f.write_str(&self.kind),
        }
    }
}

impl Display for Cond {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Cond::Compare { left, cmp, right } => write!(f, "{left} {} {right}", cmp.as_str()),
            Cond::IsError { of, error: Some(k) } => write!(f, "{of} is error({k})"),
            Cond::IsError { of, error: None } => write!(f, "{of} is error"),
            Cond::IsOk { of } => write!(f, "{of} is ok"),
        }
    }
}

impl Display for Rule {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.left, self.cmp.as_str(), self.right)?;
        for (i, c) in self.when.iter().enumerate() {
            write!(f, "{}{c}", if i == 0 { " when " } else { " and " })?;
        }
        Ok(())
    }
}

impl Display for Example {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.call, self.cmp.as_str(), self.expected)
    }
}

impl Display for UiEvent {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}(", self.kind)?;
        let mut first = true;
        if let Some(t) = &self.target {
            write!(f, "{t}")?;
            first = false;
        }
        if let Some(v) = &self.value {
            if !first {
                f.write_str(", ")?;
            }
            write!(f, "{v}")?;
        }
        f.write_char(')')
    }
}

impl Display for Outcome {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Shows { elems } => {
                f.write_str("shows ")?;
                list(f, elems)
            }
            Outcome::Hides { elems } => {
                f.write_str("hides ")?;
                list(f, elems)
            }
            Outcome::Emits { event, args } => {
                write!(f, "emits {event}")?;
                if !args.is_empty() {
                    f.write_char('(')?;
                    list(f, args)?;
                    f.write_char(')')?;
                }
                Ok(())
            }
            Outcome::Then { field, value } => write!(f, "then {field} = {value}"),
        }
    }
}

impl Display for UiExample {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut parts = vec![];
        if let Some((w, h)) = self.stage {
            parts.push(format!("at {} x {}", number(w), number(h)));
        }
        if let Some(s) = &self.state {
            parts.push(format!("state {s}"));
        }
        if !self.events.is_empty() {
            parts.push(format!(
                "on {}",
                self.events.iter().map(|e| e.to_string()).collect::<Vec<_>>().join(", ")
            ));
        }
        for o in &self.outcomes {
            parts.push(o.to_string());
        }
        f.write_str(&parts.join(" "))
    }
}
