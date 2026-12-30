//! Port of `tests/test_fix_round12.py` — the B.AI built-in provider
//! adapter.
//!
//! Pins: `bai` is a first-class provider type (config + registry); the
//! adapter speaks the OpenAI Chat wire (bearer headers, /chat/completions
//! URL, OpenAI-shaped encode/decode); history assistant messages never
//! carry `reasoning_content` (B.AI is an OpenAI-compatible gateway, not
//! native OpenAI) while `reasoning_effort` IS forwarded; and streaming
//! decode (text, reasoning, tool lifecycle, usage, [DONE]) rides on the
//! OpenAI adapter for B.AI-shaped payloads.
//!
//! Skipped (recorded in the port report): `_default_base_url` and the
//! BUILTIN_PROVIDER_TYPES catalog card (wiwi-router ownership); the final
//! ChatStreamEncoder render of the decoded stream (wiwi-wire) — the
//! adapter-owned delta-legality assertions are kept.

use serde_json::{json, Map, Value};
use wiwi_config::models::PROVIDER_TYPES;
use wiwi_ir::types as ir;
use wiwi_providers::bai_adapter::BAIAdapter;
use wiwi_providers::base::ProviderKeyRef;
use wiwi_providers::registry::get_adapter;
use wiwi_providers::ProviderAdapter;
use wiwi_streaming::IRStreamDelta;

fn text(t: &str) -> ir::Part {
    ir::Part::Text(ir::TextPart {
        text: t.to_string(),
        cache_control: None,
    })
}

fn think(t: &str) -> ir::Part {
    ir::Part::Thinking(ir::ThinkingPart {
        text: t.to_string(),
        ..Default::default()
    })
}

fn msg(role: ir::Role, parts: Vec<ir::Part>) -> ir::Message {
    ir::Message { role, parts }
}

fn bai_params() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("provider_type".to_string(), json!("bai"));
    m
}

fn bai_request(gen: ir::GenParams) -> ir::Request {
    ir::Request {
        model: "bai-model".to_string(),
        messages: vec![
            msg(ir::Role::System, vec![text("be brief")]),
            msg(ir::Role::User, vec![text("hi")]),
        ],
        gen_params: gen,
        ..Default::default()
    }
}

fn encode(req: &ir::Request) -> Map<String, Value> {
    let mut ad = BAIAdapter::new();
    ad.encode_request(req, "my-model", &bai_params())
}

fn chunk(delta: Value) -> String {
    json!({"choices": [{"index": 0, "delta": delta}]}).to_string()
}

fn finish_chunk(reason: &str) -> String {
    json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]}).to_string()
}

fn kinds(out: &[IRStreamDelta]) -> Vec<&'static str> {
    out.iter().map(|d| d.type_name()).collect()
}

// -- registration ----------------------------------------------------------

#[test]
fn bai_in_provider_types() {
    assert!(PROVIDER_TYPES.contains(&"bai"));
}

#[test]
fn registry_returns_bai_adapter() {
    let a = get_adapter("bai").expect("bai must resolve to an adapter");
    assert_eq!(a.provider_type(), "bai");
}

// -- request encoding ------------------------------------------------------

#[test]
fn encode_request_basic_shape() {
    let body = encode(&bai_request(ir::GenParams::default()));
    assert_eq!(body["model"], json!("my-model"));
    assert_eq!(body["stream"], json!(false));
    let roles: Vec<&str> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["system", "user"]);
    assert_eq!(body["messages"][1]["content"], json!("hi"));
}

#[test]
fn encode_request_omits_history_reasoning_content() {
    let req = ir::Request {
        model: "bai-model".to_string(),
        messages: vec![
            msg(ir::Role::User, vec![text("hi")]),
            msg(ir::Role::Assistant, vec![think("hmm"), text("hello")]),
            msg(ir::Role::User, vec![text("more")]),
        ],
        ..Default::default()
    };
    let body = encode(&req);
    for m in body["messages"].as_array().unwrap() {
        assert!(m.get("reasoning_content").is_none(), "leaked: {m}");
    }
    assert_eq!(body["messages"][1]["content"], json!("hello"));
}

#[test]
fn encode_request_forwards_reasoning_effort() {
    let gen = ir::GenParams {
        reasoning_effort: Some("high".to_string()),
        ..Default::default()
    };
    let body = encode(&bai_request(gen));
    assert_eq!(body["reasoning_effort"], json!("high"));
}

