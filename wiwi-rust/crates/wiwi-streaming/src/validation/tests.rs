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
    let s = schema(json!({"type": "object", "properties": {"a": {"type": ["string", "null"]}}}));
    let (ok, msg) = validate_tool_args("t", r#"{"a": "x"}"#, s.as_ref());
    assert!(ok, "a legal union type was rejected: {msg}");
}

#[test]
fn union_type_array_at_top_level_is_a_union() {
    let s = schema(json!({"type": ["object", "null"], "properties": {"a": {"type": "integer"}}}));
    let (ok, msg) = validate_tool_args("t", r#"{"a": 1}"#, s.as_ref());
    assert!(ok, "a legal top-level union was rejected: {msg}");
}

#[test]
fn union_type_still_rejects_a_real_mismatch() {
    let s = schema(json!({"type": "object", "properties": {"a": {"type": ["string", "null"]}}}));
    let (ok, _) = validate_tool_args("t", r#"{"a": 42}"#, s.as_ref());
    assert!(
        !ok,
        "a value matching no union member must still be rejected"
    );
}

#[test]
fn union_type_accepts_null_for_nullable_property() {
    let s = schema(json!({"type": "object", "properties": {"a": {"type": ["string", "null"]}}}));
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
    let s = schema(json!({"type": "object", "required": [null, {"a": 1}], "properties": ["a"]}));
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
    let s3 = schema(json!({"type": "object", "properties": {"a": {"type": ["string", "null"]}}}))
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
