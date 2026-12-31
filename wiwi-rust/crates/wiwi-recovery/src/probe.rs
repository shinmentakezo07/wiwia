//! Port of `ProbeVerdict`, `probe_verdict`, `_body_is_error_envelope`, and
//! `_probe_request` — the HealthHealer probe contract: what a probe response
//! means, and how the cheap probe request is shaped.

use serde_json::Value;
use wiwi_streaming::{LineSSEParser, SSEEvent};

/// Port of `ProbeVerdict` — classification of a HealthHealer probe outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ProbeVerdict {
    #[serde(rename = "healthy")]
    Healthy,
    #[serde(rename = "alive_throttled")]
    AliveThrottled,
    #[serde(rename = "creds_valid_model_bad")]
    CredsValidModelBad,
    #[serde(rename = "creds_rejected")]
    CredsRejected,
    #[serde(rename = "unreachable")]
    Unreachable,
}

/// Port of `probe_verdict` — classify a probe HTTP outcome; `status=None`
/// means transport failure.
///
/// A 200 is only HEALTHY when its body is a real completion. An envelope
/// provider may ride business errors on HTTP 200 as a `{"code": N, "msg":
/// …}` envelope — a dead session would otherwise be declared healthy and
/// restored into rotation (AUDIT #96). `allow_unframed` gates the lenient
/// SSE parser used for envelope providers (OpenCode): every other provider gets
/// the strict parser (round 194).
pub fn probe_verdict(
    status: Option<u16>,
    body: Option<&[u8]>,
    allow_unframed: bool,
) -> ProbeVerdict {
    match status {
        Some(200) => {
            if body_is_error_envelope(body, allow_unframed) {
                ProbeVerdict::Unreachable
            } else {
                ProbeVerdict::Healthy
            }
        }
        Some(429) => ProbeVerdict::AliveThrottled,
        Some(401) | Some(403) => ProbeVerdict::CredsRejected,
        Some(400) | Some(404) => ProbeVerdict::CredsValidModelBad,
        _ => ProbeVerdict::Unreachable,
    }
}

/// Port of `_body_is_error_envelope` — True when a 200 probe body is an
/// error, not a completion. Two families of shape count: the
/// `{"code": <non-zero>, "msg": …}` envelope, and the dialect error bodies
/// (`{"type": "error", "error": {...}}` / `{"error": {...}}`) which decode
/// into an empty-but-successful turn (AUDIT #269). A force-stream probe
/// receives the envelope inside an SSE `data:` frame, so SSE payloads are
/// parsed when the body is not a bare JSON object. Deliberately shape-based
/// rather than adapter-based.
pub fn body_is_error_envelope(body: Option<&[u8]>, allow_unframed: bool) -> bool {
    let Some(body) = body else { return false };
    let text = String::from_utf8_lossy(body);

    fn is_error(data: &Value) -> bool {
        let Some(obj) = data.as_object() else {
            return false;
        };
        match obj.get("code") {
            Some(Value::Bool(_)) => false,
            Some(Value::Number(n)) => n.as_i64() != Some(0),
            _ => false,
        }
    }

    fn is_error_object(data: &Value) -> bool {
        let Some(obj) = data.as_object() else {
            return false;
        };
        if obj.get("type") == Some(&Value::String("error".into()))
            && obj.get("error").map(|e| e.is_object()).unwrap_or(false)
        {
            return true;
        }
        match obj.get("error") {
            Some(Value::Object(err)) if !err.is_empty() => {
                // OpenAI's `{"error": {"message": …, "type": …}}`. Require a
                // marker so a content body that merely carries an "error"
                // key is not misread.
                ["message", "type", "code", "param"]
                    .iter()
                    .any(|k| err.contains_key(*k))
            }
            _ => false,
        }
    }

    fn is_error_payload(payload: &str) -> bool {
        match serde_json::from_str::<Value>(payload) {
            Ok(data) => is_error(&data) || is_error_object(&data),
            Err(_) => false,
        }
    }

    if let Ok(data) = serde_json::from_str::<Value>(&text) {
        if is_error(&data) || is_error_object(&data) {
            return true;
        }
    }

    // force_stream providers return SSE even for HTTP 200 business errors.
    // Parse complete frames (including a final frame without a trailing
    // blank line) before classifying as healthy. `split_sse_lines`, not a
    // generic line splitter: U+2028/U+2029/U+0085 are legal unescaped inside
    // a JSON string, and splitting on them tears the frame (AUDIT #566).
    let mut parser = LineSSEParser::new(allow_unframed);
    for line in wiwi_streaming::split_sse_lines(&text) {
        if let Some(SSEEvent { data, .. }) = parser.feed_line(&line) {
            if is_error_payload(&data) {
                return true;
            }
        }
    }
    match parser.flush() {
        Some(SSEEvent { data, .. }) => is_error_payload(&data),
        None => false,
    }
}

/// Consecutive creds-valid/model-bad probes before the escalation is logged
/// as an error. The circuit keeps escalating its (capped) backoff rather than
/// going permanently dead (AUDIT #537).
pub const MODEL_BAD_DEAD_STREAK: i64 = 3;
pub const PROBE_MAX_TOKENS: i64 = 1;
pub const PROBE_CONCURRENCY: usize = 4;

/// Port of `_probe_request` — minimal 1-token completion request; cheap on
/// every provider. `model_id` should be the deployment's native model id;
/// no adapter reads `ir.Request.model` for its wire body.
pub fn probe_request(stream: bool, model_id: &str) -> wiwi_ir::Request {
    let mut req = wiwi_ir::Request::new(model_id);
    req.messages.push(wiwi_ir::Message {
        role: wiwi_ir::Role::User,
        parts: vec![wiwi_ir::Part::Text(wiwi_ir::TextPart {
            text: "ping".to_string(),
            cache_control: None,
        })],
    });
    req.gen_params.max_tokens = Some(PROBE_MAX_TOKENS);
    req.stream = stream;
    req
}

#[cfg(test)]
mod tests;
