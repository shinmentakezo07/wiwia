//! Port of `wiwi/streaming/validation.py` — tool-call argument validation on
//! close.
//!
//! Validates accumulated tool-call arguments against the tool's JSON schema
//! when a `ToolCallClose` delta arrives. Violations are logged via `tracing`
//! and returned to the caller (which attaches them to request metadata)
//! rather than failing the stream — the client still receives the tool call,
//! but with a warning flag.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::partial_json::parse_repaired_json;

/// Cap raw tool-arg payloads at 1 MiB to bound memory and JSON-parse time.
/// A model can otherwise emit an unbounded stream that grows the buffer
/// without limit, eventually OOM-ing the gateway process.
pub const MAX_TOOL_ARGS_BYTES: usize = 1024 * 1024;

/// Stable short hash of `raw_args` for log correlation without leaking PII.
fn fingerprint(raw_args: &str) -> String {
    // Python encodes with `errors="replace"`; a Rust `&str` is always valid
    // UTF-8, so `as_bytes` is exact and no replacement is ever needed.
    let digest = Sha256::digest(raw_args.as_bytes());
    hex::encode(digest)[..16].to_string()
}

/// Port of `validate_tool_args` — validate `raw_args` against `schema`.
///
/// Returns `(valid, message)`. When `schema` is None or empty, validation is
/// skipped and `(true, "")` is returned. Violations are logged but never
/// panic — the caller decides whether to attach a warning.
///
/// Two Python-level defensive coercions are enforced by the type system
/// instead of at runtime:
/// * a truthy NON-dict schema (a bare string, a list) used to reach
///   `schema.get` and raise `AttributeError` out of the pump's mid-stream
///   handler — a caller-supplied malformed tool schema cooled a healthy
///   deployment for a shape that carries no validation semantics
///   (AUDIT_REPORT H4). `Option<&Map>` makes "not a dict" unrepresentable;
///   the empty-map skip below is the defence in depth for every caller.
/// * a non-string `raw_args` (a dict from an adapter that skipped
///   `coerce_args_fragment`, an int from a hand-written caller) raised
///   `AttributeError` out of the same seam (AUDIT #176's round); the `&str`
///   parameter enforces the documented type at the boundary.
pub fn validate_tool_args(
    tool_name: &str,
    raw_args: &str,
    schema: Option<&Map<String, Value>>,
) -> (bool, String) {
    let Some(schema) = schema.filter(|s| !s.is_empty()) else {
        return (true, String::new());
    };
    // Reject oversize payloads up front so a hostile/malformed model cannot
    // push megabytes of args into a JSON parse. We never log the payload
    // itself — just length and a short fingerprint.
    let raw_bytes = raw_args.len();
    if raw_bytes > MAX_TOOL_ARGS_BYTES {
        let msg = format!("tool '{tool_name}': arguments exceed {MAX_TOOL_ARGS_BYTES} byte cap");
        tracing::warn!(
            tool = tool_name,
            bytes = raw_bytes,
            fingerprint = fingerprint(raw_args),
            "tool_args_oversize"
        );
        return (false, msg);
    }
    let args: Value = match serde_json::from_str(raw_args) {
        Ok(v) => v,
        Err(_) => {
            // A stream truncated mid-args (token limit, client disconnect, a
            // provider that drops the tail) is the COMMON case, not the
            // exceptional one — the non-streaming path already repairs it
            // before parsing (gateway `_apply_event`). Validating the
            // unrepaired text here flagged those calls as "not valid JSON"
            // while the very same payload produced a clean tool call on a
            // non-streaming request, so the advisory signal was wrong
            // roughly half the time it fired. Repair first, exactly like
            // the sync path; only genuinely unrepairable input is a
            // violation.
            match parse_repaired_json(raw_args) {
                Some(v) => v,
                None => {
                    let msg = format!("tool '{tool_name}': arguments are not valid JSON");
                    // Never log raw_args: tool arguments often contain user
                    // secrets.
                    tracing::warn!(
                        tool = tool_name,
                        bytes = raw_bytes,
                        fingerprint = fingerprint(raw_args),
                        "tool_args_invalid_json"
                    );
                    return (false, msg);
                }
            }
        }
    };

    // Basic type checking against the schema.
    let expected_type = schema.get("type").filter(|v| json_truthy(v));
    if let Some(expected) = expected_type {
        if !check_type(&args, Some(expected)) {
            let msg = format!(
                "tool '{tool_name}': expected {}, got {}",
                render_expected(expected),
                python_type_name(&args)
            );
            tracing::warn!(
                tool = tool_name,
                expected = %render_expected(expected),
                actual = python_type_name(&args),
                "tool_args_type_mismatch"
            );
            return (false, msg);
        }

        // Check required properties for object type.
        if expected == "object" {
            if let Value::Object(args_map) = &args {
                if let Some(violation) = check_object_schema(tool_name, schema, args_map) {
                    return violation;
                }
            }
        }
    }

    (true, String::new())
}

