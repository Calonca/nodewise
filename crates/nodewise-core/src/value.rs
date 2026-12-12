//! Values as the checks see them: read from Rust's `Debug` text, or from a contract's literals, and
//! compared with the contract's rules (names without case and `_`, `Ok`/`Some` see-through, numbers
//! within 1e-9 relative for `≈`).

use nodewise_contract::{Cmp, Expr, same_name};

#[derive(Debug, Clone, PartialEq)]
pub enum V {
    Num(f64),
    Str(String),
    Bool(bool),
    Unit,
    List(Vec<V>),
    Tuple(Vec<V>),
    /// An enum variant, or `Ok`, `Err`, `Some`, `None`; a payload-less name too.
    Variant(String, Vec<V>),
    /// A struct or a struct variant; a contract record has an empty name.
    Struct(String, Vec<(String, V)>),
    Map(Vec<(V, V)>),
    /// A contract's `error(kind, payload...)`.
    Error(String, Vec<V>),
}

impl std::fmt::Display for V {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn list(f: &mut std::fmt::Formatter<'_>, xs: &[V]) -> std::fmt::Result {
            for (i, x) in xs.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                write!(f, "{x}")?;
            }
            Ok(())
        }
        match self {
            V::Num(n) => f.write_str(&nodewise_contract::format_number(*n)),
            V::Str(s) => write!(f, "{s:?}"),
            V::Bool(b) => write!(f, "{b}"),
            V::Unit => f.write_str("none"),
            V::List(xs) => {
                f.write_str("[")?;
                list(f, xs)?;
                f.write_str("]")
            }
            V::Tuple(xs) => {
                f.write_str("(")?;
                list(f, xs)?;
                f.write_str(")")
            }
            V::Variant(n, xs) if n == "None" && xs.is_empty() => f.write_str("none"),
            V::Variant(n, xs) if (n == "Ok" || n == "Some") && xs.len() == 1 => write!(f, "{}", xs[0]),
            V::Variant(n, xs) if n == "Err" && xs.len() == 1 => write!(f, "error({})", ErrInner(&xs[0])),
            V::Variant(n, xs) => {
                f.write_str(&snake(n))?;
                if !xs.is_empty() {
                    f.write_str("(")?;
                    list(f, xs)?;
                    f.write_str(")")?;
                }
                Ok(())
            }
            V::Struct(n, fs) => {
                if !n.is_empty() {
                    write!(f, "{} ", snake(n))?;
                }
                f.write_str("{")?;
                for (i, (k, v)) in fs.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                f.write_str("}")
            }
            V::Map(kv) => {
                f.write_str("map(")?;
                for (i, (k, v)) in kv.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                f.write_str(")")
            }
            V::Error(k, xs) => {
                write!(f, "error({k}")?;
                if !xs.is_empty() {
                    f.write_str("(")?;
                    list(f, xs)?;
                    f.write_str(")")?;
                }
                f.write_str(")")
            }
        }
    }
}

/// The inside of `Err(..)`, written as the contract writes an error kind.
struct ErrInner<'a>(&'a V);
impl std::fmt::Display for ErrInner<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            V::Struct(n, fs) => {
                write!(f, "{}(", snake(n))?;
                for (i, (_, v)) in fs.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{v}")?;
                }
                f.write_str(")")
            }
            v => write!(f, "{v}"),
        }
    }
}

