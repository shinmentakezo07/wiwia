//! Round 186 — an unreadable Anthropic block index must not be guessed onto
//! block 0. Rust twin of `tests/test_fix_round186.py`.

use std::collections::HashMap;

use serde_json::{json, Value};
use wiwi_providers::base::ProviderAdapter;
use wiwi_providers::fresh_adapter;
use wiwi_streaming::deltas as dl;

fn start(index: Value, block: Value) -> String {
    json!({"type": "content_block_start", "index": index, "content_block": block}).to_string()
}

fn tool_start(index: Value, call_id: &str, name: &str) -> String {
    start(
        index,
        json!({"type": "tool_use", "id": call_id, "name": name}),
    )
}

fn args(index: Value, fragment: &str) -> String {
    json!({
        "type": "content_block_delta",
        "index": index,
        "delta": {"type": "input_json_delta", "partial_json": fragment}
    })
    .to_string()
}

fn stop(index: Value) -> String {
    json!({"type": "content_block_stop", "index": index}).to_string()
}

fn feed(adapter: &mut Box<dyn ProviderAdapter>, frames: &[String]) -> Vec<dl::IRStreamDelta> {
    let mut out: Vec<dl::IRStreamDelta> = Vec::new();
    for raw in frames {
        let v: Value = serde_json::from_str(raw).unwrap();
        let event = v.get("type").and_then(Value::as_str).unwrap_or("");
        out.extend(adapter.decode_stream_event(event, raw));
    }
    out
}

fn args_by_block(
    adapter: &mut Box<dyn ProviderAdapter>,
    frames: &[String],
) -> HashMap<i64, String> {
    let mut bufs: HashMap<i64, Vec<String>> = HashMap::new();
    for d in feed(adapter, frames) {
        match d {
            dl::IRStreamDelta::ToolCallOpen(o) => {
                bufs.insert(o.index, Vec::new());
            }
            dl::IRStreamDelta::ToolCallArgsDelta(a) => {
                bufs.entry(a.index).or_default().push(a.args_fragment);
            }
            _ => {}
        }
    }
    bufs.into_iter().map(|(i, v)| (i, v.concat())).collect()
}

#[test]
fn an_unreadable_index_does_not_corrupt_a_live_sibling() {
    let mut a = fresh_adapter("anthropic").unwrap();
    let args = args_by_block(
        &mut a,
        &[
            tool_start(json!(0), "A", "Grep"),
            tool_start(json!(1), "B", "Read"),
            args(json!([1]), r#"{"p":"a"}"#),
        ],
    );
    assert_eq!(
        args.get(&0).map(String::as_str),
        Some(""),
        "block 0 stole block 1's args: {args:?}"
    );
    assert_eq!(
        args.get(&1).map(String::as_str).unwrap_or(""),
        "",
        "a fragment appeared from nowhere: {args:?}"
    );
}

#[test]
fn a_non_integral_float_index_does_not_land_on_block_zero() {
    let mut a = fresh_adapter("anthropic").unwrap();
    let args = args_by_block(
        &mut a,
        &[
            tool_start(json!(0), "A", "Grep"),
            args(json!(1.5), r#"{"p":"a"}"#),
        ],
    );
    assert_eq!(args.get(&0).map(String::as_str), Some(""), "{args:?}");
}

#[test]
fn a_numeric_string_index_is_dropped_not_coerced() {
    let mut a = fresh_adapter("anthropic").unwrap();
    let args = args_by_block(
        &mut a,
        &[
            tool_start(json!(0), "A", "Grep"),
            tool_start(json!(1), "B", "Read"),
            args(json!("1"), r#"{"p":"a"}"#),
        ],
    );
    assert_eq!(args.get(&0).map(String::as_str), Some(""), "{args:?}");
    assert_eq!(
        args.get(&1).map(String::as_str).unwrap_or(""),
        "",
        "{args:?}"
    );
}

#[test]
fn args_for_an_unopened_index_are_dropped() {
    let mut a = fresh_adapter("anthropic").unwrap();
    let out = a.decode_stream_event("content_block_delta", &args(json!(7), "ORPHAN"));
    assert!(out.is_empty(), "{out:?}");
}

#[test]
fn an_unreadable_start_does_not_supersede_a_live_call() {
    let mut a = fresh_adapter("anthropic").unwrap();
    let opened = a.decode_stream_event("content_block_start", &tool_start(json!(0), "A", "Grep"));
    let dropped = a.decode_stream_event(
        "content_block_start",
        &start(
            json!([0]),
            json!({"type": "tool_use", "id": "B", "name": "Read"}),
        ),
    );
    let closed = a.decode_stream_event("content_block_stop", &stop(json!(0)));
    assert!(matches!(
        opened.first(),
        Some(dl::IRStreamDelta::ToolCallOpen(_))
    ));
    assert!(dropped.is_empty(), "{dropped:?}");
    assert_eq!(closed.len(), 1, "{closed:?}");
    match &closed[0] {
        dl::IRStreamDelta::ToolCallClose(c) => assert_eq!(c.index, 0),
        other => panic!("expected ToolCallClose, got {other:?}"),
    }
}

#[test]
fn an_unreadable_stop_closes_the_only_open_call() {
    let mut a = fresh_adapter("anthropic").unwrap();
    a.decode_stream_event("content_block_start", &tool_start(json!(3), "A", "Grep"));
    let out = a.decode_stream_event("content_block_stop", &stop(json!([3])));
    assert_eq!(out.len(), 1, "{out:?}");
    match &out[0] {
        dl::IRStreamDelta::ToolCallClose(c) => assert_eq!(c.index, 3),
        other => panic!("expected ToolCallClose, got {other:?}"),
    }
}

#[test]
fn an_unreadable_stop_with_several_open_calls_closes_none() {
    let mut a = fresh_adapter("anthropic").unwrap();
    a.decode_stream_event("content_block_start", &tool_start(json!(0), "A", "Grep"));
    a.decode_stream_event("content_block_start", &tool_start(json!(1), "B", "Read"));
    let out = a.decode_stream_event("content_block_stop", &stop(json!([0])));
    assert!(out.is_empty(), "{out:?}");
}

#[test]
fn an_unreadable_result_block_does_not_guess_its_number() {
    let mut a = fresh_adapter("anthropic").unwrap();
    let out = a.decode_stream_event(
        "content_block_start",
        &start(
            json!([2]),
            json!({"type": "web_search_tool_result", "tool_use_id": "srv_1", "content": []}),
        ),
    );
    assert!(out.is_empty(), "{out:?}");
}

#[test]
fn the_whole_float_control_still_routes_to_its_own_block() {
    let mut a = fresh_adapter("anthropic").unwrap();
    let args = args_by_block(
        &mut a,
        &[
            tool_start(json!(1), "B", "Read"),
            args(json!(1.0), r#"{"p":"a"}"#),
        ],
    );
    assert_eq!(
        args.get(&1).map(String::as_str),
        Some(r#"{"p":"a"}"#),
        "{args:?}"
    );
    serde_json::from_str::<Value>(args.get(&1).unwrap()).expect("args must be valid JSON");
}

#[test]
fn done_terminator_still_flushes_open_tools() {
    let mut a = fresh_adapter("anthropic").unwrap();
    a.decode_stream_event("content_block_start", &tool_start(json!(0), "A", "Grep"));
    let out = a.decode_stream_event("", "[DONE]");
    let names: Vec<&str> = out.iter().map(|d| d.type_name()).collect();
    assert_eq!(names, vec!["ToolCallClose", "Finish", "StreamEnd"]);
}
