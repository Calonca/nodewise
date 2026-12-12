//! Tokens of one contract line.

use crate::ParseError;

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Num(f64),
    Str(String),
    Ident(String),
    /// Punctuation and operators: `( ) [ ] { } , : . = ≈ != < <= > >= + - * / | |> ..`
    P(&'static str),
}

impl std::fmt::Display for Tok {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Tok::Num(n) => write!(f, "{n}"),
            Tok::Str(s) => write!(f, "{s:?}"),
            Tok::Ident(s) => f.write_str(s),
            Tok::P(p) => f.write_str(p),
        }
    }
}

const PUNCT: &[&str] = &[
    "|>", "..", "::", "!=", "<=", ">=", "~=", "≈", "(", ")", "[", "]", "{", "}", ",", ":", ".", "=", "<",
    ">", "+", "-", "*", "/", "|", "\\",
];

pub fn lex(line: &str, at: usize) -> Result<Vec<Tok>, ParseError> {
    let mut out = vec![];
    let b = line.as_bytes();
    let mut i = 0;
    while i < line.len() {
        let c = line[i..].chars().next().unwrap();
        if c.is_whitespace() {
            i += c.len_utf8();
            continue;
        }
        if c == '"' {
            let mut s = String::new();
            let mut j = i + 1;
            loop {
                let Some(d) = line[j..].chars().next() else {
                    return Err(ParseError::at(at, "a text has no closing `\"`"));
                };
                j += d.len_utf8();
                match d {
                    '"' => break,
                    '\\' => {
                        let Some(e) = line[j..].chars().next() else {
                            return Err(ParseError::at(at, "a text ends with `\\`"));
                        };
                        j += e.len_utf8();
                        s.push(match e {
                            'n' => '\n',
                            't' => '\t',
                            other => other,
                        });
                    }
                    d => s.push(d),
                }
            }
            out.push(Tok::Str(s));
            i = j;
            continue;
        }
        if c.is_ascii_digit() {
            let mut j = i;
            while j < b.len() && (b[j].is_ascii_digit() || b[j] == b'_') {
                j += 1;
            }
            // A fraction, but not the `..` of a range.
            if j + 1 < b.len() && b[j] == b'.' && b[j + 1].is_ascii_digit() {
                j += 1;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
            }
            if j < b.len() && (b[j] == b'e' || b[j] == b'E') {
                let mut k = j + 1;
                if k < b.len() && (b[k] == b'-' || b[k] == b'+') {
                    k += 1;
                }
                if k < b.len() && b[k].is_ascii_digit() {
                    while k < b.len() && b[k].is_ascii_digit() {
                        k += 1;
                    }
                    j = k;
                }
            }
            let text: String = line[i..j].chars().filter(|c| *c != '_').collect();
            let n =
                text.parse::<f64>().map_err(|_| ParseError::at(at, format!("`{text}` is not a number")))?;
            out.push(Tok::Num(n));
            i = j;
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let mut j = i;
            while let Some(d) = line[j..].chars().next() {
                if d.is_alphanumeric() || d == '_' {
                    j += d.len_utf8();
                } else {
                    break;
                }
            }
            out.push(Tok::Ident(line[i..j].to_string()));
            i = j;
            continue;
        }
        match PUNCT.iter().find(|p| line[i..].starts_with(**p)) {
            Some(p) => {
                out.push(Tok::P(if *p == "~=" { "≈" } else { p }));
                i += p.len();
            }
            None => return Err(ParseError::at(at, format!("unexpected `{c}`"))),
        }
    }
    Ok(out)
}
