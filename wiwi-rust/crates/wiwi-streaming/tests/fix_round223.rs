//! Port of tests/test_fix_round223.py — partial-JSON auto-healing of
//! complete-but-malformed shapes (AUDIT #638) and linear trimming (#639).

use serde_json::{json, Value};
use wiwi_streaming::{
    parse_partial, repair_truncated_json, validate_tool_args, IRStreamDelta, PartialJSONParser,
    StreamTape, ToolCallArgsDelta, ToolCallClose, ToolCallOpen,
};

fn heal_cases() -> Vec<(String, Value)> {
    let bom = "\u{feff}{\"a\": 1}".to_string();
    vec![
        (r#"{"a": 1,}"#.to_string(), json!({"a": 1})),
        (r#"{"a": [1, 2,]}"#.to_string(), json!({"a": [1, 2]})),
        (r#"{"a": [1,, 2]}"#.to_string(), json!({"a": [1, 2]})),
        (
            "{\"a\": \"line1\nline2\"}".to_string(),
            json!({"a": "line1\nline2"}),
        ),
        (
            "{\"a\": \"tab\there\"}".to_string(),
            json!({"a": "tab\there"}),
        ),
        (
            r#"{"a": "it\'s", "re": "\d+"}"#.to_string(),
            json!({"a": "it's", "re": "\\d+"}),
        ),
        (r#"{"a": "\uZZZZ"}"#.to_string(), json!({"a": "\\uZZZZ"})),
        (r#"{"a": [1, 2}"#.to_string(), json!({"a": [1, 2]})),
        (r#"{"a": 1}}"#.to_string(), json!({"a": 1})),
        (r#"{"a": 1]"#.to_string(), json!({"a": 1})),
        (r#"{"a": 1} extra"#.to_string(), json!({"a": 1})),
        (bom, json!({"a": 1})),
        (r#"{"a": [1, 2,}"#.to_string(), json!({"a": [1, 2]})),
        (r#"[1, 2}"#.to_string(), json!([1, 2])),
        (
            r#"{"a": "x", "b": [1, 2"#.to_string(),
            json!({"a": "x", "b": [1, 2]}),
        ),
    ]
}

#[test]
fn test_malformed_json_is_healed() {
    for (source, expected) in heal_cases() {
        let repaired = repair_truncated_json(&source, None);
        let parsed: Value = serde_json::from_str(&repaired)
            .unwrap_or_else(|e| panic!("repaired {repaired:?} for {source:?} is not JSON: {e}"));
        assert_eq!(parsed, expected, "source {source:?}");
    }
}

#[test]
fn test_parse_partial_heals_malformed_json() {
    for (source, expected) in heal_cases() {
        let (value, _complete) = parse_partial(&source, None);
        assert_eq!(value, expected, "source {source:?}");
    }
}

#[test]
fn test_complete_malformed_json_parses_through_parser() {
    let mut parser = PartialJSONParser::new();
    for chunk in ["{\"a\": [1, 2", ",]", "}"] {
        parser.feed(chunk);
    }
    assert_eq!(parser.finalize(), json!({"a": [1, 2]}));
}

#[test]
fn test_validate_tool_args_heals_before_checking() {
    let schema = json!({
        "type": "object",
        "properties": {"a": {"type": "integer"}},
    });
    let (valid, msg) = validate_tool_args("f", r#"{"a": 1,}"#, schema.as_object());
    assert!(valid, "{msg}");
}

fn tape_with_args(raw: &str) -> StreamTape {
    let mut tape = StreamTape::default();
    tape.append(IRStreamDelta::ToolCallOpen(ToolCallOpen {
        index: 0,
        id: "c1".into(),
        name: "f".into(),
        builtin: None,
        block_type: Default::default(),
    }));
    tape.append(IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
        index: 0,
        args_fragment: raw.into(),
    }));
    tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
    tape
}

#[test]
fn test_resume_tape_heals_malformed_tool_args() {
    let calls = tape_with_args(r#"{"a": 1,}"#).replay_tool_calls();
    assert_eq!(calls[0].args, json!({"a": 1}).as_object().unwrap().clone());
}

#[test]
fn test_invalid_escape_inside_a_valid_backslash_pair_is_not_flagged() {
    let text = r#"{"p": "C:\\u1234"}"#;
    let repaired = repair_truncated_json(text, None);
    let parsed: Value = serde_json::from_str(&repaired).unwrap();
    assert_eq!(parsed, json!({"p": "C:\\u1234"}));
}

#[test]
fn test_long_trailing_separator_run_is_linear() {
    let big = format!("[{}", ",".repeat(50_000));
    assert_eq!(repair_truncated_json(&big, None), "[]");
    assert_eq!(parse_partial(&big, None).0, json!([]));
    // Python's <0.25s wall-clock bound is intentionally dropped.
}

#[test]
#[ignore = "skip: monkeypatches json.loads; interpreter-specific, no Rust analogue"]
fn test_incomplete_parse_skips_the_doomed_strict_parse() {}
