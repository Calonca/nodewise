//! Computes a syntax tree.

use crate::{BinaryOp, Constant, Error, Expr, Function};

impl Expr {
    // contract Expr.eval
    //   out     number | error(division_by_zero, domain, out_of_range)
    //   example eval(number(2)) = 2
    //   example eval(constant(pi)) ≈ 3.141592653589793
    //   example eval(neg(number(3))) = -3
    //   example eval(percent(number(50))) = 0.5
    //   example eval(binary(add, number(200), percent(number(10)))) = 220
    //   example eval(binary(sub, number(200), percent(number(10)))) = 180
    //   example eval(binary(mul, number(200), percent(number(10)))) = 20
    //   example eval(call(sqrt, number(16))) = 4
    //   example eval(binary(div, number(1), number(0))) = error(division_by_zero)
    //   example eval(binary(pow, number(10), number(400))) = error(out_of_range)
    //   example eval(binary(mul, number(1e308), number(10))) = error(out_of_range)
    //   rule    eval(number(x)) = x
    //   rule    eval(neg(number(x))) = -x
    //   rule    eval(percent(number(x))) ≈ x / 100
    //   rule    eval(binary(add, number(x), percent(number(y)))) ≈ x + x * y / 100
    /// The value of the expression.
    ///
    /// A percent is a hundredth (`50%` is 0.5), except on the right of `+` or `-`, where it is that
    /// share of the left side, as on a desk calculator: `200 + 10%` is 220.
    pub fn eval(&self) -> Result<f64, Error> {
        let value = match self {
            Expr::Number(n) => *n,
            Expr::Constant(Constant::Pi) => std::f64::consts::PI,
            Expr::Constant(Constant::E) => std::f64::consts::E,
            Expr::Neg(inner) => -inner.eval()?,
            Expr::Percent(inner) => inner.eval()? / 100.0,
            Expr::Binary(op, lhs, rhs) => {
                let l = lhs.eval()?;
                let r = match (op, rhs.as_ref()) {
                    (BinaryOp::Add | BinaryOp::Sub, Expr::Percent(share)) => l * share.eval()? / 100.0,
                    _ => rhs.eval()?,
                };
                binary(*op, l, r)?
            }
            Expr::Call(function, arg) => call(*function, arg.eval()?)?,
        };
        if value.is_finite() { Ok(value) } else { Err(Error::OutOfRange) }
    }
}

// contract binary
//   out     number | error(division_by_zero, domain)
//   example binary(add, 1, 2) = 3
//   example binary(sub, 1, 2) = -1
//   example binary(mul, 3, 4) = 12
//   example binary(div, 1, 4) = 0.25
//   example binary(pow, 2, 10) = 1024
//   example binary(pow, -2, 3) = -8
//   example binary(div, 1, 0) = error(division_by_zero)
//   example binary(pow, 0, -1) = error(division_by_zero)
//   example binary(pow, -8, 0.5) = error(domain("A negative number has no real fractional power"))
//   rule    binary(add, x, y) = binary(add, y, x)
//   rule    binary(mul, x, 1) = x
//   rule    binary(sub, x, x) = 0
//   rule    binary(div, x, y) * y ≈ x when y != 0
fn binary(op: BinaryOp, l: f64, r: f64) -> Result<f64, Error> {
    Ok(match op {
        BinaryOp::Add => l + r,
        BinaryOp::Sub => l - r,
        BinaryOp::Mul => l * r,
        BinaryOp::Div if r == 0.0 => return Err(Error::DivisionByZero),
        BinaryOp::Div => l / r,
        BinaryOp::Pow if l == 0.0 && r < 0.0 => return Err(Error::DivisionByZero),
        BinaryOp::Pow if l < 0.0 && r.fract() != 0.0 => {
            return Err(Error::Domain("A negative number has no real fractional power"));
        }
        BinaryOp::Pow => l.powf(r),
    })
}

