use super::*;
use crate::types::StopReason;
use serde_json::{json, Map, Value};

#[test]
fn normalize_finish_totality() {
    assert_eq!(normalize_finish_reason(&json!("stop")), StopReason::Stop);
    assert_eq!(
        normalize_finish_reason(&json!("tool_calls")),
        StopReason::ToolCall
    );
    assert_eq!(
        normalize_finish_reason(&json!("tool_use")),
        StopReason::ToolCall
    );
    assert_eq!(
        normalize_finish_reason(&json!("max_tokens")),
        StopReason::Length
    );
    assert_eq!(
        normalize_finish_reason(&json!("end_turn")),
        StopReason::Stop
    );
    assert_eq!(
        normalize_finish_reason(&json!("stop_sequence")),
        StopReason::StopSequence
    );
    // Non-string and unknown both degrade to Stop without raising.
    assert_eq!(normalize_finish_reason(&json!(42)), StopReason::Stop);
    assert_eq!(normalize_finish_reason(&json!(null)), StopReason::Stop);
    assert_eq!(
        normalize_finish_reason(&json!("weird_new_reason")),
        StopReason::Stop
    );
}

#[test]
fn ir_to_openai_fallbacks() {
    assert_eq!(ir_to_openai_finish("tool_call"), "tool_calls");
    assert_eq!(ir_to_openai_finish("context_window_exceeded"), "length");
    // Anthropic-only reasons degrade to the OpenAI fallback.
    assert_eq!(ir_to_openai_finish("pause_turn"), "stop");
    assert_eq!(ir_to_openai_finish("compaction"), "stop");
    assert_eq!(ir_to_openai_finish("junk"), "stop");
}

#[test]
fn tool_call_validity() {
    assert!(tool_call_finish_is_valid("stop", 0, 0));
    assert!(!tool_call_finish_is_valid("tool_call", 0, 0));
    assert!(tool_call_finish_is_valid("tool_call", 1, 0));
    assert!(tool_call_finish_is_valid("tool_call", 0, 1));
}

#[test]
fn extras_ops() {
    let src = serde_json::from_value::<Map<String, Value>>(
        json!({"model": "gpt-4o", "temperature": 0.7, "user": "u1"}),
    )
    .unwrap();
    let extras = carry_extras(&src, &["model"]);
    assert!(extras.contains_key("temperature"));
    assert!(!extras.contains_key("model"));

    let a = serde_json::from_value::<Map<String, Value>>(json!({"x": 1})).unwrap();
    let b = serde_json::from_value::<Map<String, Value>>(json!({"x": 2, "y": 3})).unwrap();
    let merged = merge_extras(&[Some(&a), None, Some(&b)]);
    assert_eq!(merged.get("x"), Some(&json!(2)));
    assert_eq!(merged.get("y"), Some(&json!(3)));
}

#[test]
fn coercions() {
    assert_eq!(coerce_float(&json!(0.5)), Some(0.5));
    assert_eq!(coerce_float(&json!(1)), Some(1.0));
    assert_eq!(coerce_float(&json!(true)), None);
    assert_eq!(coerce_float(&json!("0.5")), None);
    assert_eq!(coerce_float(&json!([1])), None);

    assert!(wire_bool(&json!(true)));
    assert!(wire_bool(&json!(1)));
    assert!(!wire_bool(&json!("false")));
    assert!(!wire_bool(&json!(0)));
    assert!(!wire_bool(&json!([1])));

    assert_eq!(wire_bool_opt(&json!(null)), None);
    assert_eq!(wire_bool_opt(&json!("yes")), None);
    assert_eq!(wire_bool_opt(&json!(true)), Some(true));
    assert_eq!(wire_bool_opt(&json!(1)), Some(true));
    assert_eq!(wire_bool_opt(&json!(0)), Some(false));
}