/// The object-schema half of `validate_tool_args` (`required` + per-property
/// types). Returns `Some((false, msg))` on the first violation to feed the
/// `?`-shaped early return above; `None` means "keep validating / valid".
fn check_object_schema(
    tool_name: &str,
    schema: &Map<String, Value>,
    args_map: &Map<String, Value>,
) -> Option<(bool, String)> {
    // The nested keyword reads are caller-controlled shapes too: a `required`
    // that is not a list (null, an int, a string) is not iterable and
    // `properties` that is not a dict has no `.get`, so both raised out of
    // the pump's mid-stream handler — the caller's own stream died with no
    // finish_reason and the deployment's key was cooled for every other
    // user. Same seam, same rule as the top-level guard above: a shape that
    // carries no validation semantics is skipped, not raised on (AUDIT #192).
    let required: &[Value] = match schema.get("required") {
        Some(Value::Array(items)) => items,
        _ => &[],
    };
    // A member is matched against the args keys by hashing it: an unhashable
    // one (a nested dict/list, a plausible hand-written mistake) raised
    // TypeError on the lookup — the same crash by another door. It names no
    // property, so it is skipped rather than raised on; every other member
    // keeps its historical semantics (a non-string scalar can never equal a
    // JSON object key and stays "missing").
    let mut missing: Vec<&Value> = Vec::new();
    for r in required {
        match r {
            Value::Array(_) | Value::Object(_) => continue,
            Value::String(s) => {
                if !args_map.contains_key(s) {
                    missing.push(r);
                }
            }
            _ => missing.push(r),
        }
    }
    if !missing.is_empty() {
        let list = py_value_repr(&Value::Array(
            missing.iter().map(|v| (*v).clone()).collect(),
        ));
        let msg = format!("tool '{tool_name}': missing required properties: {list}");
        tracing::warn!(tool = tool_name, missing = %list, "tool_args_missing_required");
        return Some((false, msg));
    }

    // Per-property types. Without this the declared types were never
    // enforced at all — `check_type` only ran on the whole args object, so a
    // boolean in a "number" field passed validation untouched.
    if let Some(Value::Object(properties)) = schema.get("properties") {
        for (prop, value) in args_map {
            let Some(Value::Object(spec)) = properties.get(prop) else {
                continue;
            };
            let want = spec.get("type");
            // A property with no `type` is unconstrained, not "must be
            // null": JSON Schema treats an absent keyword as
            // always-satisfied, and `description`/`enum`/`anyOf`/`$ref`/
            // `const`-only properties are common in real tool definitions.
            // `check_type(value, None)` already returns true for an unknown
            // type, so an old `not want` short-circuit only served to reject
            // them first (AUDIT #141).
            if !check_type(value, want) {
                let expected = render_expected(want.unwrap_or(&Value::Null));
                let msg = format!(
                    "tool '{tool_name}': property '{prop}' expected {expected}, got {}",
                    json_type_name(value)
                );
                tracing::warn!(
                    tool = tool_name,
                    prop = prop,
                    expected = %expected,
                    actual = json_type_name(value),
                    "tool_args_property_type_mismatch"
                );
                return Some((false, msg));
            }
        }
    }
    None
}

/// JSON-schema-ish name for a decoded value (for the per-property messages).
fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "boolean",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "integer"
            } else {
                "number"
            }
        }
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
        Value::Null => "null",
    }
}

/// Python's `type(args).__name__`, used only by the TOP-LEVEL mismatch
/// message (the Python formats `type(args).__name__` there and
/// `_type_name(value)` per-property; both spellings are preserved).
fn python_type_name(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
        Value::Null => "NoneType",
    }
}

/// Render an `expected` value into a message: a bare string for the string
/// form (Python's f-string interpolation of a str), Python `repr` for
/// anything else (lists render as `['object', 'null']`, matching Python's
/// f-string `{expected_type}`).
fn render_expected(expected: &Value) -> String {
    match expected {
        Value::String(s) => s.clone(),
        other => py_value_repr(other),
    }
}

