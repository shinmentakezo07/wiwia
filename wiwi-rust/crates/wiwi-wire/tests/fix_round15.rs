//! Round-15 regressions — port of `tests/test_fix_round15.py`.
//!
//! Pins non-string tool/assistant id coercion at the IR/wire boundary plus
//! interleaved text/thinking-during-open-tool legality on the Anthropic
//! encoder, and the [DONE]-terminated stream completion contract.
//!
//! ADAPTATION: the Rust IR stores ids as `String`, so a numeric id cannot be
//! constructed at all (stronger than Python's `__post_init__` coercion). The
//! coercion tests therefore assert the numeric id is emitted as a JSON string
//! at the wire boundary; the adapter-level [DONE] decode / gateway tests live
//! in wiwi-providers / wiwi-core and are marked `#[ignore]`.

use serde_json::{Map, Value};
use wiwi_ir::types as ir;
use wiwi_streaming::deltas::*;
use wiwi_wire::anthropic_messages::AnthropicStreamEncoder;
use wiwi_wire::openai_chat::ChatStreamEncoder;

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

fn text(t: &str) -> IRStreamDelta {
    IRStreamDelta::TextDelta(TextDelta { text: t.into() })
}

fn thinking(t: &str) -> IRStreamDelta {
    IRStreamDelta::ThinkingDelta(ThinkingDelta {
        text: t.into(),
        ..Default::default()
    })
}

fn start(model: &str) -> IRStreamDelta {
    IRStreamDelta::StreamStart(StreamStart {
        model: model.into(),
        ..Default::default()
    })
}

fn close(index: i64) -> IRStreamDelta {
    IRStreamDelta::ToolCallClose(ToolCallClose { index })
}

fn finish_tool_call() -> IRStreamDelta {
    IRStreamDelta::Finish(Finish {
        stop_reason: Some(wiwi_ir::StopReason::ToolCall),
        stop_sequence: None,
    })
}

// ---------------------------------------------------------------------------
// IR boundary id coercion
// ---------------------------------------------------------------------------

#[test]
fn ir_tool_use_part_coerces_non_string_id() {
    let p = ir::ToolUsePart::new(12345_i64.to_string(), "f", Map::new());
    assert_eq!(p.id, "12345");
    assert_eq!(Value::String(p.id.clone()).as_str(), Some("12345"));
}

#[test]
fn ir_tool_result_part_coerces_non_string_id() {
    let p = ir::ToolResultPart::new(100_i64.to_string(), "ok");
    assert_eq!(p.tool_use_id, "100");
}

#[test]
fn anthropic_encoder_coerces_non_string_tool_id() {
    let mut enc = AnthropicStreamEncoder::new("m", "r1");
    let mut out = Vec::new();
    for d in [
        start("m"),
        open(0, "12345", "f"),
        args(0, "{\"a\":"),
        close(0),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        finish_tool_call(),
        IRStreamDelta::StreamEnd,
    ] {
        if let Some(c) = enc.feed(&d) {
            out.extend(c);
        }
    }
    out.extend(enc.final_frame());
    let blob = String::from_utf8(out).unwrap();
    assert!(blob.contains("\"id\":\"12345\""), "blob={blob}");
    assert!(!blob.contains("\"id\":12345"), "blob={blob}");
}

#[test]
fn openai_chat_encoder_coerces_non_string_tool_id() {
    let mut enc = ChatStreamEncoder::new("m", "r1", false);
    let mut frames: Vec<String> = vec![];
    for d in [start("m"), open(0, "99", "f")] {
        if let Some(c) = enc.feed(&d) {
            frames.push(String::from_utf8(c).unwrap());
        }
    }
    let open_frame = frames
        .iter()
        .find(|f| f.contains("\"tool_calls\""))
        .expect("tool_calls open frame");
    assert!(open_frame.contains("\"id\":\"99\""), "frame={open_frame}");
    assert!(!open_frame.contains("\"id\":99"), "frame={open_frame}");
}

// ---------------------------------------------------------------------------
// Interleaved text/thinking-during-tool legality
// ---------------------------------------------------------------------------

fn render_anthropic(seq: &[IRStreamDelta]) -> String {
    let mut enc = AnthropicStreamEncoder::new("m", "r1");
    let mut out = Vec::new();
    for d in seq {
        if let Some(c) = enc.feed(d) {
            out.extend(c);
        }
    }
    out.extend(enc.final_frame());
    String::from_utf8(out).unwrap()
}

fn data_payloads(blob: &str) -> Vec<Value> {
    blob.split("\n\n")
        .filter(|b| !b.trim().is_empty())
        .filter_map(|b| {
            b.lines()
                .find_map(|l| l.strip_prefix("data: "))
                .map(str::to_string)
        })
        .filter(|d| !d.trim().is_empty())
        .map(|d| serde_json::from_str::<Value>(&d).expect("sse json"))
        .collect()
}

