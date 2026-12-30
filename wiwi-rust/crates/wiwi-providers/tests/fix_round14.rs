//! Port of `tests/test_fix_round14.py` — B.AI respects client reasoning
//! effort on non-DeepSeek models.
//!
//! Pins: `reasoning_effort: "none"` on a non-DeepSeek B.AI model must never
//! be forwarded verbatim (not a valid OpenAI-compatible effort value) — it
//! becomes the `thinking: {"type": "disabled"}` toggle; named efforts
//! (low/medium/high/xhigh/max) pass through unchanged with no `thinking`
//! key; with tools + none, the strict compatible path still strips history
//! reasoning_content.

use serde_json::{json, Map, Value};
use wiwi_ir::types as ir;
use wiwi_providers::bai_adapter::BAIAdapter;
use wiwi_providers::ProviderAdapter;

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

fn bai_req(tools: bool, gen: ir::GenParams) -> ir::Request {
    let schema: Map<String, Value> = serde_json::from_value(json!({"type": "object"})).unwrap();
    ir::Request {
        model: "gpt-5.5".to_string(),
        messages: vec![
            msg(ir::Role::User, vec![text("weather?")]),
            msg(ir::Role::Assistant, vec![think("hmm"), text("checking…")]),
            msg(ir::Role::User, vec![text("more?")]),
        ],
        tools: if tools {
            vec![ir::Tool {
                name: "t".to_string(),
                description: "d".to_string(),
                parameters_json_schema: schema,
                ..Default::default()
            }]
        } else {
            vec![]
        },
        gen_params: gen,
        ..Default::default()
    }
}

fn none_gen() -> ir::GenParams {
    ir::GenParams {
        reasoning_effort: Some("none".to_string()),
        ..Default::default()
    }
}

fn encode(req: &ir::Request) -> Map<String, Value> {
    let mut params = Map::new();
    params.insert("provider_type".to_string(), json!("bai"));
    let mut ad = BAIAdapter::new();
    ad.encode_request(req, "gpt-5.5", &params)
}

#[test]
fn plain_bai_model_none_disables_thinking() {
    let body = encode(&bai_req(false, none_gen()));
    assert!(
        !body.contains_key("reasoning_effort"),
        "'none' must never be forwarded as an effort string"
    );
    assert_eq!(body["thinking"], json!({"type": "disabled"}));
}

#[test]
fn plain_bai_model_none_with_tools_disables_and_strips_history() {
    let body = encode(&bai_req(true, none_gen()));
    assert!(!body.contains_key("reasoning_effort"));
    assert_eq!(body["thinking"], json!({"type": "disabled"}));
    for m in body["messages"].as_array().unwrap() {
        assert!(m.get("reasoning_content").is_none(), "leaked: {m}");
    }
}

#[test]
fn plain_bai_model_forwards_named_efforts() {
    for effort in ["low", "medium", "high", "xhigh", "max"] {
        let gen = ir::GenParams {
            reasoning_effort: Some(effort.to_string()),
            ..Default::default()
        };
        let body = encode(&bai_req(false, gen));
        assert_eq!(body["reasoning_effort"], json!(effort), "effort {effort}");
        assert!(!body.contains_key("thinking"), "effort {effort}");
    }
}

#[test]
fn plain_bai_model_no_effort_no_reasoning_keys() {
    let body = encode(&bai_req(false, ir::GenParams::default()));
    assert!(!body.contains_key("reasoning_effort"));
    assert!(!body.contains_key("thinking"));
}
