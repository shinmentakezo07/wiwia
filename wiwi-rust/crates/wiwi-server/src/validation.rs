//! Port of `wiwi/server/validation.py` — shared numeric/boolean validators
//! for admin routes and backup payloads.
//!
//! JSON `bool` is not accepted as a number/integer, non-finite floats are
//! rejected, integral floats (`60.0`) are accepted by `integer` (matching
//! Python's `isinstance(value, float) and value.is_integer()`), and numeric
//! strings are accepted only when `allow_string` is set. Messages match
//! Python's `ValueError` strings verbatim so 400 bodies match.

use serde_json::Value;

pub const MAX_INT64: i64 = i64::MAX;

/// Python's `:g` formatting for simple limit values (`0.0` -> `"0"`,
/// `0.5` -> `"0.5"`).
fn fmt_limit(v: f64) -> String {
    if v.fract() == 0.0 && v.is_finite() && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// Port of `finite_float(value, field, minimum, strict_minimum, allow_string)`.
pub fn finite_float(
    value: &Value,
    field: &str,
    minimum: Option<f64>,
    strict_minimum: bool,
    allow_string: bool,
) -> Result<f64, String> {
    let not_num = || format!("{field} must be a number");
    if value.is_boolean() || value.is_null() {
        return Err(not_num());
    }
    let out = if let Some(n) = value.as_f64() {
        n
    } else if allow_string {
        if let Some(s) = value.as_str() {
            parse_py_float_str(s).ok_or_else(not_num)?
        } else {
            return Err(not_num());
        }
    } else {
        return Err(not_num());
    };
    if !out.is_finite() {
        return Err(format!("{field} must be a finite number"));
    }
    if let Some(min) = minimum {
        if strict_minimum && out <= min {
            return Err(format!("{field} must be greater than {}", fmt_limit(min)));
        }
        if !strict_minimum && out < min {
            return Err(format!("{field} must be at least {}", fmt_limit(min)));
        }
    }
    Ok(out)
}

/// Port of `integer(value, field, minimum, maximum, allow_string)`.
pub fn integer(
    value: &Value,
    field: &str,
    minimum: Option<i64>,
    maximum: Option<i64>,
    allow_string: bool,
) -> Result<i64, String> {
    let not_int = || format!("{field} must be an integer");
    if value.is_boolean() || value.is_null() {
        return Err(not_int());
    }
    // Python's `int` is unbounded, then min/max checks run on the exact value
    // so oversized values report `must be at least` / `must be at most` rather
    // than `must be an integer`. Use i128 (and f64 bounds) to preserve that
    // check order before converting to i64.
    let out128: i128 = if let Some(n) = value.as_i64() {
        n as i128
    } else if let Some(u) = value.as_u64() {
        u as i128
    } else if let Some(f) = value.as_f64() {
        if !f.is_finite() || f.fract() != 0.0 {
            return Err(not_int());
        }
        if f >= i128::MAX as f64 || f <= i128::MIN as f64 {
            if let Some(min) = minimum {
                if f < 0.0 {
                    return Err(format!("{field} must be at least {min}"));
                }
            }
            if let Some(max) = maximum {
                if f > 0.0 {
                    return Err(format!("{field} must be at most {max}"));
                }
            }
            return Err(not_int());
        }
        f.trunc() as i128
    } else if allow_string {
        if let Some(s) = value.as_str() {
            parse_py_int_str(s).ok_or_else(not_int)?
        } else {
            return Err(not_int());
        }
    } else {
        return Err(not_int());
    };
    if let Some(min) = minimum {
        if out128 < min as i128 {
            return Err(format!("{field} must be at least {min}"));
        }
    }
    if let Some(max) = maximum {
        if out128 > max as i128 {
            return Err(format!("{field} must be at most {max}"));
        }
    }
    if out128 < i64::MIN as i128 || out128 > i64::MAX as i128 {
        if let Some(max) = maximum {
            if out128 > max as i128 {
                return Err(format!("{field} must be at most {max}"));
            }
        }
        return Err(not_int());
    }
    Ok(out128 as i64)
}

/// Python `float(str)` — trims whitespace and accepts `_` separators between
/// ASCII digits (`"1_000.5"` -> `1000.5`).
fn parse_py_float_str(s: &str) -> Option<f64> {
    let t = s.trim();
    if !t.contains('_') {
        return t.parse::<f64>().ok();
    }
    let b = t.as_bytes();
    let mut out = String::with_capacity(t.len());
    for (i, &c) in b.iter().enumerate() {
        if c == b'_' {
            let prev_ok = i > 0 && b[i - 1].is_ascii_digit();
            let next_ok = i + 1 < b.len() && b[i + 1].is_ascii_digit();
            if !prev_ok || !next_ok {
                return None;
            }
            continue;
        }
        out.push(c as char);
    }
    out.parse::<f64>().ok()
}

/// Python `int(str)` (base 10) — trims whitespace, accepts `+`/`-` sign and
/// `_` separators between ASCII digits, rejects decimal points/exponents.
fn parse_py_int_str(s: &str) -> Option<i128> {
    let t = s.trim();
    let b = t.as_bytes();
    if b.is_empty() {
        return None;
    }
    let (sign, rest) = match b[0] {
        b'+' => (1i128, &b[1..]),
        b'-' => (-1i128, &b[1..]),
        _ => (1i128, b),
    };
    if rest.is_empty() {
        return None;
    }
    let mut digits = String::with_capacity(rest.len());
    for (i, &c) in rest.iter().enumerate() {
        if c == b'_' {
            let prev_ok = i > 0 && rest[i - 1].is_ascii_digit();
            let next_ok = i + 1 < rest.len() && rest[i + 1].is_ascii_digit();
            if !prev_ok || !next_ok {
                return None;
            }
            continue;
        }
        if !c.is_ascii_digit() {
            return None;
        }
        digits.push(c as char);
    }
    let mag = digits.parse::<i128>().ok()?;
    sign.checked_mul(mag)
}

/// Port of `boolean(value, field)`.
pub fn boolean(value: &Value, field: &str) -> Result<bool, String> {
    value
        .as_bool()
        .ok_or_else(|| format!("{field} must be a boolean"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finite_float_rules() {
        assert_eq!(
            finite_float(&json!(1.5), "x", Some(0.0), false, false),
            Ok(1.5)
        );
        assert!(finite_float(&json!(true), "x", None, false, false).is_err());
        assert_eq!(
            finite_float(&json!(true), "x", None, false, false).unwrap_err(),
            "x must be a number"
        );
        assert_eq!(
            finite_float(&json!(-1.0), "'input_per_1m'", Some(0.0), false, false).unwrap_err(),
            "'input_per_1m' must be at least 0"
        );
        assert_eq!(
            finite_float(&json!(0.0), "t", Some(0.0), true, false).unwrap_err(),
            "t must be greater than 0"
        );
        // Overflow-parsed non-finite or string NaN (allow_string) rejected.
        assert_eq!(
            finite_float(&json!("nan"), "x", None, false, true).unwrap_err(),
            "x must be a finite number"
        );
        // Strings rejected unless allow_string.
        assert!(finite_float(&json!("1.5"), "x", None, false, false).is_err());
        assert_eq!(finite_float(&json!("1.5"), "x", None, false, true), Ok(1.5));
    }

    #[test]
    fn integer_rules() {
        // Integral float accepted (JSON producers emit 1.0), fractional rejected.
        assert_eq!(
            integer(&json!(60.0), "rpm", None, Some(MAX_INT64), false),
            Ok(60)
        );
        assert_eq!(
            integer(&json!(60.5), "rpm", None, None, false).unwrap_err(),
            "rpm must be an integer"
        );
        assert!(integer(&json!(true), "rpm", None, None, false).is_err());
        assert_eq!(
            integer(
                &json!(0),
                "max_input_tokens",
                Some(1),
                Some(MAX_INT64),
                false
            )
            .unwrap_err(),
            "max_input_tokens must be at least 1"
        );
        // Above int64 max is rejected with `at most` (no panic/wrap).
        assert!(integer(&json!(u64::MAX), "rpm", None, Some(MAX_INT64), false).is_err());
        assert_eq!(
            integer(&json!("100"), "rpm", None, Some(MAX_INT64), true),
            Ok(100)
        );
        assert!(integer(&json!("abc"), "rpm", None, None, true).is_err());
        assert_eq!(integer(&json!("1_000"), "rpm", None, None, true), Ok(1000));
        assert!(integer(&json!("1_0.5"), "rpm", None, None, true).is_err());
        // Python int() is unbounded then checks min/max, so oversized numeric
        // values report the bound error, not "must be an integer".
        assert_eq!(
            integer(
                &json!("99999999999999999999999"),
                "rpm",
                Some(1),
                Some(1000),
                true
            )
            .unwrap_err(),
            "rpm must be at most 1000"
        );
        assert_eq!(
            integer(&json!(1e30), "rpm", Some(1), Some(1000), false).unwrap_err(),
            "rpm must be at most 1000"
        );
        assert_eq!(
            finite_float(&json!("1_000.5"), "x", None, false, true),
            Ok(1000.5)
        );
    }

    #[test]
    fn boolean_rules() {
        assert_eq!(boolean(&json!(false), "disabled"), Ok(false));
        assert_eq!(
            boolean(&json!(1), "disabled").unwrap_err(),
            "disabled must be a boolean"
        );
    }
}
