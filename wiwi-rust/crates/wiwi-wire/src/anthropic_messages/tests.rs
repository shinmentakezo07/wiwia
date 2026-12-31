use super::*;

use std::collections::BTreeMap;

use serde_json::json;
use serde_json::{Map, Value};
use wiwi_ir as ir;
use wiwi_ir::builtin_tools as bt;
use wiwi_streaming::deltas as dl;

use crate::common::DialectError;

use super::helpers::{coerce_int_ladder, py_truthy};

// -- helpers -------------------------------------------------------------

fn map(v: Value) -> Map<String, Value> {
    serde_json::from_value(v).unwrap()
}

/// Decode a json! body into a Map and run decode_request.
fn decode(v: Value) -> Result<ir::Request, DialectError> {
    decode_request(&map(v))
}

// -- tracing capture (round 238 / AUDIT #807) --------------------------

use crate::test_capture::capture_events;

#[test]
fn anthropic_prologue_drops_are_logged() {
    // The prologue's Python events: a non-text system block, a non-dict
    // system block, a non-dict message entry, and the empty non-assistant
    // turn drop (round 238; sequence verified against
    // wiwi/wire/anthropic_messages.py).
    let (events, req) = capture_events(|| {
        decode(json!({
            "model": "m",
            "system": [{"type": "future_block"}, 7],
            "messages": ["junk", {"role": "user", "content": []}],
        }))
        .expect("well-formed body")
    });
    assert!(req.messages.is_empty(), "{:?}", req.messages);
    let names: Vec<&str> = events.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "anthropic_unsupported_system_block",
            "anthropic_unsupported_system_block",
            "anthropic_malformed_message_skipped",
            "anthropic_empty_message_dropped",
        ],
        "got: {events:?}"
    );
    assert!(events[0]
        .field("block_type")
        .is_some_and(|v| v.contains("future_block")));
    assert!(events[1]
        .field("block_type")
        .is_some_and(|v| v.contains("None")));
    assert!(events[3].field("role").is_some_and(|v| v.contains("user")));
}

#[test]
fn anthropic_content_block_drops_are_logged() {
    // The block-decode ladder: malformed, malformed_type, then the
    // image/document source dispatch. A missing image source logs
    // unknown_source_type (Python's 'or {}' reaches the dispatch), a
    // truthy non-dict source logs malformed_source; the base64-empty and
    // file-no-file_id guards stay silent, as in Python (round 238).
    let (events, req) = capture_events(|| {
        decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                7,
                {"type": 5},
                {"type": "image", "source": 7},
                {"type": "image"},
                {"type": "image", "source": {"type": "url"}},
                {"type": "image", "source": {"type": "base64", "data": ""}},
                {"type": "image", "source": {"type": "file"}},
                {"type": "document", "source": 7},
                {"type": "document", "source": {"type": "base64"}},
                {"type": "document", "source": {"type": "url"}},
                {"type": "document", "source": {"type": "banana"}},
                {"type": "future_block"},
            ]}],
        }))
        .expect("well-formed body")
    });
    // Every block dropped, so the turn itself is dropped too.
    assert!(req.messages.is_empty(), "{:?}", req.messages);
    let names: Vec<&str> = events.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "anthropic_malformed_content_block",
            "anthropic_malformed_content_block",
            "anthropic_unsupported_content_block",
            "anthropic_unsupported_content_block",
            "anthropic_unsupported_content_block",
            "anthropic_unsupported_content_block",
            "anthropic_unsupported_content_block",
            "anthropic_unsupported_content_block",
            "anthropic_unsupported_content_block",
            "anthropic_empty_message_dropped",
        ],
        "got: {events:?}"
    );
    assert_eq!(events[0].field("reason"), Some("malformed"));
    assert_eq!(events[1].field("reason"), Some("malformed_type"));
    for e in &events[2..5] {
        assert!(e.field("block_type").is_some_and(|v| v.contains("image")));
    }
    assert_eq!(events[2].field("reason"), Some("malformed_source"));
    assert_eq!(events[3].field("reason"), Some("unknown_source_type"));
    assert_eq!(events[4].field("reason"), Some("no_url"));
    for e in &events[5..8] {
        assert!(e
            .field("block_type")
            .is_some_and(|v| v.contains("document")));
    }
    assert_eq!(events[5].field("reason"), Some("no_payload"));
    assert_eq!(events[6].field("reason"), Some("no_url"));
    assert_eq!(events[7].field("reason"), Some("unknown_source_type"));
    assert!(events[8]
        .field("block_type")
        .is_some_and(|v| v.contains("future_block")));
    assert_eq!(events[8].field("reason"), None);
    assert!(events[9].field("role").is_some_and(|v| v.contains("user")));
}

#[test]
fn anthropic_tool_result_and_tools_drops_are_logged() {
    // The tool_result inner image ladder and the tools-loop guards. The
    // base64-empty and unknown-source-type guards stay silent here
    // (Python's tool_result arm has no else), and the ToolResultPart
    // still decodes (round 238).
    let (events, req) = capture_events(|| {
        decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": [
                    7,
                    {"type": "image", "source": 7},
                    {"type": "image", "source": {"type": "url"}},
                    {"type": "image", "source": {"type": "file"}},
                    {"type": "image", "source": {"type": "base64", "data": ""}},
                    {"type": "image", "source": {"type": "banana"}}
                ]}
            ]}],
            "tools": ["junk", {"type": 7}],
        }))
        .expect("well-formed body")
    });
    assert_eq!(req.messages.len(), 1, "{:?}", req.messages);
    let names: Vec<&str> = events.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "anthropic_unsupported_content_block",
            "anthropic_unsupported_content_block",
            "anthropic_unsupported_content_block",
            "anthropic_unsupported_content_block",
            "anthropic_malformed_tool_skipped",
            "anthropic_malformed_tool_skipped",
        ],
        "got: {events:?}"
    );
    let reasons: Vec<Option<&str>> = events[0..4].iter().map(|e| e.field("reason")).collect();
    assert_eq!(
        reasons,
        vec![
            Some("malformed"),
            Some("malformed_source"),
            Some("no_url"),
            Some("no_file_id"),
        ],
        "got: {events:?}"
    );
    for e in &events[0..4] {
        assert!(e
            .field("block_type")
            .is_some_and(|v| v.contains("tool_result")));
    }
    assert_eq!(events[4].field("reason"), Some("malformed"));
    assert_eq!(events[5].field("reason"), Some("malformed_type"));
}

/// Parse encoder output into (event, data) pairs.
fn events(raw: &[u8]) -> Vec<(String, Value)> {
    let text = std::str::from_utf8(raw).unwrap_or("");
    text.split("\n\n")
        .filter(|f| !f.is_empty())
        .map(|frame| {
            let mut event = String::new();
            let mut data = String::new();
            for line in frame.lines() {
                if let Some(e) = line.strip_prefix("event: ") {
                    event = e.to_string();
                }
                if let Some(d) = line.strip_prefix("data: ") {
                    data = d.to_string();
                }
            }
            (event, serde_json::from_str(&data).unwrap_or(Value::Null))
        })
        .collect()
}

/// Feed deltas through the encoder and return its frames plus
/// final_frame's — the way `server/app.py` drives it.
fn run_stream(deltas: &[dl::IRStreamDelta]) -> Vec<(String, Value)> {
    let mut enc = AnthropicStreamEncoder::new("m", "r");
    let mut raw = Vec::new();
    for d in deltas {
        if let Some(chunk) = enc.feed(d) {
            raw.extend(chunk);
        }
    }
    raw.extend(enc.final_frame());
    events(&raw)
}

/// The compact `KIND idx [type]` trace of block lifecycle + delta events
/// (the Python round-127 helper).
fn block_trace(frames: &[(String, Value)]) -> Vec<String> {
    frames
        .iter()
        .filter_map(|(event, data)| match event.as_str() {
            "content_block_start" => Some(format!(
                "OPEN {} {}",
                data["index"],
                data["content_block"]["type"].as_str().unwrap_or("?")
            )),
            "content_block_delta" => Some(format!(
                "DELTA {} {}",
                data["index"],
                data["delta"]["type"].as_str().unwrap_or("?")
            )),
            "content_block_stop" => Some(format!("CLOSE {}", data["index"])),
            _ => None,
        })
        .collect()
}

fn start() -> dl::IRStreamDelta {
    dl::IRStreamDelta::StreamStart(dl::StreamStart {
        model: "m".into(),
        ..Default::default()
    })
}

fn open(index: i64, id: &str, name: &str) -> dl::IRStreamDelta {
    dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
        index,
        id: id.into(),
        name: name.into(),
        builtin: None,
        block_type: Default::default(),
    })
}

fn builtin_open(index: i64, id: &str, name: &str) -> dl::IRStreamDelta {
    dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
        index,
        id: id.into(),
        name: name.into(),
        builtin: Some(name.to_string()),
        block_type: ir::ToolUseBlockType::ServerToolUse,
    })
}

// -- decode: system + messages --------------------------------------------

#[test]
fn decode_requires_a_model() {
    assert!(decode(json!({"messages": []})).is_err());
    assert!(decode(json!({"model": "", "messages": []})).is_err());
    assert!(decode(json!({"model": 5, "messages": []})).is_err());
}

#[test]
fn decode_rejects_non_list_messages_and_tools() {
    assert!(decode(json!({"model": "m", "messages": "x"})).is_err());
    assert!(decode(json!({"model": "m", "messages": [], "tools": "x"})).is_err());
}

#[test]
fn decode_system_string_and_block_list() {
    // test_codecs.py::test_anthropic_decode_system_and_tools
    let req = decode(json!({
        "model": "claude-sonnet-4-20250514",
        "max_tokens": 1024,
        "system": "be brief",
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "weather?",
                                          "cache_control": {"type": "ephemeral"}}]},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_1",
                                                "name": "get_weather",
                                                "input": {"city": "SF"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_1",
                                          "content": "sunny"}]},
        ],
        "tools": [{"name": "get_weather", "description": "w",
                   "input_schema": {"type": "object"}}],
    }))
    .unwrap();
    assert_eq!(req.messages.len(), 4);
    assert_eq!(req.messages[0].role, ir::Role::System);
    match &req.messages[0].parts[0] {
        ir::Part::Text(t) => assert_eq!(t.text, "be brief"),
        other => panic!("system not text: {other:?}"),
    }
    match &req.messages[1].parts[0] {
        ir::Part::Text(t) => {
            assert_eq!(
                t.cache_control.as_ref().unwrap().get("type"),
                Some(&json!("ephemeral"))
            )
        }
        other => panic!("user not text: {other:?}"),
    }
    match &req.messages[2].parts[0] {
        ir::Part::ToolUse(t) => assert_eq!(t.name, "get_weather"),
        other => panic!("assistant not tool_use: {other:?}"),
    }
    match &req.messages[3].parts[0] {
        ir::Part::ToolResult(t) => assert_eq!(t.content, "sunny"),
        other => panic!("user not tool_result: {other:?}"),
    }
}

#[test]
fn decode_system_block_list_only_text_blocks() {
    let req = decode(json!({
        "model": "m",
        "system": [
            {"type": "text", "text": "one", "cache_control": {"type": "ephemeral"}},
            {"type": "image", "source": {"type": "url", "url": "https://x"}},
            {"type": "text", "text": null},
            "junk",
        ],
        "messages": [],
    }))
    .unwrap();
    assert_eq!(req.messages.len(), 1);
    assert_eq!(req.messages[0].role, ir::Role::System);
    assert_eq!(req.messages[0].parts.len(), 2);
    match &req.messages[0].parts[1] {
        ir::Part::Text(t) => {
            assert_eq!(t.text, "");
            assert!(t.cache_control.is_none());
        }
        other => panic!("not text: {other:?}"),
    }
}