#[test]
fn typed_passthrough_predicates() {
    assert!(wire_str(&json!("x")));
    assert!(!wire_str(&json!(1)));
    assert!(wire_int(&json!(5)));
    assert!(wire_int(&json!(5.0)));
    assert!(!wire_int(&json!(5.5)));
    assert!(!wire_int(&json!(true)));
    assert!(wire_number(&json!(0.5)));
    assert!(wire_number(&json!(2)));
    assert!(!wire_number(&json!(true)));
    assert!(!wire_number(&json!("0.5")));
    assert!(wire_bool_ok(&json!(true)));
    assert!(wire_bool_ok(&json!(0)));
    assert!(wire_bool_ok(&json!(1)));
    assert!(!wire_bool_ok(&json!(2)));
    assert!(!wire_bool_ok(&json!("true")));
    assert!(wire_str_map(&json!({"a": "b"})));
    assert!(!wire_str_map(&json!({"a": 1})));
    assert!(!wire_str_map(&json!(["a"])));
    assert!(wire_number_map(&json!({"k": 1, "j": -2.5})));
    assert!(!wire_number_map(&json!({"k": "x"})));
    assert!(!wire_number_map(&json!({"k": true})));
    assert!(wire_str_list(&json!(["text", "audio"])));
    assert!(!wire_str_list(&json!(["text", 1])));
    assert!(wire_object(&json!({})));
    assert!(!wire_object(&json!([])));
    assert!(wire_array(&json!([])));
    assert!(!wire_array(&json!({})));
    assert!(wire_str_or_object(&json!("c1")));
    assert!(wire_str_or_object(&json!({})));
    assert!(!wire_str_or_object(&json!(1)));
    assert!(wire_array_or_str(&json!([])));
    assert!(wire_array_or_str(&json!("default")));
    assert!(!wire_array_or_str(&json!({})));
}

#[test]
fn drop_malformed_filters_only_bad_typed_keys() {
    let src = serde_json::from_value::<Map<String, Value>>(json!({
        "user": 7,
        "store": false,
        "extra": 3,
        "metadata": {"a": "b"},
    }))
    .unwrap();
    let table: TypedPassthroughTable = &[
        ("user", wire_str),
        ("store", wire_bool_ok),
        ("metadata", wire_str_map),
    ];
    let out = drop_malformed(src, table);
    assert!(!out.contains_key("user"));
    assert_eq!(out.get("store"), Some(&json!(false)));
    assert_eq!(out.get("extra"), Some(&json!(3)));
    assert_eq!(out.get("metadata"), Some(&json!({"a": "b"})));
}

#[test]
fn output_cap_range() {
    assert_eq!(check_output_cap(None, "max_tokens"), Ok(None));
    assert_eq!(check_output_cap(Some(0), "max_tokens"), Ok(Some(0)));
    assert_eq!(
        check_output_cap(Some(MAX_OUTPUT_TOKENS), "max_tokens"),
        Ok(Some(MAX_OUTPUT_TOKENS))
    );
    let err = check_output_cap(Some(-1), "max_tokens").unwrap_err();
    assert!(err.contains("must not be negative"), "{err}");
    let err = check_output_cap(Some(MAX_OUTPUT_TOKENS + 1), "max_tokens").unwrap_err();
    assert!(err.contains("must be no greater than"), "{err}");
    assert_eq!(
        wire_output_cap(&json!(128), "max_output_tokens"),
        Ok(Some(128))
    );
    // Malformed cap is None-dropped, not an error.
    assert_eq!(
        wire_output_cap(&json!("junk"), "max_output_tokens"),
        Ok(None)
    );
    // Out of range is an error.
    assert!(wire_output_cap(&json!(1e18), "max_output_tokens").is_err());
}

#[test]
fn prompt_conventions() {
    // OpenAI convention: inclusive.
    assert_eq!(inclusive_prompt(100, 20, Some(true)), 100);
    assert_eq!(inclusive_prompt(100, 20, Some(false)), 120);
    assert_eq!(inclusive_prompt(100, 20, None), 100);
    // Anthropic convention: exclusive.
    assert_eq!(exclusive_prompt(80, 20, Some(true)), 60);
    assert_eq!(exclusive_prompt(80, 20, Some(false)), 80);
    assert_eq!(exclusive_prompt(80, 20, None), 80);
}
#[test]
fn wire_output_cap_round233_junk_sweep() {
    // Round 233 / AUDIT #681 parity: every JSON-representable malformed
    // shape None-drops rather than raising or silently uncapping.
    for junk in [
        json!(null),
        json!([1]),
        json!({"a": 1}),
        json!(true),
        json!(false),
        json!(1.5),
        json!("50"),
        json!("junk"),
    ] {
        assert_eq!(
            wire_output_cap(&junk, "max_output_tokens"),
            Ok(None),
            "{junk:?}"
        );
    }
    // An integral float widens exactly like Python's `wire_int` rule.
    assert_eq!(
        wire_output_cap(&json!(16.0), "max_output_tokens"),
        Ok(Some(16))
    );
    assert_eq!(
        wire_output_cap(&json!(0.0), "max_output_tokens"),
        Ok(Some(0))
    );
}
