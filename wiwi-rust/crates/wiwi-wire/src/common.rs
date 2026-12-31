//! Port of the shared wire-codec helpers that Python kept in
//! `wiwi/wire/openai_chat.py` and cross-imported. Hoisted into `common` so
//! the codec modules (openai_chat, openai_responses, anthropic_messages,
//! openai_completions) stay independent of each other in the Rust crate —
//! the Python cross-imports (`from wiwi.wire.openai_chat import ...`) map to
//! `use crate::common::*`.

use serde_json::{Map, Value};
use wiwi_ir::translation as tr;

/// Unix seconds (`int(time.time())`), shared by the wire encoders.
pub(crate) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Frame one JSON value as an SSE `data:` event.
pub(crate) fn sse_json(value: &Value) -> Vec<u8> {
    wiwi_streaming::sse::sse_frame("", &serde_json::to_vec(value).unwrap_or_default(), None)
}

/// OpenAI-shaped error envelope shared by the Chat and Completions streams:
/// `{"error": {"message", "type", "code"}}` (`code` mirrors the type).
pub(crate) fn openai_error_body(etype: &str, message: &str) -> Map<String, Value> {
    let mut error = Map::new();
    error.insert("message".to_string(), Value::String(message.to_string()));
    error.insert("type".to_string(), Value::String(etype.to_string()));
    error.insert("code".to_string(), Value::String(etype.to_string()));
    let mut body = Map::new();
    body.insert("error".to_string(), Value::Object(error));
    body
}

/// Non-empty string coercion shared by decode guards: junk/empty reads as
/// absent (AUDIT #184's sibling).
pub(crate) fn non_empty_str(raw: Option<&Value>) -> Option<&str> {
    raw.and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// Port of the shared `model` requirement: a non-empty string.
pub(crate) fn required_model(body: &Map<String, Value>) -> Result<&str, DialectError> {
    body.get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| DialectError::new("'model' is required"))
}

/// Port of the shared `n` guard: absent (null) or 1 only.
pub(crate) fn check_single_choice(body: &Map<String, Value>) -> Result<(), DialectError> {
    if let Some(n) = body.get("n") {
        if !(n.is_null() || n.as_f64() == Some(1.0) || *n == Value::Bool(true)) {
            return Err(DialectError::new(
                "'n' must be 1 (multiple choices unsupported)",
            ));
        }
    }
    Ok(())
}

/// Port of `stream_options.include_usage` — absent options/field reads false.
pub(crate) fn stream_include_usage(body: &Map<String, Value>) -> bool {
    tr::wire_bool(
        body.get("stream_options")
            .and_then(Value::as_object)
            .and_then(|o| o.get("include_usage"))
            .unwrap_or(&Value::Null),
    )
}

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

/// Port of `_max_token_cap` — resolve the output-token cap, preferring a
/// usable `max_tokens` (a usable value — including `0` — wins; UPDATE.md
/// §6.2).
///
/// `max_completion_tokens` is the newer alias. Presence and usability
/// differ: selecting on presence would pick `max_tokens` first and then let a
/// non-numeric value coerce to `None`, discarding a good alias beside it.
/// Resolve to an int first, and only consult the alias when that is genuinely
/// `None`. An integer out of range is an error here (`check_output_cap`,
/// AUDIT #629).
pub fn max_token_cap(body: &Map<String, Value>) -> Result<Option<i64>, DialectError> {
    let primary = tr::wire_output_cap(body.get("max_tokens").unwrap_or(&Value::Null), "max_tokens")
        .map_err(DialectError::new)?;
    if primary.is_some() {
        return Ok(primary);
    }
    tr::wire_output_cap(
        body.get("max_completion_tokens").unwrap_or(&Value::Null),
        "max_completion_tokens",
    )
    .map_err(DialectError::new)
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
        assert_eq!(max_token_cap(&body).unwrap(), Some(0));
        let body: serde_json::Map<String, Value> =
            serde_json::from_value(json!({"max_tokens": "junk", "max_completion_tokens": 512}))
                .unwrap();
        assert_eq!(max_token_cap(&body).unwrap(), Some(512));
        let body: serde_json::Map<String, Value> = serde_json::from_value(json!({})).unwrap();
        assert_eq!(max_token_cap(&body).unwrap(), None);
        let body: serde_json::Map<String, Value> =
            serde_json::from_value(json!({"max_tokens": -1})).unwrap();
        assert!(max_token_cap(&body).is_err());
        let body: serde_json::Map<String, Value> =
            serde_json::from_value(json!({"max_completion_tokens": 2147483648i64})).unwrap();
        assert!(max_token_cap(&body).is_err());
    }

    #[test]
    fn str_coercion() {
        assert_eq!(str_or_empty(&json!("x")), "x");
        assert_eq!(str_or_empty(&json!(7)), "");
        assert_eq!(str_or_empty(&Value::Null), "");
    }
}