#[test]
fn encode_request_maps_thinking_budget_to_effort() {
    let gen = ir::GenParams {
        thinking_budget: Some(32_000),
        ..Default::default()
    };
    let body = encode(&bai_request(gen));
    assert_eq!(body["reasoning_effort"], json!("high"));
}

#[test]
fn encode_request_no_reasoning_by_default() {
    let body = encode(&bai_request(ir::GenParams::default()));
    assert!(!body.contains_key("reasoning_effort"));
    assert!(!body.contains_key("reasoning"));
}

#[test]
fn encode_request_tools_and_tool_choice() {
    let schema: Map<String, Value> = serde_json::from_value(json!({
        "type": "object", "properties": {"city": {"type": "string"}}}))
    .unwrap();
    let req = ir::Request {
        model: "bai-model".to_string(),
        messages: vec![msg(ir::Role::User, vec![text("weather?")])],
        tools: vec![ir::Tool {
            name: "get_weather".to_string(),
            description: "Get weather".to_string(),
            parameters_json_schema: schema,
            ..Default::default()
        }],
        tool_choice: Some(ir::ToolChoice::Auto),
        ..Default::default()
    };
    let body = encode(&req);
    assert_eq!(body["tools"][0]["function"]["name"], json!("get_weather"));
    assert_eq!(body["tool_choice"], json!("auto"));
}

#[test]
fn encode_request_stream_options_only_when_client_asked() {
    let body = encode(&bai_request(ir::GenParams::default()));
    assert!(!body.contains_key("stream_options"));
}

#[test]
fn encode_request_extra_body_passes_through() {
    // Python: test_encode_request_rejects_extra_body_kept (deployment
    // extra_body passes through, setdefault semantics).
    let mut params = bai_params();
    params.insert("extra_body".to_string(), json!({"user": "u-42"}));
    let mut ad = BAIAdapter::new();
    let body = ad.encode_request(&bai_request(ir::GenParams::default()), "my-model", &params);
    assert_eq!(body["user"], json!("u-42"));
}

#[test]
fn headers_use_bearer_auth() {
    let h = BAIAdapter::new().headers(&ProviderKeyRef::new("main", "sk-bai-test"));
    assert_eq!(h["Authorization"], "Bearer sk-bai-test");
}

#[test]
fn build_url_appends_chat_completions() {
    let a = BAIAdapter::new();
    assert_eq!(
        a.build_url("https://api.b.ai/v1", "m", false),
        "https://api.b.ai/v1/chat/completions"
    );
    assert_eq!(
        a.build_url("https://api.b.ai/v1/", "m", true),
        "https://api.b.ai/v1/chat/completions"
    );
}

// -- response decoding -----------------------------------------------------

#[test]
fn decode_response_text_and_usage() {
    let body = json!({
        "id": "chatcmpl-x", "object": "chat.completion",
        "choices": [{"index": 0,
                     "message": {"role": "assistant", "content": "Hello!"},
                     "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 12, "completion_tokens": 8, "total_tokens": 20}
    });
    let mut ad = BAIAdapter::new();
    let turn = ad.decode_response(200, body.to_string().as_bytes());
    assert_eq!(turn.text, "Hello!");
    assert_eq!(turn.stop_reason.as_str(), "stop");
    assert_eq!(turn.usage.prompt_tokens, 12);
    assert_eq!(turn.usage.completion_tokens, 8);
    assert!(turn.tool_calls.is_empty());
}

#[test]
fn decode_response_reasoning_and_tool_calls() {
    let body = json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "reasoning_content": "thinking about it",
                "tool_calls": [{
                    "id": "call_01", "type": "function",
                    "function": {"name": "get_weather",
                                 "arguments": r#"{"city":"Shenzhen"}"#},
                }],
            },
            "finish_reason": "tool_calls",
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5,
                  "completion_tokens_details": {"reasoning_tokens": 3}},
    });
    let mut ad = BAIAdapter::new();
    let turn = ad.decode_response(200, body.to_string().as_bytes());
    assert_eq!(turn.thinking[0].text, "thinking about it");
    assert_eq!(turn.stop_reason.as_str(), "tool_call");
    assert_eq!(turn.tool_calls[0].name, "get_weather");
    assert_eq!(
        turn.tool_calls[0].args.get("city"),
        Some(&json!("Shenzhen"))
    );
    assert_eq!(turn.usage.reasoning_tokens, 3);
}

// -- streaming decoding ----------------------------------------------------

