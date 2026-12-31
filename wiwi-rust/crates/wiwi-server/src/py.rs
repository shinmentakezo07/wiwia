//! Python scalar-parity helpers shared by the admin routes, CLI and
//! validation layer.
//!
//! The gateway's request validation and error bodies match Python's
//! `json.loads` / `int()` / `str()` / `bool()` semantics verbatim, so these
//! helpers live in one module instead of drifting across copies.

use serde_json::Value;

/// Python `bool(v)` for a JSON value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `not v` for a JSON value.
pub fn falsy(v: &Value) -> bool {
    !truthy(v)
}

/// Python `str(v)` for the scalar shapes the admin surface accepts.
pub fn str_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(b) => (if *b { "True" } else { "False" }).to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// Python `str(v or "")` — falsy values become `""`, truthy ones `str()`.
pub fn truthy_str(v: Option<&Value>) -> String {
    match v {
        None => String::new(),
        Some(v) if falsy(v) => String::new(),
        Some(v) => str_of(v),
    }
}

/// Python `repr(str)` for the common cases (`'abc'`, or `"a'b"` when the
/// string carries single but not double quotes).
pub fn str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python `int(str)` (base 10) with base-10 digits/underscores, saturating at
/// the i64 bounds (used for `int(qp.get(key))` backup parameters).
pub fn int_literal(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let u = t.strip_prefix(['+', '-']).unwrap_or(t);
    if u.is_empty() {
        return None;
    }
    let b = u.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        if c == b'_'
            && (i == 0
                || i + 1 == b.len()
                || !b[i - 1].is_ascii_digit()
                || !b[i + 1].is_ascii_digit())
        {
            return None;
        }
    }
    let clean: String = t.chars().filter(|c| *c != '_').collect();
    if let Ok(v) = clean.parse::<i64>() {
        return Some(v);
    }
    let core = clean.strip_prefix(['+', '-']).unwrap_or(&clean);
    if !core.is_empty() && core.bytes().all(|c| c.is_ascii_digit()) {
        return Some(if clean.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        });
    }
    None
}

/// Pydantic's lax `int` parsing of a query-string value: accepts surrounding
/// whitespace, `_` separators between digits, integral `.0` decimals and
/// saturating integers beyond i64.
pub fn lax_int(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let unsigned = t.strip_prefix(['+', '-']).unwrap_or(t);
    if unsigned.is_empty() {
        return None;
    }
    let b = unsigned.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        if c == b'_'
            && (i == 0
                || i + 1 == b.len()
                || !b[i - 1].is_ascii_digit()
                || !b[i + 1].is_ascii_digit())
        {
            return None;
        }
    }
    let clean: String = t.chars().filter(|c| *c != '_').collect();
    if let Ok(v) = clean.parse::<i64>() {
        return Some(v);
    }
    let core = clean.strip_prefix(['+', '-']).unwrap_or(&clean);
    if !core.is_empty() && core.bytes().all(|c| c.is_ascii_digit()) {
        return Some(if clean.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        });
    }
    if core.contains('.') && !core.contains(['e', 'E']) {
        if let Ok(f) = clean.parse::<f64>() {
            if f.is_finite() && f.fract() == 0.0 {
                if f >= 9_223_372_036_854_775_808.0 {
                    return Some(i64::MAX);
                }
                if f <= -9_223_372_036_854_775_808.0 {
                    return Some(i64::MIN);
                }
                return Some(f as i64);
            }
        }
    }
    None
}

/// Python `int(str)` (base 10), exact through i128 (used by the JSON
/// validator so overflow is reported against the bound, not as a type error).
pub fn int_exact(s: &str) -> Option<i128> {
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

/// Python `float(str)` — trims whitespace and accepts `_` separators between
/// ASCII digits (`"1_000.5"` -> `1000.5`).
pub fn float_str(s: &str) -> Option<f64> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn truthy_str_and_repr_match_python_shapes() {
        assert!(truthy(&json!([1])));
        assert!(falsy(&json!(0)));
        assert_eq!(truthy_str(Some(&json!(""))), "");
        assert_eq!(truthy_str(Some(&json!(0))), "");
        assert_eq!(truthy_str(Some(&json!(true))), "True");
        assert_eq!(str_of(&Value::Null), "None");
        assert_eq!(str_repr("a'b"), "\"a'b\"");
        assert_eq!(str_repr("a\n"), "'a\\n'");
    }

    #[test]
    fn integer_parsers_handle_underscores_floats_and_saturation() {
        assert_eq!(int_literal(" 1_024 "), Some(1024));
        assert_eq!(int_literal("80.5"), None);
        assert_eq!(int_literal("99999999999999999999999"), Some(i64::MAX));
        assert_eq!(lax_int("60.0"), Some(60));
        assert_eq!(lax_int("60.5"), None);
        assert_eq!(lax_int("-1"), Some(-1));
        assert_eq!(int_exact("1_000"), Some(1000));
        assert_eq!(
            int_exact("99999999999999999999999"),
            Some(99_999_999_999_999_999_999_999)
        );
        assert_eq!(float_str("1_000.5"), Some(1000.5));
        assert_eq!(float_str("1__0.5"), None);
    }
}
