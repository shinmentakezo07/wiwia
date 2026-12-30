//! Round-24 regressions — port of `tests/test_fix_round24.py`.
//!
//! Pins streaming/state and decode-robustness bugs in the OpenAI <->
//! Anthropic translation layer: usage chunk gating/shape, pending thinking
//! signatures, Responses completed/incomplete shape and event names,
//! stop_sequence capture/emission, server_tool_use history decode, empty
//! text blocks, non-dict content items, malformed thinking, max_tokens=0,
//! developer role, and legacy function_call finish mapping.
//!
//! Adapter-only tests (reset state, stop_sequence capture on decode,
//! empty-text filtering on encode_request, refusal/compaction decode) live
//! in wiwi-providers and are marked `#[ignore]`.

use serde_json::{json, Map, Value};
use wiwi_ir::types as ir;
use wiwi_streaming::deltas::*;
use wiwi_wire::anthropic_messages as am;
use wiwi_wire::openai_chat as oc;
use wiwi_wire::openai_responses as orp;

fn body(v: Value) -> Map<String, Value> {
    v.as_object().expect("object body").clone()
}

fn start(model: &str) -> IRStreamDelta {
    IRStreamDelta::StreamStart(StreamStart {
        model: model.into(),
        ..Default::default()
    })
}

fn text(t: &str) -> IRStreamDelta {
    IRStreamDelta::TextDelta(TextDelta { text: t.into() })
}

fn thinking(t: &str) -> IRStreamDelta {
    IRStreamDelta::ThinkingDelta(ThinkingDelta {
        text: t.into(),
        ..Default::default()
    })
}

fn open(index: i64, id: &str, name: &str) -> IRStreamDelta {
    IRStreamDelta::ToolCallOpen(ToolCallOpen {
        index,
        id: id.into(),
        name: name.into(),
        builtin: None,
        block_type: Default::default(),
    })
}

fn args(index: i64, fragment: &str) -> IRStreamDelta {
    IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
        index,
        args_fragment: fragment.into(),
    })
}

fn close(index: i64) -> IRStreamDelta {
    IRStreamDelta::ToolCallClose(ToolCallClose { index })
}

fn finish(reason: wiwi_ir::StopReason) -> IRStreamDelta {
    IRStreamDelta::Finish(Finish {
        stop_reason: Some(reason),
        stop_sequence: None,
    })
}

fn frames(encoded: &[u8]) -> Vec<(Option<String>, Value)> {
    let text = String::from_utf8(encoded.to_vec()).unwrap();
    let mut out = Vec::new();
    for chunk in text.split("\n\n") {
        let chunk = chunk.trim();
        if chunk.is_empty() {
            continue;
        }
        let mut evt: Option<String> = None;
        let mut data: Option<String> = None;
        for line in chunk.lines() {
            if let Some(v) = line.strip_prefix("event:") {
                evt = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("data:") {
                data = Some(v.trim().to_string());
            }
        }
        if let Some(d) = data {
            if !d.is_empty() {
                out.push((evt, serde_json::from_str::<Value>(&d).expect("sse json")));
            }
        }
    }
    out
}

fn run_chat(deltas: &[IRStreamDelta], include_usage: bool) -> Vec<u8> {
    let mut enc = oc::ChatStreamEncoder::new("gpt-4o", "r1", include_usage);
    let mut out = Vec::new();
    for d in deltas {
        if let Some(c) = enc.feed(d) {
            out.extend(c);
        }
    }
    out.extend(enc.final_frame(None, None));
    out
}

fn run_anthropic(deltas: &[IRStreamDelta]) -> Vec<u8> {
    let mut enc = am::AnthropicStreamEncoder::new("claude", "r1");
    let mut out = Vec::new();
    for d in deltas {
        if let Some(c) = enc.feed(d) {
            out.extend(c);
        }
    }
    out.extend(enc.final_frame());
    out
}

fn run_responses(deltas: &[IRStreamDelta]) -> Vec<u8> {
    let mut enc = orp::ResponsesStreamEncoder::new("gpt-5", "r1");
    let mut out = Vec::new();
    for d in deltas {
        out.extend(enc.feed(d));
    }
    out.extend(enc.completed());
    out
}

// ---------------------------------------------------------------------------
// C1.4: usage chunk gating + empty-choices shape
// ---------------------------------------------------------------------------

#[test]
fn chat_stream_omits_usage_without_include_usage() {
    let deltas = [
        start("gpt-4o"),
        text("hi"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 5,
            output: 2,
            ..Default::default()
        }),
        finish(wiwi_ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ];
    let fs = frames(&run_chat(&deltas, false));
    assert!(fs.iter().all(|(_, d)| d.get("usage").is_none()));
}

#[test]
fn chat_stream_usage_in_empty_choices_chunk_when_requested() {
    let deltas = [
        start("gpt-4o"),
        text("hi"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 5,
            output: 2,
            ..Default::default()
        }),
        finish(wiwi_ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ];
    let fs = frames(&run_chat(&deltas, true));
    let usage_frames: Vec<_> = fs
        .iter()
        .filter(|(_, d)| d.get("usage").is_some())
        .collect();
    assert_eq!(usage_frames.len(), 1);
    assert_eq!(usage_frames[0].1["choices"], json!([]));
    assert_eq!(usage_frames[0].1["usage"]["prompt_tokens"], 5);
}

#[test]
fn chat_stream_finish_chunk_has_no_usage_when_requested() {
    let deltas = [
        start("gpt-4o"),
        text("hi"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 5,
            output: 2,
            ..Default::default()
        }),
        finish(wiwi_ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ];
    let fs = frames(&run_chat(&deltas, true));
    let finish_frames: Vec<_> = fs
        .iter()
        .filter(|(_, d)| {
            d.get("choices")
                .and_then(|c| c.as_array())
                .map(|a| {
                    !a.is_empty()
                        && a[0]
                            .get("finish_reason")
                            .map(|v| !v.is_null())
                            .unwrap_or(false)
                })
                .unwrap_or(false)
        })
        .collect();
    assert!(
        !finish_frames.is_empty(),
        "a finish chunk must still be emitted"
    );
    assert!(finish_frames.iter().all(|(_, d)| d.get("usage").is_none()));
}

// ---------------------------------------------------------------------------
// C1.2: pending thinking signature at stream end / wrong block
// ---------------------------------------------------------------------------

#[test]
fn anthropic_pending_sig_flushed_at_stream_end() {
    let deltas = [
        start("claude"),
        thinking("thinking hard"),
        text("answer"),
        IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: String::new(),
            signature: Some("sig-abc".into()),
            ..Default::default()
        }),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 3,
            output: 4,
            ..Default::default()
        }),
        finish(wiwi_ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ];
    let fs = frames(&run_anthropic(&deltas));
    let sigs: Vec<_> = fs
        .iter()
        .filter(|(_, d)| {
            d["type"] == "content_block_delta" && d["delta"]["type"] == "signature_delta"
        })
        .collect();
    assert!(sigs
        .iter()
        .any(|(_, d)| d["delta"]["signature"] == "sig-abc"));
}