#[test]
fn decode_string_content_becomes_one_text_part() {
    let req = decode(json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hello"}],
    }))
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::Text(t) => assert_eq!(t.text, "hello"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_assistant_content_null_is_kept() {
    // AUDIT #167: `content: null` must not collapse turn alternation.
    let req = decode(json!({
        "model": "m",
        "messages": [
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": null},
            {"role": "user", "content": "next"},
        ],
    }))
    .unwrap();
    assert_eq!(req.messages.len(), 3);
    assert_eq!(req.messages[1].role, ir::Role::Assistant);
    assert!(req.messages[1].parts.is_empty());
}

#[test]
fn decode_mid_conversation_system_role_is_preserved() {
    // AUDIT #156: only `tool` folds into user.
    let req = decode(json!({
        "model": "m",
        "messages": [
            {"role": "user", "content": "q"},
            {"role": "system", "content": "steer"},
            {"role": "tool", "content": "payload"},
            {"role": 7, "content": "junk role"},
        ],
    }))
    .unwrap();
    assert_eq!(req.messages[1].role, ir::Role::System);
    assert_eq!(req.messages[2].role, ir::Role::User);
    assert_eq!(req.messages[3].role, ir::Role::User);
}

#[test]
fn decode_malformed_blocks_are_skipped() {
    let req = decode(json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            "a bare string",
            5,
            {"text": "no type"},
            {"type": 7},
            {"type": "text", "text": "real"},
        ]}],
    }))
    .unwrap();
    assert_eq!(req.messages[0].parts.len(), 1);
    match &req.messages[0].parts[0] {
        ir::Part::Text(t) => assert_eq!(t.text, "real"),
        other => panic!("{other:?}"),
    }
}

// -- decode: block kinds ---------------------------------------------------

#[test]
fn decode_image_sources() {
    let req = decode(json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "data": "QQ=="}},
            {"type": "image", "source": {"type": "base64", "data": "QQ==",
                                          "media_type": null}},
            {"type": "image", "source": {"type": "base64", "data": "QQ==",
                                          "media_type": "image/jpeg"}},
            {"type": "image", "source": {"type": "base64", "data": ""}},
            {"type": "image", "source": {"type": "url", "url": "https://x/y.png"}},
            {"type": "image", "source": {"type": "url", "url": ""}},
            {"type": "image", "source": {"type": "file", "file_id": "file-1"}},
            {"type": "image", "source": "junk"},
            {"type": "image", "source": {"type": "file", "file_id": 7}},
        ]}],
    }))
    .unwrap();
    let parts = &req.messages[0].parts;
    // Python keeps five: three base64 arms, the url arm and the file arm
    // (the empty-data / empty-url / junk-source / non-string-file_id arms
    // are dropped).
    assert_eq!(parts.len(), 5, "junk arms drop: {parts:?}");
    match &parts[0] {
        ir::Part::Image(i) => {
            assert_eq!(i.b64.as_deref(), Some("QQ=="));
            assert_eq!(i.mime, "image/png"); // missing mime default
        }
        other => panic!("{other:?}"),
    }
    match &parts[1] {
        // AUDIT #187: explicit null media_type falls back to the default.
        ir::Part::Image(i) => assert_eq!(i.mime, "image/png"),
        other => panic!("{other:?}"),
    }
    match &parts[2] {
        ir::Part::Image(i) => assert_eq!(i.mime, "image/jpeg"),
        other => panic!("{other:?}"),
    }
    match &parts[3] {
        ir::Part::Image(i) => assert_eq!(i.url.as_deref(), Some("https://x/y.png")),
        other => panic!("{other:?}"),
    }
    // The fifth arm is the Files-API reference (the dedicated request
    // below pins its cache_control).
    match &parts[4] {
        ir::Part::Image(i) => assert_eq!(i.file_id.as_deref(), Some("file-1")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_image_file_source() {
    let req = decode(json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "file", "file_id": "file-1"},
             "cache_control": {"type": "ephemeral"}}]},
        ],
    }))
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::Image(i) => {
            assert_eq!(i.file_id.as_deref(), Some("file-1"));
            assert_eq!(
                i.cache_control.as_ref().unwrap().get("type"),
                Some(&json!("ephemeral"))
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_document_sources_with_title_and_context_guards() {
    // AUDIT #184: junk title/context becomes absent, never forwarded.
    let req = decode(json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            {"type": "document",
             "source": {"type": "base64", "media_type": "application/pdf", "data": "QQ=="},
             "title": 5, "context": ["a", "b"]}]},
        ],
    }))
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::Document(d) => {
            assert!(d.name.is_none(), "junk title stored: {:?}", d.name);
            assert!(d.context.is_none(), "junk context stored: {:?}", d.context);
            assert_eq!(d.b64.as_deref(), Some("QQ=="));
        }
        other => panic!("{other:?}"),
    }

    // Real metadata survives, and the url arm is guarded too.
    let req = decode(json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            {"type": "document", "source": {"type": "url", "url": "https://x/doc.pdf"},
             "title": "Q3 report", "context": "internal only"}]},
        ],
    }))
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::Document(d) => {
            assert_eq!(d.name.as_deref(), Some("Q3 report"));
            assert_eq!(d.context.as_deref(), Some("internal only"));
            assert_eq!(d.url.as_deref(), Some("https://x/doc.pdf"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_document_file_source() {
    // AUDIT #607/round 213: a Files-API document reference decodes.
    let req = decode(json!({
            "model": "claude-x", "max_tokens": 10,
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "summarize"},
                {"type": "document",
                 "source": {"type": "file", "file_id": "file-abc"},
                 "title": "spec.pdf", "cache_control": {"type": "ephemeral"}}]}]}))
    .unwrap();
    let parts = &req.messages[0].parts;
    assert_eq!(parts.len(), 2);
    match &parts[1] {
        ir::Part::Document(d) => {
            assert_eq!(d.file_id.as_deref(), Some("file-abc"));
            assert_eq!(d.name.as_deref(), Some("spec.pdf"));
            assert!(d.context.is_none());
            assert_eq!(
                d.cache_control.as_ref().unwrap().get("type"),
                Some(&json!("ephemeral"))
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_document_file_source_without_an_id_is_dropped() {
    for source in [
        json!({"type": "file"}),
        json!({"type": "file", "file_id": null}),
        json!({"type": "file", "file_id": ""}),
        json!({"type": "file", "file_id": 7}),
    ] {
        let req = decode(json!({
                "model": "claude-x", "max_tokens": 10,
                "messages": [{"role": "user", "content": [
                    {"type": "document", "source": source},
                    {"type": "text", "text": "describe"}]}]}))
        .unwrap();
        let texts: Vec<&str> = req.messages[0]
            .parts
            .iter()
            .filter_map(|p| match p {
                ir::Part::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["describe"], "source: {source}");
    }
}

#[test]
fn decode_tool_use_missing_id_is_rejected() {
    // AUDIT #368.
    for id in [json!(null), json!(""), json!(5), json!(null)] {
        let err = decode(json!({
                "model": "m",
                "messages": [{"role": "assistant", "content": [
                    {"type": "tool_use", "id": id, "name": "f", "input": {}}]}]}))
        .is_err();
        assert!(err, "id {id:?} must be rejected");
    }
}

#[test]
fn decode_tool_use_guards_name_and_input() {
    let req = decode(json!({
            "model": "m",
            "messages": [{"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu_1", "name": null, "input": "raw string"}]}]}))
    .unwrap();
    match &req.messages[0].parts[0] {
        // AUDIT #186: explicit null name → "", not forwarded as null.
        ir::Part::ToolUse(t) => {
            assert_eq!(t.name, "");
            // A truthy non-dict input is junk: coerce to {}.
            assert!(t.args.is_empty());
            assert_eq!(t.block_type, ir::ToolUseBlockType::ToolUse);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_tool_use_keeps_cache_control() {
    let req = decode(json!({
            "model": "m",
            "messages": [{"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu_1", "name": "f", "input": {},
                 "cache_control": {"type": "ephemeral"}}]}]}))
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::ToolUse(t) => {
            assert_eq!(
                t.cache_control.as_ref().unwrap().get("type"),
                Some(&json!("ephemeral"))
            )
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_server_tool_use_id_guarded_but_type_kept() {
    // AUDIT #479: a non-str id normalizes to "" — never "None" on replay.
    for (btype, raw_id) in [("server_tool_use", json!(null)), ("mcp_tool_use", json!(5))] {
        let req = decode(json!({
                "model": "claude-x", "max_tokens": 16,
                "messages": [{"role": "assistant", "content": [
                    {"type": btype, "id": raw_id, "name": "web_search",
                     "input": {"query": "cats"}}]}]}))
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolUse(t) => {
                assert_eq!(t.id, "", "id {raw_id:?} reached the IR as {:?}", t.id);
                // The block type is what keeps the paired result paired on
                // replay, so the guard must not have cost the arm its
                // other invariants (AUDIT #156).
                assert_eq!(t.block_type.as_str(), btype);
                assert_eq!(t.builtin.as_deref(), Some("web_search"));
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn decode_string_server_tool_use_id_is_preserved() {
    let req = decode(json!({
            "model": "claude-x", "max_tokens": 16,
            "messages": [{"role": "assistant", "content": [
                {"type": "server_tool_use", "id": "srvtoolu_1",
                 "name": "web_search", "input": {"query": "cats"}}]}]}))
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::ToolUse(t) => assert_eq!(t.id, "srvtoolu_1"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_tool_result_block_type_replays() {
    // The server-tool result family keeps its spelling (AUDIT #156).
    let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "web_search_tool_result", "tool_use_id": "srv_1",
                 "content": [{"type": "text", "text": "found"}]}]}]}))
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::ToolResult(t) => {
            assert_eq!(t.block_type, "web_search_tool_result");
            assert_eq!(t.content, "found");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_tool_result_missing_tool_use_id_is_rejected() {
    // AUDIT #331.
    assert!(decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "content": "x"}]}]}))
    .is_err());
    assert!(decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "", "content": "x"}]}]}))
    .is_err());
}

#[test]
fn decode_tool_result_multimodal_content() {
    let req = decode(json!({
    "model": "m",
    "messages": [{"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "tu_1", "is_error": "yes",
         "content": [
            {"type": "text", "text": "Found 1 tool."},
            {"type": "image", "source": {"type": "base64", "data": "QQ=="}},
            {"type": "tool_reference", "tool_name": "mcp__x"},
            "junk",
         ]}]}]}))
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::ToolResult(t) => {
            assert_eq!(t.content, "Found 1 tool.");
            assert!(t.is_error, "truthy is_error string must read as true");
            assert_eq!(t.images.len(), 1);
            assert_eq!(t.images[0].b64.as_deref(), Some("QQ=="));
            assert_eq!(t.extra_blocks.len(), 1);
            assert_eq!(t.extra_blocks[0]["tool_name"], "mcp__x");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_tool_result_blocks_only_content_flattens_to_json() {
    // A result whose only payload IS the blocks flattens to "" for
    // block-less dialects, and the blocks ride extra_blocks verbatim.
    let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu_1",
                 "content": [{"type": "tool_reference", "tool_name": "x"}]}]}]}))
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::ToolResult(t) => {
            // Python: `others` keeps the block (only image/input_image are
            // excluded) and stands in as the fallback text for dialects
            // with no block form, rendered with stdlib `json.dumps`.
            assert_eq!(
                t.content,
                r#"[{"type": "tool_reference", "tool_name": "x"}]"#
            );
            assert_eq!(t.extra_blocks.len(), 1);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_tool_result_content_shapes() {
    // str content, null content, scalar content.
    let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "a", "content": "plain"},
                {"type": "tool_result", "tool_use_id": "b", "content": null},
                {"type": "tool_result", "tool_use_id": "c", "content": 5}]}]}))
    .unwrap();
    let contents: Vec<&str> = req.messages[0]
        .parts
        .iter()
        .filter_map(|p| match p {
            ir::Part::ToolResult(t) => Some(t.content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(contents, vec!["plain", "", "5"]);
}

#[test]
fn decode_thinking_and_redacted_blocks() {
    let req = decode(json!({
            "model": "m",
            "messages": [{"role": "assistant", "content": [
                {"type": "thinking", "thinking": "plan", "signature": "sig1"},
                {"type": "thinking", "thinking": null, "signature": 7},
                {"type": "redacted_thinking", "data": "BLOB"}]}]}))
    .unwrap();
    let parts = &req.messages[0].parts;
    match &parts[0] {
        ir::Part::Thinking(t) => {
            assert_eq!(t.text, "plan");
            assert_eq!(t.signature.as_deref(), Some("sig1"));
            assert_eq!(t.block_type, ir::ThinkingBlockType::Thinking);
        }
        other => panic!("{other:?}"),
    }
    match &parts[1] {
        // A null thinking value is coerced once (AUDIT #103's guard).
        ir::Part::Thinking(t) => {
            assert_eq!(t.text, "");
            assert!(t.signature.is_none());
        }
        other => panic!("{other:?}"),
    }
    match &parts[2] {
        ir::Part::Thinking(t) => {
            assert_eq!(t.block_type, ir::ThinkingBlockType::RedactedThinking);
            assert_eq!(t.data.as_deref(), Some("BLOB"));
            assert_eq!(t.text, "");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_unknown_blocks_render_as_text() {
    // search_result / tool_reference carry meaning the model needs.
    let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_reference", "tool_name": "mcp__jira__create_issue"},
                {"type": "search_result", "url": "https://x", "title": "t"}]}]}))
    .unwrap();
    let texts: Vec<String> = req.messages[0]
        .parts
        .iter()
        .filter_map(|p| match p {
            ir::Part::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts.len(), 2);
    // Python renders `{k: v for k, v in b.items() if k != "type"}` — the
    // block type itself is deliberately absent from the text.
    assert!(texts[0].contains("mcp__jira__create_issue"), "{texts:?}");
    assert!(!texts[0].contains("tool_reference"), "{texts:?}");
    assert!(texts[1].contains("https://x"), "{texts:?}");
}