/// `DivisionByZero` -> `division_by_zero`.
pub fn snake(name: &str) -> String {
    if name.contains('_') || name.chars().all(|c| !c.is_uppercase()) {
        return name.to_string();
    }
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

// contract parse_debug
//   recorded parse_debug("DivisionByZero") = variant("DivisionByZero", [])
//   recorded parse_debug("Err(Empty)") = variant("Err", [variant("Empty", [])])
//   recorded parse_debug("Ok(14.000000000001)") = variant("Ok", [num(14.000000000001)])
//   recorded parse_debug("Ok(Binary(Add, Number(1.0), Call(Sqrt, Number(-2.5e-3))))") = variant("Ok", [variant("Binary", [variant("Add", []), variant("Number", [num(1)]), variant("Call", [variant("Sqrt", []), variant("Number", [num(-0.0025)])])])])
//   recorded parse_debug("Some(inf)") = variant("Some", [num(inf)])
//   recorded parse_debug("[(1, 'x'), ()]") = list([tuple([num(1), str("x")]), unit])
//   recorded parse_debug("[(Number(2.5), 0), Plus]") = list([tuple([variant("Number", [num(2.5)]), num(0)]), variant("Plus", [])])
/// Reads Rust's `{:?}` text.
pub fn parse_debug(text: &str) -> Result<V, String> {
    let mut p = D { s: text.as_bytes(), i: 0, text };
    let v = p.value()?;
    p.ws();
    if p.i != p.s.len() {
        return Err(format!("unread text after a value: `{}`", &text[p.i..]));
    }
    Ok(v)
}

struct D<'a> {
    s: &'a [u8],
    i: usize,
    text: &'a str,
}

impl D<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.s.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn seq(&mut self, close: u8) -> Result<Vec<V>, String> {
        let mut out = vec![];
        if self.eat(close) {
            return Ok(out);
        }
        loop {
            out.push(self.value()?);
            if self.eat(b',') {
                if self.eat(close) {
                    return Ok(out);
                }
                continue;
            }
            if self.eat(close) {
                return Ok(out);
            }
            return Err(format!("expected `,` or `{}` at {}", close as char, self.i));
        }
    }
    fn quoted(&mut self, q: u8) -> Result<String, String> {
        self.i += 1;
        let mut out = String::new();
        loop {
            let Some(c) = self.text[self.i..].chars().next() else {
                return Err("a text is not closed".into());
            };
            self.i += c.len_utf8();
            if c as u32 == q as u32 {
                return Ok(out);
            }
            if c == '\\' {
                let e = self.text[self.i..].chars().next().ok_or("bad escape")?;
                self.i += e.len_utf8();
                match e {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '0' => out.push('\0'),
                    'u' => {
                        let end = self.text[self.i..].find('}').ok_or("bad \\u escape")?;
                        let hex = &self.text[self.i + 1..self.i + end];
                        self.i += end + 1;
                        out.push(u32::from_str_radix(hex, 16).ok().and_then(char::from_u32).unwrap_or('?'));
                    }
                    c => out.push(c),
                }
            } else {
                out.push(c);
            }
        }
    }
    fn value(&mut self) -> Result<V, String> {
        self.ws();
        let Some(&c) = self.s.get(self.i) else { return Err("expected a value at the end".into()) };
        match c {
            b'"' => Ok(V::Str(self.quoted(b'"')?)),
            b'\'' => Ok(V::Str(self.quoted(b'\'')?)),
            b'[' => {
                self.i += 1;
                Ok(V::List(self.seq(b']')?))
            }
            b'(' => {
                self.i += 1;
                let xs = self.seq(b')')?;
                Ok(if xs.is_empty() { V::Unit } else { V::Tuple(xs) })
            }
            b'{' => {
                self.i += 1;
                let mut kv = vec![];
                if self.eat(b'}') {
                    return Ok(V::Map(kv));
                }
                loop {
                    let k = self.value()?;
                    if !self.eat(b':') {
                        return Err(format!("expected `:` in a map at {}", self.i));
                    }
                    kv.push((k, self.value()?));
                    if self.eat(b',') {
                        if self.eat(b'}') {
                            break;
                        }
                        continue;
                    }
                    if self.eat(b'}') {
                        break;
                    }
                    return Err(format!("expected `,` or `}}` at {}", self.i));
                }
                Ok(V::Map(kv))
            }
            b'-' | b'0'..=b'9' => {
                let st = self.i;
                self.i += 1;
                while self.i < self.s.len()
                    && (self.s[self.i].is_ascii_alphanumeric()
                        || matches!(self.s[self.i], b'.' | b'+' | b'-'))
                {
                    // `-` and `+` only right after an `e` (exponent).
                    if matches!(self.s[self.i], b'+' | b'-') && !matches!(self.s[self.i - 1], b'e' | b'E') {
                        break;
                    }
                    self.i += 1;
                }
                let t = &self.text[st..self.i];
                match t {
                    "-inf" => Ok(V::Num(f64::NEG_INFINITY)),
                    _ => t.parse::<f64>().map(V::Num).map_err(|_| format!("`{t}` is not a number")),
                }
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let st = self.i;
                while self.i < self.s.len()
                    && (self.s[self.i].is_ascii_alphanumeric() || matches!(self.s[self.i], b'_' | b':'))
                {
                    self.i += 1;
                }
                let name = self.text[st..self.i].rsplit("::").next().unwrap().to_string();
                match name.as_str() {
                    "true" => return Ok(V::Bool(true)),
                    "false" => return Ok(V::Bool(false)),
                    "NaN" => return Ok(V::Num(f64::NAN)),
                    "inf" => return Ok(V::Num(f64::INFINITY)),
                    _ => {}
                }
                if self.eat(b'(') {
                    return Ok(V::Variant(name, self.seq(b')')?));
                }
                let save = self.i;
                if self.eat(b'{') {
                    let mut fs = vec![];
                    if self.eat(b'}') {
                        return Ok(V::Struct(name, fs));
                    }
                    loop {
                        self.ws();
                        if self.text[self.i..].starts_with("..") {
                            self.i += 2;
                            self.eat(b'}');
                            break;
                        }
                        let st = self.i;
                        while self.i < self.s.len()
                            && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'_')
                        {
                            self.i += 1;
                        }
                        let k = self.text[st..self.i].to_string();
                        if !self.eat(b':') {
                            return Err(format!("expected `:` after the field `{k}`"));
                        }
                        fs.push((k, self.value()?));
                        if self.eat(b',') {
                            if self.eat(b'}') {
                                break;
                            }
                            continue;
                        }
                        if self.eat(b'}') {
                            break;
                        }
                        return Err(format!("expected `,` or `}}` at {}", self.i));
                    }
                    return Ok(V::Struct(name, fs));
                }
                self.i = save;
                Ok(V::Variant(name, vec![]))
            }
            _ => Err(format!("unexpected `{}` at {}", c as char, self.i)),
        }
    }
}

