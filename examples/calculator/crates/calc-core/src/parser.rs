//! Builds the syntax tree, by recursive descent over the tokens.
//!
//! From the loosest binding to the tightest:
//!
//! ```text
//! sum     = product (("+" | "-") product)*
//! product = signed (("*" | "/") signed | implicit)*     implicit: 2pi, 3(4), 2 sqrt(9)
//! signed  = ("-" | "+") signed | power                    so -2^2 is -(2^2)
//! power   = percent ("^" signed)?                         right to left: 2^3^2 is 2^9
//! percent = atom "%"*
//! atom    = number | constant | function "(" sum ")" | "(" sum ")"
//! ```

use crate::Error;
use crate::token::{Spanned, Token, tokenize};

// contract Expr
//   type    Expr = enum(number(number), constant(Constant), neg(Expr), percent(Expr), \
//     binary(BinaryOp, Expr, Expr), call(Function, Expr))
//   example parse("2") = number(2)
//   example parse("pi") = constant(pi)
//   example parse("-2") = neg(number(2))
//   example parse("50%") = percent(number(50))
//   example parse("1 + 2") = binary(add, number(1), number(2))
//   example parse("sqrt(4)") = call(sqrt, number(4))
/// A parsed expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Number(f64),
    Constant(Constant),
    /// `-x`.
    Neg(Box<Expr>),
    /// `x%`: x / 100, except as the right side of `+` or `-` (see [`Expr::eval`]).
    Percent(Box<Expr>),
    Binary(BinaryOp, Box<Expr>, Box<Expr>),
    Call(Function, Box<Expr>),
}

// contract BinaryOp
//   example parse("1 + 2") = binary(add, number(1), number(2))
//   example parse("1 - 2") = binary(sub, number(1), number(2))
//   example parse("1 × 2") = binary(mul, number(1), number(2))
//   example parse("1 ÷ 2") = binary(div, number(1), number(2))
//   example parse("1 ^ 2") = binary(pow, number(1), number(2))
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
}

// contract Constant
//   example parse("pi") = constant(pi)
//   example parse("π") = constant(pi)
//   example parse("E") = constant(e)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Constant {
    Pi,
    E,
}

// contract Function
//   example parse("abs(1)") = call(abs, number(1))
//   example parse("LOG(1)") = call(log, number(1))
/// The functions a line can call. Angles are in radians; `log` is base 10, `ln` base e.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Function {
    Sqrt,
    Abs,
    Sin,
    Cos,
    Tan,
    Ln,
    Log,
}

impl Function {
    // contract Function.ALL
    //   example len(ALL) = 7
    //   example ALL = [["sqrt", sqrt], ["abs", abs], ["sin", sin], ["cos", cos], ["tan", tan], ["ln", ln], \
    //     ["log", log]]
    /// Every function, as a line spells it.
    pub const ALL: [(&'static str, Function); 7] = [
        ("sqrt", Function::Sqrt),
        ("abs", Function::Abs),
        ("sin", Function::Sin),
        ("cos", Function::Cos),
        ("tan", Function::Tan),
        ("ln", Function::Ln),
        ("log", Function::Log),
    ];

    // contract Function.name
    //   example name(sqrt) = "sqrt"
    //   example name(abs) = "abs"
    //   example name(ln) = "ln"
    //   example name(log) = "log"
    //   gen     f: one_of(sqrt, abs, sin, cos, tan, ln, log)
    //   rule    parse(name(f) + "(2)") = call(f, number(2))
    //   rule    evaluate(name(f) + "(0.5)") = call(f, 0.5)
    pub fn name(self) -> &'static str {
        Self::ALL.iter().find(|(_, f)| *f == self).map(|(n, _)| *n).unwrap_or("?")
    }
}

