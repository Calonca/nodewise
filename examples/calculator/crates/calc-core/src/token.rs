//! Splits a line into tokens.

use crate::Error;

// contract Token
//   example tokenize("2") = [[number(2), 0]]
//   example tokenize("pi") = [[ident("pi"), 0]]
//   example tokenize("+-*/^%()") = [[plus, 0], [minus, 1], [star, 2], [slash, 3], [caret, 4], [percent, 5], \
//     [l_paren, 6], [r_paren, 7]]
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Token {
    Number(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Caret,
    Percent,
    LParen,
    RParen,
}

impl Token {
    // contract Token.text
    //   example text(plus) = "+"
    //   example text(minus) = "-"
    //   example text(r_paren) = ")"
    //   example text(number(2.5)) = "2.5"
    //   example text(number(0.1 + 0.2)) = "0.3"
    //   example text(ident("sqrt")) = "sqrt"
    //   gen     t: one_of(plus, minus, star, slash, caret, percent, l_paren, r_paren, number(2.5), number(1e20), \
    //     ident("abc"))
    //   rule    tokenize(text(t)) = [[t, 0]]
    /// How the token reads in a message.
    pub(crate) fn text(&self) -> String {
        match self {
            Token::Number(n) => crate::format_number(*n),
            Token::Ident(name) => name.clone(),
            Token::Plus => "+".into(),
            Token::Minus => "-".into(),
            Token::Star => "*".into(),
            Token::Slash => "/".into(),
            Token::Caret => "^".into(),
            Token::Percent => "%".into(),
            Token::LParen => "(".into(),
            Token::RParen => ")".into(),
        }
    }
}

// contract Spanned
//   note    a tuple (token, byte offset); the contract language has no tuple type, so no `type` line
//   example tokenize("1 + 2") = [[number(1), 0], [plus, 2], [number(2), 4]]
/// A token and the byte offset it starts at.
pub(crate) type Spanned = (Token, usize);

// contract tokenize
//   out     list<Spanned> | error(unexpected_char, bad_number)
//   example tokenize("") = []
//   example tokenize("  ") = []
//   example tokenize("12.5+sqrt(2)") = [[number(12.5), 0], [plus, 4], [ident("sqrt"), 5], [l_paren, 9], \
//     [number(2), 10], [r_paren, 11]]
//   example tokenize(" .5 3.") = [[number(0.5), 1], [number(3), 4]]
//   example tokenize("2pi") = [[number(2), 0], [ident("pi"), 1]]
//   example tokenize("1.5e20 2e-3") = [[number(1.5e20), 0], [number(0.002), 7]]
//   example tokenize("2e") = [[number(2), 0], [ident("e"), 1]]
//   example tokenize("6×2÷3−1") = [[number(6), 0], [star, 1], [number(2), 3], [slash, 4], [number(3), 6], \
//     [minus, 7], [number(1), 10]]
//   example tokenize("1.2.3") = error(bad_number("1.2.3", 0))
//   example tokenize("1 + .") = error(bad_number(".", 4))
//   example tokenize("2 $ 3") = error(unexpected_char("$", 2))
//   gen     x: number(0..1000000)
//   gen     s: text("0123456789+-*/()%.e pi", max 10)
//   rule    tokenize(format_number(x)) = [[number(x), 0]]
//   rule    len(tokenize(s + " " + s)) = 2 * len(tokenize(s)) when tokenize(s) is ok
/// Splits `source` into tokens. Spaces separate tokens and are dropped. `×`, `÷` and `−` are read as
/// `*`, `/` and `-`. Numbers are decimal (`12`, `0.5`, `.5`, `3.`) with an optional exponent when
/// digits follow the `e` (`1.5e20`, `2e-3`), so results can be typed back in; `2e` alone is two
/// times e.
pub(crate) fn tokenize(source: &str) -> Result<Vec<Spanned>, Error> {
    let mut tokens = Vec::new();
    let mut chars = source.char_indices().peekable();
    while let Some(&(at, ch)) = chars.peek() {
        let single = match ch {
            '+' => Some(Token::Plus),
            '-' | '−' => Some(Token::Minus),
            '*' | '×' => Some(Token::Star),
            '/' | '÷' => Some(Token::Slash),
            '^' => Some(Token::Caret),
            '%' => Some(Token::Percent),
            '(' => Some(Token::LParen),
            ')' => Some(Token::RParen),
            _ => None,
        };
        if let Some(token) = single {
            chars.next();
            tokens.push((token, at));
        } else if ch.is_whitespace() {
            chars.next();
        } else if ch.is_ascii_digit() || ch == '.' {
            let mut text = String::new();
            while let Some(&(_, c)) = chars.peek() {
                if !(c.is_ascii_digit() || c == '.') {
                    break;
                }
                text.push(c);
                chars.next();
            }
            if let Some(exponent) = exponent(source, at + text.len()) {
                text.push_str(exponent);
                for _ in exponent.chars() {
                    chars.next();
                }
            }
            let bad = || Error::BadNumber { text: text.clone(), at };
            if text == "." || text.matches('.').count() > 1 {
                return Err(bad());
            }
            tokens.push((Token::Number(text.parse().map_err(|_| bad())?), at));
        } else if ch.is_alphabetic() {
            let mut name = String::new();
            while let Some(&(_, c)) = chars.peek() {
                if !c.is_alphanumeric() {
                    break;
                }
                name.push(c);
                chars.next();
            }
            tokens.push((Token::Ident(name), at));
        } else {
            return Err(Error::UnexpectedChar { ch, at });
        }
    }
    Ok(tokens)
}

// contract exponent
//   example exponent("1e5", 1) = "e5"
//   example exponent("2e-3", 1) = "e-3"
//   example exponent("4E+1", 1) = "E+1"
//   example exponent("1e5+2", 1) = "e5"
//   example exponent("2e", 1) = none
//   example exponent("2exp", 1) = none
//   example exponent("2e+", 1) = none
//   example exponent("12", 1) = none
//   example exponent("12", 5) = none
//   gen     n: int(0..100000)
//   rule    exponent("e" + format_number(n) + "x", 0) = "e" + format_number(n)
/// The exponent (`e20`, `e-3`) that starts at byte `from`, if one does.
fn exponent(source: &str, from: usize) -> Option<&str> {
    let rest = source.get(from..)?;
    let after_e = rest.strip_prefix(['e', 'E'])?;
    let sign = usize::from(after_e.starts_with(['+', '-']));
    let digits = after_e[sign..].bytes().take_while(u8::is_ascii_digit).count();
    // `2e` followed by a name (`2exp`) or nothing is a product with e.
    (digits > 0).then(|| &rest[..1 + sign + digits])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(source: &str) -> Vec<Token> {
        tokenize(source).unwrap().into_iter().map(|(t, _)| t).collect()
    }

    #[test]
    fn splits_numbers_operators_and_names() {
        use Token::*;
        assert_eq!(
            kinds("12.5+sqrt(2)*-3^2%"),
            vec![
                Number(12.5),
                Plus,
                Ident("sqrt".into()),
                LParen,
                Number(2.0),
                RParen,
                Star,
                Minus,
                Number(3.0),
                Caret,
                Number(2.0),
                Percent
            ]
        );
    }

    #[test]
    fn reads_decimal_forms_and_skips_spaces() {
        use Token::*;
        assert_eq!(kinds(" .5  3. 0.25 "), vec![Number(0.5), Number(3.0), Number(0.25)]);
        assert_eq!(kinds("2pi"), vec![Number(2.0), Ident("pi".into())]);
        assert_eq!(kinds("1.5e20 2e-3 4E+1"), vec![Number(1.5e20), Number(0.002), Number(40.0)]);
        assert_eq!(kinds("2e"), vec![Number(2.0), Ident("e".into())]);
        assert_eq!(kinds("2e+"), vec![Number(2.0), Ident("e".into()), Plus]);
    }

    #[test]
    fn reads_the_keypad_symbols() {
        use Token::*;
        assert_eq!(
            kinds("6×2÷3−1"),
            vec![Number(6.0), Star, Number(2.0), Slash, Number(3.0), Minus, Number(1.0)]
        );
    }

    #[test]
    fn rejects_bad_numbers_and_characters() {
        assert_eq!(tokenize("1.2.3"), Err(Error::BadNumber { text: "1.2.3".into(), at: 0 }));
        assert_eq!(tokenize("1 + ."), Err(Error::BadNumber { text: ".".into(), at: 4 }));
        assert_eq!(tokenize("2 $ 3"), Err(Error::UnexpectedChar { ch: '$', at: 2 }));
    }
}