// -- decode: tools ----------------------------------------------------------

#[test]
fn decode_function_tools_with_type_omitted_and_junk_schema() {
    let req = decode(json!({
    "model": "m",
    "messages": [],
    "tools": [
        {"name": "f1", "description": "d", "input_schema": {"type": "object"}},
        {"type": "custom", "name": "f2", "input_schema": "oops", "strict": true},
        {"type": "function", "name": null, "input_examples": [{"a": 1}]},
        {"type": ["list"]},
        "junk",
    ]}))
    .unwrap();
    assert_eq!(req.tools.len(), 3);
    assert_eq!(req.tools[0].name, "f1");
    // A non-dict schema is coerced to {"type": "object"}.
    assert_eq!(
        req.tools[1].parameters_json_schema.get("type"),
        Some(&json!("object"))
    );
    assert_eq!(req.tools[1].strict, Some(true));
    // AUDIT #186: explicit null name → "".
    assert_eq!(req.tools[2].name, "");
    assert_eq!(
        req.tools[2].input_examples.as_ref().map(|v| v.len()),
        Some(1)
    );
}

#[test]
fn decode_builtin_server_tools() {
    let req = decode(json!({
    "model": "m",
    "messages": [],
    "tools": [
        {"type": "web_search_20250305", "name": "web_search",
         "max_uses": 3, "allowed_domains": ["a.com"],
         "unknown_key": "dropped"},
        {"type": "tool_search_tool_regex_20251119", "name": "ts"},
        {"type": "web_search_20999999"},   // future versioned family
    ]}))
    .unwrap();
    assert_eq!(req.tools.len(), 3);
    assert_eq!(req.tools[0].builtin.as_deref(), Some("web_search"));
    assert_eq!(req.tools[0].name, "web_search");
    let cfg = req.tools[0].builtin_config.as_ref().unwrap();
    assert_eq!(cfg.get("max_uses"), Some(&json!(3)));
    assert!(cfg.contains_key("allowed_domains"));
    assert!(!cfg.contains_key("unknown_key"), "config subset only");
    assert_eq!(req.tools[1].builtin.as_deref(), Some("tool_search_regex"));
    assert_eq!(req.tools[2].builtin.as_deref(), Some("web_search"));
    // Never emitted as a function tool.
    assert_eq!(
        req.tools[0].parameters_json_schema.get("type"),
        Some(&json!("object"))
    );
}

#[test]
fn decode_unknown_server_tool_round_trips_on_its_own_surface() {
    // Round 178/179 (AUDIT #531): an unknown builtin keeps its raw wire
    // type + the surface that declared it.
    let req = decode(json!({
            "model": "m",
            "messages": [],
            "tools": [{"type": "code_execution_20250522"}]}))
    .unwrap();
    let t = &req.tools[0];
    assert_eq!(t.builtin.as_deref(), Some("code_execution_20250522"));
    assert_eq!(t.name, "code_execution_20250522");
    let cfg = t.builtin_config.as_ref().unwrap();
    assert_eq!(
        cfg.get(bt::WIRE_TYPE_KEY),
        Some(&json!("code_execution_20250522"))
    );
    assert_eq!(cfg.get(bt::WIRE_SURFACE_KEY), Some(&json!("anthropic")));
    assert_eq!(
        bt::passthrough_wire_type("anthropic", t.builtin_config.as_ref()),
        Some("code_execution_20250522".to_string())
    );
    assert_eq!(
        bt::passthrough_wire_type("gemini", t.builtin_config.as_ref()),
        None
    );
}

#[test]
fn decode_tool_choice_shapes() {
    let req = decode(json!({
            "model": "m", "messages": [],
            "tool_choice": {"type": "any", "disable_parallel_tool_use": true}}))
    .unwrap();
    assert_eq!(req.tool_choice, Some(ir::ToolChoice::Required));
    assert_eq!(req.gen_params.disable_parallel_tool_use, Some(true));

    let req = decode(json!({
            "model": "m", "messages": [],
            "tool_choice": {"type": "tool", "name": "get_weather"}}))
    .unwrap();
    assert_eq!(
        req.tool_choice,
        Some(ir::ToolChoice::Named("get_weather".into()))
    );

    let req = decode(json!({
            "model": "m", "messages": [], "tool_choice": {"type": "auto"}}))
    .unwrap();
    assert_eq!(req.tool_choice, Some(ir::ToolChoice::Auto));

    let req = decode(json!({
            "model": "m", "messages": [], "tool_choice": {"type": "none"}}))
    .unwrap();
    assert_eq!(req.tool_choice, Some(ir::ToolChoice::None));

    // AUDIT #186: `"name": null` → "", not forwarded as null.
    let req = decode(json!({
            "model": "m", "messages": [],
            "tool_choice": {"type": "tool", "name": null}}))
    .unwrap();
    assert_eq!(req.tool_choice, Some(ir::ToolChoice::Named("".into())));

    // A typed-wrong disable_parallel_tool_use is dropped, not forwarded.
    let req = decode(json!({
            "model": "m", "messages": [],
            "tool_choice": {"type": "auto", "disable_parallel_tool_use": "yes"}}))
    .unwrap();
    assert_eq!(req.gen_params.disable_parallel_tool_use, None);

    // Junk / absent tool_choice.
    for tc in [json!("auto"), json!(true), json!(null), json!({})] {
        let req = decode(json!({"model": "m", "messages": [], "tool_choice": tc})).unwrap();
        assert!(req.tool_choice.is_none(), "tc {tc:?}");
    }
}

// -- decode: thinking / effort / sampling -----------------------------------

#[test]
fn decode_thinking_config() {
    let req = decode(json!({
            "model": "m", "messages": [],
            "thinking": {"type": "enabled", "budget_tokens": 2048}}))
    .unwrap();
    assert_eq!(req.gen_params.thinking_type.as_deref(), Some("enabled"));
    assert_eq!(req.gen_params.thinking_budget, Some(2048));

    // Numeric strings and whole floats coerce; junk drops the mode.
    let req = decode(json!({
            "model": "m", "messages": [],
            "thinking": {"type": "enabled", "budget_tokens": "1024"}}))
    .unwrap();
    assert_eq!(req.gen_params.thinking_budget, Some(1024));

    let req = decode(json!({
            "model": "m", "messages": [],
            "thinking": {"type": "enabled", "budget_tokens": 2048.0}}))
    .unwrap();
    assert_eq!(req.gen_params.thinking_budget, Some(2048));

    let req = decode(json!({
            "model": "m", "messages": [],
            "thinking": {"type": "enabled", "budget_tokens": "abc"}}))
    .unwrap();
    assert_eq!(req.gen_params.thinking_type, None);
    assert_eq!(req.gen_params.thinking_budget, None);

    // disabled maps to reasoning_effort="none" so OpenAI upstreams turn
    // reasoning off; adaptive is model-driven.
    let req = decode(json!({
            "model": "m", "messages": [], "thinking": {"type": "disabled"}}))
    .unwrap();
    assert_eq!(req.gen_params.thinking_type.as_deref(), Some("disabled"));
    assert_eq!(req.gen_params.reasoning_effort.as_deref(), Some("none"));

    let req = decode(json!({
            "model": "m", "messages": [], "thinking": {"type": "adaptive"}}))
    .unwrap();
    assert_eq!(req.gen_params.thinking_type.as_deref(), Some("adaptive"));
    assert_eq!(req.gen_params.reasoning_effort, None);

    // Malformed thinking is ignored.
    let req = decode(json!({"model": "m", "messages": [], "thinking": "on"})).unwrap();
    assert_eq!(req.gen_params.thinking_type, None);
}

#[test]
fn decode_output_config_effort_and_format() {
    // AUDIT #156: output_config.effort must not be discarded.
    let req = decode(json!({
            "model": "m", "messages": [],
            "output_config": {"effort": "high"}}))
    .unwrap();
    assert_eq!(req.gen_params.effort.as_deref(), Some("high"));
    // Junk effort is dropped.
    let req = decode(json!({
            "model": "m", "messages": [],
            "output_config": {"effort": 5, "format": {"type": "text"}}}))
    .unwrap();
    assert_eq!(req.gen_params.effort, None);

    // output_config.format json_schema (AUDIT #359 coercion).
    let req = decode(json!({
            "model": "m", "messages": [],
            "output_config": {"format": {"type": "json_schema", "name": "out",
                                          "schema": {"type": "object"},
                                          "strict": true}}}))
    .unwrap();
    match &req.gen_params.response_format {
        Some(ir::ResponseFormat::JsonSchema {
            json_schema,
            name,
            strict,
        }) => {
            assert_eq!(json_schema.get("type"), Some(&json!("object")));
            assert_eq!(name.as_deref(), Some("out"));
            assert_eq!(*strict, Some(true));
        }
        other => panic!("{other:?}"),
    }
    // A junk schema is coerced to the always-legal empty object.
    let req = decode(json!({
            "model": "m", "messages": [],
            "output_config": {"format": {"type": "json_schema", "schema": "oops"}}}))
    .unwrap();
    match &req.gen_params.response_format {
        Some(ir::ResponseFormat::JsonSchema { json_schema, .. }) => {
            assert_eq!(json_schema.get("type"), Some(&json!("object")))
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_max_tokens_and_stop_sequences() {
    // AUDIT #325: this ladder accepts digit strings, deliberately.
    let req = decode(json!({"model": "m", "messages": [], "max_tokens": "77"})).unwrap();
    assert_eq!(req.gen_params.max_tokens, Some(77));
    let req = decode(json!({"model": "m", "messages": [], "max_tokens": 1024})).unwrap();
    assert_eq!(req.gen_params.max_tokens, Some(1024));
    let req = decode(json!({"model": "m", "messages": [], "max_tokens": true})).unwrap();
    assert_eq!(req.gen_params.max_tokens, None);
    let req = decode(json!({"model": "m", "messages": [], "max_tokens": 7.5})).unwrap();
    assert_eq!(req.gen_params.max_tokens, None);

    // A bare stop string is ONE sequence; non-string list items drop.
    let req = decode(json!({
            "model": "m", "messages": [], "stop_sequences": "END"}))
    .unwrap();
    assert_eq!(req.gen_params.stop, vec!["END"]);
    let req = decode(json!({
            "model": "m", "messages": [], "stop_sequences": ["a", 1, "b"]}))
    .unwrap();
    assert_eq!(req.gen_params.stop, vec!["a", "b"]);
    let req = decode(json!({"model": "m", "messages": [], "stop_sequences": 5})).unwrap();
    assert!(req.gen_params.stop.is_empty());

    // Sampling params: coerce_float / coerce_int (AUDIT #83/#187).
    let req = decode(json!({
            "model": "m", "messages": [],
            "temperature": 0.5, "top_p": 1, "top_k": 40, "stream": 1}))
    .unwrap();
    assert_eq!(req.gen_params.temperature, Some(0.5));
    assert_eq!(req.gen_params.top_p, Some(1.0));
    assert_eq!(req.gen_params.top_k, Some(40));
    assert!(req.stream, "wire_bool: 1 streams");
    let req = decode(json!({
            "model": "m", "messages": [], "top_k": true, "stream": "true"}))
    .unwrap();
    assert_eq!(req.gen_params.top_k, None, "bool top_k must be rejected");
    assert!(
        !req.stream,
        "a string is a client bug, not a request to stream"
    );
}

#[test]
fn decode_extras_passthrough_and_unmodelled_drop() {
    let req = decode(json!({
            "model": "m", "messages": [],
            "mcp_servers": [{"type": "url", "url": "https://mcp", "name": "n"}],
            "service_tier": "standard",
            "metadata": {"user_id": "u"},
            "totally_unknown": 1}))
    .unwrap();
    assert!(req.extras.contains_key("mcp_servers"));
    assert_eq!(req.extras.get("service_tier"), Some(&json!("standard")));
    assert!(req.extras.contains_key("metadata"));
    // Unmodelled keys are dropped by the allowlist (and logged once).
    assert!(!req.extras.contains_key("totally_unknown"));
    assert_eq!(req.extras.len(), 3);
}

// -- encoder: basics ---------------------------------------------------------

#[test]
fn stream_text_sequence_is_well_formed() {
    // test_codecs.py::test_anthropic_stream_encoder_sequence
    let mut enc = AnthropicStreamEncoder::new("claude-x", "abc123");
    let mut raw = Vec::new();
    for d in [
        start(),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "Hel".into() }),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "lo".into() }),
        open(0, "tu_9", "f"),
        dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
            index: 0,
            args_fragment: "{\"a\":".into(),
        }),
        dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
            index: 0,
            args_fragment: "1}".into(),
        }),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
        dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            prompt: 10,
            output: 5,
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::ToolCall),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ] {
        if let Some(chunk) = enc.feed(&d) {
            raw.extend(chunk);
        }
    }
    raw.extend(enc.final_frame());
    let blob = String::from_utf8(raw.clone()).unwrap();
    assert!(blob.contains("message_start"));
    assert!(blob.contains("text_delta") && blob.contains("\"Hel\""));
    assert!(blob.contains("tool_use") && blob.contains("tu_9"));
    assert!(blob.contains("input_json_delta"));
    assert!(blob.contains("message_delta") && blob.contains("\"tool_use\""));
    // blocks: text(1) + tool_use(1); each start = one content_block_start
    assert_eq!(blob.matches("event: content_block_start").count(), 2);
    assert_eq!(blob.matches("event: content_block_stop").count(), 2);
}

