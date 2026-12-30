//! Round 187 — a malformed `top_k` is reported as malformed, not unsupported.
//! Rust twin of `tests/test_fix_round187.py`.
//!
//! Note: Rust's IR types `GenParams.top_k` as `Option<i64>`, so the Python
//! test's uncoercible string value is unrepresentable here. The IFM half is
//! pinned with an integer value (the field is carried without the "no
//! equivalent" warning); the OpenAI control is ported verbatim.

use serde_json::Map;
use wiwi_ir::types as ir;
use wiwi_providers::base::{ProviderAdapter, WarningChannel};
use wiwi_providers::ifm_adapter::IFMAdapter;
use wiwi_providers::openai_adapter::OpenAIAdapter;

const MODEL: &str = "IFM/K2-Horizon-375B-A23B";

fn req(top_k: Option<i64>) -> ir::Request {
    ir::Request {
        model: MODEL.to_string(),
        messages: vec![ir::Message {
            role: ir::Role::User,
            parts: vec![ir::Part::Text(ir::TextPart {
                text: "hi".to_string(),
                cache_control: None,
            })],
        }],
        gen_params: ir::GenParams {
            top_k,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn an_adapter_without_supports_top_k_still_calls_it_unsupported() {
    let mut adapter = OpenAIAdapter::new();
    let body = adapter.encode_request(&req(Some(20)), MODEL, &Map::new());
    assert!(!body.contains_key("top_k"));
    let warnings = adapter.translation_warnings();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("no Chat Completions equivalent")),
        "{warnings:?}"
    );
}

#[test]
fn ifm_accepts_an_integer_top_k_without_the_no_equivalent_warning() {
    let mut adapter = IFMAdapter::new();
    let body = adapter.encode_request(&req(Some(20)), MODEL, &Map::new());
    assert_eq!(body.get("top_k"), Some(&serde_json::json!(20)));
    let warnings = adapter.translation_warnings();
    assert!(
        !warnings
            .iter()
            .any(|w| w.contains("no Chat Completions equivalent")),
        "{warnings:?}"
    );
}
