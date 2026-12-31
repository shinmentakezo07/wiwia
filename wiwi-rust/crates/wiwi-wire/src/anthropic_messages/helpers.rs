//! Wire-semantics helpers shared by the Anthropic Messages submodules.

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::builtin_tools as bt;

/// Python truthiness for a decoded JSON value — `bool(x)` and the `x or y`
/// idiom. `None`/`false`/`0`/`""`/`[]`/`{}` are falsy; everything else (a
/// non-empty string, a junk number) is truthy. Several decode guards key on
/// it (`tool_choice or {}`, `is_error=bool(...)`).
pub(super) fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// A text field coerced the way every decode site here does: a missing key, an
/// explicit null, or a non-string value all become `""` (AUDIT #186).
pub(super) fn str_field(map: &Map<String, Value>, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Optional text field: junk degrades to absent rather than `""` (AUDIT #184).
pub(super) fn opt_str_field(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).map(String::from)
}

/// A required-when-present id/url/payload read: missing, null, non-string, and
/// the empty string are all absent.
pub(super) fn nonempty_str_field<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// `d.get(key)` when it is an object, else an empty object (`or {}`-style
/// guard for `input_schema` / `input` fields).
pub(super) fn object_field_or_empty(map: &Map<String, Value>, key: &str) -> Map<String, Value> {
    match map.get(key) {
        Some(Value::Object(o)) => o.clone(),
        _ => Map::new(),
    }
}

/// Object-or-default schema: a non-dict `input_schema`/`schema` becomes the
/// always-legal `{"type": "object"}` (AUDIT #359).
pub(super) fn schema_object_or_default(raw: Option<&Value>) -> Map<String, Value> {
    match raw {
        Some(Value::Object(o)) => o.clone(),
        _ => {
            let mut m = Map::new();
            m.insert("type".to_string(), json!("object"));
            m
        }
    }
}

/// `media_type` with a dialect default when the value is missing or non-string
/// (an explicit null must not reach the upstream — AUDIT #187).
pub(super) fn media_type_or(src: &Map<String, Value>, default: &str) -> String {
    match src.get("media_type") {
        Some(Value::String(m)) => m.clone(),
        _ => default.to_string(),
    }
}

/// Python `{"thinking_tokens": n} if n else {}` — shared by the sync response
/// and the streaming final frame so both omit a zero (AUDIT #398).
pub(super) fn output_tokens_details(reasoning_tokens: i64) -> Value {
    if reasoning_tokens != 0 {
        json!({"thinking_tokens": reasoning_tokens})
    } else {
        json!({})
    }
}

/// Coerce a decoded `cache_control` value onto the IR's `CacheControl`
/// (`Option<Map>`). The Python forwards the raw value verbatim; the Rust IR
/// type can only hold an object, so junk degrades to `None` (the Rust
/// type-system convention — a malformed marker is dropped, never mangled).
pub(super) fn cache_control_of(v: Option<&Value>) -> ir::CacheControl {
    v.and_then(|v| v.as_object()).cloned()
}

/// Port of the max_tokens / budget_tokens ladder — NOT `ir::coerce_int`
/// (AUDIT #83/#325): this ladder deliberately accepts digit strings
/// (`"77"` → 77) and whole floats (`2048.0` → 2048), which `coerce_int`
/// rejects. The divergence is recorded in AUDIT #325 and is a product call,
/// not a cleanup — unifying the two would change this codec's wire behaviour.
pub(super) fn coerce_int_ladder(raw: &Value) -> Option<i64> {
    match raw {
        // `isinstance(True, int)` is True in Python; the bool check runs first.
        Value::Bool(_) => None,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else {
                match n.as_f64() {
                    // `.is_integer()` on a float.
                    Some(f) if f.fract() == 0.0 && f.is_finite() => Some(f as i64),
                    _ => None,
                }
            }
        }
        // Python `s.strip().isdigit()` then `int(s)` (int tolerates the
        // surrounding whitespace). ASCII digits only: Unicode digit
        // oddities (²) are junk, not numbers.
        Value::String(s) => {
            let t = s.trim();
            if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
                // Python int() is arbitrary-precision: a digit string past
                // i64::MAX is still a huge positive int (so check_output_cap
                // rejects it for max_tokens, and thinking_budget_to_effort
                // maps it to "xhigh" and leaves thinking_type="enabled").
                // Saturating to i64::MAX preserves both outcomes on an i64 IR.
                Some(t.parse::<i64>().unwrap_or(i64::MAX))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Canonical builtin for an Anthropic wire tool type — wraps
/// `bt::canonical_for` with the exact family-stem match of
/// `builtin_tools.py:canonical_for` (AUDIT #691, UPDATE.md Round 235:
/// `tool_search_tool_bm25` / `tool_search_tool_regex` without the version
/// suffix are stems, not `stem_` prefixes). Same local guard in
/// `openai_responses.rs`; the shared `wiwi-ir` helper itself is untouched.
pub(super) fn canonical_anthropic(wire_type: &str) -> Option<&'static str> {
    if let Some(c) = bt::canonical_for("anthropic", wire_type) {
        return Some(c);
    }
    for (canonical, row) in bt::builtin_tool_types() {
        if let Some(Some(family)) = row.get("anthropic") {
            if let Some((stem, _)) = family.rsplit_once('_') {
                if wire_type == stem {
                    return Some(*canonical);
                }
            }
        }
    }
    None
}

/// The last `keep` chars of `s` (Python `t[-room:]`).
pub(super) fn tail_chars(s: &str, keep: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    let start = chars.len().saturating_sub(keep);
    chars[start..].iter().collect()
}

/// Python stdlib `json.dumps` with default options: `", "` / `": "` separators
/// and `ensure_ascii=True` (escapes non-ASCII, DEL, and control chars, with
/// UTF-16 surrogate pairs for astral code points). The Messages decoder uses
/// stdlib `json.dumps` (not orjson) when rendering `tool_reference` /
/// `search_result` / `container_upload` blocks and non-text `tool_result`
/// payloads to text, so the IR text must match character-for-character.
pub(super) fn py_json_dumps(v: &Value) -> String {
    let mut out = String::new();
    write_py_json(v, &mut out);
    out
}

fn write_py_json(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if n.is_f64() {
                out.push_str(&py_float_repr(n.as_f64().unwrap_or(0.0)));
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_py_json_str(s, out),
        Value::Array(a) => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json(item, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, val)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json_str(k, out);
                out.push_str(": ");
                write_py_json(val, out);
            }
            out.push('}');
        }
    }
}

