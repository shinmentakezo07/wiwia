//! Round 172 (adapter half) — Anthropic/Gemini encode and decode seams:
//! thinking_type on mode alone, file_id rendering, tool_result extra-block
//! non-duplication, tool_result image cache_control replay, Gemini zero
//! budget / input examples / usage convention. Rust twin of the adapter tests
//! in tests/test_fix_round172.py.

use serde_json::{json, Map, Value};
use wiwi_ir::types as ir;
use wiwi_providers::openai_adapter::role_parts_to_content;
use wiwi_providers::{AnthropicAdapter, GeminiAdapter, ProviderAdapter};
use wiwi_wire::anthropic_messages as am;

fn user_text(text: &str) -> ir::Message {
    ir::Message {
        role: ir::Role::User,
        parts: vec![ir::Part::Text(ir::TextPart {
            text: text.to_string(),
            cache_control: None,
        })],
    }
}

fn m(v: Value) -> Map<String, Value> {
    v.as_object().expect("object body").clone()
}

#[test]
fn anthropic_adapter_enables_thinking_on_mode_only() {
    let mut a = AnthropicAdapter::new();
    let req = ir::Request {
        model: "c".into(),
        messages: vec![user_text("x")],
        gen_params: ir::GenParams {
            thinking_type: Some("enabled".into()),
            max_tokens: Some(100),
            ..Default::default()
        },
        ..Default::default()
    };
    let body = a.encode_request(&req, "claude", &Map::new());
    assert_eq!(body["thinking"]["type"], json!("enabled"));
    assert!(body["thinking"]["budget_tokens"].as_i64().expect("budget") >= 1024);
}

#[test]
fn openai_adapter_file_id_never_becomes_corrupt_data_url() {
    let msgs = vec![ir::Message {
        role: ir::Role::User,
        parts: vec![ir::Part::Image(ir::ImagePart {
            file_id: Some("file-9".into()),
            ..Default::default()
        })],
    }];
    let mut warnings = Vec::new();
    let out = role_parts_to_content(&msgs, false, &mut warnings);
    let blob = serde_json::to_string(&out).expect("serialize");
    assert!(blob.contains("file-9"));
    assert!(!blob.contains("base64,None"));
}

#[test]
fn anthropic_tool_result_blocks_not_duplicated_into_content() {
    let body = m(json!({"model": "c", "max_tokens": 8, "messages": [{
        "role": "user",
        "content": [{"type": "tool_result", "tool_use_id": "t1",
                     "content": [{"type": "tool_reference", "name": "search"}]}]}]}));
    let r = am::decode_request(&body).expect("decode");
    match &r.messages[0].parts[0] {
        ir::Part::ToolResult(tr) => {
            assert_eq!(
                tr.extra_blocks,
                vec![json!({"type": "tool_reference", "name": "search"})]
            );
        }
        other => panic!("expected ToolResultPart, got {other:?}"),
    }
    let mut a = AnthropicAdapter::new();
    let out = a.encode_request(&r, "c", &Map::new());
    let tr_block = &out["messages"][0]["content"][0];
    let types: Vec<&str> = tr_block["content"]
        .as_array()
        .expect("content array")
        .iter()
        .filter_map(|b| b["type"].as_str())
        .collect();
    assert_eq!(types, vec!["tool_reference"]);
}

#[test]
fn anthropic_tool_result_image_keeps_cache_control_on_replay() {
    let mut a = AnthropicAdapter::new();
    let req = ir::Request {
        model: "c".into(),
        messages: vec![ir::Message {
            role: ir::Role::User,
            parts: vec![ir::Part::ToolResult(ir::ToolResultPart {
                tool_use_id: "t1".into(),
                content: "shot".into(),
                images: vec![ir::ImagePart {
                    b64: Some("AAAA".into()),
                    cache_control: Some(m(json!({"type": "ephemeral"}))),
                    ..Default::default()
                }],
                ..Default::default()
            })],
        }],
        ..Default::default()
    };
    let body = a.encode_request(&req, "claude", &Map::new());
    let blocks = body["messages"][0]["content"][0]["content"]
        .as_array()
        .expect("content blocks");
    let img = blocks
        .iter()
        .find(|b| b["type"] == json!("image"))
        .expect("image block");
    assert_eq!(img["cache_control"], json!({"type": "ephemeral"}));
}

#[test]
fn gemini_zero_budget_disables_thinking() {
    let mut a = GeminiAdapter::new();
    let req = ir::Request {
        model: "g".into(),
        messages: vec![user_text("x")],
        gen_params: ir::GenParams {
            thinking_budget: Some(0),
            ..Default::default()
        },
        ..Default::default()
    };
    let body = a.encode_request(&req, "gem-2.5", &Map::new());
    assert_eq!(
        body["generationConfig"]["thinkingConfig"],
        json!({"thinkingBudget": 0})
    );
}

#[test]
fn gemini_renders_input_examples_into_description() {
    let mut a = GeminiAdapter::new();
    let mut tool = ir::Tool::new("t", "");
    tool.input_examples = Some(vec![m(json!({"q": 1}))]);
    let req = ir::Request {
        model: "g".into(),
        messages: vec![user_text("x")],
        tools: vec![tool],
        ..Default::default()
    };
    let body = a.encode_request(&req, "gem-2.5", &Map::new());
    let desc = body["tools"][0]["functionDeclarations"][0]["description"]
        .as_str()
        .expect("description");
    assert!(desc.contains("Example inputs"));
    assert!(desc.contains("\"q\":1"));
}

#[test]
fn gemini_records_usage_convention() {
    let mut a = GeminiAdapter::new();
    let payload = json!({
        "candidates": [{"content": {"parts": [{"text": "hi"}]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 50, "cachedContentTokenCount": 20,
                          "candidatesTokenCount": 3}
    })
    .to_string();
    let turn = a.decode_response(200, payload.as_bytes());
    assert_eq!(turn.usage.cached_in_prompt, Some(true));
}