#[test]
fn stream_text_and_reasoning_deltas() {
    let mut a = BAIAdapter::new();
    let out = a.decode_stream_event(
        "",
        &json!({"choices": [{"delta": {"content": "Hi", "reasoning_content": "hmm"}}]}).to_string(),
    );
    assert!(out
        .iter()
        .any(|d| matches!(d, IRStreamDelta::TextDelta(t) if t.text == "Hi")));
    assert!(out
        .iter()
        .any(|d| matches!(d, IRStreamDelta::ThinkingDelta(t) if t.text == "hmm")));
}

#[test]
fn stream_tool_call_open_args_close() {
    let mut a = BAIAdapter::new();
    let mut out = Vec::new();
    out.extend(a.decode_stream_event(
        "",
        &chunk(json!({"tool_calls": [
        {"index": 0, "id": "call_1", "type": "function",
         "function": {"name": "f", "arguments": ""}}]})),
    ));
    out.extend(a.decode_stream_event(
        "",
        &chunk(json!({"tool_calls": [
        {"index": 0, "function": {"arguments": r#"{"x":"#}}]})),
    ));
    out.extend(a.decode_stream_event(
        "",
        &chunk(json!({"tool_calls": [
        {"index": 0, "function": {"arguments": "1}"}}]})),
    ));
    out.extend(a.decode_stream_event("", &finish_chunk("tool_calls")));
    let ks = kinds(&out);
    assert_eq!(ks.iter().filter(|k| **k == "ToolCallOpen").count(), 1);
    assert_eq!(ks.iter().filter(|k| **k == "ToolCallArgsDelta").count(), 2);
    assert_eq!(ks.iter().filter(|k| **k == "ToolCallClose").count(), 1);
    let open = out
        .iter()
        .find_map(|d| match d {
            IRStreamDelta::ToolCallOpen(o) => Some(o),
            _ => None,
        })
        .unwrap();
    assert_eq!(open.id, "call_1");
    assert_eq!(open.name, "f");
    let args: String = out
        .iter()
        .filter_map(|d| match d {
            IRStreamDelta::ToolCallArgsDelta(x) => Some(x.args_fragment.clone()),
            _ => None,
        })
        .collect();
    let parsed: Map<String, Value> = serde_json::from_str(&args).unwrap();
    assert_eq!(parsed.get("x"), Some(&json!(1)));
    assert!(matches!(
        out.last(),
        Some(IRStreamDelta::Finish(f)) if f.stop_reason == Some(ir::StopReason::ToolCall)
    ));
}

#[test]
fn stream_usage_final_and_done() {
    let mut a = BAIAdapter::new();
    let out = a.decode_stream_event(
        "",
        &json!({"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": 3,
                  "prompt_tokens_details": {"cached_tokens": 2}}})
        .to_string(),
    );
    assert_eq!(out.len(), 1);
    match &out[0] {
        IRStreamDelta::UsageFinal(u) => {
            assert_eq!((u.prompt, u.cached, u.reasoning, u.output), (7, 2, 0, 3));
            assert_eq!(u.cached_in_prompt, Some(true));
        }
        _ => panic!("expected a single UsageFinal, got {:?}", kinds(&out)),
    }
    let done = a.decode_stream_event("", "[DONE]");
    assert_eq!(done.len(), 1);
    assert!(matches!(done[0], IRStreamDelta::StreamEnd));
}

#[test]
fn stream_full_pass_is_legal_ir() {
    // The adapter-owned half of test_stream_full_pass_roundtrip_via_wire: a
    // complete B.AI SSE sequence decodes into a legal IR delta sequence.
    // (The ChatStreamEncoder render half is wiwi-wire's contract.)
    let mut a = BAIAdapter::new();
    let mut deltas = Vec::new();
    for data in [
        json!({"choices": [{"delta": {"reasoning_content": "hmm"}}]}).to_string(),
        json!({"choices": [{"delta": {"content": "Hi"}}]}).to_string(),
        json!({"choices": [], "usage": {"prompt_tokens": 4, "completion_tokens": 2}}).to_string(),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}).to_string(),
        "[DONE]".to_string(),
    ] {
        deltas.extend(a.decode_stream_event("", &data));
    }
    let ks = kinds(&deltas);
    assert_eq!(ks.iter().filter(|k| **k == "UsageFinal").count(), 1);
    let usage_pos = ks.iter().position(|k| *k == "UsageFinal").unwrap();
    let last_text = ks.iter().rposition(|k| *k == "TextDelta").unwrap();
    assert!(
        usage_pos > last_text,
        "UsageFinal must follow the last text: {ks:?}"
    );
    let n = ks.len();
    assert!(n >= 2);
    assert_eq!(ks[n - 2], "Finish");
    assert_eq!(ks[n - 1], "StreamEnd");
}
