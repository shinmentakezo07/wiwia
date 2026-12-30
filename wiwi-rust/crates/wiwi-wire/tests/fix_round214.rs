//! Round-214 regressions — port of `tests/test_fix_round214.py`.
//!
//! Pins AUDIT #618 (refusal slot: Chat/Responses encoders emit a dedicated
//! refusal instead of burying it in content) and AUDIT #619 (tool_result
//! block_type degrades to the open `*_tool_result` family at the IR boundary).

use serde_json::Value;
use wiwi_ir::types as ir;
use wiwi_wire::{openai_chat, openai_responses};

// TODO(wiwi-providers): `OpenAIAdapter.decode_response` refusal parsing is
// owned by wiwi-providers; port there when that crate's tests are wired.
#[test]
#[ignore = "cross-crate: OpenAIAdapter.decode_response lives in wiwi-providers"]
fn adapter_keeps_refusal_separate_and_mirrors_into_text() {
    let turn = ir::AssistantTurn {
        text: "I can't help with that.".into(),
        refusal: Some("I can't help with that.".into()),
        ..Default::default()
    };
    assert_eq!(turn.refusal.as_deref(), Some("I can't help with that."));
    assert_eq!(turn.text, "I can't help with that.");
}

// TODO(wiwi-providers): non-string refusal is filtered by the OpenAI adapter.
#[test]
#[ignore = "cross-crate: OpenAIAdapter.decode_response lives in wiwi-providers"]
fn adapter_ignores_non_string_refusal() {
    let turn = ir::AssistantTurn {
        text: "hi".into(),
        refusal: None,
        ..Default::default()
    };
    assert!(turn.refusal.is_none());
    assert_eq!(turn.text, "hi");
}

#[test]
fn chat_encoder_emits_refusal_slot_not_content() {
    let turn = ir::AssistantTurn {
        text: "no".into(),
        refusal: Some("no".into()),
        ..Default::default()
    };
    let out = openai_chat::encode_response(&turn, "m", "r");
    let msg = &out["choices"][0]["message"];
    assert_eq!(msg["refusal"], "no");
    assert!(
        msg["content"].is_null(),
        "content must be None when refusal is set"
    );
}

#[test]
fn chat_encoder_without_refusal_has_no_refusal_key() {
    let turn = ir::AssistantTurn {
        text: "hi".into(),
        ..Default::default()
    };
    let out = openai_chat::encode_response(&turn, "m", "r");
    let msg = out["choices"][0]["message"].as_object().unwrap();
    assert!(!msg.contains_key("refusal"));
}

#[test]
fn responses_encoder_emits_refusal_content_part() {
    let turn = ir::AssistantTurn {
        text: "no".into(),
        refusal: Some("no".into()),
        ..Default::default()
    };
    let out = openai_responses::encode_response(&turn, "m", "r");
    let output = out["output"].as_array().unwrap();
    let msg = output
        .iter()
        .find(|i| i["type"] == "message")
        .expect("message item");
    let expected = vec![serde_json::json!({"type": "refusal", "refusal": "no"})];
    assert_eq!(msg["content"], Value::Array(expected));
}

#[test]
fn tool_result_block_type_degrades() {
    for bad in ["junk", "5", "", "tool_use"] {
        let mut p = ir::ToolResultPart::new("t", "c");
        p.block_type = bad.to_string();
        p.normalize_block_type();
        assert_eq!(p.block_type, "tool_result", "bad input {bad:?}");
    }
}

#[test]
fn tool_result_block_type_open_family_kept() {
    for good in [
        "tool_result",
        "web_search_tool_result",
        "mcp_tool_result",
        "future_x_tool_result",
    ] {
        let mut p = ir::ToolResultPart::new("t", "c");
        p.block_type = good.to_string();
        p.normalize_block_type();
        assert_eq!(p.block_type, good);
    }
}
