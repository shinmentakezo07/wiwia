//! Cross-language wire-codec conformance: the Rust half.
//!
//! Reads the SAME golden-vector table as the Python suite
//! (`tests/fixtures/wire_conformance.json`, generated from the Python
//! implementation by `scripts/gen_wire_conformance.py`) and asserts this
//! crate's decode/encode/error/stream surfaces reproduce every recorded
//! expectation. The provider request-encode vectors live in the sibling
//! `wiwi-providers/tests/conformance.rs`.
//!
//! Failure here means one of two things:
//! * a Rust codec changed behaviour vs Python (fix the Rust code), or
//! * Python changed and the fixture was not regenerated (rerun the generator,
//!   then read the diff — it is a behaviour change on the Python side).

use serde_json::{json, Map, Value};
use wiwi_ir::{AssistantTurn, Request};
use wiwi_streaming::deltas::IRStreamDelta;
use wiwi_wire::{anthropic_messages, openai_chat, openai_completions, openai_responses};

const FIXTURE: &str = include_str!("../../../../tests/fixtures/wire_conformance.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("conformance fixture is valid JSON")
}

fn case<'a>(root: &'a Value, name: &str) -> &'a Value {
    root["cases"]
        .as_array()
        .expect("cases is an array")
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("fixture has no case named {name}"))
}

fn names_with_prefix(root: &Value, prefix: &str) -> Vec<String> {
    root["cases"]
        .as_array()
        .expect("cases array")
        .iter()
        .filter_map(|c| c["name"].as_str())
        .filter(|n| n.starts_with(prefix))
        .map(str::to_string)
        .collect()
}