#[test]
fn anthropic_pending_sig_not_flushed_into_later_block() {
    let deltas = [
        start("claude"),
        thinking("first"),
        text("text"),
        IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: String::new(),
            signature: Some("sig-old".into()),
            ..Default::default()
        }),
        thinking("second"),
        text("more"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        finish(wiwi_ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ];
    let fs = frames(&run_anthropic(&deltas));
    let sigs: Vec<&Value> = fs
        .iter()
        .filter(|(_, d)| {
            d["type"] == "content_block_delta" && d["delta"]["type"] == "signature_delta"
        })
        .map(|(_, d)| d)
        .collect();
    assert!(sigs
        .iter()
        .any(|s| s["index"] == 0 && s["delta"]["signature"] == "sig-old"));
}

// ---------------------------------------------------------------------------
// C1.3 + C1.5 + C1.6 + C2.14: Responses encoder shape
// ---------------------------------------------------------------------------

#[test]
fn responses_completed_includes_output_array() {
    let deltas = [
        start("gpt-5"),
        text("hello"),
        open(0, "call_1", "get_weather"),
        args(0, "{\"city\":\"SF\"}"),
        close(0),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 2,
            output: 3,
            ..Default::default()
        }),
        finish(wiwi_ir::StopReason::ToolCall),
        IRStreamDelta::StreamEnd,
    ];
    let fs = frames(&run_responses(&deltas));
    let completed: Vec<_> = fs
        .iter()
        .filter(|(_, d)| d["type"] == "response.completed")
        .collect();
    assert!(!completed.is_empty(), "response.completed must be emitted");
    let output = completed[0].1["response"]["output"]
        .as_array()
        .expect("response.completed must carry the output array");
    assert!(!output.is_empty());
    let kinds: Vec<&str> = output.iter().map(|o| o["type"].as_str().unwrap()).collect();
    assert!(kinds.contains(&"message"));
    assert!(kinds.contains(&"function_call"));
}

