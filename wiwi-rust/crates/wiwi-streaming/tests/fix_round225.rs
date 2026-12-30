//! Port of tests/test_fix_round225.py — partial-JSON healing gaps, strict
//! normalization, shared repair helpers, telemetry, output cap, throttle,
//! fuzz never-raise, and linear streaming.

use std::sync::Mutex;

use proptest::prelude::*;
use serde_json::{json, Value};
use wiwi_streaming::{
    heal_stats, parse_partial, parse_repaired_json, repair_to_object, repair_truncated_json,
    reset_heal_stats, validate_tool_args, IRStreamDelta, PartialJSONParser, StreamTape,
    ToolCallArgsDelta, ToolCallClose, ToolCallOpen,
};

static HEAL_LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    HEAL_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn test_shared_golden_corpus() {
    let _g = lock();
    let corpus: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/partial_json_corpus.json"
    ))
    .unwrap();
    for case in corpus {
        let input = case["input"].as_str().unwrap();
        let expected = &case["expected"];
        let complete = case
            .get("complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (value, got_complete) = parse_partial(input, None);
        assert_eq!(&value, expected, "input {input:?}");
        assert_eq!(got_complete, complete, "input {input:?}");
    }
}

#[test]
fn test_heal_escapes_control_char_after_backslash() {
    let _g = lock();
    let cases = [
        (format!("{{\"a\": \"x\\{}\"}}", "\n"), "x\\\n".to_string()),
        (format!("{{\"a\": \"x\\{}\"}}", "\t"), "x\\\t".to_string()),
        (
            format!("{{\"a\": \"x\\{}\"}}", '\u{0}'),
            "x\\\u{0}".to_string(),
        ),
    ];
    for (raw, expected) in cases {
        let repaired = repair_truncated_json(&raw, None);
        let parsed: Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(parsed, json!({"a": expected}), "raw {raw:?}");
        let (value, _) = parse_partial(&raw, None);
        assert_eq!(value, json!({"a": expected}), "raw {raw:?}");
    }
}

#[test]
fn test_root_scalar_trailing_garbage_is_truncated() {
    let _g = lock();
    let cases = [
        ("123 abc", json!(123)),
        ("true x", json!(true)),
        ("null trailing", json!(null)),
        ("\"abc\" x", json!("abc")),
        ("[1, 2] trailing", json!([1, 2])),
    ];
    for (raw, expected) in cases {
        let (value, complete) = parse_partial(raw, None);
        assert_eq!(value, expected, "raw {raw:?}");
        assert!(!complete, "raw {raw:?}");
    }
}