/// Python `str(value)` for JSON values appearing in Python list/dict reprs.
fn py_value_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => py_str_repr(s),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(py_value_repr).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_str_repr(k), py_value_repr(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

/// Python `repr(str)` for the common string shapes in schema property names.
fn py_str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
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

/// Python truthiness for a JSON value (`None`, `false`, `0`, `""`, `[]`,
/// `{}` are falsy) — the `if expected_type` gate in `validate_tool_args`,
/// and the `bool(rec.get(...))` coercions in the tape journal.
pub fn json_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Port of `_check_type` — check that `value` matches the JSON schema
/// `expected` type.
///
/// `expected` is normally a type string, but may also be the **array** form
/// `["string", "null"]` — the canonical nullable encoding emitted by OpenAI
/// structured outputs, Pydantic v2, and Claude Code's own tool definitions.
/// A list is a union: the value is valid when it matches any member. The old
/// Python code passed the list straight to `type_map.get()`, and hashing an
/// unhashable list raised TypeError out of the stream pump, killing the
/// response mid-flight (AUDIT #138). A non-string, non-list expected value
/// and an unknown type name both mean "unconstrained".
pub fn check_type(value: &Value, expected: Option<&Value>) -> bool {
    match expected {
        None => true, // no type keyword: unconstrained
        Some(Value::Array(members)) => members.iter().any(|m| check_type(value, Some(m))),
        Some(Value::String(expected)) => check_type_keyword(value, expected),
        Some(_) => true, // unsupported type form: unconstrained
    }
}

/// The string-keyword arm of `check_type` (`_JSON_TYPE_MAP` in the Python).
/// In Python, `bool` is a subclass of `int` (and thus of `int|float`), so it
/// is rejected explicitly for "integer" and "number" — a JSON boolean is not
/// a JSON number. serde_json models booleans and numbers as distinct
/// types, so the subclass hazard cannot arise structurally; the keyword
/// checks below document the same intent.
fn check_type_keyword(value: &Value, expected: &str) -> bool {
    match expected {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true, // unknown type: skip
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema(v: Value) -> Option<Map<String, Value>> {
        v.as_object().cloned()
    }

    // -- TestSchemaValidation (test_streaming_improvements.py) -------------

    #[test]
    fn valid_args() {
        let s = schema(json!({"type": "object", "properties": {"name": {"type": "string"}}}));
        let (valid, msg) = validate_tool_args("search", r#"{"name": "test"}"#, s.as_ref());
        assert!(valid);
        assert_eq!(msg, "");
    }

    #[test]
    fn invalid_json() {
        let s = schema(json!({"type": "object"}));
        let (valid, msg) = validate_tool_args("search", "not json", s.as_ref());
        assert!(!valid);
        assert!(msg.contains("not valid JSON"));
    }

    #[test]
    fn type_mismatch() {
        let s = schema(json!({"type": "object"}));
        let (valid, msg) = validate_tool_args("search", "[1, 2, 3]", s.as_ref());
        assert!(!valid);
        // The Python top-level message interpolates `type(args).__name__`.
        assert!(msg.contains("expected object"));
        assert!(msg.contains("list"));
    }

    #[test]
    fn missing_required() {
        let s = schema(json!({"type": "object", "required": ["name"]}));
        let (valid, msg) = validate_tool_args("search", r#"{"age": 30}"#, s.as_ref());
        assert!(!valid);
        assert!(msg.contains("missing required"));
        assert!(msg.contains("name"));
    }

    #[test]
    fn no_schema_skips_validation() {
        let (valid, msg) = validate_tool_args("search", "anything", None);
        assert!(valid);
        assert_eq!(msg, "");
        // An empty schema map is the same "no validation semantics" case.
        let empty = Map::new();
        let (valid, msg) = validate_tool_args("search", "anything", Some(&empty));
        assert!(valid);
        assert_eq!(msg, "");
    }

    #[test]
    fn integer_not_bool() {
        // bool is a subclass of int in Python, so it must be rejected
        // explicitly for "integer". Per-property types are checked, not
        // just the top-level object type — previously this returned true,
        // letting a boolean through an integer field (AUDIT #20).
        let s = schema(json!({"type": "object", "properties": {"count": {"type": "integer"}}}));
        let (valid, msg) = validate_tool_args("test", r#"{"count": true}"#, s.as_ref());
        assert!(!valid);
        assert!(msg.contains("count"));
    }

    #[test]
    fn number_not_bool() {
        let s = schema(json!({"type": "object", "properties": {"score": {"type": "number"}}}));
        let (valid, msg) = validate_tool_args("test", r#"{"score": true}"#, s.as_ref());
        assert!(!valid);
        assert!(msg.contains("score"));
    }

    #[test]
    fn property_type_ok() {
        let s = schema(json!({"type": "object", "properties": {"score": {"type": "number"}}}));
        let (valid, _msg) = validate_tool_args("test", r#"{"score": 1.5}"#, s.as_ref());
        assert!(valid);
    }

    // -- union type arrays (AUDIT #138, test_fix_round49) -------------------

    #[test]
    fn union_type_array_in_property_is_a_union() {
        let s =
            schema(json!({"type": "object", "properties": {"a": {"type": ["string", "null"]}}}));
        let (ok, msg) = validate_tool_args("t", r#"{"a": "x"}"#, s.as_ref());
        assert!(ok, "a legal union type was rejected: {msg}");
    }

    #[test]
    fn union_type_array_at_top_level_is_a_union() {
        let s =
            schema(json!({"type": ["object", "null"], "properties": {"a": {"type": "integer"}}}));
        let (ok, msg) = validate_tool_args("t", r#"{"a": 1}"#, s.as_ref());
        assert!(ok, "a legal top-level union was rejected: {msg}");
    }

    #[test]
    fn union_type_still_rejects_a_real_mismatch() {
        let s =
            schema(json!({"type": "object", "properties": {"a": {"type": ["string", "null"]}}}));
        let (ok, _) = validate_tool_args("t", r#"{"a": 42}"#, s.as_ref());
        assert!(
            !ok,
            "a value matching no union member must still be rejected"
        );
    }

    #[test]
    fn union_type_accepts_null_for_nullable_property() {
        let s =
            schema(json!({"type": "object", "properties": {"a": {"type": ["string", "null"]}}}));
        let (ok, msg) = validate_tool_args("t", r#"{"a": null}"#, s.as_ref());
        assert!(ok, "null must satisfy a [string,null] union: {msg}");
    }

    // -- repair before flagging (test_fix_round94) --------------------------

    #[test]
    fn repairs_truncated_args_before_flagging() {
        let s = schema(
            json!({"type": "object", "properties": {"a": {"type": "integer"}}, "required": ["a"]}),
        );
        let (ok, msg) = validate_tool_args("f", r#"{"a": 1"#, s.as_ref());
        assert!(ok, "{msg}");
    }

    #[test]
    fn still_flags_unrepairable_args() {
        let s = schema(json!({"type": "object"}));
        let (ok, msg) = validate_tool_args("f", "not json at all", s.as_ref());
        assert!(!ok);
        assert!(msg.contains("not valid JSON"));
    }

    #[test]
    fn flags_property_type_mismatch_after_repair() {
        // Repair only rescues SHAPE; a schema violation inside the repaired
        // value is still a violation.
        let s = schema(json!({"type": "object", "properties": {"a": {"type": "integer"}}}));
        let (ok, _) = validate_tool_args("f", r#"{"a": "x"#, s.as_ref());
        assert!(!ok);
    }

    // -- malformed nested schemas are skipped, never raised (AUDIT #192,
    //    test_fix_round79) -----------------------------------------------------

    #[test]
    fn malformed_nested_schemas_validate_clean() {
        for s in [
            json!({"type": "object", "properties": ["a"]}),
            json!({"type": "object", "properties": "nope"}),
            json!({"type": "object", "properties": 7}),
            json!({"type": "object", "required": null}),
            json!({"type": "object", "required": 3}),
            json!({"type": "object", "required": [{"a": 1}]}), // unhashable member
            json!({"type": "object", "required": [["a"]]}),    // unhashable member
        ] {
            let s = schema(s).unwrap();
            assert_eq!(
                validate_tool_args("t", r#"{"x": 1}"#, Some(&s)),
                (true, String::new()),
                "malformed schema must be skipped, not raised on: {s:?}"
            );
        }
    }

    #[test]
    fn hashable_junk_member_still_takes_the_reject_path() {
        // None IS hashable in Python: it lands in `missing`, the ordinary
        // reject path — the contract is "nothing raises", not "everything
        // validates clean".
        let s =
            schema(json!({"type": "object", "required": [null, {"a": 1}], "properties": ["a"]}));
        let (ok, msg) = validate_tool_args("t", r#"{"x": 1}"#, s.as_ref());
        assert!(!ok, "the hashable None member must count as missing: {msg}");
    }

    #[test]
    fn malformed_nested_schema_does_not_suppress_real_violations() {
        let s = schema(
            json!({"type": "object", "required": ["y"], "properties": {"y": {"type": "string"}}}),
        );
        let (ok, msg) = validate_tool_args("t", r#"{"x": 1}"#, s.as_ref());
        assert!(!ok);
        assert!(msg.contains("y"));
        let (ok, _) = validate_tool_args("t", r#"{"y": 1}"#, s.as_ref());
        assert!(!ok, "property type still enforced");
        let (ok, _) = validate_tool_args("t", r#"{"y": "s"}"#, s.as_ref());
        assert!(ok);
    }

    // -- per-property checks (test_fix_round9) -------------------------------

    #[test]
    fn valid_property_types_pass() {
        let s = schema(json!({"type": "object",
            "properties": {"n": {"type": "number"}, "s": {"type": "string"}, "b": {"type": "boolean"}}}));
        let (valid, _) = validate_tool_args("t", r#"{"n": 1.5, "s": "hi", "b": true}"#, s.as_ref());
        assert!(valid);
    }

    #[test]
    fn undeclared_properties_are_not_rejected() {
        let s = schema(json!({"type": "object", "properties": {"a": {"type": "string"}}}));
        let (valid, _) = validate_tool_args("t", r#"{"a": "x", "extra": 1}"#, s.as_ref());
        assert!(valid);
    }

    #[test]
    fn property_with_no_type_is_unconstrained() {
        // AUDIT #141: `description`/`enum`/`anyOf`-only properties are
        // always-satisfied, not "must be null".
        let s = schema(json!({"type": "object", "properties": {"a": {"description": "any"}}}));
        let (ok, msg) = validate_tool_args("t", r#"{"a": 7}"#, s.as_ref());
        assert!(ok, "{msg}");
    }

    // -- the oversize cap (test_fix_round6) ----------------------------------

    #[test]
    fn caps_oversize() {
        let huge = "x".repeat(2 * 1024 * 1024); // 2 MiB, above the 1 MiB cap
        let s = schema(json!({"type": "string"}));
        let (valid, msg) = validate_tool_args("t", &huge, s.as_ref());
        assert!(!valid);
        assert!(msg.to_lowercase().contains("too large") || msg.to_lowercase().contains("cap"));
    }

    #[test]
    fn under_cap_works() {
        let s = schema(json!({"type": "string"}));
        let (valid, _msg) = validate_tool_args("t", r#""hi""#, s.as_ref());
        assert!(valid);
    }

    #[test]
    fn python_repr_messages_match_ground_truth() {
        // Exact strings verified against wiwi.streaming.validation.validate_tool_args.
        let s1 = schema(json!({"type": "object", "required": ["a", "b"]})).unwrap();
        assert_eq!(
            validate_tool_args("t", "{\"x\":1}", Some(&s1)),
            (
                false,
                "tool 't': missing required properties: ['a', 'b']".to_string()
            )
        );
        let s2 = schema(json!({"type": "object", "required": [null, true, "a", 1.5]})).unwrap();
        assert_eq!(
            validate_tool_args("t", "{\"x\":1}", Some(&s2)),
            (
                false,
                "tool 't': missing required properties: [None, True, 'a', 1.5]".to_string()
            )
        );
        let s3 =
            schema(json!({"type": "object", "properties": {"a": {"type": ["string", "null"]}}}))
                .unwrap();
        assert_eq!(
            validate_tool_args("t", "{\"a\":true}", Some(&s3)),
            (
                false,
                "tool 't': property 'a' expected ['string', 'null'], got boolean".to_string()
            )
        );
        let s4 = schema(json!({"type": ["object", "null"]})).unwrap();
        assert_eq!(
            validate_tool_args("t", "123", Some(&s4)),
            (
                false,
                "tool 't': expected ['object', 'null'], got int".to_string()
            )
        );
    }

    #[test]
    fn messages_never_carry_the_raw_payload() {
        // H6: log/message surfaces carry length + fingerprint, never the raw
        // args (tool arguments often contain user secrets).
        let secret = "not-valid-json-super-secret-pw-1234";
        let s = schema(json!({"type": "string"}));
        let (valid, msg) = validate_tool_args("t", secret, s.as_ref());
        assert!(!valid);
        assert!(!msg.contains(secret));
        assert_eq!(fingerprint(secret).len(), 16);
        assert_ne!(fingerprint(secret), secret);
    }
}