#[test]
fn responses_incomplete_terminal_event_on_length() {
    let deltas = [
        start("gpt-5"),
        text("partial"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 2,
            output: 99,
            ..Default::default()
        }),
        finish(wiwi_ir::StopReason::Length),
        IRStreamDelta::StreamEnd,
    ];
    let fs = frames(&run_responses(&deltas));
    let incomplete: Vec<_> = fs
        .iter()
        .filter(|(_, d)| d["type"] == "response.incomplete")
        .collect();
    assert!(
        !incomplete.is_empty(),
        "truncated stream must end with response.incomplete"
    );
    let resp = &incomplete[0].1["response"];
    assert_eq!(resp["status"], "incomplete");
    assert_eq!(
        resp["incomplete_details"],
        json!({"reason": "max_output_tokens"})
    );
    assert!(fs.iter().all(|(_, d)| d["type"] != "response.completed"));
}

#[test]
fn responses_encode_response_incomplete_status() {
    let turn = ir::AssistantTurn {
        text: "partial".into(),
        stop_reason: wiwi_ir::StopReason::Length,
        ..Default::default()
    };
    let out = orp::encode_response(&turn, "gpt-5", "r1");
    assert_eq!(out["status"], "incomplete");
    assert_eq!(
        out["incomplete_details"],
        json!({"reason": "max_output_tokens"})
    );
}

