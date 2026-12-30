//! Port of tests/test_fix_round222.py — deep-nesting robustness for tool
//! args validation/parsing/tape replay, reasoning blob preservation in the
//! thinking-part fold, and the unframed SSE stale-event-name fix.

use serde_json::json;
use wiwi_streaming::{
    fold_thinking_parts, parse_partial, validate_tool_args, IRStreamDelta, LineSSEParser,
    StreamTape, ThinkingDelta, ToolCallArgsDelta, ToolCallClose, ToolCallOpen,
};

fn deep() -> String {
    format!("{}{}", "[".repeat(10_000), "]".repeat(10_000))
}

fn tape_with_tool_args(raw: &str) -> StreamTape {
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

// -- #634: deep nesting must not escape "never raises" helpers --------------

#[test]
fn test_validate_tool_args_deep_nesting_is_a_violation_not_a_raise() {
    let schema = json!({"type": "array"});
    let (valid, msg) = validate_tool_args("t", &deep(), schema.as_object());
    assert!(!valid);
    assert!(msg.contains("not valid JSON"), "msg: {msg}");
}

#[test]
fn test_parse_partial_deep_nesting_returns_empty_not_a_raise() {
    let (value, complete) = parse_partial(&deep(), None);
    assert_eq!(value, json!({}));
    assert!(!complete);
}

#[test]
fn test_partial_json_parser_deep_nesting_never_raises() {
    let mut parser = wiwi_streaming::PartialJSONParser::new();
    assert_eq!(parser.feed(&deep()), json!({}));
    assert_eq!(parser.finalize(), json!({}));
}

// -- #635/#637: tool-call args replay robustness -----------------------------

#[test]
fn test_replay_tool_calls_deep_nesting_does_not_raise() {
    let raw = deep();
    let calls = tape_with_tool_args(&raw).replay_tool_calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].args.is_empty());
    assert_eq!(calls[0].raw_args.as_deref(), Some(raw.as_str()));
}

#[test]
fn test_replay_tool_calls_non_dict_args_stay_out_of_args() {
    let calls = tape_with_tool_args("[]").replay_tool_calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].args.is_empty());
    assert_eq!(calls[0].raw_args.as_deref(), Some("[]"));
}

// -- #635: fold_thinking_parts must keep the Responses reasoning blob --------

#[test]
fn test_fold_thinking_parts_preserves_encrypted_content() {
    let deltas = vec![IRStreamDelta::ThinkingDelta(ThinkingDelta {
        text: "plan".into(),
        encrypted_content: Some("BLOB".into()),
        ..Default::default()
    })];
    let parts = fold_thinking_parts(&deltas);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].text, "plan");
    assert_eq!(parts[0].encrypted_content.as_deref(), Some("BLOB"));
}

#[test]
fn test_fold_thinking_parts_keeps_a_blob_only_block() {
    let deltas = vec![IRStreamDelta::ThinkingDelta(ThinkingDelta {
        text: String::new(),
        encrypted_content: Some("BLOB".into()),
        ..Default::default()
    })];
    let parts = fold_thinking_parts(&deltas);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].text, "");
    assert_eq!(parts[0].encrypted_content.as_deref(), Some("BLOB"));
}

#[test]
fn test_fold_thinking_parts_blob_ends_at_signature_boundary() {
    let deltas = vec![
        IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: "one".into(),
            encrypted_content: Some("B1".into()),
            ..Default::default()
        }),
        IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: String::new(),
            signature: Some("sig1".into()),
            ..Default::default()
        }),
        IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: "two".into(),
            ..Default::default()
        }),
    ];
    let parts = fold_thinking_parts(&deltas);
    let got: Vec<(&str, Option<&str>, Option<&str>)> = parts
        .iter()
        .map(|p| {
            (
                p.text.as_str(),
                p.signature.as_deref(),
                p.encrypted_content.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![("one", Some("sig1"), Some("B1")), ("two", None, None)]
    );
}

#[test]
fn test_resume_tape_replay_thinking_parts_keeps_the_blob() {
    let mut tape = StreamTape::default();
    tape.append(IRStreamDelta::ThinkingDelta(ThinkingDelta {
        text: "plan".into(),
        encrypted_content: Some("BLOB".into()),
        ..Default::default()
    }));
    let parts = tape.replay_thinking_parts();
    assert_eq!(parts[0].encrypted_content.as_deref(), Some("BLOB"));
}

// -- #636: unframed parser must not leak a stale event name ------------------

#[test]
fn test_unframed_bare_payload_clears_a_stale_event_name() {
    let mut parser = LineSSEParser::new(true);
    assert!(parser.feed_line("event: ping").is_none());
    let bare = parser.feed_line("{\"a\": 1}").unwrap();
    assert_eq!(bare.event, "");
    assert_eq!(bare.data, "{\"a\": 1}");
    assert!(parser.feed_line("data: x").is_none());
    let framed = parser.feed_line("").unwrap();
    assert_eq!(framed.event, "");
    assert_eq!(framed.data, "x");
}
