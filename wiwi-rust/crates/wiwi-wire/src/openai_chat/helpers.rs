//! Shared wire-semantics helpers for the Chat dialect.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use wiwi_ir as ir;

pub(super) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Parse a `data:` URL into `(b64, mime)`. An absent media type falls back to
/// `default_mime` (`image/png` for images, `application/pdf` for documents).
pub(super) fn data_url(url: &str, default_mime: &str) -> Option<(String, String)> {
    let (header, b64) = url.split_once(',')?;
    if b64.is_empty() {
        // An empty data URL payload is not an image/document: it used to
        // reach the upstream as `"data": ""` (the AUDIT #168 class).
        return None;
    }
    let raw = header.get(5..).unwrap_or("");
    let mime = raw.split(';').next().unwrap_or("");
    Some((
        b64.to_string(),
        if mime.is_empty() {
            default_mime.to_string()
        } else {
            mime.to_string()
        },
    ))
}

/// `role` → IR role. `developer` unifies to system and the legacy `function`
/// reply role to tool; anything unknown (including a non-string) becomes a
/// user message rather than being forwarded upstream (AUDIT #166).
pub(super) fn role_of(raw: Option<&Value>) -> ir::Role {
    match raw.and_then(Value::as_str) {
        Some("system") | Some("developer") => ir::Role::System,
        Some("assistant") => ir::Role::Assistant,
        Some("tool") | Some("function") => ir::Role::Tool,
        _ => ir::Role::User,
    }
}

/// Python's `str(value)` for the junk shapes the tool-content arm stringifies.
pub(super) fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}