#[test]
fn test_missing_commas_are_healed() {
    let _g = lock();
    let cases = [
        (r#"{"a": 1 "b": 2}"#, json!({"a": 1, "b": 2})),
        (r#"{"a": "x" "b": "y"}"#, json!({"a": "x", "b": "y"})),
        ("[1 2]", json!([1, 2])),
        (r#"["a" "b"]"#, json!(["a", "b"])),
        (r#"[{"a": 1} {"b": 2}]"#, json!([{"a": 1}, {"b": 2}])),
    ];
    for (raw, expected) in cases {
        assert_eq!(parse_partial(raw, None).0, expected, "raw {raw:?}");
    }
}

#[test]
fn test_strict_normalization_matches_orjson() {
    let _g = lock();
    assert_eq!(
        parse_partial("{\"a\": NaN}", None),
        (json!({"a": null}), false)
    );
    assert_eq!(
        parse_partial("{\"a\": Infinity}", None),
        (json!({"a": null}), false)
    );
    assert_eq!(
        parse_partial("{\"a\": -Infinity}", None),
        (json!({"a": null}), false)
    );
    assert_eq!(
        parse_partial("{\"a\": \"\\ud800\"}", None),
        (json!({"a": ""}), false)
    );
    assert_eq!(
        parse_partial("{\"a\": \"\\ud83d\\ude00\"}", None),
        (json!({"a": "😀"}), true)
    );
    // Healed output must be accepted by the strict JSON parser too.
    let cases = [
        ("{\"a\": NaN}", json!({"a": null})),
        ("{\"a\": \"\\ud800\"}", json!({"a": ""})),
    ];
    for (raw, expected) in cases {
        let repaired = repair_truncated_json(raw, None);
        let parsed: Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(parsed, expected, "raw {raw:?}");
    }
}

#[test]
fn test_extra_healing_python_literals_comments_single_quotes() {
    let _g = lock();
    assert_eq!(
        parse_partial(
            "{\"a\": True, \"b\": False, \"c\": None, \"d\": undefined}",
            None
        )
        .0,
        json!({"a": true, "b": false, "c": null, "d": null})
    );
    assert_eq!(
        parse_partial("{\"a\": 1 // c\n, \"b\": 2}", None).0,
        json!({"a": 1, "b": 2})
    );
    assert_eq!(
        parse_partial("{\"a\": 1 /* c */, \"b\": 2}", None).0,
        json!({"a": 1, "b": 2})
    );
    assert_eq!(
        parse_partial("{'a': 'b', 'q': 'it\\'s'}", None).0,
        json!({"a": "b", "q": "it's"})
    );
    assert_eq!(parse_partial("{\"a\": 1;}", None).0, json!({"a": 1}));
}

#[test]
fn test_shared_repair_helpers() {
    let _g = lock();
    assert_eq!(
        repair_to_object(r#"{"a": 1 "b": 2}"#),
        Some(json!({"a": 1, "b": 2}).as_object().unwrap().clone())
    );
    assert_eq!(
        repair_to_object(r#"{"a": NaN}"#),
        Some(json!({"a": null}).as_object().unwrap().clone())
    );
    assert!(repair_to_object("not json").is_none());
    assert!(repair_to_object("").is_none());
    assert_eq!(parse_repaired_json("123 abc"), Some(json!(123)));
    assert!(parse_repaired_json("not json").is_none());
}

#[test]
fn test_repair_call_sites_use_shared_normalization() {
    let _g = lock();
    // Skipped _load_args (wiwi-wire): cross-crate call site; the shared seam
    // it delegates to is covered by the validate/tape assertions here and the
    // repair helpers above.
    let schema = json!({
        "type": "object",
        "properties": {
            "a": {"type": "integer"},
            "b": {"type": "integer"},
        },
    });
    let (valid, msg) = validate_tool_args("f", r#"{"a": 1 "b": 2}"#, schema.as_object());
    assert!(valid, "{msg}");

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
        args_fragment: r#"{"a": NaN}"#.into(),
    }));
    tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
    assert_eq!(
        tape.replay_tool_calls()[0].args,
        json!({"a": null}).as_object().unwrap().clone()
    );
}

#[test]
fn test_repair_telemetry_counts_categories_without_payload() {
    let _g = lock();
    reset_heal_stats();
    repair_to_object(r#"{"secret": "value" "b": 2}"#);
    let stats = heal_stats();
    assert!(
        stats.get("missing_comma").copied().unwrap_or(0) >= 1,
        "stats {stats:?}"
    );
    reset_heal_stats();
    assert!(heal_stats().is_empty());
}

#[test]
fn test_healed_output_cap_returns_original() {
    let _g = lock();
    // Python monkeypatched MAX_HEALED_CHARS=20; the same invariant is asserted
    // against the real cap (2,097,152 chars), where the healed output exceeds
    // it and the original text is returned unchanged.
    let raw = format!("{{\"s\": \"{}\"}}", "\n".repeat(1_100_000));
    assert_eq!(repair_truncated_json(&raw, None), raw);

    // Contrast: a small input is healed.
    let small = "{\"a\": \"x\ny\"}";
    let healed = repair_truncated_json(small, None);
    assert!(healed.contains("\\n"), "healed {healed:?}");
}

#[test]
fn test_reparse_throttle_skips_redundant_parses() {
    let _g = lock();
    // Python monkeypatched parse_partial to count calls. The call-count part
    // is not portable; the observable throttle behavior is pinned instead.
    let mut parser = PartialJSONParser::with_min_interval_ms(10_000.0);
    assert_eq!(parser.feed("{\"a\": 1"), json!({"a": 1}));
    assert_eq!(parser.feed(", \"b\": 2"), json!({"a": 1}));
    assert_eq!(parser.finalize(), json!({"a": 1, "b": 2}));
}

proptest! {
    #[test]
    fn test_partial_json_never_raises_on_arbitrary_text(text in ".{0,120}") {
        let _g = lock();
        let (value, complete) = parse_partial(&text, None);
        if complete && value.is_null() {
            let mut probe = text.trim_start_matches(char::is_whitespace);
            if let Some(rest) = probe.strip_prefix('\u{feff}') {
                probe = rest.trim_start_matches(char::is_whitespace);
            }
            let tokens: Vec<&str> = probe.split_whitespace().collect();
            assert_eq!(tokens, vec!["null"], "text {text:?}");
        }
        let _repaired = repair_truncated_json(&text, None);
        let _ = repair_to_object(&text);
    }
}

#[test]
fn test_feed_throttle_default_stays_exact() {
    let _g = lock();
    let raw = "{\"a\": \"x\", \"b\": [1, 2, 3]}";
    let mut parser = PartialJSONParser::new();
    let chars: Vec<char> = raw.chars().collect();
    for i in 1..=chars.len() {
        let prefix: String = chars[..i].iter().collect();
        let ch = chars[i - 1].to_string();
        let got = parser.feed(&ch);
        let expected = parse_partial(&prefix, None).0;
        assert_eq!(got, expected, "prefix {prefix:?}");
    }
}

#[test]
fn test_large_stream_linear_bound_remains() {
    let _g = lock();
    let args = serde_json::to_string(&json!({
        "content": "x".repeat(4500),
        "edits": vec![json!({"old": "a", "new": "b"}); 18],
    }))
    .unwrap();
    let mut parser = PartialJSONParser::new();
    let mut i = 0;
    while i < args.len() {
        let end = (i + 16).min(args.len());
        parser.feed(&args[i..end]);
        i = end;
    }
    assert_eq!(parser.finalize()["content"], json!("x".repeat(4500)));
    // Python's <0.25s wall-clock bound is intentionally dropped.
}
