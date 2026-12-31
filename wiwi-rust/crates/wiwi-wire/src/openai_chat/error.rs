//! Error rendering for the Chat Completions dialect.

use serde_json::{Map, Value};

/// Port of `error_body` — the OpenAI-shaped error envelope:
/// `{"error": {"message", "type", "code"}}` (`code` mirrors the type).
pub fn error_body(_status: u16, etype: &str, message: &str) -> Map<String, Value> {
    crate::common::openai_error_body(etype, message)
}