fn input_json_fragments(blob: &str) -> Vec<String> {
    data_payloads(blob)
        .iter()
        .filter(|p| p["type"] == "content_block_delta")
        .filter_map(|p| p["delta"].get("partial_json").and_then(|v| v.as_str()))
        .map(str::to_string)
        .collect()
}

fn block_types(blob: &str) -> std::collections::BTreeMap<i64, String> {
    let mut out = std::collections::BTreeMap::new();
    for p in data_payloads(blob) {
        if p["type"] == "content_block_start" {
            let idx = p["index"].as_i64().unwrap();
            let ty = p["content_block"]["type"].as_str().unwrap().to_string();
            out.insert(idx, ty);
        }
    }
    out
}

fn assert_deltas_legal(blob: &str) {
    let types = block_types(blob);
    for p in data_payloads(blob) {
        if p["type"] != "content_block_delta" {
            continue;
        }
        let idx = p["index"].as_i64().unwrap();
        let dtype = p["delta"]["type"].as_str().unwrap();
        let expected = match dtype {
            "input_json_delta" => "tool_use",
            "text_delta" => "text",
            "thinking_delta" => "thinking",
            other => panic!("unexpected delta type {other}"),
        };
        assert_eq!(
            types.get(&idx).map(String::as_str),
            Some(expected),
            "{dtype} on non-{expected} block {idx}"
        );
    }
}

#[test]
fn anthropic_interleaved_text_tool_keeps_input_json_on_tool() {
    let blob = render_anthropic(&[
        start("m"),
        open(0, "c", "get_weather"),
        args(0, "{\"city\":\""),
        text("wait"),
        args(0, "SZ\"}"),
        close(0),
        finish_tool_call(),
        IRStreamDelta::StreamEnd,
    ]);
    assert_deltas_legal(&blob);
    assert_eq!(input_json_fragments(&blob).join(""), "{\"city\":\"SZ\"}");
}

#[test]
fn anthropic_interleaved_thinking_tool_keeps_input_json_on_tool() {
    let blob = render_anthropic(&[
        start("m"),
        open(0, "c", "get_weather"),
        args(0, "{\"city\":\""),
        thinking("hmm"),
        args(0, "SZ\"}"),
        close(0),
        finish_tool_call(),
        IRStreamDelta::StreamEnd,
    ]);
    assert_deltas_legal(&blob);
    assert_eq!(input_json_fragments(&blob).join(""), "{\"city\":\"SZ\"}");
}

#[test]
fn anthropic_parallel_toolargs_legal() {
    let blob = render_anthropic(&[
        start("m"),
        open(0, "c0", "f0"),
        open(1, "c1", "f1"),
        args(0, "{\"a\":"),
        text("x"),
        args(1, "{\"b\":"),
        close(0),
        close(1),
        finish_tool_call(),
        IRStreamDelta::StreamEnd,
    ]);
    assert_deltas_legal(&blob);
}

// ---------------------------------------------------------------------------
// [DONE]-terminated stream with no finish/usage (DeepSeek/B.A.I)
// ---------------------------------------------------------------------------

#[test]
fn chat_final_frame_emits_finish_reason_even_without_finish_delta() {
    // Wire-level half of round15's `test_openai_decode_done_no_finish_terminates`:
    // after a stream ends with no Finish delta, final_frame(stop="stop") still
    // emits a client-visible finish_reason.
    let mut enc = ChatStreamEncoder::new("m", "r1", false);
    for d in [start("m"), text("hello"), IRStreamDelta::StreamEnd] {
        let _ = enc.feed(&d);
    }
    let final_frame = enc.final_frame(None, Some("stop"));
    let s = String::from_utf8(final_frame).unwrap();
    assert!(s.contains("\"finish_reason\":\"stop\""), "{s}");
}

#[test]
#[ignore = "cross-crate: OpenAIAdapter.decode_stream_event lives in wiwi-providers"]
fn openai_decode_done_no_finish_terminates() {
    // Port target: adapter maps `[DONE]` to StreamEnd with no Finish, then the
    // Chat encoder + final_frame emits finish_reason=stop.
}

#[test]
#[ignore = "cross-crate: OpenAIAdapter.decode_stream_event lives in wiwi-providers"]
fn openai_decode_stream_event_produces_finish_when_provider_sends_it() {
    // Port target: a normal upstream finish_reason maps to Finish + UsageFinal + TextDelta.
}

#[test]
#[ignore = "cross-crate: OpenAIAdapter.decode_stream_event lives in wiwi-providers"]
fn openai_decode_stream_event_ignores_empty_finish_reason() {
    // Port target: finish_reason: null yields no Finish.
}

#[test]
#[ignore = "cross-crate: Gateway/router streaming loop lives in wiwi-core + wiwi-providers"]
fn done_terminated_no_finish_is_clean_completion() {
    // Port target: a [DONE]-only upstream stream synthesizes Finish(stop) and
    // StreamEnd without cooling the provider key.
}
