//! Port of `tests/test_fix_round76.py` — Anthropic Messages codec defects
//! (AUDIT #178, #167, #168, #186, #187): deferred block close on hosted
//! calls, `content: null` assistant turns, malformed image/null coercion.

use serde_json::{json, Map, Value};
use wiwi_ir as ir;
use wiwi_providers::anthropic_adapter::AnthropicAdapter;
use wiwi_providers::openai_adapter::OpenAIAdapter;
use wiwi_providers::ProviderAdapter;
use wiwi_streaming::deltas as dl;
use wiwi_wire::anthropic_messages as am;

fn frames(blob: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for raw in blob.split("\n\n") {
        if raw.trim().is_empty() {
            continue;
        }
        for line in raw.lines() {
            if let Some(data) = line.strip_prefix("data: ") {
                out.push(serde_json::from_str(data).expect("SSE frame is JSON"));
            }
        }
    }
    out
}

fn render(deltas: Vec<dl::IRStreamDelta>) -> Vec<Value> {
    let mut enc = am::AnthropicStreamEncoder::new("claude-x", "req-1");
    let mut blob = String::new();
    for d in &deltas {
        if let Some(chunk) = enc.feed(d) {
            blob.push_str(&String::from_utf8_lossy(&chunk));
        }
    }
    blob.push_str(&String::from_utf8_lossy(&enc.final_frame()));
    frames(&blob)
}

fn assert_blocks_balanced(frames: &[Value]) {
    let starts: Vec<i64> = frames
        .iter()
        .filter(|f| f.get("type").and_then(Value::as_str) == Some("content_block_start"))
        .map(|f| f["index"].as_i64().unwrap())
        .collect();
    let stops: Vec<i64> = frames
        .iter()
        .filter(|f| f.get("type").and_then(Value::as_str) == Some("content_block_stop"))
        .map(|f| f["index"].as_i64().unwrap())
        .collect();
    assert!(
        starts.windows(2).all(|w| w[0] <= w[1]),
        "block indices not monotonic: {starts:?}"
    );
    let mut s = starts.clone();
    let mut e = stops.clone();
    s.sort_unstable();
    e.sort_unstable();
    assert_eq!(
        s, e,
        "unbalanced content blocks: starts={starts:?} stops={stops:?}"
    );
    let mut sorted = stops.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(
        sorted.len(),
        stops.len(),
        "duplicate content_block_stop: {stops:?}"
    );
}

fn upstream(req: &ir::Request) -> Map<String, Value> {
    AnthropicAdapter::new().encode_request(req, "claude-x", &Map::new())
}

fn decode_am(body: Value) -> ir::Request {
    am::decode_request(body.as_object().unwrap()).expect("anthropic request decodes")
}

fn tool_open(index: i64, id: &str, name: &str) -> dl::IRStreamDelta {
    dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
        index,
        id: id.to_string(),
        name: name.to_string(),
        builtin: None,
        block_type: ir::ToolUseBlockType::ToolUse,
    })
}

fn server_open(index: i64, id: &str, name: &str) -> dl::IRStreamDelta {
    dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
        index,
        id: id.to_string(),
        name: name.to_string(),
        builtin: Some(name.to_string()),
        block_type: ir::ToolUseBlockType::ServerToolUse,
    })
}

fn args(index: i64, fragment: &str) -> dl::IRStreamDelta {
    dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
        index,
        args_fragment: fragment.to_string(),
    })
}

fn close(index: i64) -> dl::IRStreamDelta {
    dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index })
}

fn server_result(index: i64, id: &str) -> dl::IRStreamDelta {
    dl::IRStreamDelta::ServerToolResultDelta(dl::ServerToolResultDelta {
        index,
        block: json!({"type": "web_search_tool_result", "tool_use_id": id, "content": []})
            .as_object()
            .unwrap()
            .clone(),
        builtin: Some("web_search".to_string()),
    })
}