#[test]
fn message_start_carries_prompt_usage() {
    // AUDIT #156 + round 154.
    let mut enc = AnthropicStreamEncoder::new("claude", "R");
    let raw = enc
        .feed(&dl::IRStreamDelta::StreamStart(dl::StreamStart {
            model: "claude".into(),
            prompt: 11,
            cached: 7,
            cache_creation: 3,
            ..Default::default()
        }))
        .unwrap();
    let (ev, data) = &events(&raw)[0];
    assert_eq!(ev, "message_start");
    let u = &data["message"]["usage"];
    assert_eq!(
        (
            u["input_tokens"].clone(),
            u["cache_read_input_tokens"].clone(),
            u["cache_creation_input_tokens"].clone(),
        ),
        (json!(11), json!(7), json!(3))
    );
    assert_eq!(data["message"]["id"], "msg_R");
    assert_eq!(data["message"]["stop_reason"], Value::Null);
}

#[test]
fn message_start_does_not_rebase_an_unknown_convention() {
    // Round 213: cached_in_prompt None → verbatim.
    let mut enc = AnthropicStreamEncoder::new("m", "r");
    let raw = enc
        .feed(&dl::IRStreamDelta::StreamStart(dl::StreamStart {
            model: "m".into(),
            prompt: 120,
            cached: 100,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(
        events(&raw)[0].1["message"]["usage"]["input_tokens"],
        json!(120)
    );
}

#[test]
fn message_start_rebases_once_the_convention_is_known() {
    // A UsageFinal records the convention; a LATER StreamStart (a
    // resumed/replayed attempt) re-bases.
    let mut enc = AnthropicStreamEncoder::new("m", "r");
    assert_eq!(
        enc.feed(&dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            cached_in_prompt: Some(true),
            ..Default::default()
        })),
        None
    );
    let raw = enc
        .feed(&dl::IRStreamDelta::StreamStart(dl::StreamStart {
            model: "m".into(),
            prompt: 120,
            cached: 100,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(
        events(&raw)[0].1["message"]["usage"]["input_tokens"],
        json!(20)
    );
}

#[test]
fn text_stream_is_one_block_with_deltas_inline() {
    // Round 127 control: OPEN 0 text, DELTA 0 text_delta, CLOSE 0.
    let frames = run_stream(&[
        start(),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
        dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            output: 2,
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    assert_eq!(
        block_trace(&frames),
        vec!["OPEN 0 text", "DELTA 0 text_delta", "CLOSE 0"]
    );
}

// -- encoder: tool blocks + deferral ------------------------------------------

#[test]
fn single_tool_flushes_deferred_text_after_the_tool_closes() {
    // Round 127 control (byte-for-byte trace).
    let frames = run_stream(&[
        start(),
        open(0, "toolu_a", "Grep"),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "MID".into() }),
        dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            output: 9,
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::ToolCall),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    assert_eq!(
        block_trace(&frames),
        vec![
            "OPEN 0 tool_use",
            "CLOSE 0",
            "OPEN 1 text",
            "DELTA 1 text_delta",
            "CLOSE 1"
        ]
    );
}

#[test]
fn parallel_tools_close_in_batch_without_wrapping_text() {
    // Round 127 control: siblings close together at final_frame.
    let frames = run_stream(&[
        start(),
        open(0, "toolu_a", "Grep"),
        open(1, "toolu_b", "Read"),
        dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            output: 9,
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::ToolCall),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    assert_eq!(
        block_trace(&frames),
        vec!["OPEN 0 tool_use", "OPEN 1 tool_use", "CLOSE 1", "CLOSE 0"]
    );
}

#[test]
fn tool_close_does_not_flush_while_a_sibling_tool_block_is_open() {
    // Round 200: `_open_block` tracks only the most recent block; the
    // guard must consult the open SET.
    let mut enc = AnthropicStreamEncoder::new("test-model", "req_1");
    let mut raw = Vec::new();
    for d in [
        start(),
        open(0, "toolu_a", "Grep"),
        open(1, "toolu_b", "Read"),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "MID".into() }),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 1 }),
    ] {
        if let Some(chunk) = enc.feed(&d) {
            raw.extend(chunk);
        }
    }
    let body = String::from_utf8(raw).unwrap().replace(' ', "");
    assert!(
        !body.contains("\"type\":\"text\""),
        "deferred text flushed while a parallel sibling tool block was still open"
    );
    // And round 156's exact state: still in tool mode on the sibling.
    assert_eq!(enc.open_block, Some("tool"));
    assert_eq!(enc.open_tool, Some(0));

    // Feed output only: the terminal `final_frame` legitimately drains the
    // buffer once the stream ENDS, so it is not part of this check (the
    // Python round-200 test collects `feed` alone).
    let mut enc2 = AnthropicStreamEncoder::new("m", "r");
    let mut raw2 = Vec::new();
    for d in [
        start(),
        open(0, "a", "alpha"),
        open(1, "b", "beta"),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 1 }),
        dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "after current close".into(),
        }),
    ] {
        if let Some(chunk) = enc2.feed(&d) {
            raw2.extend(chunk);
        }
    }
    let frames = events(&raw2);
    assert_eq!(enc2.open_block, Some("tool"));
    assert_eq!(enc2.open_tool, Some(0));
    let text_deltas: Vec<&Value> = frames
        .iter()
        .filter(|(e, d)| e == "content_block_delta" && d["delta"]["type"] == "text_delta")
        .map(|(_, d)| d)
        .collect();
    assert!(
        text_deltas.is_empty(),
        "text emitted before the last sibling closed"
    );
}

#[test]
fn deferred_text_survives_the_reordering() {
    // Round 127: the buffered text must not be dropped.
    let frames = run_stream(&[
        start(),
        open(0, "toolu_a", "Grep"),
        open(1, "toolu_b", "Read"),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "MID".into() }),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 1 }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::ToolCall),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    let payload = serde_json::to_string(&frames).unwrap();
    assert!(payload.contains("MID"), "buffered text lost: {payload}");
}

#[test]
fn repeat_open_supersedes_the_still_open_block() {
    // Round 176 (encoder half): the superseded block must close.
    let frames = run_stream(&[
        start(),
        open(0, "call_1", "f"),
        dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
            index: 0,
            args_fragment: "{\"a\":".into(),
        }),
        open(0, "call_2", "f"),
        dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
            index: 0,
            args_fragment: "1}".into(),
        }),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    let trace = block_trace(&frames);
    assert_eq!(
        trace,
        vec![
            "OPEN 0 tool_use",
            "DELTA 0 input_json_delta",
            "CLOSE 0",
            "OPEN 1 tool_use",
            "DELTA 1 input_json_delta",
            "CLOSE 1"
        ]
    );
}

#[test]
fn args_fragment_for_an_unknown_index_is_dropped() {
    // Never stamp input_json_delta onto a text/thinking block.
    let frames = run_stream(&[
        start(),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
        dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
            index: 7,
            args_fragment: "{\"x\":".into(),
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    let trace = block_trace(&frames);
    assert_eq!(trace, vec!["OPEN 0 text", "DELTA 0 text_delta", "CLOSE 0"]);
    assert!(frames
        .iter()
        .all(|(_, d)| d["delta"]["type"] != "input_json_delta"));
}

#[test]
fn deferred_buffer_cap_evicts_the_oldest() {
    let mut enc = AnthropicStreamEncoder::new("m", "r");
    enc.feed(&start()).unwrap();
    enc.feed(&open(0, "t", "f")).unwrap();
    let big = "x".repeat(MAX_DEFERRED_CHARS + 100);
    // Deferred behind the open tool block: feed yields nothing.
    assert!(enc
        .feed(&dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: big.clone()
        }))
        .is_none());
    // A single delta larger than the cap is trimmed to the cap.
    assert!(enc.deferred_chars <= MAX_DEFERRED_CHARS);
    assert_eq!(enc.deferred.len(), 1);
    // The kept tail is the newest part.
    let kept = &enc.deferred[0].text;
    assert_eq!(kept.len(), MAX_DEFERRED_CHARS);
    assert!(kept.ends_with('x'));

    // Many small deltas: the oldest is evicted, the newest survives.
    let mut enc2 = AnthropicStreamEncoder::new("m", "r");
    enc2.feed(&start()).unwrap();
    enc2.feed(&open(0, "t", "f")).unwrap();
    for i in 0..200 {
        let d = dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "y".repeat(2048),
        });
        let _ = i;
        assert!(enc2.feed(&d).is_none());
    }
    assert!(
        enc2.deferred_chars <= MAX_DEFERRED_CHARS,
        "{}",
        enc2.deferred_chars
    );
    // An empty text+no-sig entry is dropped outright.
    let mut enc3 = AnthropicStreamEncoder::new("m", "r");
    enc3.feed(&start()).unwrap();
    enc3.feed(&open(0, "t", "f")).unwrap();
    assert!(enc3
        .feed(&dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "".into()
        }))
        .is_none());
    assert!(enc3.deferred.is_empty());
    // A signature-only entry survives (it ends a buffered thinking run).
    assert!(enc3
        .feed(&dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            signature: Some("s".into()),
            ..Default::default()
        }))
        .is_none());
    assert_eq!(enc3.deferred.len(), 1);
}

// -- encoder: thinking + signatures --------------------------------------------