/// Replace wall-clock fields every encoder stamps with `int(time.time())`.
fn normalize_times(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, val) in map {
                if (k == "created" || k == "created_at") && val.is_i64() {
                    out.insert(k.clone(), json!(0));
                } else {
                    out.insert(k.clone(), normalize_times(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(normalize_times).collect()),
        other => other.clone(),
    }
}

fn decode_outcome(dialect: &str, body: &Value) -> Result<Value, String> {
    let obj = body.as_object().expect("decode input is an object");
    let req: Result<Request, String> = match dialect {
        "openai_chat" => openai_chat::decode_request(obj).map_err(|e| e.to_string()),
        "anthropic_messages" => anthropic_messages::decode_request(obj).map_err(|e| e.to_string()),
        "openai_responses" => {
            openai_responses::decode_request(obj, None).map_err(|e| e.to_string())
        }
        "openai_completions" => openai_completions::decode_request(obj).map_err(|e| e.to_string()),
        other => panic!("unknown dialect {other}"),
    };
    req.map(|r| serde_json::to_value(r).expect("request serializes"))
}

#[test]
fn decode_requests_match_python() {
    let root = fixture();
    for name in names_with_prefix(&root, "decode:") {
        let c = case(&root, &name);
        let dialect = c["dialect"].as_str().expect("dialect");
        let inputs = c["inputs"].as_array().expect("inputs");
        let expects = c["expect"].as_array().expect("expect");
        for (input, expected) in inputs.iter().zip(expects) {
            let got = match decode_outcome(dialect, input) {
                Ok(v) => json!({"ok": v}),
                Err(e) => json!({"raise": e}),
            };
            assert_eq!(&got, expected, "{name}: input {input}");
        }
    }
}

fn encode_outcome(dialect: &str, turn: &AssistantTurn, model: &str, req_id: &str) -> Value {
    let body = match dialect {
        "openai_chat" => openai_chat::encode_response(turn, model, req_id),
        "anthropic_messages" => anthropic_messages::encode_response(turn, model, req_id),
        "openai_responses" => openai_responses::encode_response(turn, model, req_id),
        "openai_completions" => openai_completions::encode_response(turn, model, req_id),
        other => panic!("unknown dialect {other}"),
    };
    normalize_times(&Value::Object(body))
}

#[test]
fn encode_response_matches_python() {
    let root = fixture();
    for name in names_with_prefix(&root, "encode_response:") {
        let c = case(&root, &name);
        let dialect = c["dialect"].as_str().expect("dialect");
        let inputs = c["inputs"].as_array().expect("inputs");
        let expects = c["expect"].as_array().expect("expect");
        for (input, expected) in inputs.iter().zip(expects) {
            let turn: AssistantTurn =
                serde_json::from_value(input["turn"].clone()).expect("turn deserializes");
            let model = input["model"].as_str().expect("model");
            let req_id = input["req_id"].as_str().expect("req_id");
            let got = json!({"ok": encode_outcome(dialect, &turn, model, req_id)});
            assert_eq!(&got, expected, "{name}: req_id {req_id}");
        }
    }
}

#[test]
fn error_bodies_match_python() {
    let root = fixture();
    for name in names_with_prefix(&root, "error_body:") {
        let c = case(&root, &name);
        let dialect = c["dialect"].as_str().expect("dialect");
        let inputs = c["inputs"].as_array().expect("inputs");
        let expects = c["expect"].as_array().expect("expect");
        for (input, expected) in inputs.iter().zip(expects) {
            let status = input["status"].as_u64().expect("status");
            let etype = input["etype"].as_str().expect("etype");
            let message = input["message"].as_str().expect("message");
            let body = match dialect {
                "openai_chat" | "openai_completions" => {
                    openai_chat::error_body(status as u16, etype, message)
                }
                "anthropic_messages" => anthropic_messages::error_body(
                    status as i64,
                    etype,
                    message,
                    input["request_id"].as_str().unwrap_or(""),
                ),
                "openai_responses" => openai_responses::error_body(status as u16, etype, message),
                other => panic!("unknown dialect {other}"),
            };
            let got = json!({"ok": Value::Object(body)});
            assert_eq!(&got, expected, "{name}: input {input}");
        }
    }
}

/// Parse concatenated SSE frames into normalized (event, JSON data) events.
/// Mirrors the Python helper: compare parsed payloads, not raw bytes, so the
/// wall-clock `created` field and frame batching cannot cause spurious diffs.
fn parse_sse(frames: &[Vec<u8>]) -> Vec<Value> {
    let mut blob: Vec<u8> = Vec::new();
    for f in frames {
        blob.extend_from_slice(f);
    }
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < blob.len() {
        // Find the next blank-line frame terminator.
        let end = blob[i..]
            .windows(2)
            .position(|w| w == b"\n\n")
            .map(|p| i + p)
            .unwrap_or(blob.len());
        let chunk = &blob[i..end];
        i = (end + 2).min(blob.len());
        if chunk.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let text = String::from_utf8_lossy(chunk);
        let mut event = String::new();
        let mut data_lines: Vec<&str> = Vec::new();
        for line in text.split('\n') {
            if let Some(rest) = line.strip_prefix("event: ") {
                event = rest.to_string();
            } else if let Some(rest) = line.strip_prefix("data: ") {
                data_lines.push(rest);
            }
        }
        let data_raw = data_lines.join("\n");
        let data = if data_raw == "[DONE]" {
            json!("[DONE]")
        } else {
            let parsed: Value =
                serde_json::from_str(&data_raw).expect("SSE data payload is valid JSON");
            normalize_times(&parsed)
        };
        out.push(json!({"event": event, "data": data}));
    }
    out
}

fn run_stream(
    dialect: &str,
    model: &str,
    req_id: &str,
    include_usage: bool,
    events: &[Value],
) -> Vec<Value> {
    let parsed: Vec<IRStreamDelta> = events
        .iter()
        .map(|e| serde_json::from_value(e.clone()).expect("delta deserializes"))
        .collect();
    let mut frames: Vec<Vec<u8>> = Vec::new();
    let mut saw_error = false;
    match dialect {
        "openai_chat" => {
            let mut enc = openai_chat::ChatStreamEncoder::new(model, req_id, include_usage);
            for d in &parsed {
                if let Some(f) = enc.feed(d) {
                    frames.push(f);
                }
                if matches!(d, IRStreamDelta::StreamError(_)) {
                    saw_error = true;
                }
            }
            if !saw_error {
                frames.push(enc.final_frame(None, None));
            }
        }
        "anthropic_messages" => {
            let mut enc = anthropic_messages::AnthropicStreamEncoder::new(model, req_id);
            for d in &parsed {
                if let Some(f) = enc.feed(d) {
                    frames.push(f);
                }
                if matches!(d, IRStreamDelta::StreamError(_)) {
                    saw_error = true;
                }
            }
            if !saw_error {
                frames.push(enc.final_frame());
            }
        }
        "openai_responses" => {
            let mut enc = openai_responses::ResponsesStreamEncoder::new(model, req_id);
            for d in &parsed {
                let f = enc.feed(d);
                if !f.is_empty() {
                    frames.push(f);
                }
                if matches!(d, IRStreamDelta::StreamError(_)) {
                    saw_error = true;
                }
            }
            if !saw_error {
                frames.push(enc.completed());
            }
        }
        "openai_completions" => {
            let mut enc =
                openai_completions::CompletionStreamEncoder::new(model, req_id, include_usage);
            for d in &parsed {
                if let Some(f) = enc.feed(d) {
                    frames.push(f);
                }
                if matches!(d, IRStreamDelta::StreamError(_)) {
                    saw_error = true;
                }
            }
            if !saw_error {
                frames.push(enc.final_frame(None, None));
            }
        }
        other => panic!("unknown dialect {other}"),
    }
    parse_sse(&frames)
}

#[test]
fn stream_encoding_matches_python() {
    let root = fixture();
    for name in names_with_prefix(&root, "stream:") {
        let c = case(&root, &name);
        let dialect = c["dialect"].as_str().expect("dialect");
        let inputs = c["inputs"].as_array().expect("inputs");
        let expects = c["expect"].as_array().expect("expect");
        for (input, expected) in inputs.iter().zip(expects) {
            let model = input["model"].as_str().expect("model");
            let req_id = input["req_id"].as_str().expect("req_id");
            let include_usage = input["include_usage"].as_bool().unwrap_or(false);
            let events = input["events"].as_array().expect("events");
            let got = json!({"ok": run_stream(
                dialect, model, req_id, include_usage, events,
            )});
            assert_eq!(&got, expected, "{name}: req_id {req_id}");
        }
    }
}

#[test]
fn fixture_is_present_and_populated() {
    let root = fixture();
    let cases = root["cases"].as_array().expect("cases array");
    assert_eq!(cases.len(), 28, "case count changed unexpectedly");
    let vectors: usize = cases
        .iter()
        .map(|c| c["inputs"].as_array().map(|a| a.len()).unwrap_or(0))
        .sum();
    assert!(vectors >= 400, "fixture shrank to {vectors} vectors");
    let prefixes = [
        "decode:",
        "encode_response:",
        "error_body:",
        "stream:",
        "provider_encode:",
    ];
    for c in cases {
        let name = c["name"].as_str().expect("case name");
        assert!(
            prefixes.iter().any(|p| name.starts_with(p)),
            "wire test does not assert case {name}"
        );
    }
}
