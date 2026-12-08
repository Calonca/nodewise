//! Writes a result for a person to read.

// contract format_number
//   example format_number(14) = "14"
//   example format_number(0.1 + 0.2) = "0.3"
//   example format_number(1 / 3) = "0.333333333333"
//   example format_number(-0) = "0"
//   example format_number(1.5e20) = "1.5e20"
//   example format_number(1e-12) = "1e-12"
//   rule    len(format_number(x)) <= 18
//   rule    format_number(-x) = "-" + format_number(x) when x > 0
/// `value` with at most 12 significant digits and no trailing zeros: `0.1 + 0.2` reads 0.3, and
/// `1/3` reads 0.333333333333. Very large and very small numbers are written as `1.5e20`.
pub fn format_number(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    let magnitude = value.abs();
    if !(1e-9..1e15).contains(&magnitude) {
        let text = format!("{value:.11e}");
        let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
        return format!("{}e{exponent}", trim(mantissa));
    }
    let integer_digits = magnitude.log10().floor() as i32 + 1;
    let decimals = (12 - integer_digits).clamp(0, 20) as usize;
    let text = trim(&format!("{value:.decimals$}")).to_owned();
    if text == "-0" { "0".to_owned() } else { text }
}

// contract trim
//   example trim("1.500") = "1.5"
//   example trim("2.000") = "2"
//   example trim("-0.0") = "-0"
//   example trim("100") = "100"
//   example trim("1.05") = "1.05"
//   example trim("") = ""
//   gen     s: text("0123456789", max 8)
//   rule    trim(s + ".000") = s
//   rule    trim(s) = s
fn trim(number: &str) -> &str {
    if number.contains('.') { number.trim_end_matches('0').trim_end_matches('.') } else { number }
}

#[cfg(test)]
mod tests {
    use super::format_number;

    #[test]
    fn writes_plain_numbers() {
        assert_eq!(format_number(14.0), "14");
        assert_eq!(format_number(-2.5), "-2.5");
        assert_eq!(format_number(0.1 + 0.2), "0.3");
        assert_eq!(format_number(1.0 / 3.0), "0.333333333333");
        assert_eq!(format_number(2.0 / 3.0), "0.666666666667");
        assert_eq!(format_number(-0.0), "0");
        assert_eq!(format_number(123456789012.0), "123456789012");
    }

    #[test]
    fn writes_extremes_with_an_exponent() {
        assert_eq!(format_number(1.5e20), "1.5e20");
        assert_eq!(format_number(1e-12), "1e-12");
        assert_eq!(format_number(-2.0f64.powi(60)), "-1.15292150461e18");
    }
}
