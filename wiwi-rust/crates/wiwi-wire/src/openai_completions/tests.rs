use super::*;

use serde_json::{json, Map, Value};
use wiwi_ir as ir;
use wiwi_streaming::deltas as dl;

fn body(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

#[test]
fn a_bare_prompt_becomes_one_user_turn() {
    let req = decode_request(&body(json!({"model": "g", "prompt": "hi"}))).unwrap();
    assert_eq!(req.messages.len(), 1);
    assert!(matches!(req.messages[0].role, ir::Role::User));
    match &req.messages[0].parts[0] {
        ir::Part::Text(t) => assert_eq!(t.text, "hi"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn logprobs_and_echo_accept_false_zero_and_null_only() {
    for v in [json!(0), json!(0.0), json!(false), json!(null)] {
        assert!(
            decode_request(&body(
                json!({"model": "g", "prompt": "hi", "logprobs": v, "echo": v})
            ))
            .is_ok(),
            "{v}"
        );
    }
    for v in [json!(1), json!(true), json!("false"), json!("0")] {
        assert!(
            decode_request(&body(json!({"model": "g", "prompt": "hi", "logprobs": v}))).is_err(),
            "{v}"
        );
    }
}

#[test]
fn unsupported_parameters_are_refused_loudly() {
    for (extra, needle) in [
        (json!({"logprobs": 2}), "logprobs"),
        (json!({"echo": true}), "echo"),
        (json!({"best_of": 2}), "best_of"),
        (json!({"suffix": "x"}), "suffix"),
        (json!({"n": 2}), "n"),
    ] {
        let mut v = json!({"model": "g", "prompt": "hi"});
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        let err = decode_request(&body(v)).unwrap_err();
        assert!(err.0.contains(needle), "{}", err.0);
    }
    // `false`-valued no-ops are accepted.
    assert!(decode_request(&body(
        json!({"model": "g", "prompt": "hi", "logprobs": false, "echo": false})
    ))
    .is_ok());
    // A token-id prompt is refused.
    assert!(decode_request(&body(json!({"model": "g", "prompt": [1, 2]}))).is_err());
    // Multi-prompt is refused; a one-element list is accepted.
    assert!(decode_request(&body(json!({"model": "g", "prompt": ["a", "b"]}))).is_err());
    assert!(decode_request(&body(json!({"model": "g", "prompt": ["a"]}))).is_ok());
}

#[test]
fn max_completion_tokens_is_the_alias() {
    let req = decode_request(&body(
        json!({"model": "g", "prompt": "x", "max_completion_tokens": 7}),
    ))
    .unwrap();
    assert_eq!(req.gen_params.max_tokens, Some(7));
    let req = decode_request(&body(json!({"model": "g", "prompt": "x", "max_tokens": 0}))).unwrap();
    assert_eq!(req.gen_params.max_tokens, Some(0));
}

#[test]
fn encode_drops_tools_and_rebases_the_prompt() {
    let turn = ir::AssistantTurn {
        text: "done".into(),
        tool_calls: vec![ir::ToolUsePart {
            name: "f".into(),
            ..Default::default()
        }],
        stop_reason: ir::StopReason::ToolCall,
        usage: ir::Usage {
            prompt_tokens: 10,
            cached_tokens: 4,
            completion_tokens: 3,
            cached_in_prompt: Some(false),
            ..Default::default()
        },
        ..Default::default()
    };
    let out = encode_response(&turn, "m", "r1");
    assert_eq!(out["choices"][0]["finish_reason"], json!("stop"));
    assert_eq!(out["usage"]["prompt_tokens"], json!(14));
    assert_eq!(out["usage"]["total_tokens"], json!(17));
    assert_eq!(out["object"], json!("text_completion"));
}

#[test]
fn stream_emits_text_and_a_usage_tail_only_when_asked() {
    let mut enc = CompletionStreamEncoder::new("m", "r", true);
    assert!(enc
        .feed(&dl::IRStreamDelta::StreamStart(Default::default()))
        .is_some());
    let frame = enc
        .feed(&dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "hi".into(),
        }))
        .unwrap();
    let text = String::from_utf8(frame).unwrap();
    assert!(text.contains("\"text\":\"hi\""), "{text}");
    assert!(enc
        .feed(&dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "why".into(),
            ..Default::default()
        }))
        .is_none());
    let tail = enc.final_frame(
        Some(dl::UsageFinal {
            prompt: 2,
            output: 1,
            ..Default::default()
        }),
        Some(ir::StopReason::Stop),
    );
    let tail = String::from_utf8(tail).unwrap();
    assert!(tail.contains("\"finish_reason\":\"stop\""), "{tail}");
    assert!(tail.contains("\"usage\""), "{tail}");
    assert_eq!(tail.matches("data:").count(), 2, "{tail}");

    let mut quiet = CompletionStreamEncoder::new("m", "r", false);
    let tail = String::from_utf8(quiet.final_frame(None, None)).unwrap();
    assert!(!tail.contains("usage"), "{tail}");
}

#[test]
fn typed_passthrough_is_filtered_and_valid_values_ride() {
    let req = decode_request(&body(json!({
        "model": "g",
        "prompt": "hi",
        "user": 7,
        "frequency_penalty": "x",
        "logit_bias": {"1": "x"},
        "zqx": 3
    })))
    .unwrap();
    for field in ["user", "frequency_penalty", "logit_bias"] {
        assert!(!req.extras.contains_key(field), "{field}");
    }
    assert_eq!(req.extras.get("zqx"), Some(&json!(3)));

    let req = decode_request(&body(json!({
        "model": "g",
        "prompt": "hi",
        "user": "u",
        "frequency_penalty": 0.5,
        "logit_bias": {"1": -2}
    })))
    .unwrap();
    for field in ["user", "frequency_penalty", "logit_bias"] {
        assert!(req.extras.contains_key(field), "{field}");
    }
}

#[test]
fn output_token_cap_has_a_range() {
    let err = decode_request(&body(json!({
        "model": "g", "prompt": "x", "max_tokens": -1
    })))
    .unwrap_err();
    assert!(err.0.contains("must not be negative"), "{}", err.0);
    let err = decode_request(&body(json!({
        "model": "g", "prompt": "x", "max_completion_tokens": 2147483648i64
    })))
    .unwrap_err();
    assert!(err.0.contains("must be no greater than"), "{}", err.0);
    let req = decode_request(&body(json!({
        "model": "g", "prompt": "x", "max_tokens": 0
    })))
    .unwrap();
    assert_eq!(req.gen_params.max_tokens, Some(0));
}
