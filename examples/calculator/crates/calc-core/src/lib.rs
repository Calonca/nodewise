//! The calculator's arithmetic: text in, a number or a plain error out.
//!
//! ```
//! assert_eq!(calc_core::evaluate("2 + 3 * 4"), Ok(14.0));
//! assert_eq!(calc_core::format_number(calc_core::evaluate("1 / 4").unwrap()), "0.25");
//! ```
//!
//! [`parse`] turns a line into an [`Expr`] (a syntax tree) and [`Expr::eval`] computes it; [`evaluate`]
//! does both. Nothing here does I/O or knows about a screen.

mod error;
mod eval;
mod format;
mod parser;
mod token;

pub use error::Error;
pub use format::format_number;
pub use parser::{BinaryOp, Constant, Expr, Function, parse};

// contract evaluate
//   out     number | error(empty, unexpected_char, bad_number, unexpected, incomplete, \
//     missing_close_paren, unknown_name, missing_argument, division_by_zero, domain, out_of_range)
//   example evaluate("2 + 3 * 4") = 14
//   example evaluate("200 + 10%") = 220
//   example evaluate("2 ^ 3 ^ 2") = 512
//   example evaluate("sin(pi)")   = 0
//   example evaluate("0.1 + 0.2") ≈ 0.3
//   example evaluate("2 +")       = error(incomplete)
//   gen     x: number(-1000000..1000000)
//   rule    evaluate(format_number(x)) ≈ x
//   rule    evaluate(format_number(x) + " - " + format_number(x)) = 0
/// Parses and computes `source`.
pub fn evaluate(source: &str) -> Result<f64, Error> {
    parse(source)?.eval()
}
