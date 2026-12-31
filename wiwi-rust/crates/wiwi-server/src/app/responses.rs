//! Response encoding helpers: JSON-body admission, JSON responses, and the
//! per-surface codec table.

use super::*;

/// Port of `json_body`: a malformed or non-object body is a 400 in the
/// caller's dialect.
pub async fn json_body(
    state: &AppState,
    headers: &HeaderMap,
    path: &str,
    body: Bytes,
    limit_mb: Option<f64>,
) -> Result<Map<String, Value>, APIError> {
    let surface = surface_for_path(path);
    let cap_mb = match limit_mb {
        Some(v) => v,
        // Read without holding the config lock across the parse: the body is
        // already in memory, so the limit is a pure number read.
        None => {
            let cfg = state.config.read().await;
            cfg.wiwi_settings.max_request_body_mb as f64
        }
    };
    let limit = cap_mb * 1024.0 * 1024.0;
    if body.len() as f64 > limit {
        return Err(APIError::new(
            413,
            "invalid_request_error",
            format!("request body exceeds {} MiB", fmt_g(cap_mb)),
            surface,
        ));
    }
    if body.is_empty() {
        return Err(APIError::new(
            400,
            "invalid_request_error",
            "request body must be a JSON object",
            surface,
        ));
    }
    let value: Value = serde_json::from_slice(&body).map_err(|_| {
        APIError::new(
            400,
            "invalid_request_error",
            "request body is not valid JSON",
            surface,
        )
    })?;
    match value {
        Value::Object(m) => {
            let _ = headers;
            Ok(m)
        }
        _ => Err(APIError::new(
            400,
            "invalid_request_error",
            "request body must be a JSON object",
            surface,
        )),
    }
}

/// A JSON response with optional extra headers.
pub fn json_response(status: u16, value: Value, headers: &[(&str, String)]) -> Response {
    let body = serde_json::to_vec(&value).unwrap_or_default();
    let mut b = Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::OK))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, body.len());
    for (name, value) in headers {
        if let Ok(v) = HeaderValue::from_str(value) {
            b = b.header(*name, v);
        }
    }
    b.body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// The 200 JSON shape every admin/v1 success path uses.
pub fn ok(value: Value) -> Response {
    json_response(200, value, &[])
}

// -- the shared execution pipeline -----------------------------------------

/// Merges server-held history into a Responses body:
/// `(body, previous output items, previous input items)`.
pub type HistoryFn = fn(&Map<String, Value>, &[Value], Option<&[Value]>) -> Map<String, Value>;

/// The per-surface codec triple `run_chat_like` needs.
#[derive(Clone, Copy)]
pub struct Codec {
    pub decode: fn(&Map<String, Value>) -> Result<ir::Request, wiwi_wire::common::DialectError>,
    pub encode: fn(&ir::AssistantTurn, &str, &str) -> Map<String, Value>,
    /// `Some` when the surface merges server-held history (`previous_response_id`).
    pub history: Option<HistoryFn>,
    pub store_response: bool,
}

/// The Responses codec's two-argument decoder adapted to the pipeline's
/// one-argument shape (history is merged into the body before decode).
fn decode_responses(
    body: &Map<String, Value>,
) -> Result<ir::Request, wiwi_wire::common::DialectError> {
    wiwi_wire::openai_responses::decode_request(body, None)
}

pub fn codec_for(surface: Surface) -> Codec {
    match surface {
        Surface::Messages => Codec {
            decode: wiwi_wire::anthropic_messages::decode_request,
            encode: wiwi_wire::anthropic_messages::encode_response,
            history: None,
            store_response: false,
        },
        Surface::Responses => Codec {
            decode: decode_responses,
            encode: wiwi_wire::openai_responses::encode_response,
            history: Some(wiwi_wire::openai_responses::with_history),
            store_response: true,
        },
        Surface::Completions => Codec {
            decode: wiwi_wire::openai_completions::decode_request,
            encode: wiwi_wire::openai_completions::encode_response,
            history: None,
            store_response: false,
        },
        _ => Codec {
            decode: wiwi_wire::openai_chat::decode_request,
            encode: wiwi_wire::openai_chat::encode_response,
            history: None,
            store_response: false,
        },
    }
}