/// A contract expression with no call of a node, as a value. `None` when it needs code to run.
pub fn literal(e: &Expr) -> Option<V> {
    literal_with(e, &|_| None)
}

/// As [`literal`], with a rule's variables: a name `var` gives back as its value (`[[t, 0]]`,
/// `number(x)`), so a value built from variables needs no Rust and no type to put it in.
pub fn literal_with(e: &Expr, var: &dyn Fn(&str) -> Option<V>) -> Option<V> {
    let literal = |e: &Expr| literal_with(e, var);
    Some(match e {
        Expr::Name { name } if var(name).is_some() => var(name)?,
        Expr::Number { value } => V::Num(*value),
        Expr::Text { value } => V::Str(value.clone()),
        Expr::Bool { value } => V::Bool(*value),
        Expr::None => V::Variant("None".into(), vec![]),
        Expr::List { items } => V::List(items.iter().map(literal).collect::<Option<_>>()?),
        Expr::Tuple { items } => V::Tuple(items.iter().map(literal).collect::<Option<_>>()?),
        Expr::Record { fields } => V::Struct(
            String::new(),
            fields.iter().map(|(k, v)| Some((k.clone(), literal(v)?))).collect::<Option<_>>()?,
        ),
        Expr::Name { name } => V::Variant(name.clone(), vec![]),
        // `error("text")`: an error that is a text (`Result<_, String>`), as a failed check prints it.
        Expr::Call { name, args }
            if name == "error" && args.len() == 1 && matches!(args[0], Expr::Text { .. }) =>
        {
            V::Variant("Err".into(), vec![literal(&args[0])?])
        }
        Expr::Call { name, args } if name == "error" && !args.is_empty() => {
            let (kind, payload) = match args.first()? {
                Expr::Name { name } => (name.clone(), vec![]),
                Expr::Call { name, args } => (name.clone(), args.iter().map(literal).collect::<Option<_>>()?),
                _ => return None,
            };
            V::Error(kind, payload)
        }
        Expr::Neg { of } => match literal(of)? {
            V::Num(n) => V::Num(-n),
            _ => return None,
        },
        // A variant with a payload. Whether `name` is a node is decided by the caller.
        Expr::Call { name, args } => {
            V::Variant(name.clone(), args.iter().map(literal).collect::<Option<_>>()?)
        }
        _ => return None,
    })
}