// contract parse
//   out     Expr | error(empty, unexpected_char, bad_number, unexpected, incomplete, missing_close_paren, \
//     unknown_name, missing_argument)
//   example parse("1 + 2 * 3") = binary(add, number(1), binary(mul, number(2), number(3)))
//   example parse("1 - 2 - 3") = binary(sub, binary(sub, number(1), number(2)), number(3))
//   example parse("2 ^ 3 ^ 2") = binary(pow, number(2), binary(pow, number(3), number(2)))
//   example parse("-2^2") = neg(binary(pow, number(2), number(2)))
//   example parse("2^-1") = binary(pow, number(2), neg(number(1)))
//   example parse("--3") = neg(neg(number(3)))
//   example parse("2pi") = binary(mul, number(2), constant(pi))
//   example parse("3(1+1)") = binary(mul, number(3), binary(add, number(1), number(1)))
//   example parse("200 + 10%") = binary(add, number(200), percent(number(10)))
//   example parse("") = error(empty)
//   example parse("   ") = error(empty)
//   example parse("2 +") = error(incomplete)
//   example parse("(1 + 2") = error(missing_close_paren)
//   example parse("1 + 2)") = error(unexpected(")", 5))
//   example parse("()") = error(unexpected(")", 1))
//   example parse("2 3") = error(unexpected("3", 2))
//   example parse("foo(1)") = error(unknown_name("foo"))
//   example parse("sqrt 4") = error(missing_argument("sqrt"))
//   example parse("2 # 2") = error(unexpected_char("#", 2))
//   gen     x: number(0..1000000)
//   gen     s: one_of("1+2", "2^3^2", "-2^2", "50%", "200+10%", "2pi", "3(1+1)", "sqrt(16)/4", "1/3", \
//     "2*(3-1)", "--4", "8% * 50", "ln(e)", "2 sqrt(9)", "1/0", "abs(-3.5)", "1.5e3", "tan(pi/4)")
//   rule    parse(format_number(x)) = number(x)
//   rule    parse("(" + s + ")") = parse(s)
//   rule    parse(s).eval() = evaluate(s)
/// Parses one line into its syntax tree.
pub fn parse(source: &str) -> Result<Expr, Error> {
    let tokens = tokenize(source)?;
    if tokens.is_empty() {
        return Err(Error::Empty);
    }
    let mut parser = Parser { tokens, next: 0 };
    let expr = parser.sum()?;
    match parser.peek() {
        None => Ok(expr),
        Some(_) => Err(parser.unexpected()),
    }
}

// contract Parser
//   example parse("1 +") = error(incomplete)
struct Parser {
    tokens: Vec<Spanned>,
    next: usize,
}

