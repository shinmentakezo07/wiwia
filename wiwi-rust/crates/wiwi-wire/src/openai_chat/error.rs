//! Error rendering for the Chat Completions dialect.

use serde_json::{Map, Value};

/// Port of `error_body` — the OpenAI-shaped error envelope:
/// `{"error": {"message", "type", "code"}}` (`code` mirrors the type).
pub fn error_body(_status: u16, etype: &str, message: &str) -> Map<String, Value> {
    let mut error = Map::new();
    error.insert("message".to_string(), Value::String(message.to_string()));
    error.insert("type".to_string(), Value::String(etype.to_string()));
    error.insert("code".to_string(), Value::String(etype.to_string()));
    let mut body = Map::new();
    body.insert("error".to_string(), Value::Object(error));
    body
}
