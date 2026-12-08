use std::fmt;

// contract Error
//   type    Error = enum(empty, unexpected_char(text, int), bad_number(text, int), unexpected(text, int), \
//     incomplete, missing_close_paren, unknown_name(text), missing_argument(text), division_by_zero, \
//     domain(text), out_of_range)
//   example evaluate("") = error(empty)
//   example evaluate("2 $ 3") = error(unexpected_char("$", 2))
//   example evaluate("2 * / 3") = error(unexpected("/", 4))
//   example evaluate("2 *") = error(incomplete)
//   example evaluate("ln(0)") = error(domain("A logarithm needs a number above zero"))
/// Why a line has no value. Its `Display` is a sentence to show the person as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Nothing to compute.
    Empty,
    /// A character that is no part of an expression, at a byte offset.
    UnexpectedChar {
        ch: char,
        at: usize,
    },
    /// A number such as `1.2.3`.
    BadNumber {
        text: String,
        at: usize,
    },
    /// A token where it cannot go, such as the `*` of `2 + * 3`.
    Unexpected {
        token: String,
        at: usize,
    },
    /// The line stops before the expression does, as `2 +` does.
    Incomplete,
    /// A `(` that is never closed.
    MissingCloseParen,
    /// A name that is neither a function nor a constant.
    UnknownName(String),
    /// A function written without its parentheses, as `sqrt 4`.
    MissingArgument(String),
    DivisionByZero,
    /// A function given a value it is not defined for, as `sqrt(-1)`.
    Domain(&'static str),
    /// The result is infinite or not a number.
    OutOfRange,
}

impl fmt::Display for Error {
    // contract Error.fmt
    //   example text(empty) = "Type an expression"
    //   example text(unexpected_char("$", 2)) = "“$” is not part of an expression"
    //   example text(bad_number("1.2.3", 0)) = "“1.2.3” is not a number"
    //   example text(unexpected("/", 4)) = "“/” is out of place"
    //   example text(incomplete) = "The expression is incomplete"
    //   example text(missing_close_paren) = "A parenthesis is not closed"
    //   example text(unknown_name("foo")) = "“foo” is not a known function or constant"
    //   example text(missing_argument("sqrt")) = "Write sqrt with parentheses, as sqrt(…)"
    //   example text(division_by_zero) = "Division by zero"
    //   example text(domain("tan is not defined there")) = "tan is not defined there"
    //   example text(out_of_range) = "The result is too large"
    //   gen     e: one_of(empty, incomplete, missing_close_paren, division_by_zero, out_of_range, \
    //     unknown_name("x"), missing_argument("ln"), unexpected("+", 0), bad_number("1..", 3))
    //   rule    len(text(e)) > 10
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Empty => write!(f, "Type an expression"),
            Error::UnexpectedChar { ch, .. } => write!(f, "“{ch}” is not part of an expression"),
            Error::BadNumber { text, .. } => write!(f, "“{text}” is not a number"),
            Error::Unexpected { token, .. } => write!(f, "“{token}” is out of place"),
            Error::Incomplete => write!(f, "The expression is incomplete"),
            Error::MissingCloseParen => write!(f, "A parenthesis is not closed"),
            Error::UnknownName(name) => write!(f, "“{name}” is not a known function or constant"),
            Error::MissingArgument(name) => write!(f, "Write {name} with parentheses, as {name}(…)"),
            Error::DivisionByZero => write!(f, "Division by zero"),
            Error::Domain(why) => write!(f, "{why}"),
            Error::OutOfRange => write!(f, "The result is too large"),
        }
    }
}

impl std::error::Error for Error {}
