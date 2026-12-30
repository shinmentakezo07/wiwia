//! Round-47 regressions — port of `tests/test_fix_round47.py`.
//!
//! Pins #111: the terminal frame must close EVERY open tool block/item, not
//! just one, on the Anthropic and Responses surfaces. #129 (adapter
//! synthesized-open index surviving finish) lives in wiwi-providers.

use serde_json::Value;
use wiwi_ir::StopReason;
use wiwi_streaming::deltas::*;
use wiwi_wire::anthropic_messages::AnthropicStreamEncoder;
use wiwi_wire::openai_responses::ResponsesStreamEncoder;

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

fn parallel_tool_seq() -> Vec<IRStreamDelta> {
    vec![
        IRStreamDelta::StreamStart(StreamStart {
            model: "claude".into(),
            ..Default::default()
        }),
        open(0, "t0", "get_weather"),
        args(0, "{\"city\":\"SF\"}"),
        open(1, "t1", "get_time"),
        args(1, "{\"tz\":\"PT\"}"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 5,
            output: 7,
            ..Default::default()
        }),
        IRStreamDelta::Finish(Finish {
            stop_reason: Some(StopReason::ToolCall),
            stop_sequence: None,
        }),
        IRStreamDelta::StreamEnd,
    ]
}

#[test]
fn anthropic_encoder_closes_every_open_tool_block() {
    let mut enc = AnthropicStreamEncoder::new("claude", "req1");
    let mut body = Vec::new();
    for d in parallel_tool_seq() {
        if let Some(c) = enc.feed(&d) {
            body.extend(c);
        }
    }
    body.extend(enc.final_frame());
    let full = String::from_utf8(body).unwrap();
    let starts = full.matches("\"type\":\"content_block_start\"").count();
    let stops = full.matches("\"type\":\"content_block_stop\"").count();
    assert_eq!(starts, 2, "expected 2 tool blocks opened, got {starts}");
    assert_eq!(
        stops, starts,
        "every content_block_start needs a content_block_stop"
    );
    let compact: String = full.chars().filter(|c| *c != ' ').collect();
    assert!(compact.contains("\"content_block_stop\",\"index\":0"));
    assert!(compact.contains("\"content_block_stop\",\"index\":1"));
}

#[test]
fn responses_encoder_closes_every_open_tool_item() {
    let mut enc = ResponsesStreamEncoder::new("gpt", "req1");
    let mut body = Vec::new();
    for d in parallel_tool_seq() {
        body.extend(enc.feed(&d));
    }
    body.extend(enc.completed());
    let full = String::from_utf8(body).unwrap();
    let added = full.matches("\"response.output_item.added\"").count();
    let done = full.matches("\"response.output_item.done\"").count();
    assert_eq!(added, 2, "expected 2 items opened, got {added}");
    assert_eq!(
        done, added,
        "every output_item.added needs an output_item.done"
    );
    let completed_line = full
        .lines()
        .find(|ln| ln.contains("\"response.completed\""))
        .expect("no terminal response.completed event");
    let payload = completed_line.strip_prefix("data: ").expect("data prefix");
    let resp: Value = serde_json::from_str(payload).expect("completed json");
    let fc = resp["response"]["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i.get("type").and_then(|v| v.as_str()) == Some("function_call"))
        .count();
    assert_eq!(
        fc, 2,
        "terminal payload must carry both function_call items"
    );
}

// TODO(wiwi-providers): the synthesized-open index state lives on
// OpenAIAdapter (`decode_stream_event`), owned by wiwi-providers.
#[test]
#[ignore = "cross-crate: OpenAIAdapter.decode_stream_event lives in wiwi-providers"]
fn openai_adapter_reopen_after_finish_emits_open_before_args() {
    // Port target: after finish_reason clears open tool indices, a new call
    // reusing index 0 with a real id must emit ToolCallOpen before
    // ToolCallArgsDelta.
}
