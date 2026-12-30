//! Round 189 — the IR exported lookups are total, as their contracts say
//! (AUDIT #126): canonical_for, wire_type_for and carry_extras map or return
//! None/empty rather than raising.
//!
//! Skipped Python cases: non-string wire_type/surface/canonical and mixed-key
//! extras are Python-interpreter-specific — Rust &str and Map<String, Value>
//! rule those shapes out at the boundary, and serde_json keys are strings.

use serde_json::{json, Map, Value};
use wiwi_ir::{builtin_tools as bt, translation as tr};

#[test]
fn canonical_for_still_maps_known_spellings() {
    assert_eq!(
        bt::canonical_for("anthropic", "web_search_20250305"),
        Some("web_search")
    );
    assert_eq!(
        bt::canonical_for("openai_responses", "web_search"),
        Some("web_search")
    );
}

#[test]
fn canonical_for_still_accepts_the_versioned_anthropic_family() {
    assert_eq!(
        bt::canonical_for("anthropic", "web_search_20991231"),
        Some("web_search")
    );
}

#[test]
fn canonical_for_still_accepts_decode_aliases() {
    assert_eq!(
        bt::canonical_for("openai_responses", "web_search_preview"),
        Some("web_search")
    );
}

#[test]
fn canonical_for_unknown_string_is_none_not_an_error() {
    assert_eq!(bt::canonical_for("anthropic", "nope"), None);
    assert_eq!(bt::canonical_for("anthropic", ""), None);
    assert_eq!(bt::canonical_for("", "web_search_20250305"), None);
}

#[test]
fn wire_type_for_still_maps_known_names() {
    assert_eq!(
        bt::wire_type_for("anthropic", "web_search"),
        Some("web_search_20250305")
    );
    assert_eq!(
        bt::wire_type_for("openai_responses", "web_search"),
        Some("web_search")
    );
}

#[test]
fn wire_type_for_surface_without_a_spelling_is_none() {
    assert_eq!(bt::wire_type_for("openai_chat", "web_search"), None);
    assert_eq!(bt::wire_type_for("anthropic", "not_a_builtin"), None);
}

#[test]
fn carry_extras_honours_the_denylist() {
    let source: Map<String, Value> =
        serde_json::from_value(json!({"model": "m", "user": "u", "top_k": 3})).unwrap();
    let out = tr::carry_extras(&source, &["model"]);
    assert_eq!(out.len(), 2);
    assert!(!out.contains_key("model"));
    assert_eq!(out.get("user"), Some(&json!("u")));
}
