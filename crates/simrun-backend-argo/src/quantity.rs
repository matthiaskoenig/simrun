//! The quantities of Kubernetes, `parse_quantity` of the python client
//! (`kubernetes.utils.quantity`), as the float python makes of its `Decimal`.
//!
//! A quantity is a decimal number with an optional suffix, `Ki`, `Mi`, `Gi`,
//! `Ti`, `Pi` and `Ei` of base 1024, `n`, `u`, `m`, `k`, `K`, `M`, `G`, `T`,
//! `P` and `E` of base 1000. The number is read as `Decimal` reads it
//! (whitespace around, underscores anywhere), and the value is the closest
//! float of the exact product, which is what `float(Decimal)` gives for the
//! quantities the API server writes. The special values of `Decimal`
//! (`Infinity`, `NaN`) and digits other than ASCII are refused; a product of
//! more than 28 digits, which `Decimal` rounds before the float, is not
//! rounded twice.

use serde_json::Value as Json;

use crate::py::str_of;
use simrun_core::backend::BackendError;

/// The suffixes and their exponents, `_EXPONENTS`.
const EXPONENTS: [(char, i32); 10] = [
    ('n', -3),
    ('u', -2),
    ('m', -1),
    ('K', 1),
    ('k', 1),
    ('M', 2),
    ('G', 3),
    ('T', 4),
    ('P', 5),
    ('E', 6),
];

fn exponent(suffix: char) -> Option<i32> {
    EXPONENTS
        .iter()
        .find(|(c, _)| *c == suffix)
        .map(|(_, e)| *e)
}

/// A decimal number: its sign, its digits and its exponent of ten.
struct Decimal {
    negative: bool,
    digits: String,
    exponent: i64,
}

impl Decimal {
    /// The number of a text as `Decimal(text)` reads it, None where it raises.
    fn parse(text: &str) -> Option<Self> {
        let cleaned: String = text.trim().chars().filter(|c| *c != '_').collect();
        let (negative, rest) = match cleaned.as_bytes().first() {
            Some(b'-') => (true, &cleaned[1..]),
            Some(b'+') => (false, &cleaned[1..]),
            _ => (false, cleaned.as_str()),
        };
        let (mantissa, power) = match rest.find(['e', 'E']) {
            Some(at) => (&rest[..at], Some(&rest[at + 1..])),
            None => (rest, None),
        };
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let ascii = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if whole.is_empty() && fraction.is_empty() || !ascii(whole) || !ascii(fraction) {
            return None;
        }
        let mut exponent: i64 = match power {
            None => 0,
            Some(power) => {
                let digits = power.strip_prefix(['+', '-']).unwrap_or(power);
                if digits.is_empty() || !ascii(digits) {
                    return None;
                }
                // a longer exponent is far beyond the floats either way
                let significant = digits.trim_start_matches('0');
                let value: i64 = if significant.is_empty() {
                    0
                } else {
                    significant[..significant.len().min(15)].parse().ok()?
                };
                if power.starts_with('-') {
                    -value
                } else {
                    value
                }
            }
        };
        exponent -= fraction.len() as i64;
        Some(Self {
            negative,
            digits: format!("{whole}{fraction}"),
            exponent,
        })
    }

    /// The closest float.
    fn to_f64(&self) -> f64 {
        let sign = if self.negative { "-" } else { "" };
        format!("{sign}{}e{}", self.digits, self.exponent)
            .parse()
            .unwrap_or(f64::NAN)
    }
}

/// The value of a quantity, `float(parse_quantity(value))`.
///
/// A number is taken as it is; any other value but a text is refused as
/// python refuses its `str`.
///
/// # Errors
///
/// The number or the suffix is invalid, with the messages of python.
pub fn parse_quantity(value: &Json) -> Result<f64, BackendError> {
    match value {
        Json::Number(n) => return Ok(n.as_f64().unwrap_or(f64::NAN)),
        Json::Bool(b) => return Ok(f64::from(u8::from(*b))),
        Json::String(_) => {}
        other => {
            return Err(BackendError::Invalid(format!(
                "Invalid number format: {}",
                str_of(other)
            )));
        }
    }
    let quantity = value.as_str().unwrap_or_default();
    let chars: Vec<char> = quantity.chars().collect();
    let n = chars.len();
    let mut number = quantity;
    let mut suffix: Option<(char, bool)> = None;
    if n >= 2 && chars[n - 1] == 'i' {
        if exponent(chars[n - 2]).is_some() {
            number = &quantity[..quantity.len() - 1 - chars[n - 2].len_utf8()];
            suffix = Some((chars[n - 2], true));
        }
    } else if n >= 1 && exponent(chars[n - 1]).is_some() {
        number = &quantity[..quantity.len() - chars[n - 1].len_utf8()];
        suffix = Some((chars[n - 1], false));
    }
    let Some(mut decimal) = Decimal::parse(number) else {
        return Err(BackendError::Invalid(format!(
            "Invalid number format: {number}"
        )));
    };
    let Some((letter, binary)) = suffix else {
        return Ok(decimal.to_f64());
    };
    // the SI inconsistency: `k` of base 1000, `Ki` of base 1024
    if binary && letter == 'k' {
        return Err(BackendError::Invalid(format!(
            "{quantity} has unknown suffix"
        )));
    }
    let power = exponent(letter).unwrap_or_default();
    if binary {
        // a power of two scales the closest float exactly
        Ok(decimal.to_f64() * 2f64.powi(10 * power))
    } else {
        decimal.exponent += 3 * i64::from(power);
        Ok(decimal.to_f64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn of(text: &str) -> Result<f64, BackendError> {
        parse_quantity(&json!(text))
    }

    #[test]
    fn quantities_with_suffixes() {
        assert_eq!(of("250m").unwrap(), 0.25);
        assert_eq!(of("512Mi").unwrap(), 536_870_912.0);
        assert_eq!(of("1E3m").unwrap(), 1.0);
        assert_eq!(of(" 2 ").unwrap(), 2.0);
        assert_eq!(of("1_000").unwrap(), 1000.0);
        assert_eq!(of(".5").unwrap(), 0.5);
        assert_eq!(of("0.1").unwrap(), 0.1);
    }

    #[test]
    fn refusals_of_python() {
        assert_eq!(
            of("abc").unwrap_err().to_string(),
            "Invalid number format: abc"
        );
        assert_eq!(of("5ki").unwrap_err().to_string(), "5ki has unknown suffix");
        assert_eq!(of("Mi").unwrap_err().to_string(), "Invalid number format: ");
        assert_eq!(
            parse_quantity(&Json::Null).unwrap_err().to_string(),
            "Invalid number format: None"
        );
    }
}