#[test]
fn thinking_deltas_with_signature_end_the_block() {
    // Round 213: two signed blocks stay two blocks.
    let frames = run_stream(&[
        start(),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "th".into(),
            ..Default::default()
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            signature: Some("SIG1".into()),
            ..Default::default()
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "th2".into(),
            ..Default::default()
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            signature: Some("SIG2".into()),
            ..Default::default()
        }),
        dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "answer".into(),
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    assert_eq!(
        block_trace(&frames),
        vec![
            "OPEN 0 thinking",
            "DELTA 0 thinking_delta",
            "DELTA 0 signature_delta",
            "CLOSE 0",
            "OPEN 1 thinking",
            "DELTA 1 thinking_delta",
            "DELTA 1 signature_delta",
            "CLOSE 1",
            "OPEN 2 text",
            "DELTA 2 text_delta",
            "CLOSE 2",
        ]
    );
    // The client's view: each block carries its own signature.
    let sig = |frames: &[(String, Value)], idx: i64| {
        frames
            .iter()
            .filter(|(e, d)| {
                e == "content_block_delta"
                    && d["delta"]["type"] == "signature_delta"
                    && d["index"] == json!(idx)
            })
            .map(|(_, d)| d["delta"]["signature"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(sig(&frames, 0), vec!["SIG1"]);
    assert_eq!(sig(&frames, 1), vec!["SIG2"]);
}

#[test]
fn a_signature_continuing_a_block_does_not_split_it() {
    // Round 213 control: text that merely continues a block (no signature
    // seen yet) still coalesces.
    let frames = run_stream(&[
        start(),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "al".into(),
            ..Default::default()
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "pha".into(),
            ..Default::default()
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            signature: Some("S".into()),
            ..Default::default()
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "beta".into(),
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish::default()),
        dl::IRStreamDelta::StreamEnd,
    ]);
    assert_eq!(
        block_trace(&frames),
        vec![
            "OPEN 0 thinking",
            "DELTA 0 thinking_delta",
            "DELTA 0 thinking_delta",
            "DELTA 0 signature_delta",
            "CLOSE 0",
            "OPEN 1 thinking",
            "DELTA 1 thinking_delta",
            "CLOSE 1",
        ]
    );
}

#[test]
fn pending_sig_is_flushed_at_final_frame() {
    // Round 24: a late signature must not be dropped.
    let frames = run_stream(&[
        start(),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "thinking hard".into(),
            ..Default::default()
        }),
        dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "answer".into(),
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            signature: Some("sig-abc".into()),
            ..Default::default()
        }),
        dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            prompt: 3,
            output: 4,
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    let sigs: Vec<(i64, String)> = frames
        .iter()
        .filter(|(e, d)| e == "content_block_delta" && d["delta"]["type"] == "signature_delta")
        .map(|(_, d)| {
            (
                d["index"].as_i64().unwrap(),
                d["delta"]["signature"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert!(
        sigs.iter().any(|(_, s)| s == "sig-abc"),
        "late signature must be flushed at final_frame, not dropped: {sigs:?}"
    );
}

#[test]
fn pending_sig_is_not_adopted_by_a_later_block() {
    // Round 24: the signature for block N flushes to block N, not N+1.
    let frames = run_stream(&[
        start(),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "first".into(),
            ..Default::default()
        }),
        dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "text".into(),
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            signature: Some("sig-old".into()),
            ..Default::default()
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "second".into(),
            ..Default::default()
        }),
        dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "more".into(),
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    let sigs: Vec<(i64, String)> = frames
        .iter()
        .filter(|(e, d)| e == "content_block_delta" && d["delta"]["type"] == "signature_delta")
        .map(|(_, d)| {
            (
                d["index"].as_i64().unwrap(),
                d["delta"]["signature"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert!(
        sigs.iter().any(|(i, s)| *i == 0 && s == "sig-old"),
        "sig-old must attach to the FIRST thinking block: {sigs:?}"
    );
}

#[test]
fn deferred_then_live_thinking_keep_their_own_signatures() {
    // Round 213: thinking buffered behind a tool call, then a second
    // signed block once the tool has closed.
    let frames = run_stream(&[
        start(),
        open(0, "a", "f"),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "th".into(),
            ..Default::default()
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            signature: Some("SIG1".into()),
            ..Default::default()
        }),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "th2".into(),
            ..Default::default()
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            signature: Some("SIG2".into()),
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    // Rebuild the client's view: {index: [kind, text, signature]}.
    let mut blocks: BTreeMap<i64, (String, String, Option<String>)> = BTreeMap::new();
    for (_, f) in &frames {
        match f["type"].as_str().unwrap_or("") {
            "content_block_start" => {
                let cb = &f["content_block"];
                blocks.insert(
                    f["index"].as_i64().unwrap(),
                    (
                        cb["type"].as_str().unwrap().to_string(),
                        cb.get("thinking")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        None,
                    ),
                );
            }
            "content_block_delta" => {
                let d = &f["delta"];
                match d["type"].as_str().unwrap_or("") {
                    "thinking_delta" => {
                        blocks
                            .get_mut(&f["index"].as_i64().unwrap())
                            .unwrap()
                            .1
                            .push_str(d["thinking"].as_str().unwrap_or(""));
                    }
                    "text_delta" => {
                        blocks
                            .get_mut(&f["index"].as_i64().unwrap())
                            .unwrap()
                            .1
                            .push_str(d["text"].as_str().unwrap_or(""));
                    }
                    "input_json_delta" => {
                        blocks
                            .get_mut(&f["index"].as_i64().unwrap())
                            .unwrap()
                            .1
                            .push_str(d["partial_json"].as_str().unwrap_or(""));
                    }
                    "signature_delta" => {
                        let slot = blocks.get_mut(&f["index"].as_i64().unwrap()).unwrap();
                        assert!(slot.2.is_none(), "two signatures on one block");
                        slot.2 = Some(d["signature"].as_str().unwrap().to_string());
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    assert_eq!(blocks[&0].0, "tool_use");
    assert_eq!(
        (blocks[&1].1.as_str(), blocks[&1].2.as_deref()),
        ("th", Some("SIG1"))
    );
    assert_eq!(
        (blocks[&2].1.as_str(), blocks[&2].2.as_deref()),
        ("th2", Some("SIG2"))
    );
}

// -- encoder: redacted thinking --------------------------------------------------

#[test]
fn redacted_thinking_is_emitted_verbatim_as_its_own_block() {
    let frames = run_stream(&[
        start(),
        dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "prose".into(),
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            block_type: Some("redacted_thinking".into()),
            data: Some("BLOB".into()),
            ..Default::default()
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    assert_eq!(
        block_trace(&frames),
        vec![
            "OPEN 0 text",
            "DELTA 0 text_delta",
            "CLOSE 0",
            "OPEN 1 redacted_thinking",
            "CLOSE 1"
        ]
    );
    let start_frame = frames.iter().find(|(e, _)| {
        e == "content_block_start" && {
            // the redacted one (index 1)
            true
        }
    });
    let _ = start_frame;
    let redacted = frames
        .iter()
        .find(|(e, d)| {
            e == "content_block_start" && d["content_block"]["type"] == "redacted_thinking"
        })
        .unwrap();
    assert_eq!(redacted.1["content_block"]["data"], "BLOB");
}

#[test]
fn redacted_thinking_does_not_close_an_open_tool_block() {
    // Round 213: the tool's later argument fragments must still land on
    // the tool block.
    let frames = run_stream(&[
        start(),
        open(0, "toolu_1", "get_weather"),
        dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
            index: 0,
            args_fragment: "{\"a\"".into(),
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            block_type: Some("redacted_thinking".into()),
            data: Some("BLOB".into()),
            ..Default::default()
        }),
        dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
            index: 0,
            args_fragment: ":1}".into(),
        }),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
        dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            prompt: 1,
            output: 2,
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::ToolCall),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    let opened: Vec<i64> = frames
        .iter()
        .filter(|(e, _)| e == "content_block_start")
        .map(|(_, d)| d["index"].as_i64().unwrap())
        .collect();
    let stopped: Vec<i64> = frames
        .iter()
        .filter(|(e, _)| e == "content_block_stop")
        .map(|(_, d)| d["index"].as_i64().unwrap())
        .collect();
    assert_eq!(opened, stopped, "every start has a matching stop, in order");
    let trace = block_trace(&frames);
    // Args land on the tool block (index 0), before and after the blob.
    assert_eq!(
        trace,
        vec![
            "OPEN 0 tool_use",
            "DELTA 0 input_json_delta",
            "DELTA 0 input_json_delta",
            "CLOSE 0",
            "OPEN 1 redacted_thinking",
            "CLOSE 1",
        ]
    );
    let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
    assert_eq!(md.1["delta"]["stop_reason"], "tool_use");
}

#[test]
fn redacted_thinking_inside_the_tool_group_precedes_the_deferred_text() {
    // Round 213: arrival order is preserved.
    let frames = run_stream(&[
        start(),
        open(0, "t", "f"),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            block_type: Some("redacted_thinking".into()),
            data: Some("BLOB".into()),
            ..Default::default()
        }),
        dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "prose".into(),
        }),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    assert_eq!(
        block_trace(&frames),
        vec![
            "OPEN 0 tool_use",
            "CLOSE 0",
            "OPEN 1 redacted_thinking",
            "CLOSE 1",
            "OPEN 2 text",
            "DELTA 2 text_delta",
            "CLOSE 2",
        ]
    );
}

// -- encoder: server tools ---------------------------------------------------

#[test]
fn server_tool_call_and_result_are_emitted_as_a_pair() {
    let mut enc = AnthropicStreamEncoder::new("claude-x", "r1");
    enc.feed(&start()).unwrap();
    // The call is buffered, not emitted.
    assert_eq!(
        enc.feed(&builtin_open(0, "srvtoolu_1", "web_search")),
        None,
        "a hosted call is buffered until its result arrives"
    );
    assert_eq!(
        enc.feed(&dl::IRStreamDelta::ToolCallArgsDelta(
            dl::ToolCallArgsDelta {
                index: 0,
                args_fragment: "{\"query\":".into(),
            }
        )),
        None
    );
    assert_eq!(
        enc.feed(&dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
            index: 0
        })),
        None,
        "the buffered call survives its Close"
    );
    let out = enc
        .feed(&dl::IRStreamDelta::ServerToolResultDelta(
            dl::ServerToolResultDelta {
                index: 1,
                block: map(json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": "srvtoolu_1",
                    "content": [{"type": "web_search_result", "url": "https://x"}]
                })),
                builtin: Some("web_search".into()),
            },
        ))
        .unwrap();
    let blob = String::from_utf8(out.clone()).unwrap();
    // The call: server_tool_use + its raw args; then the result block.
    assert!(
        blob.contains("\"type\":\"server_tool_use\"")
            || blob.contains("\"type\": \"server_tool_use\"")
    );
    assert!(blob.contains("srvtoolu_1"));
    assert!(blob.contains("web_search_tool_result"));
    // The buffered args ride as the block's single input_json_delta.
    let evs = events(&out);
    let arg_deltas: Vec<&Value> = evs
        .iter()
        .filter(|(e, d)| e == "content_block_delta" && d["delta"]["type"] == "input_json_delta")
        .map(|(_, d)| d)
        .collect();
    assert_eq!(arg_deltas.len(), 1, "args concatenated once: {blob}");
    assert_eq!(arg_deltas[0]["delta"]["partial_json"], "{\"query\":");
    // Both blocks are complete (start + stop). Count the DATA type only:
    // every frame also repeats the event name on its `event:` line.
    assert_eq!(blob.matches("\"type\":\"content_block_start\"").count(), 2);
    assert_eq!(blob.matches("\"type\":\"content_block_stop\"").count(), 2);
}

#[test]
fn a_fallback_paired_result_names_the_call_it_ships_with() {
    // Round 158 / AUDIT #479: ONE id for the pair.
    let mut enc = AnthropicStreamEncoder::new("claude-x", "r1");
    enc.feed(&start()).unwrap();
    // A hosted call is BUFFERED until its result arrives (feed -> None).
    assert!(enc
        .feed(&builtin_open(0, "srvtoolu_real", "web_search"))
        .is_none());
    // Args and Close for a buffered call are accumulated, not emitted.
    assert!(enc
        .feed(&dl::IRStreamDelta::ToolCallArgsDelta(
            dl::ToolCallArgsDelta {
                index: 0,
                args_fragment: "{\"query\": \"cats\"}".into(),
            }
        ))
        .is_none());
    assert!(enc
        .feed(&dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
            index: 0
        }))
        .is_none());
    let out = enc
        .feed(&dl::IRStreamDelta::ServerToolResultDelta(
            dl::ServerToolResultDelta {
                index: 1,
                block: map(json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": "upstream_rewrote_this",
                    "content": []})),
                builtin: Some("web_search".into()),
            },
        ))
        .unwrap();
    let blob = String::from_utf8(out).unwrap();
    assert!(blob.matches("srvtoolu_real").count() >= 2, "{blob}");
    assert!(
        !blob.contains("upstream_rewrote_this"),
        "the result kept an id no emitted call has: {blob}"
    );
}