#[test]
fn server_call_closes_deferred_text_block_first() {
    let frames = render(vec![
        dl::IRStreamDelta::StreamStart(dl::StreamStart {
            model: "claude-x".into(),
            ..Default::default()
        }),
        tool_open(1, "toolu_grep", "Grep"),
        dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "Searching now.".into(),
        }),
        server_open(3, "srvtoolu_1", "web_search"),
        args(3, r#"{"query": "x"}"#),
        close(3),
        server_result(3, "srvtoolu_1"),
        dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            prompt: 10,
            output: 5,
            ..Default::default()
        }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    assert_blocks_balanced(&frames);
    let pairs: Vec<(String, i64)> = frames
        .iter()
        .filter(|f| {
            matches!(
                f["type"].as_str(),
                Some("content_block_start" | "content_block_stop")
            )
        })
        .map(|f| {
            (
                f["type"].as_str().unwrap().to_string(),
                f["index"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("content_block_start".into(), 0),
            ("content_block_stop".into(), 0),
            ("content_block_start".into(), 1),
            ("content_block_stop".into(), 1),
            ("content_block_start".into(), 2),
            ("content_block_stop".into(), 2),
            ("content_block_start".into(), 3),
            ("content_block_stop".into(), 3),
        ]
    );
    let kinds: std::collections::BTreeMap<i64, String> = frames
        .iter()
        .filter(|f| f["type"].as_str() == Some("content_block_start"))
        .map(|f| {
            (
                f["index"].as_i64().unwrap(),
                f["content_block"]["type"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(kinds[&2], "server_tool_use");
    assert_eq!(kinds[&3], "web_search_tool_result");
    let texts: Vec<&str> = frames
        .iter()
        .filter(|f| f.get("type").and_then(Value::as_str) == Some("content_block_delta"))
        .filter(|f| f["delta"]["type"].as_str() == Some("text_delta"))
        .filter_map(|f| f["delta"]["text"].as_str())
        .collect();
    assert_eq!(texts, vec!["Searching now."]);
}

#[test]
fn server_call_does_not_stamp_signature_on_the_result_block() {
    let frames = render(vec![
        dl::IRStreamDelta::StreamStart(dl::StreamStart {
            model: "claude-x".into(),
            ..Default::default()
        }),
        tool_open(0, "toolu_grep", "Grep"),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "pondering".into(),
            signature: Some("sig-abc".into()),
            ..Default::default()
        }),
        server_open(1, "srvtoolu_1", "web_search"),
        close(1),
        server_result(1, "srvtoolu_1"),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    assert_blocks_balanced(&frames);
    let kinds: std::collections::BTreeMap<i64, String> = frames
        .iter()
        .filter(|f| f["type"].as_str() == Some("content_block_start"))
        .map(|f| {
            (
                f["index"].as_i64().unwrap(),
                f["content_block"]["type"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(kinds[&1], "thinking");
    assert_eq!(kinds[&2], "server_tool_use");
    assert_eq!(kinds[&3], "web_search_tool_result");
    let sigs: Vec<(i64, String)> = frames
        .iter()
        .filter(|f| f.get("type").and_then(Value::as_str) == Some("content_block_delta"))
        .filter(|f| f["delta"]["type"].as_str() == Some("signature_delta"))
        .map(|f| {
            (
                f["index"].as_i64().unwrap(),
                f["delta"]["signature"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        sigs,
        vec![(1, "sig-abc".to_string())],
        "signature stamped on the wrong block: {sigs:?} (blocks: {kinds:?})"
    );
}

#[test]
fn result_without_a_buffered_call_is_dropped_and_blocks_stay_balanced() {
    let frames = render(vec![
        dl::IRStreamDelta::StreamStart(dl::StreamStart { model: "claude-x".into(), ..Default::default() }),
        tool_open(0, "toolu_grep", "Grep"),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "Searching now.".into() }),
        dl::IRStreamDelta::ServerToolResultDelta(dl::ServerToolResultDelta {
            index: 1,
            block: json!({"type": "web_search_tool_result", "tool_use_id": "srvtoolu_unknown", "content": []})
                .as_object().unwrap().clone(),
            builtin: Some("web_search".into()),
        }),
        dl::IRStreamDelta::Finish(dl::Finish { stop_reason: Some(ir::StopReason::Stop), stop_sequence: None }),
        dl::IRStreamDelta::StreamEnd,
    ]);
    assert_blocks_balanced(&frames);
    let kinds: std::collections::BTreeMap<i64, String> = frames
        .iter()
        .filter(|f| f["type"].as_str() == Some("content_block_start"))
        .map(|f| {
            (
                f["index"].as_i64().unwrap(),
                f["content_block"]["type"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(kinds.get(&0).map(String::as_str), Some("tool_use"));
    assert_eq!(kinds.get(&1).map(String::as_str), Some("text"));
    assert_eq!(kinds.len(), 2);
    let texts: Vec<&str> = frames
        .iter()
        .filter(|f| f.get("type").and_then(Value::as_str) == Some("content_block_delta"))
        .filter(|f| f["delta"]["type"].as_str() == Some("text_delta"))
        .filter_map(|f| f["delta"]["text"].as_str())
        .collect();
    assert_eq!(texts, vec!["Searching now."]);
}

#[test]
fn null_content_assistant_turn_is_preserved() {
    let req = decode_am(json!({
        "model": "claude-x", "max_tokens": 10,
        "messages": [{"role": "assistant", "content": null}, {"role": "user", "content": "hi"}],
    }));
    assert_eq!(req.messages.len(), 2);
    assert_eq!(req.messages[0].role, ir::Role::Assistant);
    assert_eq!(req.messages[1].role, ir::Role::User);
    let body = OpenAIAdapter::new().encode_request(&req, "gpt-x", &Map::new());
    let roles: Vec<&str> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["role"].as_str())
        .collect();
    assert!(roles.contains(&"assistant"), "{roles:?}");
    assert!(roles.contains(&"user"), "{roles:?}");
}

#[test]
fn null_content_assistant_turn_keeps_the_following_tool_turn() {
    let req = decode_am(json!({
        "model": "claude-x", "max_tokens": 10,
        "messages": [
            {"role": "user", "content": "do it"},
            {"role": "assistant", "content": null},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "f", "input": {}}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]},
        ],
    }));
    let roles: Vec<ir::Role> = req.messages.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        vec![
            ir::Role::User,
            ir::Role::Assistant,
            ir::Role::Assistant,
            ir::Role::User
        ]
    );
}

#[test]
fn base64_image_without_data_is_dropped() {
    let req = decode_am(json!({
        "model": "claude-x", "max_tokens": 10,
        "messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64"}},
            {"type": "text", "text": "describe"}]}],
    }));
    let body = serde_json::to_string(&upstream(&req)).unwrap();
    assert!(
        !body.contains("\"data\": null") && !body.contains("\"data\":null"),
        "{body}"
    );
    assert!(!body.contains("\"type\": \"image\""), "{body}");
    let texts: Vec<String> = req.messages[0]
        .parts
        .iter()
        .filter_map(|p| match p {
            ir::Part::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec!["describe"]);
}

#[test]
fn url_and_file_images_without_a_reference_are_dropped() {
    for source in [
        json!({"type": "url"}),
        json!({"type": "file"}),
        json!({"type": "url", "url": ""}),
        json!({"type": "file", "file_id": null}),
    ] {
        let req = decode_am(json!({
            "model": "claude-x", "max_tokens": 10,
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": source},
                {"type": "text", "text": "describe"}]}],
        }));
        let body = serde_json::to_string(&upstream(&req)).unwrap();
        assert!(!body.contains("\"type\": \"image\""), "{source} -> {body}");
        assert!(!body.contains("\"data\": null"), "{source}");
    }
}

#[test]
fn tool_result_image_without_data_is_dropped() {
    let req = decode_am(json!({
        "model": "claude-x", "max_tokens": 10,
        "messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": [
                {"type": "image", "source": {"type": "base64"}}]}]}],
    }));
    let ir::Part::ToolResult(tr) = &req.messages[0].parts[0] else {
        panic!("expected tool_result")
    };
    assert!(tr.images.is_empty());
    let body = serde_json::to_string(&upstream(&req)).unwrap();
    assert!(!body.contains("\"data\": null"), "{body}");
}

