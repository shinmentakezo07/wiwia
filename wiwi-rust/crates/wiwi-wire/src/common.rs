//! Port of the shared wire-codec helpers that Python kept in
//! `wiwi/wire/openai_chat.py` and cross-imported. Hoisted into `common` so
//! the codec modules (openai_chat, openai_responses, anthropic_messages,
//! openai_completions) stay independent of each other in the Rust crate —
//! the Python cross-imports (`from wiwi.wire.openai_chat import ...`) map to
//! `use crate::common::*`.

use serde_json::Value;

/// Port of `DialectError` — a decode failure caused by a malformed caller
/// body (maps to HTTP 400, not a gateway 500).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct DialectError(pub String);

impl DialectError {
    pub fn new(msg: impl Into<String>) -> Self {
        DialectError(msg.into())
    }
}

/// Port of `_str_or_empty` — coerce a decoded text field to `str`, mapping
/// junk to `""` (AUDIT #184).
pub fn str_or_empty(raw: &Value) -> String {
    raw.as_str().unwrap_or("").to_string()
}

/// Port of `_legacy_call_id` — deterministic synthetic call id for the legacy
/// `functions` protocol (the wire carries no id; the same name on both sides
/// pairs, which is exactly the association the legacy wire encodes).
pub fn legacy_call_id(name: &str) -> String {
    format!("call_legacy_{name}")
}

/// Port of `_max_token_cap` — resolve the output-token cap, preferring
/// `max_tokens` (a usable value — including `0` — wins; UPDATE.md §6.2).
pub fn max_token_cap(body: &serde_json::Map<String, Value>) -> Option<i64> {
    let primary = body.get("max_tokens").and_then(wiwi_ir::coerce_int);
    if primary.is_some() {
        return primary;
    }
    body.get("max_completion_tokens")
        .and_then(wiwi_ir::coerce_int)
}

/// Port of `_stop_list` — normalize a decoded `stop` field to the
/// `Vec<String>` the IR types. A bare string is ONE sequence, not one per
/// character; non-string items inside a list are dropped (AUDIT #127/#185).
pub fn stop_list(raw: &Value) -> Vec<String> {
    match raw {
        Value::String(s) => vec![s.clone()],
        Value::Array(items) => items
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stop_list_shapes() {
        assert_eq!(stop_list(&json!("end")), vec!["end"]);
        assert_eq!(stop_list(&json!(["a", 1, "b"])), vec!["a", "b"]);
        assert_eq!(stop_list(&json!(true)), Vec::<String>::new());
        assert_eq!(stop_list(&json!(null)), Vec::<String>::new());
    }

    #[test]
    fn token_cap_prefers_usable_primary() {
        let body: serde_json::Map<String, Value> =
            serde_json::from_value(json!({"max_tokens": 0, "max_completion_tokens": 512})).unwrap();
        assert_eq!(max_token_cap(&body), Some(0));
        let body: serde_json::Map<String, Value> =
            serde_json::from_value(json!({"max_tokens": "junk", "max_completion_tokens": 512}))
                .unwrap();
        assert_eq!(max_token_cap(&body), Some(512));
        let body: serde_json::Map<String, Value> = serde_json::from_value(json!({})).unwrap();
        assert_eq!(max_token_cap(&body), None);
    }

    #[test]
    fn str_coercion() {
        assert_eq!(str_or_empty(&json!("x")), "x");
        assert_eq!(str_or_empty(&json!(7)), "");
        assert_eq!(str_or_empty(&Value::Null), "");
    }
}