/// Format an f64 the way CPython's `repr`/`json.dumps` does: shortest round-
/// trip digits (ryu already computes those), fixed notation when the decimal
/// point position `decpt` is in `-3..=16`, scientific otherwise with at
/// least two exponent digits (`1e-07`, not `1e-7`).
fn py_float_repr(f: f64) -> String {
    if f == 0.0 {
        return if f.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    let raw = serde_json::Number::from_f64(f)
        .map(|n| n.to_string())
        .unwrap_or_else(|| format!("{f}"));
    let (neg, body) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest.to_string()),
        None => (false, raw),
    };
    let (mant, exp): (&str, i32) = match body.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().unwrap_or(0)),
        None => (body.as_str(), 0),
    };
    let mut point_pos: i32 = match mant.find('.') {
        Some(dot) => dot as i32,
        None => mant.len() as i32,
    } + exp;
    let all_digits: String = mant.chars().filter(|c| *c != '.').collect();
    let trimmed_lead = all_digits.trim_start_matches('0');
    point_pos -= (all_digits.len() - trimmed_lead.len()) as i32;
    let digits = trimmed_lead.trim_end_matches('0');
    if digits.is_empty() {
        return if neg { "-0.0" } else { "0.0" }.to_string();
    }
    let nd = digits.len() as i32;
    let decpt = point_pos;
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if decpt <= -4 || decpt > 16 {
        out.push(digits.as_bytes()[0] as char);
        if nd > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let exp10 = decpt - 1;
        out.push('e');
        out.push(if exp10 < 0 { '-' } else { '+' });
        let mag = exp10.unsigned_abs();
        if mag < 10 {
            out.push('0');
        }
        out.push_str(&mag.to_string());
    } else if decpt <= 0 {
        out.push_str("0.");
        for _ in 0..(-decpt) {
            out.push('0');
        }
        out.push_str(digits);
    } else if decpt >= nd {
        out.push_str(digits);
        for _ in 0..(decpt - nd) {
            out.push('0');
        }
        out.push_str(".0");
    } else {
        out.push_str(&digits[..decpt as usize]);
        out.push('.');
        out.push_str(&digits[decpt as usize..]);
    }
    out
}

fn write_py_json_str(s: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (' '..='~').contains(&c) => out.push(c),
            c => {
                let code = c as u32;
                if code <= 0xFFFF {
                    out.push_str("\\u");
                    for shift in [12, 8, 4, 0] {
                        out.push(HEX[(code >> shift) as usize & 0xF] as char);
                    }
                } else {
                    let v = code - 0x10000;
                    let hi = 0xD800 + (v >> 10);
                    let lo = 0xDC00 + (v & 0x3FF);
                    for unit in [hi, lo] {
                        out.push_str("\\u");
                        for shift in [12, 8, 4, 0] {
                            out.push(HEX[(unit >> shift) as usize & 0xF] as char);
                        }
                    }
                }
            }
        }
    }
    out.push('"');
}
