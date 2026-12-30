//! Round-25 regressions — port of `tests/test_fix_round25.py`.
//!
//! Pins parallel tool-call encoder integrity on the Responses and Anthropic
//! surfaces: no duplicate `output_item.done` after an interleave, per-index
//! routing of args/close, and safe handling of orphan args. AUDIT #1/#4
//! (stream pump encode guard and streaming Retry-After) live in wiwi-core.

use serde_json::Value;
use wiwi_streaming::deltas::*;
use wiwi_wire::anthropic_messages::AnthropicStreamEncoder;
use wiwi_wire::openai_responses::ResponsesStreamEncoder;

fn start() -> IRStreamDelta {
    IRStreamDelta::StreamStart(StreamStart {
        model: "m".into(),
        group: "g".into(),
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

fn text(t: &str) -> IRStreamDelta {
    IRStreamDelta::TextDelta(TextDelta { text: t.into() })
}

fn thinking(t: &str) -> IRStreamDelta {
    IRStreamDelta::ThinkingDelta(ThinkingDelta {
        text: t.into(),
        ..Default::default()
    })
}

fn events(blob: &[u8]) -> Vec<Value> {
    let text = String::from_utf8(blob.to_vec()).unwrap();
    let mut out = Vec::new();
    for frame in text.split("\n\n") {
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

fn feed_responses(seq: &[IRStreamDelta]) -> Vec<u8> {
    let mut enc = ResponsesStreamEncoder::new("m", "r1");
    let mut out = Vec::new();
    for d in seq {
        out.extend(enc.feed(d));
    }
    out
}

fn feed_anthropic(seq: &[IRStreamDelta]) -> Vec<u8> {
    let mut enc = AnthropicStreamEncoder::new("m", "r1");
    let mut out = Vec::new();
    for d in seq {
        if let Some(c) = enc.feed(d) {
            out.extend(c);
        }
    }
    out
}

fn done_events(blob: &[u8]) -> Vec<Value> {
    events(blob)
        .into_iter()
        .filter(|e| e["type"] == "response.output_item.done")
        .collect()
}

#[test]
fn responses_no_duplicate_output_item_done_after_text_interleave() {
    let blob = feed_responses(&[
        start(),
        open(0, "c0", "f0"),
        open(1, "c1", "f1"),
        args(0, "{\"a\":"),
        args(1, "{\"b\":"),
        text("interjected"),
        close(0),
        close(1),
        IRStreamDelta::StreamEnd,
    ]);
    let mut idxs: Vec<i64> = done_events(&blob)
        .iter()
        .map(|e| e["output_index"].as_i64().unwrap())
        .collect();
    let n = idxs.len();
    idxs.sort_unstable();
    idxs.dedup();
    assert_eq!(idxs.len(), n, "duplicate output_item.done");
}

#[test]
fn responses_no_duplicate_output_item_done_after_thinking_interleave() {
    let blob = feed_responses(&[
        start(),
        open(0, "c0", "f0"),
        open(1, "c1", "f1"),
        args(1, "{\"b\":"),
        thinking("hmm"),
        close(0),
        close(1),
        IRStreamDelta::StreamEnd,
    ]);
    let mut idxs: Vec<i64> = done_events(&blob)
        .iter()
        .map(|e| e["output_index"].as_i64().unwrap())
        .collect();
    let n = idxs.len();
    idxs.sort_unstable();
    idxs.dedup();
    assert_eq!(idxs.len(), n, "duplicate output_item.done");
}

#[test]
fn responses_stream_end_does_not_reclose_a_closed_tool() {
    let blob = feed_responses(&[
        start(),
        open(0, "c0", "f0"),
        args(0, "{\"a\":"),
        close(0),
        IRStreamDelta::StreamEnd,
    ]);
    let idxs: Vec<i64> = done_events(&blob)
        .iter()
        .map(|e| e["output_index"].as_i64().unwrap())
        .collect();
    assert_eq!(idxs, vec![0]);
}

#[test]
fn responses_parallel_args_route_to_own_output_index() {
    let blob = feed_responses(&[
        start(),
        open(0, "c0", "f0"),
        open(1, "c1", "f1"),
        args(0, "{\"a\":"),
        args(1, "{\"b\":"),
        args(0, "1}"),
        close(0),
        close(1),
    ]);
    let routed: Vec<(i64, String)> = events(&blob)
        .into_iter()
        .filter(|e| e["type"] == "response.function_call_arguments.delta")
        .map(|e| {
            (
                e["output_index"].as_i64().unwrap(),
                e["delta"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        routed,
        vec![
            (0, "{\"a\":".to_string()),
            (1, "{\"b\":".to_string()),
            (0, "1}".to_string()),
        ]
    );
}

#[test]
fn responses_parallel_close_uses_own_output_index() {
    let blob = feed_responses(&[
        start(),
        open(0, "c0", "f0"),
        open(1, "c1", "f1"),
        args(0, "{\"a\":1}"),
        args(1, "{\"b\":2}"),
        close(0),
        close(1),
    ]);
    let got: Vec<(i64, String, String)> = done_events(&blob)
        .iter()
        .map(|e| {
            (
                e["output_index"].as_i64().unwrap(),
                e["item"]["call_id"].as_str().unwrap().to_string(),
                e["item"]["arguments"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (0, "c0".to_string(), "{\"a\":1}".to_string()),
            (1, "c1".to_string(), "{\"b\":2}".to_string()),
        ]
    );
}

#[test]
fn responses_parallel_close_reversed_order() {
    let blob = feed_responses(&[
        start(),
        open(0, "c0", "f0"),
        open(1, "c1", "f1"),
        close(1),
        close(0),
    ]);
    let got: Vec<(i64, String)> = done_events(&blob)
        .iter()
        .map(|e| {
            (
                e["output_index"].as_i64().unwrap(),
                e["item"]["call_id"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(got, vec![(1, "c1".to_string()), (0, "c0".to_string())]);
}

#[test]
fn responses_sibling_open_does_not_close_first_tool() {
    let blob = feed_responses(&[start(), open(0, "c0", "f0"), open(1, "c1", "f1")]);
    assert!(
        done_events(&blob).is_empty(),
        "sibling Open prematurely closed a tool"
    );
}

#[test]
fn anthropic_parallel_args_route_to_own_block_index() {
    let blob = feed_anthropic(&[
        start(),
        open(0, "c0", "f0"),
        open(1, "c1", "f1"),
        args(0, "{\"a\":"),
        args(1, "{\"b\":"),
        args(0, "1}"),
        close(0),
        close(1),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        IRStreamDelta::Finish(Finish {
            stop_reason: Some(wiwi_ir::StopReason::ToolCall),
            stop_sequence: None,
        }),
        IRStreamDelta::StreamEnd,
    ]);
    let mut starts = std::collections::BTreeMap::new();
    let mut deltas: Vec<(i64, String)> = Vec::new();
    for e in events(&blob) {
        if e["type"] == "content_block_start" && e["content_block"]["type"] == "tool_use" {
            starts.insert(
                e["content_block"]["id"].as_str().unwrap().to_string(),
                e["index"].as_i64().unwrap(),
            );
        } else if e["type"] == "content_block_delta" && e["delta"]["type"] == "input_json_delta" {
            deltas.push((
                e["index"].as_i64().unwrap(),
                e["delta"]["partial_json"].as_str().unwrap().to_string(),
            ));
        }
    }
    let mut expected_starts = std::collections::BTreeMap::new();
    expected_starts.insert("c0".to_string(), 0_i64);
    expected_starts.insert("c1".to_string(), 1_i64);
    assert_eq!(starts, expected_starts);
    assert_eq!(
        deltas,
        vec![
            (0, "{\"a\":".to_string()),
            (1, "{\"b\":".to_string()),
            (0, "1}".to_string()),
        ]
    );
}

#[test]
fn anthropic_args_delta_with_no_open_tool_is_dropped_not_crashed() {
    let blob = feed_anthropic(&[
        start(),
        text("hello"),
        args(3, "{\"oops\":"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        IRStreamDelta::Finish(Finish {
            stop_reason: Some(wiwi_ir::StopReason::Stop),
            stop_sequence: None,
        }),
        IRStreamDelta::StreamEnd,
    ]);
    let leaked: Vec<Value> = events(&blob)
        .into_iter()
        .filter(|e| e["type"] == "content_block_delta" && e["delta"]["type"] == "input_json_delta")
        .collect();
    assert!(leaked.is_empty(), "orphan args leaked into the stream");
}

#[test]
fn anthropic_parallel_blocks_close_exactly_once() {
    let blob = feed_anthropic(&[
        start(),
        open(0, "c0", "f0"),
        open(1, "c1", "f1"),
        args(0, "{\"a\":"),
        args(1, "{\"b\":"),
        text("interjected"),
        close(0),
        close(1),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        IRStreamDelta::Finish(Finish {
            stop_reason: Some(wiwi_ir::StopReason::ToolCall),
            stop_sequence: None,
        }),
        IRStreamDelta::StreamEnd,
    ]);
    let mut stops: Vec<i64> = events(&blob)
        .into_iter()
        .filter(|e| e["type"] == "content_block_stop")
        .map(|e| e["index"].as_i64().unwrap())
        .collect();
    stops.sort_unstable();
    assert_eq!(stops, vec![0, 1]);
}

// -- AUDIT #1 pin: encode failure must not deadlock the stream pump (cross-crate)

#[test]
#[ignore = "cross-crate: Gateway._pump lives in wiwi-core"]
fn stream_pump_survives_encode_failure() {
    // Port target: encode_request failure records a 400 error and sets ready.
}

// -- AUDIT #4 pin: streaming path parses Retry-After (cross-crate)

#[test]
#[ignore = "cross-crate: Gateway._pump lives in wiwi-core"]
fn stream_error_path_parses_retry_after() {
    // Port target: 429 on streaming carries retry_after from Retry-After header.
}
