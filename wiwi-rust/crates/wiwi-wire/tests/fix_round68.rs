//! Round-68 regressions — port of `tests/test_fix_round68.py`.
//!
//! Wire-level pins: hosted tool_search vs web_search item shape on Responses,
//! closing open items on the Responses error path, and the bounded Anthropic
//! deferred buffer (evicts oldest, keeps newest, trims a single oversized
//! delta). Adapter in-band error frames, gateway resume StreamStart, and
//! pump tests live in wiwi-providers / wiwi-core and are marked `#[ignore]`.

use serde_json::{json, Map, Value};
use wiwi_ir::types as ir;
use wiwi_streaming::deltas::*;
use wiwi_wire::anthropic_messages::{AnthropicStreamEncoder, MAX_DEFERRED_CHARS};
use wiwi_wire::openai_responses::{self as orp, ResponsesStreamEncoder};

fn map(v: Value) -> Map<String, Value> {
    v.as_object().expect("object").clone()
}

fn events(blob: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for frame in blob.split("\n\n") {
        for line in frame.lines() {
            if let Some(data) = line.strip_prefix("data: ") {
                let data = data.trim();
                if !data.is_empty() {
                    out.push(serde_json::from_str::<Value>(data).expect("sse json"));
                }
            }
        }
    }
    out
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

fn text(t: &str) -> IRStreamDelta {
    IRStreamDelta::TextDelta(TextDelta { text: t.into() })
}

fn start(model: &str) -> IRStreamDelta {
    IRStreamDelta::StreamStart(StreamStart {
        model: model.into(),
        ..Default::default()
    })
}

// --------------------------------------------------------------------------
// 1. In-band error frames must become StreamError (cross-crate adapter)
// --------------------------------------------------------------------------

#[test]
#[ignore = "cross-crate: OpenAIAdapter.decode_stream_event lives in wiwi-providers"]
fn openai_adapter_maps_in_band_error_frame_to_stream_error() {
    // Port target: {\"error\": ...} with no choices produces a StreamError.
}

#[test]
#[ignore = "cross-crate: OpenAIAdapter.decode_stream_event lives in wiwi-providers"]
fn openai_adapter_in_band_error_preserves_provider_type() {
    // Port target: StreamError.etype preserves the provider's error type.
}

#[test]
#[ignore = "cross-crate: NimAdapter.decode_stream_event lives in wiwi-providers"]
fn nim_adapter_maps_in_band_error_frame_to_stream_error() {
    // Port target: NIM's own decode loop maps in-band error frames too.
}

#[test]
#[ignore = "cross-crate: OpenAIAdapter.decode_stream_event lives in wiwi-providers"]
fn error_frame_does_not_also_emit_a_usage_final() {
    // Port target: error guard runs before usage parsing.
}

#[test]
#[ignore = "cross-crate: OpenAIAdapter.decode_stream_event lives in wiwi-providers"]
fn openai_adapter_still_decodes_a_normal_chunk_after_the_error_guard() {
    // Port target: normal content chunk still produces TextDelta.
}

// --------------------------------------------------------------------------
// 2. Mid-stream resume must not emit a second StreamStart (cross-crate)
// --------------------------------------------------------------------------

#[test]
#[ignore = "cross-crate: Gateway.stream resume pump lives in wiwi-core"]
fn anthropic_resume_emits_exactly_one_stream_start() {
    // Port target: a resumed Anthropic deployment emits exactly one StreamStart.
}

// --------------------------------------------------------------------------
// 3. Hosted tool-search vs web search item shape (B4)
// --------------------------------------------------------------------------

fn builtin_turn(id: &str, name: &str, builtin: &str, query: &str) -> ir::AssistantTurn {
    ir::AssistantTurn {
        text: String::new(),
        tool_calls: vec![ir::ToolUsePart {
            id: id.into(),
            name: name.into(),
            args: map(json!({"query": query})),
            builtin: Some(builtin.into()),
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[test]
fn responses_sync_labels_tool_search_as_tool_search_call() {
    let turn = builtin_turn(
        "st_1",
        "tool_search_tool_bm25_20251119",
        "tool_search_tool_bm25_20251119",
        "crm tools",
    );
    let out = orp::encode_response(&turn, "gpt-5", "req1");
    let items: Vec<&Value> = out["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| {
            i.get("type")
                .and_then(|t| t.as_str())
                .map(|t| t.ends_with("_call"))
                .unwrap_or(false)
        })
        .collect();
    assert!(!items.is_empty());
    assert_eq!(items[0]["type"], "tool_search_call");
}

#[test]
fn responses_web_search_still_renders_as_web_search_call() {
    let turn = builtin_turn(
        "ws_1",
        "web_search_20250305",
        "web_search_20250305",
        "weather",
    );
    let out = orp::encode_response(&turn, "gpt-5", "req1");
    let items: Vec<&Value> = out["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| {
            i.get("type")
                .and_then(|t| t.as_str())
                .map(|t| t.ends_with("_call"))
                .unwrap_or(false)
        })
        .collect();
    assert_eq!(items[0]["type"], "web_search_call");
    assert_eq!(items[0]["action"]["query"], "weather");
}

#[test]
fn responses_tool_search_item_matches_the_sdk_shape() {
    let turn = builtin_turn(
        "st_2",
        "tool_search_tool_regex_20251119",
        "tool_search_tool_regex_20251119",
        "orders",
    );
    let out = orp::encode_response(&turn, "gpt-5", "req1");
    let item = out["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i.get("type").and_then(|t| t.as_str()) == Some("tool_search_call"))
        .expect("tool_search_call item");
    assert_eq!(item["execution"], "server");
    assert_eq!(item["status"], "completed");
    assert!(item.get("arguments").is_some());
}

// --------------------------------------------------------------------------
// 4. A mid-stream failure must close the items it leaves open (B5)
// --------------------------------------------------------------------------

fn responses_frames(deltas: &[IRStreamDelta]) -> String {
    let mut enc = ResponsesStreamEncoder::new("gpt-5", "req1");
    let mut out = Vec::new();
    for d in deltas {
        out.extend(enc.feed(d));
    }
    String::from_utf8(out).unwrap()
}

fn stream_error(message: &str, kind: &str) -> IRStreamDelta {
    IRStreamDelta::StreamError(StreamError {
        message: message.into(),
        kind: kind.into(),
        status: None,
        etype: None,
    })
}

#[test]
fn responses_stream_error_closes_open_message_item() {
    let body = responses_frames(&[
        start("gpt-5"),
        text("partial answer"),
        stream_error("upstream died", "connection"),
    ]);
    assert!(body.contains("response.output_item.added"), "{body}");
    assert!(
        body.contains("response.output_item.done"),
        "the open message item was never closed on the error path: {body}"
    );
    assert!(body.contains("response.failed"), "{body}");
}

#[test]
fn responses_stream_error_closes_open_tool_item() {
    let body = responses_frames(&[
        start("gpt-5"),
        open(0, "call_1", "get_weather"),
        IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
            index: 0,
            args_fragment: "{\"city\":".into(),
        }),
        stream_error("upstream died", "connection"),
    ]);
    assert!(
        body.contains("response.output_item.done"),
        "the open tool item was never closed on the error path: {body}"
    );
    assert!(body.contains("response.failed"), "{body}");
}

// --------------------------------------------------------------------------
// 5. The Anthropic encoder's deferred buffer must be bounded (B6)
// --------------------------------------------------------------------------

fn emitted_text(blob: &str) -> String {
    events(blob)
        .iter()
        .filter_map(|e| {
            if e["type"] == "content_block_delta" && e["delta"]["type"] == "text_delta" {
                e["delta"]["text"].as_str().map(str::to_string)
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("")
}

fn run_anthropic_to_close(deltas: &[IRStreamDelta]) -> String {
    let mut enc = AnthropicStreamEncoder::new("claude-x", "req1");
    let mut out = Vec::new();
    for d in deltas {
        if let Some(c) = enc.feed(d) {
            out.extend(c);
        }
    }
    out.extend(enc.final_frame());
    String::from_utf8(out).unwrap()
}

#[test]
fn anthropic_deferred_buffer_is_bounded() {
    let mut seq = vec![start("claude-x"), open(0, "t1", "tool")];
    let chunk = "x".repeat(4096);
    for _ in 0..200 {
        seq.push(text(&chunk));
    }
    seq.push(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
    let blob = run_anthropic_to_close(&seq);
    let emitted = emitted_text(&blob);
    assert!(
        emitted.chars().count() <= MAX_DEFERRED_CHARS,
        "deferred buffer grew to {} chars, cap is {}",
        emitted.chars().count(),
        MAX_DEFERRED_CHARS
    );
    assert!(
        !emitted.is_empty(),
        "the buffer must still hold the most recent content"
    );
}

#[test]
fn anthropic_deferred_keeps_the_newest_content_when_capped() {
    let mut seq = vec![start("claude-x"), open(0, "t1", "tool"), text("OLDEST")];
    let chunk = "y".repeat(4096);
    for _ in 0..200 {
        seq.push(text(&chunk));
    }
    seq.push(text("NEWEST"));
    seq.push(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
    let blob = run_anthropic_to_close(&seq);
    let joined = emitted_text(&blob);
    assert!(joined.chars().count() <= MAX_DEFERRED_CHARS);
    assert!(
        joined.contains("NEWEST"),
        "the newest content was dropped instead of the oldest"
    );
    assert!(
        !joined.contains("OLDEST"),
        "the oldest content should be evicted first"
    );
}

#[test]
fn anthropic_deferred_caps_a_single_oversized_delta() {
    let huge = "z".repeat(MAX_DEFERRED_CHARS * 3);
    let blob = run_anthropic_to_close(&[
        start("claude-x"),
        open(0, "t1", "tool"),
        text(&huge),
        IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }),
    ]);
    let emitted = emitted_text(&blob);
    assert!(
        emitted.chars().count() <= MAX_DEFERRED_CHARS,
        "a single oversized delta escaped the cap: {} > {}",
        emitted.chars().count(),
        MAX_DEFERRED_CHARS
    );
}
