use super::*;
use serde_json::json;

#[test]
fn stream_error_type_classification() {
    let mk = |etype: Option<&str>, status: Option<i64>, kind: &str| StreamError {
        message: "x".into(),
        etype: etype.map(String::from),
        status,
        kind: kind.into(),
    };
    assert_eq!(
        stream_error_type(&mk(Some("FreeTierError"), None, "unknown")),
        "FreeTierError"
    );
    assert_eq!(
        stream_error_type(&mk(None, Some(529), "unknown")),
        "overloaded_error"
    );
    assert_eq!(
        stream_error_type(&mk(None, Some(429), "unknown")),
        "rate_limit_error"
    );
    assert_eq!(
        stream_error_type(&mk(None, Some(504), "unknown")),
        "timeout"
    );
    assert_eq!(stream_error_type(&mk(None, None, "timeout")), "timeout");
    assert_eq!(
        stream_error_type(&mk(None, Some(500), "unknown")),
        "api_connection_error"
    );
    assert_eq!(
        stream_error_type(&mk(None, Some(408), "unknown")),
        "api_connection_error"
    );
    assert_eq!(stream_error_type(&mk(None, None, "unknown")), "api_error");
}

#[test]
fn merge_logprobs_concatenates_lists() {
    let a =
        serde_json::from_value::<Map<String, Value>>(json!({"content": [{"token": "a"}]})).unwrap();
    let b = serde_json::from_value::<Map<String, Value>>(
        json!({"content": [{"token": "b"}], "other": 1}),
    )
    .unwrap();
    let merged = merge_logprobs(Some(a), Some(&b)).unwrap();
    let content = merged.get("content").unwrap().as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(merged.get("other"), Some(&json!(1)));

    // Empty accumulator initializes from `new`; None/empty `new` returns `acc`.
    assert_eq!(merge_logprobs(None, Some(&b)), Some(b.clone()));
    assert!(merge_logprobs(None, None).is_none());
    assert_eq!(merge_logprobs(Some(b.clone()), None), Some(b.clone()));
    let empty = Map::new();
    assert_eq!(merge_logprobs(Some(b.clone()), Some(&empty)), Some(b));
}

#[test]
fn merge_logprobs_overwrites_explicit_null_and_initializes_from_none() {
    // Verified against wiwi.streaming.deltas.merge_logprobs.
    let new = serde_json::from_value::<Map<String, Value>>(json!({"content": [1]})).unwrap();
    assert_eq!(merge_logprobs(None, Some(&new)), Some(new.clone()));

    let acc = serde_json::from_value::<Map<String, Value>>(json!({"a": null})).unwrap();
    let upd = serde_json::from_value::<Map<String, Value>>(json!({"a": 5})).unwrap();
    assert_eq!(
        merge_logprobs(Some(acc), Some(&upd)),
        Some(serde_json::from_value(json!({"a": 5})).unwrap())
    );
}

#[test]
fn stream_error_type_skips_empty_etype_like_python_truthiness() {
    // Python `if d.etype:` is falsy for `""` (deltas.py `stream_error_type`).
    let d = StreamError {
        message: "x".into(),
        kind: "unknown".into(),
        status: Some(429),
        etype: Some(String::new()),
    };
    assert_eq!(stream_error_type(&d), "rate_limit_error");
}

#[test]
fn delta_serde_roundtrip() {
    let d = IRStreamDelta::ToolCallOpen(ToolCallOpen {
        index: 2,
        id: "call_1".into(),
        name: "get_weather".into(),
        builtin: None,
        block_type: ToolUseBlockType::ServerToolUse,
    });
    let s = serde_json::to_string(&d).unwrap();
    let back: IRStreamDelta = serde_json::from_str(&s).unwrap();
    assert!(matches!(back, IRStreamDelta::ToolCallOpen(_)));
    if let IRStreamDelta::ToolCallOpen(t) = back {
        assert_eq!(t.block_type, ToolUseBlockType::ServerToolUse);
        assert_eq!(t.index, 2);
    }
}
