//! Round-203 regressions — port of `tests/test_fix_round203.py`.
//!
//! Pins AUDIT #594: `ChatStreamEncoder` must not emit text (or thinking)
//! between two parallel `tool_calls` fragments while a sibling call is still
//! open; prose is deferred until the last open sibling closes and drained by
//! `final_frame` when it never closes.

use serde_json::Value;
use wiwi_streaming::deltas::*;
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

fn builtin_open(index: i64, id: &str, name: &str, builtin: &str) -> IRStreamDelta {
    IRStreamDelta::ToolCallOpen(ToolCallOpen {
        index,
        id: id.into(),
        name: name.into(),
        builtin: Some(builtin.into()),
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

fn start() -> IRStreamDelta {
    IRStreamDelta::StreamStart(StreamStart {
        model: "m".into(),
        ..Default::default()
    })
}

fn interleaved() -> Vec<IRStreamDelta> {
    vec![
        start(),
        open(0, "t0", "alpha"),
        open(1, "t1", "beta"),
        args(1, "{\"b\":1}"),
        close(1),
        args(0, "{\"a\":"),
        text("Let me also check X."),
        args(0, "1}"),
        close(0),
    ]
}

fn chunks(raw: &[u8]) -> Vec<Value> {
    String::from_utf8(raw.to_vec())
        .unwrap()
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|d| !d.trim().is_empty() && d.trim() != "[DONE]")
        .map(|d| serde_json::from_str::<Value>(d).expect("frame json"))
        .collect()
}

fn text_out(raw: &[u8]) -> String {
    chunks(raw)
        .iter()
        .filter_map(|c| {
            c["choices"][0]["delta"]
                .get("content")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .collect::<Vec<_>>()
        .join("")
}

fn tool_frames(raw: &[u8]) -> Vec<Value> {
    chunks(raw)
        .iter()
        .filter_map(|c| c["choices"][0]["delta"].get("tool_calls"))
        .filter_map(|v| v.as_array())
        .flatten()
        .cloned()
        .collect()
}

fn run(enc: &mut ChatStreamEncoder, deltas: &[IRStreamDelta]) -> Vec<u8> {
    let mut raw = Vec::new();
    for d in deltas {
        if let Some(b) = enc.feed(d) {
            raw.extend(b);
        }
    }
    raw
}

#[test]
fn text_waits_for_the_last_open_sibling() {
    let mut enc = ChatStreamEncoder::new("m", "r203", false);
    let frames: Vec<Option<Vec<u8>>> = interleaved().iter().map(|d| enc.feed(d)).collect();
    let before_last_close: Vec<u8> = frames[..8].iter().flatten().flatten().copied().collect();
    assert_eq!(text_out(&before_last_close), "");
}

#[test]
fn text_is_delivered_after_the_last_sibling_closes() {
    let mut enc = ChatStreamEncoder::new("m", "r203", false);
    let raw = run(&mut enc, &interleaved());
    assert_eq!(text_out(&raw), "Let me also check X.");
}

#[test]
fn deferred_text_does_not_introduce_a_new_tool_call() {
    let mut enc = ChatStreamEncoder::new("m", "r203", false);
    let raw = run(&mut enc, &interleaved());
    let opens: Vec<Value> = tool_frames(&raw)
        .into_iter()
        .filter(|tc| tc.get("id").is_some())
        .collect();
    let idx: Vec<i64> = opens
        .iter()
        .map(|tc| tc["index"].as_i64().unwrap())
        .collect();
    assert_eq!(idx, vec![0, 1]);
    let names: std::collections::HashSet<String> = opens
        .iter()
        .map(|tc| tc["function"]["name"].as_str().unwrap().to_string())
        .collect();
    let expected: std::collections::HashSet<String> = ["alpha".to_string(), "beta".to_string()]
        .into_iter()
        .collect();
    assert_eq!(names, expected);
}

#[test]
fn args_after_deferred_text_still_reach_their_own_index() {
    let mut enc = ChatStreamEncoder::new("m", "r203", false);
    let raw = run(&mut enc, &interleaved());
    let mut args_map: std::collections::BTreeMap<i64, String> = Default::default();
    for tc in tool_frames(&raw) {
        let frag = tc["function"].get("arguments").and_then(|v| v.as_str());
        if let Some(frag) = frag {
            if !frag.is_empty() {
                let e = args_map.entry(tc["index"].as_i64().unwrap()).or_default();
                e.push_str(frag);
            }
        }
    }
    assert_eq!(args_map.get(&0).map(String::as_str), Some("{\"a\":1}"));
    assert_eq!(args_map.get(&1).map(String::as_str), Some("{\"b\":1}"));
    assert_eq!(args_map.len(), 2);
}

#[test]
fn sequential_text_with_no_open_tool_is_unchanged() {
    let mut enc = ChatStreamEncoder::new("m", "r203", false);
    let raw = run(&mut enc, &[start(), text("Hello "), text("world")]);
    let got: Vec<Option<String>> = chunks(&raw)
        .iter()
        .map(|c| {
            c["choices"][0]["delta"]
                .get("content")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .collect();
    assert_eq!(
        got,
        vec![
            Some("".to_string()),
            Some("Hello ".to_string()),
            Some("world".to_string())
        ]
    );
}

#[test]
fn text_after_a_tool_fully_closes_is_inline_again() {
    let mut enc = ChatStreamEncoder::new("m", "r203", false);
    let mut frames: Vec<Vec<u8>> = vec![];
    for d in [start(), open(0, "t0", "alpha"), close(0), text("done")] {
        frames.push(enc.feed(&d).unwrap_or_default());
    }
    assert!(frames.last().unwrap().windows(4).any(|w| w == b"done"));
}

#[test]
fn thinking_waits_for_the_last_open_sibling_too() {
    let mut enc = ChatStreamEncoder::new("m", "r203", false);
    let deltas = [
        start(),
        open(0, "t0", "alpha"),
        open(1, "t1", "beta"),
        close(1),
        thinking("hmm"),
        close(0),
    ];
    let mut frames: Vec<Vec<u8>> = vec![];
    for d in &deltas {
        frames.push(enc.feed(d).unwrap_or_default());
    }
    let before: Vec<u8> = frames[..5].iter().flatten().copied().collect();
    assert!(!before.windows(3).any(|w| w == b"hmm"));
    let all: Vec<u8> = frames.iter().flatten().copied().collect();
    assert!(chunks(&all).iter().any(|c| {
        c["choices"][0]["delta"]
            .get("reasoning_content")
            .and_then(|v| v.as_str())
            == Some("hmm")
    }));
}

#[test]
fn builtin_tool_does_not_hold_text_hostage() {
    let mut enc = ChatStreamEncoder::new("m", "r203", false);
    let mut frames: Vec<Vec<u8>> = vec![];
    for d in [
        start(),
        builtin_open(0, "s0", "web_search", "web_search"),
        text("searching"),
    ] {
        frames.push(enc.feed(&d).unwrap_or_default());
    }
    assert!(frames.last().unwrap().windows(9).any(|w| w == b"searching"));
}

#[test]
fn prose_buffered_at_stream_end_is_drained_by_final_frame() {
    let mut enc = ChatStreamEncoder::new("m", "r203", false);
    let mut raw = run(
        &mut enc,
        &[start(), open(0, "t0", "alpha"), text("orphan prose")],
    );
    assert!(!raw.windows(12).any(|w| w == b"orphan prose"));
    raw.extend(enc.final_frame(None, None));
    let raw_str = String::from_utf8_lossy(&raw);
    let prose_pos = raw_str.find("orphan prose").expect("prose drained");
    let fin_pos = raw_str
        .find("\"finish_reason\":\"stop\"")
        .expect("finish chunk");
    assert!(prose_pos < fin_pos);
}

#[test]
fn final_frame_with_empty_buffer_is_unchanged() {
    let mut enc = ChatStreamEncoder::new("m", "r203", false);
    for d in [start(), text("hi")] {
        enc.feed(&d);
    }
    assert!(enc.final_frame(None, None).starts_with(b"data: "));
}

#[test]
fn stop_sequence_branch_does_not_drop_buffered_prose() {
    let mut enc = ChatStreamEncoder::new("m", "r203", false);
    for d in [
        start(),
        open(0, "t0", "alpha"),
        text("kept prose"),
        IRStreamDelta::Finish(Finish {
            stop_reason: Some(wiwi_ir::StopReason::Stop),
            stop_sequence: Some("END".into()),
        }),
    ] {
        enc.feed(&d);
    }
    let raw = enc.final_frame(None, None);
    let s = String::from_utf8_lossy(&raw);
    assert!(s.contains("kept prose"));
    assert!(s.contains("stop_sequence"));
}
