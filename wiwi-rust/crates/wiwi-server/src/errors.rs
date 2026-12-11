//! Port of `wiwi/server/errors.py` — API errors with a dialect-correct body.
//!
//! wiwi serves three inbound dialects and each expects a different error
//! envelope: OpenAI-shaped dialects want `{"error": {"message", "type",
//! "code"}}`; Anthropic's Messages API wants `{"type": "error", "error":
//! {...}}`. `APIError` gives handlers the raise shape; the application-level
//! exception handler renders it in the right dialect. The status code, the
//! error type and the message stay the same values the inline `_err` calls
//! used — a structural change with no contract change.
//!
//! The rendering is deliberately NOT the framework's default error body
//! (axum renders `{"detail": ...}` equivalents), because wiwi's clients
//! (Claude Code, Codex CLI, the OpenAI SDKs) all match on the dialect shape.

use serde_json::{Map, Value};
use wiwi_context::Surface;
use wiwi_wire::{anthropic_messages, openai_chat, openai_responses};

/// Port of `APIError` — an error with a wiwi status + error type, rendered
/// per dialect. In Python it subclasses Starlette's HTTPException; in axum
/// the app-level exception layer (IntoResponse via AppState) catches this
/// type and renders it, so it is a plain struct here.
#[derive(Debug, Clone)]
pub struct APIError {
    pub status: u16,
    /// wiwi's error vocabulary (`invalid_request_error`,
    /// `authentication_error`, …). The Anthropic renderer maps it onto
    /// Anthropic's own vocabulary; the OpenAI renderer passes it through.
    pub etype: String,
    pub message: String,
    /// Which dialect to answer in. `Messages` means Anthropic;
    /// `Responses` and `Chat` are OpenAI-shaped.
    pub surface: Surface,
}

impl std::fmt::Display for APIError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}: {}", self.status, self.etype, self.message)
    }
}

impl std::error::Error for APIError {}

impl APIError {
    pub fn new(
        status: u16,
        etype: impl Into<String>,
        message: impl Into<String>,
        surface: Surface,
    ) -> Self {
        APIError {
            status,
            etype: etype.into(),
            message: message.into(),
            surface,
        }
    }
}

/// Port of `error_body_for` — the per-dialect error-body builder. Returns the
/// codec's own `error_body` so the dialect stays the single source of truth
/// for its envelope; importing the codecs here (rather than re-deriving the
/// shapes) is what keeps `/v1/messages` and `/v1/chat/completions` from
/// drifting apart. `"messages"` is Anthropic; everything else is
/// OpenAI-shaped (the Responses dialect shares the OpenAI envelope).
pub fn error_body_for(
    surface: Surface,
    status: u16,
    etype: &str,
    message: &str,
) -> Map<String, Value> {
    match surface {
        Surface::Messages => anthropic_messages::error_body(status as i64, etype, message, ""),
        Surface::Responses => openai_responses::error_body(status, etype, message),
        _ => openai_chat::error_body(status, etype, message),
    }
}

/// Port of `render` — render `exc` into the body its dialect expects. The
/// Anthropic renderer takes the request id (the real Messages API echoes it
/// in the body) while the OpenAI-shaped ones carry it as a header only.
pub fn render(exc: &APIError, request_id: &str) -> Map<String, Value> {
    match exc.surface {
        Surface::Messages => {
            anthropic_messages::error_body(exc.status as i64, &exc.etype, &exc.message, request_id)
        }
        _ => error_body_for(exc.surface, exc.status, &exc.etype, &exc.message),
    }
}

/// Port of `validation_message` — a one-line message for a request-validation
/// failure. The dialect body has a single `message` string, so the first
/// error is the one reported. A validator's own message is used verbatim;
/// the framework's built-in errors get the field name prefixed.
pub fn validation_message(details: &[ValidationDetail]) -> String {
    let Some(first) = details.first() else {
        return "request validation failed".to_string();
    };
    // `loc` is (body, field, ...) for a body field and (query, name, …) for a
    // query parameter. Drop the leading "body"/"query" marker.
    let parts: Vec<String> = first
        .loc
        .iter()
        .filter(|p| !matches!(p.as_str(), "body" | "query" | "path"))
        .cloned()
        .collect();
    let field = parts.join(".");
    let mut msg = if first.msg.is_empty() {
        "invalid value".to_string()
    } else {
        first.msg.clone()
    };
    // The validator prefix comes off, so a custom validator's complete,
    // user-facing message survives verbatim.
    if let Some(stripped) = msg.strip_prefix("Value error, ") {
        msg = stripped.to_string();
    }
    if first.is_custom_validator {
        return msg;
    }
    if field.is_empty() {
        msg
    } else {
        format!("{field}: {msg}")
    }
}

/// One field-level validation failure, normalized from the framework's
/// rejection — filled by the axum extractor layer (the port of FastAPI's
/// `RequestValidationError.errors()`).
#[derive(Debug, Clone, Default)]
pub struct ValidationDetail {
    /// (body, field, ...) path.
    pub loc: Vec<String>,
    pub msg: String,
    /// True when a custom validator produced `msg` (Pydantic's
    /// `type == "value_error"`).
    pub is_custom_validator: bool,
}

/// axum rendering of [`APIError`]: the dialect body plus the request-id
/// header the Python exception handler adds.
impl axum::response::IntoResponse for APIError {
    fn into_response(self) -> axum::response::Response {
        let rid = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
        let body = render(&self, &rid);
        let bytes = serde_json::to_vec(&serde_json::Value::Object(body)).unwrap_or_default();
        axum::response::Response::builder()
            .status(self.status)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .header("x-wiwi-request-id", rid)
            .body(axum::body::Body::from(bytes))
            .unwrap_or_else(|_| axum::response::Response::new(axum::body::Body::empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_openai_shape_for_chat() {
        let e = APIError::new(401, "authentication_error", "bad key", Surface::Chat);
        let body = render(&e, "req_1");
        // OpenAI envelope: {"error": {"message", "type", ...}}
        assert!(body.contains_key("error"));
        let err = body.get("error").unwrap().as_object().unwrap();
        assert_eq!(err.get("type").unwrap(), "authentication_error");
        assert_eq!(err.get("message").unwrap(), "bad key");
    }

    #[test]
    fn validation_messages() {
        // Custom validator message verbatim.
        let d = ValidationDetail {
            loc: vec!["body".into(), "models".into()],
            msg: "'models' must be a list of strings".into(),
            is_custom_validator: true,
        };
        assert_eq!(
            validation_message(&[d]),
            "'models' must be a list of strings"
        );
        // Framework error gets the field name.
        let d = ValidationDetail {
            loc: vec!["body".into(), "max_tokens".into()],
            msg: "Input should be a valid integer".into(),
            is_custom_validator: false,
        };
        assert_eq!(
            validation_message(&[d]),
            "max_tokens: Input should be a valid integer"
        );
        // Empty → generic.
        assert_eq!(validation_message(&[]), "request validation failed");
        // "Value error, " prefix stripped.
        let d = ValidationDetail {
            loc: vec!["body".into()],
            msg: "Value error, bad thing".into(),
            is_custom_validator: true,
        };
        assert_eq!(validation_message(&[d]), "bad thing");
    }
}