impl Parser {
    // contract Parser.peek
    //   example peek({tokens: tokenize("+ 2"), next: 0}) = plus
    //   example peek({tokens: tokenize("+ 2"), next: 1}) = number(2)
    //   example peek({tokens: tokenize("+ 2"), next: 2}) = none
    //   example peek({tokens: tokenize(""), next: 0}) = none
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.next).map(|(t, _)| t)
    }

    // contract Parser.bump
    //   example bump({tokens: tokenize("+ 2"), next: 0}) = plus
    //   example bump({tokens: tokenize("+ 2"), next: 1}) = number(2)
    //   example bump({tokens: tokenize("+ 2"), next: 2}) = none
    fn bump(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.next).map(|(t, _)| t.clone());
        self.next += 1;
        token
    }

    // contract Parser.eat
    //   example eat({tokens: tokenize("+ 2"), next: 0}, plus) = true
    //   example eat({tokens: tokenize("+ 2"), next: 0}, minus) = false
    //   example eat({tokens: tokenize(""), next: 0}, plus) = false
    //   example eat({tokens: tokenize("+ 2"), next: 1}, number(2)) = true
    fn eat(&mut self, token: &Token) -> bool {
        let found = self.peek() == Some(token);
        if found {
            self.next += 1;
        }
        found
    }

    /// The error for the token at `next`, or for running out of them.
    // contract Parser.unexpected
    //   example unexpected({tokens: tokenize("1 + 2"), next: 1}) = unexpected("+", 2)
    //   example unexpected({tokens: tokenize("sqrt"), next: 0}) = unexpected("sqrt", 0)
    //   example unexpected({tokens: tokenize("1 +"), next: 2}) = incomplete
    fn unexpected(&self) -> Error {
        match self.tokens.get(self.next) {
            Some((token, at)) => Error::Unexpected { token: token.text(), at: *at },
            None => Error::Incomplete,
        }
    }

    // contract Parser.sum
    //   out     Expr | error(unexpected_char, bad_number, unexpected, incomplete, missing_close_paren, \
    //     unknown_name, missing_argument)
    //   example sum({tokens: tokenize("1 + 2 - 3"), next: 0}) = binary(sub, binary(add, number(1), number(2)), number(3))
    //   example sum({tokens: tokenize("1 + 2 * 3"), next: 0}) = binary(add, number(1), binary(mul, number(2), number(3)))
    //   example sum({tokens: tokenize("1 )"), next: 0}) = number(1)
    //   example sum({tokens: tokenize("1 -"), next: 0}) = error(incomplete)
    //   example sum({tokens: tokenize(")"), next: 0}) = error(unexpected(")", 0))
    fn sum(&mut self) -> Result<Expr, Error> {
        let mut lhs = self.product()?;
        loop {
            let op = match self.peek() {
                Some(Token::Plus) => BinaryOp::Add,
                Some(Token::Minus) => BinaryOp::Sub,
                _ => return Ok(lhs),
            };
            self.next += 1;
            let rhs = self.product()?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
    }

    // contract Parser.product
    //   out     Expr | error(unexpected_char, bad_number, unexpected, incomplete, missing_close_paren, \
    //     unknown_name, missing_argument)
    //   example product({tokens: tokenize("2 * 3 / 4"), next: 0}) = binary(div, binary(mul, number(2), number(3)), number(4))
    //   example product({tokens: tokenize("2 + 3"), next: 0}) = number(2)
    //   example product({tokens: tokenize("2pi"), next: 0}) = binary(mul, number(2), constant(pi))
    //   example product({tokens: tokenize("2 sqrt(9)"), next: 0}) = binary(mul, number(2), call(sqrt, number(9)))
    //   example product({tokens: tokenize("3(4)"), next: 0}) = binary(mul, number(3), number(4))
    //   example product({tokens: tokenize("2*/3"), next: 0}) = error(unexpected("/", 2))
    fn product(&mut self) -> Result<Expr, Error> {
        let mut lhs = self.signed()?;
        loop {
            let op = match self.peek() {
                Some(Token::Star) => {
                    self.next += 1;
                    BinaryOp::Mul
                }
                Some(Token::Slash) => {
                    self.next += 1;
                    BinaryOp::Div
                }
                // A name or a parenthesis right after a value multiplies it.
                Some(Token::Ident(_) | Token::LParen) => BinaryOp::Mul,
                _ => return Ok(lhs),
            };
            let rhs = self.signed()?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
    }

    // contract Parser.signed
    //   out     Expr | error(unexpected_char, bad_number, unexpected, incomplete, missing_close_paren, \
    //     unknown_name, missing_argument)
    //   example signed({tokens: tokenize("-2"), next: 0}) = neg(number(2))
    //   example signed({tokens: tokenize("--2"), next: 0}) = neg(neg(number(2)))
    //   example signed({tokens: tokenize("+2"), next: 0}) = number(2)
    //   example signed({tokens: tokenize("-2^2"), next: 0}) = neg(binary(pow, number(2), number(2)))
    //   example signed({tokens: tokenize("-"), next: 0}) = error(incomplete)
    fn signed(&mut self) -> Result<Expr, Error> {
        if self.eat(&Token::Minus) {
            return Ok(Expr::Neg(Box::new(self.signed()?)));
        }
        if self.eat(&Token::Plus) {
            return self.signed();
        }
        self.power()
    }

    // contract Parser.power
    //   out     Expr | error(unexpected_char, bad_number, unexpected, incomplete, missing_close_paren, \
    //     unknown_name, missing_argument)
    //   example power({tokens: tokenize("2^3"), next: 0}) = binary(pow, number(2), number(3))
    //   example power({tokens: tokenize("2^3^2"), next: 0}) = binary(pow, number(2), binary(pow, number(3), number(2)))
    //   example power({tokens: tokenize("2^-1"), next: 0}) = binary(pow, number(2), neg(number(1)))
    //   example power({tokens: tokenize("2*3"), next: 0}) = number(2)
    //   example power({tokens: tokenize("2^"), next: 0}) = error(incomplete)
    fn power(&mut self) -> Result<Expr, Error> {
        let base = self.percent()?;
        if self.eat(&Token::Caret) {
            let exponent = self.signed()?;
            return Ok(Expr::Binary(BinaryOp::Pow, Box::new(base), Box::new(exponent)));
        }
        Ok(base)
    }

    // contract Parser.percent
    //   out     Expr | error(unexpected_char, bad_number, unexpected, incomplete, missing_close_paren, \
    //     unknown_name, missing_argument)
    //   example percent({tokens: tokenize("50%"), next: 0}) = percent(number(50))
    //   example percent({tokens: tokenize("50%%"), next: 0}) = percent(percent(number(50)))
    //   example percent({tokens: tokenize("50"), next: 0}) = number(50)
    //   example percent({tokens: tokenize("%"), next: 0}) = error(unexpected("%", 0))
    fn percent(&mut self) -> Result<Expr, Error> {
        let mut expr = self.atom()?;
        while self.eat(&Token::Percent) {
            expr = Expr::Percent(Box::new(expr));
        }
        Ok(expr)
    }

    // contract Parser.atom
    //   out     Expr | error(unexpected_char, bad_number, unexpected, incomplete, missing_close_paren, \
    //     unknown_name, missing_argument)
    //   example atom({tokens: tokenize("7"), next: 0}) = number(7)
    //   example atom({tokens: tokenize("(1+2)"), next: 0}) = binary(add, number(1), number(2))
    //   example atom({tokens: tokenize("e"), next: 0}) = constant(e)
    //   example atom({tokens: tokenize("abs(1)"), next: 0}) = call(abs, number(1))
    //   example atom({tokens: tokenize("*"), next: 0}) = error(unexpected("*", 0))
    //   example atom({tokens: tokenize(""), next: 0}) = error(incomplete)
    fn atom(&mut self) -> Result<Expr, Error> {
        let error = self.unexpected();
        match self.bump() {
            Some(Token::Number(n)) => Ok(Expr::Number(n)),
            Some(Token::LParen) => self.closed(),
            Some(Token::Ident(name)) => self.name(name),
            _ => Err(error),
        }
    }

    /// What follows a `(`: an expression and its `)`.
    // contract Parser.closed
    //   out     Expr | error(unexpected_char, bad_number, unexpected, incomplete, missing_close_paren, \
    //     unknown_name, missing_argument)
    //   example closed({tokens: tokenize("1 + 2)"), next: 0}) = binary(add, number(1), number(2))
    //   example closed({tokens: tokenize("1 + 2"), next: 0}) = error(missing_close_paren)
    //   example closed({tokens: tokenize("1 2"), next: 0}) = error(unexpected("2", 2))
    //   example closed({tokens: tokenize(""), next: 0}) = error(incomplete)
    fn closed(&mut self) -> Result<Expr, Error> {
        let inner = self.sum()?;
        if self.eat(&Token::RParen) {
            return Ok(inner);
        }
        match self.peek() {
            None => Err(Error::MissingCloseParen),
            Some(_) => Err(self.unexpected()),
        }
    }

    // contract Parser.name
    //   out     Expr | error(unexpected_char, bad_number, unexpected, incomplete, missing_close_paren, \
    //     unknown_name, missing_argument)
    //   example name({tokens: tokenize(""), next: 0}, "pi") = constant(pi)
    //   example name({tokens: tokenize(""), next: 0}, "PI") = constant(pi)
    //   example name({tokens: tokenize(""), next: 0}, "e") = constant(e)
    //   example name({tokens: tokenize("(4)"), next: 0}, "sqrt") = call(sqrt, number(4))
    //   example name({tokens: tokenize("(0)"), next: 0}, "Sin") = call(sin, number(0))
    //   example name({tokens: tokenize("4"), next: 0}, "sqrt") = error(missing_argument("sqrt"))
    //   example name({tokens: tokenize("(1)"), next: 0}, "foo") = error(unknown_name("foo"))
    //   example name({tokens: tokenize("(4"), next: 0}, "sqrt") = error(missing_close_paren)
    fn name(&mut self, name: String) -> Result<Expr, Error> {
        let lower = name.to_lowercase();
        match lower.as_str() {
            "pi" | "π" => return Ok(Expr::Constant(Constant::Pi)),
            "e" => return Ok(Expr::Constant(Constant::E)),
            _ => {}
        }
        let Some(&(_, function)) = Function::ALL.iter().find(|(n, _)| *n == lower) else {
            return Err(Error::UnknownName(name));
        };
        if !self.eat(&Token::LParen) {
            return Err(Error::MissingArgument(lower));
        }
        Ok(Expr::Call(function, Box::new(self.closed()?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use BinaryOp::*;

    fn n(v: f64) -> Box<Expr> {
        Box::new(Expr::Number(v))
    }

    fn bin(op: BinaryOp, l: Box<Expr>, r: Box<Expr>) -> Box<Expr> {
        Box::new(Expr::Binary(op, l, r))
    }

    #[test]
    fn multiplication_binds_tighter_than_addition() {
        assert_eq!(parse("1 + 2 * 3"), Ok(*bin(Add, n(1.0), bin(Mul, n(2.0), n(3.0)))));
        assert_eq!(parse("1 - 2 - 3"), Ok(*bin(Sub, bin(Sub, n(1.0), n(2.0)), n(3.0))));
    }

    #[test]
    fn powers_bind_tightest_and_go_right_to_left() {
        assert_eq!(parse("2 ^ 3 ^ 2"), Ok(*bin(Pow, n(2.0), bin(Pow, n(3.0), n(2.0)))));
        assert_eq!(parse("2 * 3 ^ 2"), Ok(*bin(Mul, n(2.0), bin(Pow, n(3.0), n(2.0)))));
    }

    #[test]
    fn unary_minus_is_looser_than_a_power() {
        assert_eq!(parse("-2^2"), Ok(Expr::Neg(bin(Pow, n(2.0), n(2.0)))));
        assert_eq!(parse("2^-1"), Ok(*bin(Pow, n(2.0), Box::new(Expr::Neg(n(1.0))))));
        assert_eq!(parse("--3"), Ok(Expr::Neg(Box::new(Expr::Neg(n(3.0))))));
        assert_eq!(parse("2 * -3"), Ok(*bin(Mul, n(2.0), Box::new(Expr::Neg(n(3.0))))));
    }

    #[test]
    fn reads_functions_constants_and_implicit_products() {
        assert_eq!(parse("sqrt(4)"), Ok(Expr::Call(Function::Sqrt, n(4.0))));
        assert_eq!(parse("2pi"), Ok(*bin(Mul, n(2.0), Box::new(Expr::Constant(Constant::Pi)))));
        assert_eq!(parse("3(1+1)"), Ok(*bin(Mul, n(3.0), bin(Add, n(1.0), n(1.0)))));
        assert_eq!(parse("50%"), Ok(Expr::Percent(n(50.0))));
    }

    #[test]
    fn reports_what_is_wrong() {
        assert_eq!(parse(""), Err(Error::Empty));
        assert_eq!(parse("   "), Err(Error::Empty));
        assert_eq!(parse("2 +"), Err(Error::Incomplete));
        assert_eq!(parse("(1 + 2"), Err(Error::MissingCloseParen));
        assert_eq!(parse("1 + 2)"), Err(Error::Unexpected { token: ")".into(), at: 5 }));
        assert_eq!(parse("2 * / 3"), Err(Error::Unexpected { token: "/".into(), at: 4 }));
        assert_eq!(parse("()"), Err(Error::Unexpected { token: ")".into(), at: 1 }));
        assert_eq!(parse("foo(1)"), Err(Error::UnknownName("foo".into())));
        assert_eq!(parse("sqrt 4"), Err(Error::MissingArgument("sqrt".into())));
        assert_eq!(parse("2 3"), Err(Error::Unexpected { token: "3".into(), at: 2 }));
    }
}