// contract call
//   out     number | error(domain)
//   example call(sqrt, 16) = 4
//   example call(abs, -3.5) = 3.5
//   example call(sin, 0) = 0
//   example call(sin, 3.141592653589793) = 0
//   example call(cos, 0) = 1
//   example call(tan, 0.7853981633974483) ≈ 1
//   example call(ln, 2.718281828459045) ≈ 1
//   example call(log, 1000) ≈ 3
//   example call(sqrt, -1) = error(domain("A negative number has no real square root"))
//   example call(ln, 0) = error(domain("A logarithm needs a number above zero"))
//   example call(log, -1) = error(domain)
//   example call(tan, 1.5707963267948966) = error(domain("tan is not defined there"))
//   rule    call(abs, x) >= 0
//   rule    call(abs, -x) = call(abs, x)
//   rule    call(sqrt, x * x) ≈ abs(x)
//   rule    call(log, x) ≈ call(ln, x) / call(ln, 10) when x > 0
fn call(function: Function, x: f64) -> Result<f64, Error> {
    Ok(match function {
        Function::Sqrt if x < 0.0 => return Err(Error::Domain("A negative number has no real square root")),
        Function::Sqrt => x.sqrt(),
        Function::Abs => x.abs(),
        Function::Sin => trig(x.sin()),
        Function::Cos => trig(x.cos()),
        Function::Tan if x.cos().abs() < 1e-15 => return Err(Error::Domain("tan is not defined there")),
        Function::Tan => trig(x.tan()),
        Function::Ln | Function::Log if x <= 0.0 => {
            return Err(Error::Domain("A logarithm needs a number above zero"));
        }
        Function::Ln => x.ln(),
        Function::Log => x.log10(),
    })
}

// contract trig
//   example trig(0.5) = 0.5
//   example trig(-1) = -1
//   example trig(1e-16) = 0
//   example trig(-1e-16) = 0
//   example trig(1e-15) = 1e-15
//   rule    trig(x) = x when abs(x) >= 1e-15
/// A trigonometric result with the rounding left over from π taken away, so `sin(pi)` is 0.
fn trig(y: f64) -> f64 {
    if y.abs() < 1e-15 { 0.0 } else { y }
}

#[cfg(test)]
mod tests {
    use crate::{Error, evaluate};

    fn close(source: &str, expected: f64) {
        let got = evaluate(source).unwrap_or_else(|e| panic!("{source}: {e}"));
        assert!((got - expected).abs() < 1e-9, "{source} = {got}, expected {expected}");
    }

    #[test]
    fn follows_the_usual_precedence() {
        close("2 + 3 * 4", 14.0);
        close("(2 + 3) * 4", 20.0);
        close("10 - 4 - 3", 3.0);
        close("100 / 10 / 5", 2.0);
        close("2 ^ 3 ^ 2", 512.0);
        close("2 * 3 ^ 2", 18.0);
        close("1.5 + .25", 1.75);
    }

    #[test]
    fn unary_minus() {
        close("-3", -3.0);
        close("-2 ^ 2", -4.0);
        close("(-2) ^ 2", 4.0);
        close("2 ^ -1", 0.5);
        close("3 - -2", 5.0);
        close("--4", 4.0);
        close("-(1 + 2) * 2", -6.0);
    }

    #[test]
    fn percent() {
        close("50%", 0.5);
        close("200 + 10%", 220.0);
        close("200 - 10%", 180.0);
        close("200 * 10%", 20.0);
        close("8% * 50", 4.0);
    }

    #[test]
    fn functions_and_constants() {
        close("sqrt(16)", 4.0);
        close("abs(-3.5)", 3.5);
        close("sin(pi / 2)", 1.0);
        close("cos(0)", 1.0);
        close("tan(pi / 4)", 1.0);
        close("ln(e)", 1.0);
        close("log(1000)", 3.0);
        close("2pi", std::f64::consts::TAU);
        close("2 sqrt(9)", 6.0);
        close("SIN(0)", 0.0);
        assert_eq!(evaluate("sin(pi)"), Ok(0.0));
    }

    #[test]
    fn errors_are_values_not_panics() {
        assert_eq!(evaluate("1 / 0"), Err(Error::DivisionByZero));
        assert_eq!(evaluate("5 / (2 - 2)"), Err(Error::DivisionByZero));
        assert_eq!(evaluate("0 ^ -1"), Err(Error::DivisionByZero));
        assert!(matches!(evaluate("sqrt(-1)"), Err(Error::Domain(_))));
        assert!(matches!(evaluate("ln(0)"), Err(Error::Domain(_))));
        assert!(matches!(evaluate("(-8) ^ 0.5"), Err(Error::Domain(_))));
        assert!(matches!(evaluate("tan(pi / 2)"), Err(Error::Domain(_))));
        assert_eq!(evaluate("10 ^ 400"), Err(Error::OutOfRange));
        assert_eq!(evaluate("2 *"), Err(Error::Incomplete));
    }

    #[test]
    fn every_error_reads_as_a_sentence() {
        for source in ["", "1/0", "sqrt(-1)", "(1", "1)", "x", "sqrt 2", "1..2", "2 # 2", "2+", "9^999"] {
            assert!(!evaluate(source).unwrap_err().to_string().is_empty(), "{source}");
        }
    }
}