#[test]
fn a_matching_result_id_is_left_alone() {
    // Round 158 control.
    let mut enc = AnthropicStreamEncoder::new("claude-x", "r1");
    enc.feed(&start()).unwrap();
    assert!(enc.feed(&builtin_open(0, "srv_1", "web_search")).is_none());
    assert!(enc
        .feed(&dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
            index: 0
        }))
        .is_none());
    let out = enc
        .feed(&dl::IRStreamDelta::ServerToolResultDelta(
            dl::ServerToolResultDelta {
                index: 1,
                block: map(json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": "srv_1",
                    "content": []})),
                builtin: Some("web_search".into()),
            },
        ))
        .unwrap();
    assert!(String::from_utf8(out).unwrap().contains("srv_1"));
}

#[test]
fn an_unmatched_result_among_several_calls_is_dropped_but_the_stream_stays_well_formed() {
    // AUDIT #158/#178: the id MUST match when several calls are buffered.
    let mut enc = AnthropicStreamEncoder::new("m", "r");
    enc.feed(&start()).unwrap();
    assert!(enc.feed(&builtin_open(0, "srv_a", "web_search")).is_none());
    assert!(enc
        .feed(&builtin_open(1, "srv_b", "code_execution"))
        .is_none());
    let out = enc
        .feed(&dl::IRStreamDelta::ServerToolResultDelta(
            dl::ServerToolResultDelta {
                index: 5,
                block: map(json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": "names_nothing",
                    "content": []})),
                builtin: Some("web_search".into()),
            },
        ))
        .unwrap();
    let blob = String::from_utf8(out).unwrap();
    assert!(
        !blob.contains("web_search_tool_result"),
        "unpaired result emitted: {blob}"
    );
    // Both buffered calls stay pending for their own results.
    assert_eq!(enc.server_calls.len(), 2);
    // A result with no buffered call at all is dropped too.
    let mut enc2 = AnthropicStreamEncoder::new("m", "r");
    enc2.feed(&start()).unwrap();
    let out = enc2
        .feed(&dl::IRStreamDelta::ServerToolResultDelta(
            dl::ServerToolResultDelta {
                index: 0,
                block: map(json!({"type": "web_search_tool_result", "content": []})),
                builtin: Some("web_search".into()),
            },
        ))
        .unwrap();
    assert!(!String::from_utf8(out)
        .unwrap()
        .contains("web_search_tool_result"));
}

#[test]
fn an_unpaired_server_call_is_dropped_at_final_frame() {
    // A1 (AUDIT #156): a hosted call whose result never arrives is
    // dropped, not emitted unpaired.
    let frames = run_stream(&[
        start(),
        builtin_open(0, "srvtoolu_1", "web_search"),
        dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
            index: 0,
            args_fragment: "{\"query\":\"cats\"}".into(),
        }),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    assert!(
        !frames.iter().any(|(e, _d)| e == "content_block_start"),
        "unpaired server_tool_use emitted: {frames:?}"
    );
}

#[test]
fn a_server_tool_turn_is_still_a_tool_turn() {
    // The Finish arm must count the hosted call: stop stays tool_use.
    let frames = run_stream(&[
        start(),
        builtin_open(0, "srv_1", "web_search"),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
        dl::IRStreamDelta::ServerToolResultDelta(dl::ServerToolResultDelta {
            index: 1,
            block: map(json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": "srv_1",
                    "content": []})),
            builtin: Some("web_search".into()),
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::ToolCall),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
    assert_eq!(md.1["delta"]["stop_reason"], "tool_use");
}

// -- encoder: finish / usage / errors -------------------------------------------

#[test]
fn usage_final_is_buffered_last_write_wins() {
    // The contract allows repeats and early arrival; final_frame emits
    // the LAST one, once.
    let frames = run_stream(&[
        start(),
        dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            prompt: 5,
            output: 1,
            ..Default::default()
        }),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
        dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            prompt: 10,
            output: 20,
            reasoning: 15,
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
    assert_eq!(md.1["usage"]["input_tokens"], json!(10));
    assert_eq!(md.1["usage"]["output_tokens"], json!(20));
    assert_eq!(
        md.1["usage"]["output_tokens_details"]["thinking_tokens"],
        json!(15)
    );
    assert_eq!(md.1["usage"]["cache_creation_input_tokens"], json!(0));
}

#[test]
fn stream_usage_omits_thinking_details_at_zero() {
    // Round 154: a zero must not become a phantom thinking_tokens: 0.
    let frames = run_stream(&[
        start(),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
        dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            prompt: 10,
            output: 20,
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
    assert_eq!(md.1["usage"]["output_tokens_details"], json!({}));
}

#[test]
fn stream_and_sync_usage_agree() {
    // Round 154 parity: the two paths must not disagree.
    let deltas = [
        start(),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
        dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            prompt: 10,
            output: 20,
            reasoning: 15,
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ];
    let frames = run_stream(&deltas);
    let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
    let turn = ir::AssistantTurn {
        text: "hi".into(),
        usage: ir::Usage {
            prompt_tokens: 10,
            completion_tokens: 20,
            reasoning_tokens: 15,
            ..Default::default()
        },
        ..Default::default()
    };
    let sync = encode_response(&turn, "claude", "R");
    for field in [
        "input_tokens",
        "output_tokens",
        "cache_read_input_tokens",
        "output_tokens_details",
    ] {
        assert_eq!(
            md.1["usage"][field], sync["usage"][field],
            "{field}: stream and sync disagree"
        );
    }
}

#[test]
fn stream_usage_rebases_the_known_convention() {
    let frames = run_stream(&[
        start(),
        dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            prompt: 140,
            cached: 40,
            cached_in_prompt: Some(true),
            output: 5,
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish::default()),
        dl::IRStreamDelta::StreamEnd,
    ]);
    let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
    assert_eq!(md.1["usage"]["input_tokens"], json!(100));
}

#[test]
fn stop_sequence_rides_the_message_delta() {
    // Round 24.
    let frames = run_stream(&[
        start(),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
        dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: Some("\n\n".into()),
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
    assert_eq!(md.1["delta"]["stop_sequence"], "\n\n");
}

#[test]
fn a_tool_call_finish_without_blocks_downgrades_to_end_turn() {
    // AUDIT #156/#271: a tool_use stop with nothing behind it is a lie.
    let frames = run_stream(&[
        start(),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::ToolCall),
            stop_sequence: Some("END".into()),
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
    assert_eq!(md.1["delta"]["stop_reason"], "end_turn");
    // The matched sequence is cleared with the downgrade.
    assert_eq!(md.1["delta"]["stop_sequence"], Value::Null);
}

#[test]
fn stream_error_closes_blocks_clears_deferred_and_is_terminal() {
    // Round 182 + 213: nothing content-bearing may follow the error.
    let mut enc = AnthropicStreamEncoder::new("m", "r");
    let mut raw = enc.feed(&start()).unwrap();
    raw.extend(enc.feed(&open(0, "t", "f")).unwrap_or_default());
    // Text buffered behind the tool + a redacted blob.
    raw.extend(
        enc.feed(&dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "MID".into(),
        }))
        .unwrap_or_default(),
    );
    raw.extend(
        enc.feed(&dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            block_type: Some("redacted_thinking".into()),
            data: Some("BLOB".into()),
            ..Default::default()
        }))
        .unwrap_or_default(),
    );
    raw.extend(
        enc.feed(&dl::IRStreamDelta::StreamError(dl::StreamError {
            message: "boom".into(),
            kind: "connection".into(),
            status: None,
            etype: None,
        }))
        .unwrap_or_default(),
    );
    raw.extend(enc.final_frame());
    let frames = events(&raw);
    let error_at = frames.iter().position(|(e, _)| e == "error").unwrap();
    // The tool block closed BEFORE the error.
    assert!(
        frames[..error_at]
            .iter()
            .any(|(e, d)| e == "content_block_stop" && d["index"] == 0),
        "open tool block not closed before the error"
    );
    // Nothing content-bearing after.
    assert!(
        !frames[error_at + 1..]
            .iter()
            .any(|(e, _)| e == "content_block_start" || e == "content_block_delta"),
        "content after the terminal error: {frames:?}"
    );
    // The error frame itself.
    let (_, e) = &frames[error_at];
    assert_eq!(e["error"]["type"], "api_error");
    assert_eq!(e["error"]["message"], "boom");
}

#[test]
fn stream_error_type_mapping() {
    // AUDIT #478/#484: the spellings Claude Code branches on.
    let mk = |etype: Option<&str>, status: Option<i64>, kind: &str| dl::StreamError {
        message: "x".into(),
        etype: etype.map(String::from),
        status,
        kind: kind.into(),
    };
    assert_eq!(
        stream_error_type(&mk(None, None, "timeout")),
        "timeout_error"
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
        "timeout_error"
    );
    assert_eq!(
        stream_error_type(&mk(None, Some(500), "unknown")),
        "api_error",
        "wiwi's api_connection_error maps to Anthropic's api_error"
    );
    assert_eq!(
        stream_error_type(&mk(Some("service_unavailable"), None, "unknown")),
        "overloaded_error"
    );
    assert_eq!(
        stream_error_type(&mk(Some("FreeTierError"), None, "unknown")),
        "FreeTierError"
    );
}

#[test]
fn explain_reports_the_shared_vocabulary() {
    // Round 204: one stable state summary.
    let mut enc = AnthropicStreamEncoder::new("m", "r");
    assert!(enc.explain().starts_with("open=none"));
    enc.feed(&open(0, "a", "f")).unwrap();
    let e = enc.explain();
    assert!(e.contains("open=tool"), "{e}");
    assert!(e.contains("tool_calls=1"), "{e}");
    assert!(e.contains("usage=none"), "{e}");
    // Text defers behind the open tool block and usage is held for the
    // terminal delta — neither yields bytes from feed.
    assert!(enc
        .feed(&dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "d".into()
        }))
        .is_none());
    assert!(enc
        .feed(&dl::IRStreamDelta::UsageFinal(dl::UsageFinal::default()))
        .is_none());
    let e = enc.explain();
    assert!(e.contains("deferred=1item/1ch"), "{e}");
    assert!(e.contains("usage=buffered"), "{e}");
}

// -- encode_response -----------------------------------------------------------

