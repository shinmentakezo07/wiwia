use super::*;

#[test]
fn canonical_roundtrip() {
    assert_eq!(
        canonical_for("anthropic", "web_search_20250305"),
        Some("web_search")
    );
    // Versioned family decodes without a registry change.
    assert_eq!(
        canonical_for("anthropic", "web_search_20299999"),
        Some("web_search")
    );
    assert_eq!(
        canonical_for("openai_responses", "web_search"),
        Some("web_search")
    );
    // bm25 claims the ambiguous Responses spelling first.
    assert_eq!(
        canonical_for("openai_responses", "tool_search"),
        Some("tool_search_bm25")
    );
    assert_eq!(
        canonical_for("anthropic", "tool_search_tool_regex_20251119"),
        Some("tool_search_regex")
    );
    assert_eq!(
        canonical_for("anthropic", "tool_search_tool_bm25"),
        Some("tool_search_bm25")
    );
    assert_eq!(
        canonical_for("anthropic", "tool_search_tool_regex"),
        Some("tool_search_regex")
    );
    // Legacy alias decodes.
    assert_eq!(
        canonical_for("openai_responses", "web_search_preview"),
        Some("web_search")
    );
    assert_eq!(canonical_for("openai_chat", "web_search"), None);
    assert_eq!(canonical_for("gemini", "google_search"), Some("web_search"));
}

#[test]
fn wire_type_roundtrip() {
    assert_eq!(
        wire_type_for("anthropic", "web_search"),
        Some("web_search_20250305")
    );
    assert_eq!(wire_type_for("openai_chat", "web_search"), None);
    assert_eq!(wire_type_for("nope", "web_search"), None);
}

#[test]
fn builtin_names() {
    assert!(is_builtin_name("web_search"));
    assert!(is_builtin_name("tool_search_bm25"));
    assert!(!is_builtin_name("not_a_builtin"));
}

#[test]
fn registry_iteration_preserves_declaration_order() {
    let canonicals: Vec<&str> = builtin_tool_types().keys().copied().collect();
    assert_eq!(
        canonicals,
        ["web_search", "tool_search_bm25", "tool_search_regex"]
    );
}

#[test]
fn passthrough_guards() {
    use serde_json::json;
    let mut cfg = serde_json::Map::new();
    cfg.insert(WIRE_TYPE_KEY.to_string(), json!("code_execution_20250522"));
    cfg.insert(WIRE_SURFACE_KEY.to_string(), json!("anthropic"));
    assert_eq!(
        passthrough_wire_type("anthropic", Some(&cfg)),
        Some("code_execution_20250522")
    );
    assert_eq!(passthrough_wire_type("gemini", Some(&cfg)), None);
    assert_eq!(passthrough_wire_type("anthropic", None), None);
}