#[test]
fn responses_reasoning_event_names() {
    let deltas = [
        start("gpt-5"),
        thinking("pondering"),
        text("answer"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        finish(wiwi_ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ];
    let fs = frames(&run_responses(&deltas));
    let types: Vec<&str> = fs
        .iter()
        .map(|(_, d)| d["type"].as_str().unwrap())
        .collect();
    assert!(types.contains(&"response.reasoning_summary_text.delta"));
    assert!(!types.contains(&"response.reasoning_text.delta"));
    assert!(types.contains(&"response.reasoning_summary_text.done"));
}

#[test]
fn responses_message_close_emits_text_done_and_part_done() {
    let deltas = [
        start("gpt-5"),
        text("hi there"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        finish(wiwi_ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ];
    let fs = frames(&run_responses(&deltas));
    let types: Vec<&str> = fs
        .iter()
        .map(|(_, d)| d["type"].as_str().unwrap())
        .collect();
    assert!(types.contains(&"response.output_text.done"));
    assert!(types.contains(&"response.content_part.done"));
}

#[test]
fn responses_args_without_open_dropped() {
    let deltas = [
        start("gpt-5"),
        text("hi"),
        args(0, "{\"x\":1}"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        finish(wiwi_ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ];
    let fs = frames(&run_responses(&deltas));
    assert!(!fs
        .iter()
        .any(|(_, d)| d["type"] == "response.function_call_arguments.delta"));
    let completed = fs
        .iter()
        .find(|(_, d)| d["type"] == "response.completed")
        .expect("response.completed");
    let kinds: Vec<&str> = completed.1["response"]["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["type"].as_str().unwrap())
        .collect();
    assert!(!kinds.contains(&"function_call"));
}

// ---------------------------------------------------------------------------
// C1.1: anthropic adapter reset() clears pending usage state (cross-crate)
// ---------------------------------------------------------------------------

#[test]
#[ignore = "cross-crate: AnthropicAdapter stream state lives in wiwi-providers"]
fn anthropic_adapter_reset_clears_pending_usage() {
    // Port target: reset() clears _pending_prompt/_pending_cached/_pending_cache_creation.
}

// ---------------------------------------------------------------------------
// C1.7: stop_sequence capture + emission
// ---------------------------------------------------------------------------

#[test]
#[ignore = "cross-crate: AnthropicAdapter.decode_stream_event lives in wiwi-providers"]
fn anthropic_adapter_reads_stop_sequence() {
    // Port target: message_delta stop_reason stop_sequence + stop_sequence forwarded on Finish.
}

#[test]
fn anthropic_encoder_emits_stop_sequence() {
    let deltas = [
        start("claude"),
        text("hi"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        IRStreamDelta::Finish(Finish {
            stop_reason: Some(wiwi_ir::StopReason::Stop),
            stop_sequence: Some("\n\n".into()),
        }),
        IRStreamDelta::StreamEnd,
    ];
    let fs = frames(&run_anthropic(&deltas));
    let md = fs
        .iter()
        .find(|(_, d)| d["type"] == "message_delta")
        .expect("message_delta");
    assert_eq!(md.1["delta"]["stop_sequence"], "\n\n");
}

#[test]
fn anthropic_encode_response_stop_sequence() {
    let turn = ir::AssistantTurn {
        text: "hi".into(),
        stop_reason: wiwi_ir::StopReason::Stop,
        stop_sequence: Some("\n\n".into()),
        ..Default::default()
    };
    let out = am::encode_response(&turn, "claude", "r1");
    assert_eq!(out["stop_sequence"], "\n\n");
}

// ---------------------------------------------------------------------------
// C1.8: server_tool_use history decode
// ---------------------------------------------------------------------------

#[test]
fn anthropic_decode_server_tool_use_history() {
    let b = body(json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 100,
        "messages": [
            {"role": "user", "content": "search the web"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "plan", "signature": "sig1"},
                {"type": "server_tool_use", "id": "srvtoolu_01",
                 "name": "web_search", "input": {"query": "wiwi gateway"}},
                {"type": "text", "text": "found it"},
            ]},
            {"role": "user", "content": [
                {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_01",
                 "content": [{"type": "web_search_result",
                              "url": "https://example.com", "title": "ex"}]},
            ]},
        ],
    }));
    let req = am::decode_request(&b).expect("decode");
    let roles: Vec<ir::Role> = req.messages.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        vec![ir::Role::User, ir::Role::Assistant, ir::Role::User]
    );
    let assistant_parts = &req.messages[1].parts;
    assert!(assistant_parts
        .iter()
        .any(|p| matches!(p, ir::Part::ToolUse(t) if t.id == "srvtoolu_01")));
    let think: Vec<&ir::ThinkingPart> = assistant_parts
        .iter()
        .filter_map(|p| match p {
            ir::Part::Thinking(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(
        think.first().and_then(|t| t.signature.as_deref()),
        Some("sig1")
    );
    let result_parts: Vec<&ir::ToolResultPart> = req.messages[2]
        .parts
        .iter()
        .filter_map(|p| match p {
            ir::Part::ToolResult(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(
        result_parts.first().map(|t| t.tool_use_id.as_str()),
        Some("srvtoolu_01")
    );
}

// ---------------------------------------------------------------------------
// C1.9: empty text blocks never sent to Anthropic (cross-crate adapter)
// ---------------------------------------------------------------------------

#[test]
#[ignore = "cross-crate: AnthropicAdapter.encode_request lives in wiwi-providers"]
fn anthropic_adapter_filters_empty_text_parts() {
    // Port target: adapter drops empty TextPart blocks before Anthropic encode.
}

// ---------------------------------------------------------------------------
// C2: decode robustness
// ---------------------------------------------------------------------------

#[test]
fn openai_chat_non_dict_content_item_skipped() {
    let b = body(json!({
        "model": "gpt-4o",
        "messages": [{"role": "user", "content": [
            "plain string", {"type": "text", "text": "real"}]}],
    }));
    let req = oc::decode_request(&b).expect("decode");
    let texts: Vec<String> = req.messages[0]
        .parts
        .iter()
        .filter_map(|p| match p {
            ir::Part::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec!["real".to_string()]);
}

#[test]
fn anthropic_non_dict_content_block_skipped() {
    let b = body(json!({
        "model": "claude", "max_tokens": 10,
        "messages": [{"role": "user", "content": [
            "plain string", {"type": "text", "text": "real"}]}],
    }));
    let req = am::decode_request(&b).expect("decode");
    let texts: Vec<String> = req.messages[0]
        .parts
        .iter()
        .filter_map(|p| match p {
            ir::Part::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec!["real".to_string()]);
}

#[test]
fn anthropic_thinking_string_does_not_crash() {
    let b = body(json!({
        "model": "claude", "max_tokens": 10,
        "thinking": "enabled",
        "messages": [{"role": "user", "content": "hi"}],
    }));
    let req = am::decode_request(&b).expect("decode");
    assert!(req.gen_params.thinking_budget.is_none());
}

#[test]
fn openai_chat_max_tokens_zero_respected() {
    let b = body(json!({
        "model": "gpt-4o", "max_tokens": 0,
        "messages": [{"role": "user", "content": "hi"}],
    }));
    let req = oc::decode_request(&b).expect("decode");
    assert_eq!(req.gen_params.max_tokens, Some(0));
}

#[test]
#[ignore = "cross-crate: OpenAIAdapter.decode_response/decode_stream_event live in wiwi-providers"]
fn openai_legacy_function_call_finish_reason() {
    // Port target: legacy `function_call` finish reason maps to tool_call in
    // both sync decode and streaming Finish.
}

#[test]
fn openai_chat_developer_role_maps_to_system() {
    let b = body(json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "developer", "content": "be terse"},
            {"role": "user", "content": "hi"},
        ],
    }));
    let req = oc::decode_request(&b).expect("decode");
    assert_eq!(req.messages[0].role, ir::Role::System);
}

// ---------------------------------------------------------------------------
// C6 preview: refusal + compaction decode (cross-crate adapter)
// ---------------------------------------------------------------------------

#[test]
#[ignore = "cross-crate: OpenAIAdapter.decode_response lives in wiwi-providers"]
fn openai_adapter_capture_refusal() {
    // Port target: refusal field populates turn.text when content is absent.
}

#[test]
#[ignore = "cross-crate: AnthropicAdapter decode lives in wiwi-providers"]
fn anthropic_compaction_stop_reason() {
    // Port target: sync and streaming compaction stop_reason preserved as compaction.
}