/// `Ok(x)` and `Some(x)` read as `x`.
pub fn plain(v: &V) -> &V {
    match v {
        V::Variant(n, xs) if (n == "Ok" || n == "Some") && xs.len() == 1 => plain(&xs[0]),
        V::Tuple(xs) if xs.len() == 1 => plain(&xs[0]),
        v => v,
    }
}

fn close(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0) || (a.is_nan() && b.is_nan())
}

/// Whether `got` matches `want` (`approx` for `≈`).
pub fn matches(want: &V, got: &V, approx: bool) -> bool {
    let (w, g) = (plain(want), plain(got));
    match (w, g) {
        (V::Error(k, args), V::Variant(e, xs)) if e == "Err" && xs.len() == 1 => {
            let inner = &xs[0];
            let (name, payload): (&str, Vec<&V>) = match inner {
                V::Variant(n, p) => (n, p.iter().collect()),
                V::Struct(n, fs) => (n, fs.iter().map(|(_, v)| v).collect()),
                V::Str(s) => (s, vec![]),
                _ => return false,
            };
            same_name(k, name)
                && (args.is_empty()
                    || (args.len() == payload.len()
                        && args.iter().zip(payload).all(|(a, p)| matches(a, p, approx))))
        }
        (V::Error(..), _) => false,
        (V::Variant(n, xs), V::Variant(m, ys)) if n == "Err" && m == "Err" => {
            xs.len() == ys.len() && xs.iter().zip(ys).all(|(a, b)| matches(a, b, approx))
        }
        (_, V::Variant(m, _)) if m == "Err" => false,
        (V::Num(a), V::Num(b)) => {
            if approx {
                close(*a, *b)
            } else {
                a == b || (a.is_nan() && b.is_nan())
            }
        }
        (V::Str(a), V::Str(b)) => a == b,
        (V::Bool(a), V::Bool(b)) => a == b,
        (V::Unit, V::Unit) => true,
        (V::Variant(n, xs), V::Unit) | (V::Unit, V::Variant(n, xs)) => n == "None" && xs.is_empty(),
        (V::Variant(n, xs), V::Variant(m, ys)) => {
            same_name(n, m) && xs.len() == ys.len() && xs.iter().zip(ys).all(|(a, b)| matches(a, b, approx))
        }
        (V::Variant(n, xs), V::Struct(m, fs)) | (V::Struct(m, fs), V::Variant(n, xs)) if !m.is_empty() => {
            same_name(n, m)
                && xs.len() == fs.len()
                && xs.iter().zip(fs).all(|(a, (_, b))| matches(a, b, approx))
        }
        (V::Struct(n, wf), V::Struct(m, gf)) => {
            (n.is_empty() || m.is_empty() || same_name(n, m))
                && wf
                    .iter()
                    .all(|(k, v)| gf.iter().any(|(k2, v2)| same_name(k, k2) && matches(v, v2, approx)))
                && (!n.is_empty() || !m.is_empty() || wf.len() == gf.len())
        }
        (V::List(a), V::List(b)) | (V::Tuple(a), V::Tuple(b)) | (V::List(a), V::Tuple(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| matches(x, y, approx))
        }
        (V::Map(a), V::Map(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.iter().any(|(k2, v2)| matches(k, k2, false) && matches(v, v2, approx)))
        }
        // A one-character text and a char read the same; a name and a text with that name too
        // (`Domain("...")` payloads, `Function` names).
        (V::Variant(n, xs), V::Str(s)) | (V::Str(s), V::Variant(n, xs)) => xs.is_empty() && same_name(n, s),
        _ => false,
    }
}