#[test]
fn a_well_formed_image_still_round_trips() {
    let req = decode_am(json!({
        "model": "claude-x", "max_tokens": 10,
        "messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64",
                                         "media_type": "image/jpeg",
                                         "data": "aGk="}}]}],
    }));
    let ir::Part::Image(img) = &req.messages[0].parts[0] else {
        panic!("expected image")
    };
    assert_eq!(img.b64.as_deref(), Some("aGk="));
    assert_eq!(img.mime, "image/jpeg");
    let body = upstream(&req);
    assert_eq!(
        body["messages"][0]["content"][0]["source"],
        json!({
            "type": "base64", "media_type": "image/jpeg", "data": "aGk="
        })
    );
}

#[test]
fn null_tool_use_name_is_coerced() {
    let req = decode_am(json!({
        "model": "claude-x", "max_tokens": 10,
        "messages": [{"role": "assistant", "content": [
            {"type": "tool_use", "id": "t1", "name": null, "input": {}}]}],
    }));
    let ir::Part::ToolUse(p) = &req.messages[0].parts[0] else {
        panic!("expected tool_use")
    };
    assert_eq!(p.name, "");
    assert_eq!(upstream(&req)["messages"][0]["content"][0]["name"], "");
}

#[test]
fn null_tool_definition_name_and_description_are_coerced() {
    let req = decode_am(json!({
        "model": "claude-x", "max_tokens": 10,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"name": null, "description": null,
                   "input_schema": {"type": "object"}}],
    }));
    assert_eq!(req.tools[0].name, "");
    assert_eq!(req.tools[0].description, "");
    assert_eq!(upstream(&req)["tools"][0]["name"], "");
    assert_eq!(upstream(&req)["tools"][0]["description"], "");
}