#[test]
fn encode_response_basic_shape_and_key_order() {
    let turn = ir::AssistantTurn {
        text: "hello".into(),
        stop_reason: ir::StopReason::Stop,
        stop_sequence: None,
        usage: ir::Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            cached_tokens: 2,
            cache_creation_tokens: 3,
            reasoning_tokens: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    let body = encode_response(&turn, "claude-x", "req1");
    assert_eq!(
        body.keys().collect::<Vec<_>>(),
        vec![
            "id",
            "type",
            "role",
            "model",
            "content",
            "stop_reason",
            "stop_sequence",
            "usage"
        ]
    );
    assert_eq!(body["id"], "msg_req1");
    assert_eq!(body["type"], "message");
    assert_eq!(body["role"], "assistant");
    assert_eq!(body["model"], "claude-x");
    assert_eq!(body["content"], json!([{"type": "text", "text": "hello"}]));
    assert_eq!(body["stop_reason"], "end_turn");
    assert_eq!(body["stop_sequence"], Value::Null);
    let u = &body["usage"];
    assert_eq!(
        (
            u["input_tokens"].clone(),
            u["output_tokens"].clone(),
            u["cache_read_input_tokens"].clone(),
            u["cache_creation_input_tokens"].clone()
        ),
        (json!(10), json!(5), json!(2), json!(3))
    );
    assert_eq!(u["output_tokens_details"], json!({}));
}

#[test]
fn encode_response_stop_reason_vocabulary() {
    let mk = |sr: ir::StopReason| ir::AssistantTurn {
        stop_reason: sr,
        text: "x".into(),
        ..Default::default()
    };
    // A tool_call reason survives only when a call reached the client
    // (ir::translation::tool_call_finish_is_valid) — otherwise the encoder
    // downgrades it to end_turn, exactly like the Python.
    let with_call = |sr: ir::StopReason| ir::AssistantTurn {
        stop_reason: sr,
        text: "x".into(),
        tool_calls: vec![ir::ToolUsePart {
            id: "tu_1".into(),
            name: "lookup".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert_eq!(
        encode_response(&mk(ir::StopReason::Length), "m", "r")["stop_reason"],
        "max_tokens"
    );
    assert_eq!(
        encode_response(&with_call(ir::StopReason::ToolCall), "m", "r")["stop_reason"],
        "tool_use"
    );
    assert_eq!(
        encode_response(&mk(ir::StopReason::ToolCall), "m", "r")["stop_reason"],
        "end_turn",
        "tool_call with no emitted call is downgraded"
    );
    assert_eq!(
        encode_response(&mk(ir::StopReason::ContentFilter), "m", "r")["stop_reason"],
        "refusal"
    );
    assert_eq!(
        encode_response(&mk(ir::StopReason::PauseTurn), "m", "r")["stop_reason"],
        "pause_turn"
    );
    assert_eq!(
        encode_response(&mk(ir::StopReason::StopSequence), "m", "r")["stop_reason"],
        "stop_sequence"
    );
    assert_eq!(
        encode_response(&mk(ir::StopReason::ContextWindowExceeded), "m", "r")["stop_reason"],
        "model_context_window_exceeded"
    );
    assert_eq!(
        encode_response(&mk(ir::StopReason::Compaction), "m", "r")["stop_reason"],
        "compaction"
    );
}

#[test]
fn encode_response_usage_rebase_and_stop_sequence() {
    // Round 213: inclusive convention → exclusive.
    let turn = ir::AssistantTurn {
        text: "x".into(),
        stop_reason: ir::StopReason::Stop,
        stop_sequence: Some("\n\n".into()),
        usage: ir::Usage {
            prompt_tokens: 140,
            completion_tokens: 5,
            cached_tokens: 40,
            cached_in_prompt: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    let body = encode_response(&turn, "m", "r");
    assert_eq!(body["usage"]["input_tokens"], json!(100));
    assert_eq!(body["stop_sequence"], "\n\n");

    // The exclusive convention passes through verbatim.
    let turn = ir::AssistantTurn {
        usage: ir::Usage {
            prompt_tokens: 100,
            cached_tokens: 40,
            cached_in_prompt: Some(false),
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(
        encode_response(&turn, "m", "r")["usage"]["input_tokens"],
        json!(100)
    );
}

#[test]
fn encode_response_thinking_blocks() {
    let turn = ir::AssistantTurn {
        text: "answer".into(),
        thinking: vec![
            ir::ThinkingPart {
                text: "plan".into(),
                signature: Some("sig1".into()),
                ..Default::default()
            },
            ir::ThinkingPart {
                text: String::new(),
                block_type: ir::ThinkingBlockType::RedactedThinking,
                data: Some("BLOB".into()),
                ..Default::default()
            },
            ir::ThinkingPart {
                text: "unsigned".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let body = encode_response(&turn, "m", "r");
    assert_eq!(
        body["content"],
        json!([
            {"type": "thinking", "thinking": "plan", "signature": "sig1"},
            {"type": "redacted_thinking", "data": "BLOB"},
            {"type": "thinking", "thinking": "unsigned"},
            {"type": "text", "text": "answer"},
        ])
    );
}

#[test]
fn encode_response_tool_use_blocks() {
    let turn = ir::AssistantTurn {
        text: String::new(),
        stop_reason: ir::StopReason::ToolCall,
        tool_calls: vec![ir::ToolUsePart {
            id: "tu_1".into(),
            name: "get_weather".into(),
            args: map(json!({"city": "SF"})),
            ..Default::default()
        }],
        ..Default::default()
    };
    let body = encode_response(&turn, "m", "r");
    assert_eq!(
        body["content"],
        json!([{"type": "tool_use", "id": "tu_1", "name": "get_weather",
                    "input": {"city": "SF"}}])
    );
    assert_eq!(body["stop_reason"], "tool_use");
}

#[test]
fn encode_response_builtin_suppressed_without_result() {
    // A1: no result block → the hosted call is suppressed entirely.
    let turn = ir::AssistantTurn {
        text: "I cannot search".into(),
        tool_calls: vec![ir::ToolUsePart {
            id: "srv_1".into(),
            name: "web_search".into(),
            args: map(json!({"query": "cats"})),
            builtin: Some("web_search".into()),
            block_type: ir::ToolUseBlockType::ServerToolUse,
            ..Default::default()
        }],
        ..Default::default()
    };
    let body = encode_response(&turn, "m", "r");
    assert_eq!(
        body["content"],
        json!([{"type": "text", "text": "I cannot search"}])
    );
    assert_eq!(body["stop_reason"], "end_turn", "no tool block → downgrade");
}

#[test]
fn encode_response_builtin_with_result_emits_the_pair() {
    let turn = ir::AssistantTurn {
        stop_reason: ir::StopReason::ToolCall,
        tool_calls: vec![ir::ToolUsePart {
            id: "srv_1".into(),
            name: "web_search".into(),
            args: map(json!({"query": "cats"})),
            builtin: Some("web_search".into()),
            block_type: ir::ToolUseBlockType::ServerToolUse,
            ..Default::default()
        }],
        server_blocks: vec![json!({
            "type": "web_search_tool_result",
            "tool_use_id": "srv_1",
            "content": [{"type": "web_search_result", "url": "https://x"}]
        })],
        ..Default::default()
    };
    let body = encode_response(&turn, "m", "r");
    // The call, its result directly after it — and a hosted pair still
    // makes the turn a tool turn.
    assert_eq!(
        body["content"],
        json!([
            {"type": "server_tool_use", "id": "srv_1", "name": "web_search",
             "input": {"query": "cats"}},
            {"type": "web_search_tool_result", "tool_use_id": "srv_1",
             "content": [{"type": "web_search_result", "url": "https://x"}]},
        ])
    );
    assert_eq!(body["stop_reason"], "tool_use");
}

#[test]
fn encode_response_leftover_results_still_belong() {
    // A result whose call the upstream never streamed is not dropped.
    let turn = ir::AssistantTurn {
        text: "hits below".into(),
        server_blocks: vec![json!({
                "type": "web_search_tool_result",
                "tool_use_id": "ghost_call",
                "content": []})],
        ..Default::default()
    };
    let body = encode_response(&turn, "m", "r");
    assert_eq!(body["content"].as_array().unwrap().len(), 2);
    assert_eq!(body["content"][1]["type"], "web_search_tool_result");
}

#[test]
fn encode_response_empty_turn_emits_an_empty_text_block() {
    let body = encode_response(&ir::AssistantTurn::default(), "m", "r");
    assert_eq!(body["content"], json!([{"type": "text", "text": ""}]));
}

#[test]
fn encode_response_reasoning_tokens_surface_in_details() {
    let turn = ir::AssistantTurn {
        usage: ir::Usage {
            reasoning_tokens: 15,
            ..Default::default()
        },
        ..Default::default()
    };
    let body = encode_response(&turn, "m", "r");
    assert_eq!(
        body["usage"]["output_tokens_details"],
        json!({"thinking_tokens": 15})
    );
}

// -- error_body -----------------------------------------------------------------

#[test]
fn error_body_maps_wiwis_etypes() {
    let cases = [
        ("authentication_error", "authentication_error"),
        ("permission_error", "permission_error"),
        ("rate_limit_error", "rate_limit_error"),
        ("invalid_request_error", "invalid_request_error"),
        ("not_found_error", "not_found_error"),
        ("api_error", "api_error"),
        ("service_unavailable", "overloaded_error"),
        ("overloaded_error", "overloaded_error"),
        ("billing_error", "billing_error"),
        ("invalid_tool_use", "invalid_tool_use"),
        ("request_too_large", "request_too_large"),
        ("timeout_error", "timeout_error"),
        ("api_connection_error", "api_error"),
        ("timeout", "timeout_error"),
        ("budget_exceeded", "permission_error"),
        ("context_window_exceeded", "invalid_request_error"),
        ("content_policy_violation", "invalid_request_error"),
    ];
    for (etype, want) in cases {
        let body = error_body(0, etype, "boom", "");
        assert_eq!(body["error"]["type"], want, "etype {etype}");
        assert_eq!(body["error"]["message"], "boom");
        assert_eq!(body["type"], "error");
    }
    // A recognized etype WINS over the status (a budget_exceeded arrives
    // as a 402 and must stay permission_error).
    let body = error_body(402, "budget_exceeded", "x", "");
    assert_eq!(body["error"]["type"], "permission_error");
}

#[test]
fn error_body_status_fallback_for_unknown_etypes() {
    // AUDIT #476/#484: 529 is the overload signal; 504 is a timeout.
    assert_eq!(
        error_body(529, "NeverSeenBefore", "x", "")["error"]["type"],
        "overloaded_error"
    );
    assert_eq!(
        error_body(504, "NeverSeenBefore", "x", "")["error"]["type"],
        "timeout_error"
    );
    assert_eq!(
        error_body(404, "junk", "x", "")["error"]["type"],
        "not_found_error"
    );
    assert_eq!(
        error_body(413, "junk", "x", "")["error"]["type"],
        "request_too_large"
    );
    assert_eq!(
        error_body(429, "junk", "x", "")["error"]["type"],
        "rate_limit_error"
    );
    assert_eq!(
        error_body(400, "junk", "x", "")["error"]["type"],
        "invalid_request_error"
    );
    assert_eq!(
        error_body(401, "junk", "x", "")["error"]["type"],
        "authentication_error"
    );
    assert_eq!(
        error_body(403, "junk", "x", "")["error"]["type"],
        "permission_error"
    );
    assert_eq!(
        error_body(500, "junk", "x", "")["error"]["type"],
        "api_error"
    );
}

#[test]
fn error_body_echoes_the_request_id_when_given() {
    assert!(error_body(500, "api_error", "x", "")
        .get("request_id")
        .is_none());
    let body = error_body(500, "api_error", "x", "req_abc");
    assert_eq!(body["request_id"], "req_abc");
    // Key order: type, error, request_id.
    assert_eq!(
        body.keys().collect::<Vec<_>>(),
        vec!["type", "error", "request_id"]
    );
}

// -- shared helpers -----------------------------------------------------------

#[test]
fn stop_reason_out_falls_back_to_end_turn() {
    assert_eq!(stop_reason_out("stop"), "end_turn");
    assert_eq!(stop_reason_out("junk_future_reason"), "end_turn");
}

#[test]
fn py_truthy_matches_python_semantics() {
    assert!(!py_truthy(&json!(null)));
    assert!(!py_truthy(&json!(false)));
    assert!(!py_truthy(&json!(0)));
    assert!(!py_truthy(&json!("")));
    assert!(!py_truthy(&json!([])));
    assert!(!py_truthy(&json!({})));
    assert!(py_truthy(&json!(true)));
    assert!(py_truthy(&json!(1)));
    assert!(py_truthy(&json!("x")));
    assert!(py_truthy(&json!([0])));
    assert!(py_truthy(&json!({"a": 1})));
}

#[test]
fn coerce_int_ladder_accepts_digit_strings_and_whole_floats() {
    assert_eq!(coerce_int_ladder(&json!(77)), Some(77));
    assert_eq!(coerce_int_ladder(&json!("77")), Some(77));
    assert_eq!(coerce_int_ladder(&json!(" 77 ")), Some(77));
    assert_eq!(coerce_int_ladder(&json!(2048.0)), Some(2048));
    assert_eq!(coerce_int_ladder(&json!(2048.5)), None);
    assert_eq!(coerce_int_ladder(&json!(true)), None);
    assert_eq!(coerce_int_ladder(&json!("abc")), None);
    assert_eq!(
        coerce_int_ladder(&json!("-5")),
        None,
        "a minus sign is not a digit string"
    );
    assert_eq!(coerce_int_ladder(&json!(null)), None);
}

#[test]
fn typed_passthrough_is_filtered_and_valid_values_ride() {
    let req = decode(json!({
        "model": "m",
        "messages": [],
        "max_tokens": 16,
        "service_tier": 1,
        "speed": 2,
        "metadata": {"a": 1},
        "cache_control": [],
        "container": 7,
        "context_management": [],
        "mcp_servers": {},
        "fallbacks": {}
    }))
    .unwrap();
    assert!(req.extras.is_empty(), "{:?}", req.extras);

    let req = decode(json!({
        "model": "m",
        "messages": [],
        "max_tokens": 16,
        "service_tier": "standard",
        "speed": "fast",
        "metadata": {"a": "b"},
        "cache_control": {},
        "container": {"id": "c1"},
        "context_management": {},
        "mcp_servers": [],
        "fallbacks": ["default"]
    }))
    .unwrap();
    for field in [
        "service_tier",
        "speed",
        "metadata",
        "cache_control",
        "container",
        "context_management",
        "mcp_servers",
        "fallbacks",
    ] {
        assert!(req.extras.contains_key(field), "{field}");
    }
    // The two alternative spellings the wire also defines.
    let req = decode(json!({
        "model": "m", "messages": [], "max_tokens": 16,
        "container": "c1", "fallbacks": "default"
    }))
    .unwrap();
    assert_eq!(req.extras.get("container"), Some(&json!("c1")));
    assert_eq!(req.extras.get("fallbacks"), Some(&json!("default")));
}

#[test]
fn output_token_cap_has_a_range() {
    let err = decode(json!({"model": "m", "messages": [], "max_tokens": -1})).unwrap_err();
    assert!(err.0.contains("must not be negative"), "{}", err.0);
    let err = decode(json!({
        "model": "m", "messages": [], "max_tokens": 2147483648i64
    }))
    .unwrap_err();
    assert!(err.0.contains("must be no greater than"), "{}", err.0);
    let req = decode(json!({"model": "m", "messages": [], "max_tokens": 0})).unwrap();
    assert_eq!(req.gen_params.max_tokens, Some(0));
}

#[test]
fn stream_error_type_agrees_with_error_body_on_status() {
    for status in [400, 403, 429, 504, 529] {
        let d = dl::StreamError {
            message: "x".into(),
            etype: Some("something_new".into()),
            status: Some(status),
            kind: "unknown".into(),
        };
        assert_eq!(
            stream_error_type(&d),
            error_body(status, "something_new", "x", "r")["error"]["type"]
                .as_str()
                .unwrap()
        );
    }
    let unknown = dl::StreamError {
        message: "x".into(),
        etype: Some("FreeTierError".into()),
        status: None,
        kind: "unknown".into(),
    };
    assert_eq!(stream_error_type(&unknown), "FreeTierError");
}

#[test]
fn empty_thinking_delta_does_not_open_a_block() {
    let mut enc = AnthropicStreamEncoder::new("m", "r");
    enc.feed(&dl::IRStreamDelta::StreamStart(dl::StreamStart {
        model: "m".into(),
        ..Default::default()
    }))
    .unwrap();
    assert!(enc
        .feed(&dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            ..Default::default()
        }))
        .is_none());
    assert!(enc.explain().starts_with("open=none"));
}

#[test]
fn deferred_signature_entries_count_toward_cap() {
    let mut enc = AnthropicStreamEncoder::new("m", "r");
    let _ = enc.feed(&open(0, "id", "f"));
    let big = "s".repeat(10_000);
    for _ in 0..40 {
        let _ = enc.feed(&dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "".into(),
            signature: Some(big.clone()),
            ..Default::default()
        }));
    }
    assert!(enc.deferred_chars <= MAX_DEFERRED_CHARS);
    assert!(enc.deferred.len() <= MAX_DEFERRED_CHARS / big.len() + 1);
}

#[test]
fn decode_null_messages_and_tools_are_treated_as_absent() {
    // Python `if raw_messages is not None and not isinstance(...)` —
    // an explicit JSON null is the same as a missing key.
    let req = decode(json!({"model": "m", "messages": null, "tools": null})).unwrap();
    assert!(req.messages.is_empty());
    assert!(req.tools.is_empty());
    assert!(decode(json!({"model": "m", "messages": "x"})).is_err());
    assert!(decode(json!({"model": "m", "tools": {}})).is_err());
}

#[test]
fn decode_tool_with_null_type_decodes_as_function_tool() {
    // anthropic_messages.py `ttype = t.get("type")` is None for explicit
    // null; `ttype is not None` is False so the function branch runs.
    let req = decode(json!({
        "model": "m",
        "tools": [
            {"type": null, "name": "f", "input_schema": {"type": "object"}},
            {"type": [], "name": "junk"}
        ]
    }))
    .unwrap();
    assert_eq!(req.tools.len(), 1);
    assert_eq!(req.tools[0].name, "f");
    assert!(req.tools[0].builtin.is_none());
}

#[test]
fn decode_max_tokens_huge_digit_string_is_refused_not_dropped() {
    // Python int() is arbitrary-precision: an oversized digit string
    // still reaches check_output_cap and 400s rather than dropping the cap.
    let err = decode(json!({"model": "m", "max_tokens": "999999999999999999999999"}));
    assert!(err.is_err());
    assert!(err.unwrap_err().to_string().contains("max_tokens"));
    assert!(decode(json!({"model": "m", "max_tokens": "2147483648"})).is_err());
    let ok = decode(json!({"model": "m", "max_tokens": "2147483647"})).unwrap();
    assert_eq!(ok.gen_params.max_tokens, Some(2147483647));
}

#[test]
fn decode_huge_budget_string_keeps_enabled_mode_and_xhigh_effort() {
    let digits = "9".repeat(401);
    let req = decode(json!({
        "model": "m",
        "thinking": {"type": "enabled", "budget_tokens": digits}
    }))
    .unwrap();
    assert_eq!(req.gen_params.thinking_type.as_deref(), Some("enabled"));
    assert_eq!(req.gen_params.thinking_budget, Some(i64::MAX));
    assert_eq!(
        req.gen_params.effective_reasoning_effort().as_deref(),
        Some("xhigh")
    );
}

#[test]
fn decode_anthropic_tool_family_bare_stems_canonicalize() {
    let req = decode(json!({
        "model": "m",
        "tools": [
            {"type": "tool_search_tool_bm25"},
            {"type": "tool_search_tool_regex"}
        ]
    }))
    .unwrap();
    assert_eq!(req.tools[0].builtin.as_deref(), Some("tool_search_bm25"));
    assert_eq!(req.tools[1].builtin.as_deref(), Some("tool_search_regex"));
    assert!(req.tools[0]
        .builtin_config
        .as_ref()
        .is_none_or(|c| c.get(bt::WIRE_TYPE_KEY).is_none()));
}

#[test]
fn decode_block_text_fallbacks_use_stdlib_json_dumps_format() {
    let req = decode(json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            {"type": "tool_reference", "tool_name": "é😀"},
            {"type": "tool_result", "tool_use_id": "u1", "content": [
                {"type": "tool_reference", "name": "x"}
            ]},
            {"type": "tool_result", "tool_use_id": "u2", "content": {
                "a": 1, "b": [1e-7, 2.0, true]
            }}
        ]}]
    }))
    .unwrap();
    let texts: Vec<&str> = req.messages[0]
        .parts
        .iter()
        .filter_map(|p| match p {
            ir::Part::Text(t) => Some(t.text.as_str()),
            ir::Part::ToolResult(t) => Some(t.content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        vec![
            r#"{"tool_name": "\u00e9\ud83d\ude00"}"#,
            r#"[{"type": "tool_reference", "name": "x"}]"#,
            r#"{"a": 1, "b": [1e-07, 2.0, true]}"#,
        ]
    );
}

#[test]
fn encode_response_omits_empty_string_thinking_signature() {
    let mut turn = ir::AssistantTurn::default();
    turn.thinking.push(ir::ThinkingPart {
        text: "t".into(),
        signature: Some(String::new()),
        ..Default::default()
    });
    let out = encode_response(&turn, "m", "r");
    let block = &out["content"][0];
    assert_eq!(block["type"], json!("thinking"));
    assert!(block.get("signature").is_none());
}

#[test]
fn encode_response_repeated_builtin_call_id_still_emits_second_call() {
    // Python snapshots `_result_ids` before popping `_blocks_by_call`.
    let mut turn = ir::AssistantTurn {
        stop_reason: ir::StopReason::ToolCall,
        ..Default::default()
    };
    for bt in [
        ir::ToolUseBlockType::ServerToolUse,
        ir::ToolUseBlockType::ServerToolUse,
    ] {
        turn.tool_calls.push(ir::ToolUsePart {
            id: "t0".into(),
            name: "web_search".into(),
            builtin: Some("web_search".into()),
            block_type: bt,
            ..Default::default()
        });
    }
    turn.server_blocks.push(json!({
        "type": "web_search_tool_result", "tool_use_id": "t0"
    }));
    let out = encode_response(&turn, "m", "r");
    let types: Vec<&str> = out["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        vec![
            "server_tool_use",
            "web_search_tool_result",
            "server_tool_use"
        ]
    );
}

#[test]
fn stream_empty_string_signature_never_emits_or_splits_thinking() {
    let th = |text: &str, sig: Option<&str>| {
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: text.into(),
            signature: sig.map(String::from),
            ..Default::default()
        })
    };
    let frames = run_stream(&[
        th("a", Some("")),
        th("b", None),
        // A deferred thinking entry carrying sig="" behind a tool also
        // must not stamp an empty signature_delta on flush.
        open(0, "t0", "f"),
        th("c", Some("")),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
    ]);
    assert!(
        !frames
            .iter()
            .any(|(ev, d)| ev == "content_block_delta"
                && d["delta"]["type"] == json!("signature_delta")),
        "unexpected signature_delta: {frames:?}"
    );
    assert_eq!(
        block_trace(&frames),
        vec![
            "OPEN 0 thinking",
            "DELTA 0 thinking_delta",
            "DELTA 0 thinking_delta",
            "CLOSE 0",
            "OPEN 1 tool_use",
            "CLOSE 1",
            "OPEN 2 thinking",
            "DELTA 2 thinking_delta",
            "CLOSE 2",
        ]
    );
}

#[test]
fn stream_open_tool_sibling_selection_uses_insertion_order() {
    // Python `next(iter(self._tool_blocks))` after closing tool 8 from
    // insertion-ordered {5, 2, 8} picks 5 (not the smallest key, 2).
    let mut enc = AnthropicStreamEncoder::new("m", "r");
    let mut raw = Vec::new();
    for idx in [5, 2, 8] {
        raw.extend(
            enc.feed(&open(idx, &format!("t{idx}"), "f"))
                .unwrap_or_default(),
        );
    }
    raw.extend(
        enc.feed(&dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
            index: 8,
        }))
        .unwrap_or_default(),
    );
    assert_eq!(enc.open_tool, Some(5));
    raw.extend(
        enc.feed(&dl::IRStreamDelta::StreamError(dl::StreamError {
            message: "boom".into(),
            status: Some(500),
            ..Default::default()
        }))
        .unwrap_or_default(),
    );
    let evs = events(&raw);
    let stops: Vec<i64> = evs
        .iter()
        .filter(|(e, _)| e == "content_block_stop")
        .map(|(_, d)| d["index"].as_i64().unwrap())
        .collect();
    // Last 3 stops: closed tool 8 (idx 2), then tool 5 (block idx 0),
    // then remaining tool 2 (block idx 1).
    assert_eq!(&stops[stops.len() - 3..], &[2, 0, 1]);
}

#[test]
fn deferred_cap_counts_chars_and_trims_char_tail() {
    let mut enc = AnthropicStreamEncoder::new("m", "r");
    let _ = enc.feed(&open(0, "t0", "f"));
    let n = 270_000;
    let _ = enc.feed(&dl::IRStreamDelta::TextDelta(dl::TextDelta {
        text: "😀".repeat(n),
    }));
    assert_eq!(enc.deferred_chars, MAX_DEFERRED_CHARS);
    assert_eq!(enc.explain(), format!("open=tool tool_calls=1 open_tools=[0] deferred=1item/{MAX_DEFERRED_CHARS}ch usage=none"));
    let out = enc
        .feed(&dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
            index: 0,
        }))
        .unwrap();
    let evs = events(&out);
    let text_deltas: Vec<&Value> = evs
        .iter()
        .filter(|(e, d)| e == "content_block_delta" && d["delta"]["type"] == json!("text_delta"))
        .map(|(_, d)| &d["delta"]["text"])
        .collect();
    assert_eq!(text_deltas.len(), 1);
    assert_eq!(
        text_deltas[0].as_str().unwrap().chars().count(),
        MAX_DEFERRED_CHARS
    );
}