/// Compares two values with a rule's comparison.
pub fn compare(left: &V, cmp: Cmp, right: &V) -> Result<bool, String> {
    Ok(match cmp {
        Cmp::Eq => matches(right, left, false),
        Cmp::Approx => matches(right, left, true),
        Cmp::Ne => !matches(right, left, false),
        Cmp::Lt | Cmp::Le | Cmp::Gt | Cmp::Ge => {
            let (a, b) = match (plain(left), plain(right)) {
                (V::Num(a), V::Num(b)) => (*a, *b),
                (a, b) => return Err(format!("`{}` compares numbers, not {a} and {b}", cmp.as_str())),
            };
            match cmp {
                Cmp::Lt => a < b,
                Cmp::Le => a <= b,
                Cmp::Gt => a > b,
                _ => a >= b,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_debug_text() {
        let v = parse_debug("Ok(Binary(Add, Number(1.0), Call(Sqrt, Number(-2.5e-3))))").unwrap();
        assert_eq!(v.to_string(), "binary(add, number(1), call(sqrt, number(-0.0025)))");
        let v = parse_debug(r#"Err(UnexpectedChar { ch: '#', at: 2 })"#).unwrap();
        assert!(matches(
            &V::Error("unexpected_char".into(), vec![V::Str("#".into()), V::Num(2.0)]),
            &v,
            false
        ));
        assert!(matches(&V::Error("unexpected_char".into(), vec![]), &v, false));
        let v = parse_debug(r#"Entry { line: "2+\"3", error: None, items: [1, 2], m: {"a": 1} }"#).unwrap();
        assert!(matches(
            &V::Struct(
                String::new(),
                vec![("line".into(), V::Str("2+\"3".into())), ("error".into(), V::Unit)]
            ),
            &v,
            false
        ));
        assert_eq!(parse_debug("[(1, 'x'), ()]").unwrap().to_string(), "[(1, \"x\"), none]");
        assert_eq!(parse_debug("Some(inf)").unwrap(), V::Variant("Some".into(), vec![V::Num(f64::INFINITY)]));
    }

    #[test]
    fn builds_values_from_variables() {
        let e = nodewise_contract::parse_contract("contract f\n  example f(1) = [[number(x), 0], t]")
            .unwrap()
            .examples[0]
            .expected
            .clone();
        let v = literal_with(&e, &|n| match n {
            "x" => Some(V::Num(2.5)),
            "t" => Some(V::Variant("plus".into(), vec![])),
            _ => None,
        })
        .unwrap();
        assert_eq!(v.to_string(), "[[number(2.5), 0], plus]");
        assert!(matches(&v, &parse_debug("[(Number(2.5), 0), Plus]").unwrap(), false));
    }

    #[test]
    fn compares_like_the_contract() {
        let ok = parse_debug("Ok(14.000000000001)").unwrap();
        assert!(matches(&V::Num(14.0), &ok, true));
        assert!(!matches(&V::Num(14.0), &ok, false));
        assert!(!matches(&V::Num(14.0), &parse_debug("Err(Empty)").unwrap(), true));
        assert!(matches(
            &V::Variant("division_by_zero".into(), vec![]),
            &parse_debug("DivisionByZero").unwrap(),
            false
        ));
        assert!(compare(&ok, Cmp::Gt, &V::Num(3.0)).unwrap());
    }
}