#[test]
fn null_named_tool_choice_is_coerced() {
    let req = decode_am(json!({
        "model": "claude-x", "max_tokens": 10,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"name": "f", "description": "d",
                   "input_schema": {"type": "object"}}],
        "tool_choice": {"type": "tool", "name": null},
    }));
    assert_eq!(
        upstream(&req)["tool_choice"],
        json!({"type": "tool", "name": ""})
    );
}

#[test]
fn null_media_type_falls_back_to_png() {
    let req = decode_am(json!({
        "model": "claude-x", "max_tokens": 10,
        "messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "data": "aGk=",
                                         "media_type": null}}]}],
    }));
    let ir::Part::Image(img) = &req.messages[0].parts[0] else {
        panic!("expected image")
    };
    assert_eq!(img.mime, "image/png");
    assert_eq!(
        upstream(&req)["messages"][0]["content"][0]["source"],
        json!({
            "type": "base64", "media_type": "image/png", "data": "aGk="
        })
    );
}

#[test]
fn non_string_media_type_falls_back() {
    for mime in [json!([1]), json!(7), json!({"a": 1})] {
        let req = decode_am(json!({
            "model": "claude-x", "max_tokens": 10,
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "data": "aGk=",
                                             "media_type": mime}}]}],
        }));
        let ir::Part::Image(img) = &req.messages[0].parts[0] else {
            panic!("expected image")
        };
        assert_eq!(img.mime, "image/png", "{mime}");
    }
}

#[test]
fn null_document_media_type_falls_back_to_pdf() {
    let req = decode_am(json!({
        "model": "claude-x", "max_tokens": 10,
        "messages": [{"role": "user", "content": [
            {"type": "document", "source": {"type": "base64",
                                            "data": "JVBERi0=",
                                            "media_type": null}}]}],
    }));
    let ir::Part::Document(doc) = &req.messages[0].parts[0] else {
        panic!("expected document")
    };
    assert_eq!(doc.mime, "application/pdf");
}
