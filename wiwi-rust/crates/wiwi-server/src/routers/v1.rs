//! Port of `wiwi/server/routers/v1_api.py` — the inbound `/v1` surfaces.
//!
//! Every route is a thin wrapper over [`crate::app::run_chat_like`]; the only
//! thing that differs per route is the wire codec. The Playground variant
//! admits the caller by session cookie instead of a bearer key and injects
//! the account's playground virtual key server-side.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};

use wiwi_context::Surface;

use crate::app::{authenticate, json_body, json_response, run_chat_like_with_query, SharedState};
use crate::errors::APIError;

/// Extract `session_id` from the query string without rejecting a request
/// over malformed unrelated query encoding (Starlette `query_params.get`).
fn query_session(uri: &Uri) -> Option<String> {
    let q = uri.query()?;
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == "session_id" {
            return Some(percent_decode_query(v));
        }
    }
    None
}

fn percent_decode_query(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/playground/completions", post(playground_completions))
        .route("/v1/responses", post(responses_api))
        .route(
            "/v1/responses/{response_id}",
            get(responses_get).delete(responses_delete),
        )
        .route("/v1/completions", post(completions_api))
        .route("/v1/messages", post(messages_api))
        .route("/v1/messages/count_tokens", post(count_tokens))
        .route("/v1/models", get(list_models))
}

async fn chat_completions(
    State(state): State<SharedState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let len = body.len();
    let qs = query_session(&uri);
    let body = match json_body(&state, &headers, "/v1/chat/completions", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    match run_chat_like_with_query(&state, Surface::Chat, body, None, &headers, len, qs).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn playground_completions(
    State(state): State<SharedState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let actor = match crate::app::require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    if state.auth.read().await.is_none() {
        return APIError::new(500, "api_error", "gateway not initialized", Surface::Chat)
            .into_response();
    }
    let len = body.len();
    let body = match json_body(&state, &headers, "/v1/playground/completions", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let bearer = match crate::playground::playground_bearer(&state, &actor).await {
        Ok(b) => b,
        Err(_) => {
            return APIError::new(
                500,
                "api_error",
                "could not prepare the playground key",
                Surface::Chat,
            )
            .into_response()
        }
    };
    match run_chat_like_with_query(
        &state,
        Surface::Chat,
        body,
        Some(bearer),
        &headers,
        len,
        query_session(&uri),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn responses_api(
    State(state): State<SharedState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let len = body.len();
    let qs = query_session(&uri);
    let body = match json_body(&state, &headers, "/v1/responses", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    match run_chat_like_with_query(&state, Surface::Responses, body, None, &headers, len, qs).await
    {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn responses_get(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(response_id): Path<String>,
) -> Response {
    let info = match authenticate(&state, &headers, "", Surface::Responses, None).await {
        Ok(i) => i,
        Err(e) => return e.into_response(),
    };
    let row = match state.response_store().await {
        Some(st) => match st.get(&response_id, &info.key_id).await {
            Ok(r) => r,
            Err(e) => {
                return APIError::new(500, "api_error", e.to_string(), Surface::Responses)
                    .into_response()
            }
        },
        None => None,
    };
    match row {
        Some(row) => json_response(200, row.output, &[]),
        None => APIError::new(
            404,
            "not_found_error",
            format!("response '{response_id}' not found"),
            Surface::Responses,
        )
        .into_response(),
    }
}

async fn responses_delete(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(response_id): Path<String>,
) -> Response {
    let info = match authenticate(&state, &headers, "", Surface::Responses, None).await {
        Ok(i) => i,
        Err(e) => return e.into_response(),
    };
    let deleted = match state.response_store().await {
        Some(st) => match st.delete(&response_id, &info.key_id).await {
            Ok(d) => d,
            Err(e) => {
                return APIError::new(500, "api_error", e.to_string(), Surface::Responses)
                    .into_response()
            }
        },
        None => false,
    };
    if !deleted {
        return APIError::new(
            404,
            "not_found_error",
            format!("response '{response_id}' not found"),
            Surface::Responses,
        )
        .into_response();
    }
    json_response(
        200,
        json!({"id": response_id, "object": "response.deleted", "deleted": true}),
        &[],
    )
}

async fn completions_api(
    State(state): State<SharedState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let len = body.len();
    let qs = query_session(&uri);
    let body = match json_body(&state, &headers, "/v1/completions", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    match run_chat_like_with_query(&state, Surface::Completions, body, None, &headers, len, qs)
        .await
    {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn messages_api(
    State(state): State<SharedState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let len = body.len();
    let qs = query_session(&uri);
    let body = match json_body(&state, &headers, "/v1/messages", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    match run_chat_like_with_query(&state, Surface::Messages, body, None, &headers, len, qs).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn count_tokens(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body = match json_body(&state, &headers, "/v1/messages/count_tokens", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let ir_req = match wiwi_wire::anthropic_messages::decode_request(&body) {
        Ok(r) => r,
        Err(e) => {
            return APIError::new(400, "invalid_request_error", e.0, Surface::Messages)
                .into_response()
        }
    };
    if let Err(e) = authenticate(&state, &headers, &ir_req.model, Surface::Messages, None).await {
        return e.into_response();
    }
    let model = ir_req.model.clone();
    let ctx = wiwi_context::RequestContext::new(Surface::Messages, ir_req);
    let total = wiwi_core::gateway::estimate_request_tokens(&ctx, Some(&model))
        .await
        .max(1);
    json_response(200, json!({"input_tokens": total}), &[])
}

async fn list_models(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = authenticate(&state, &headers, "*", Surface::Chat, None).await {
        return e.into_response();
    }
    let mut names = state.router.group_names();
    names.sort();
    let data: Vec<Value> = names
        .into_iter()
        .map(|n| json!({"id": n, "object": "model", "owned_by": "wiwi"}))
        .collect();
    json_response(200, json!({"object": "list", "data": data}), &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_session_decodes_percent_and_plus_without_rejecting_other_params() {
        let uri: Uri = "/v1/chat/completions?foo=%ZZ&session_id=sess%20a%2Bb+c"
            .parse()
            .unwrap();
        assert_eq!(query_session(&uri), Some("sess a+b c".to_string()));
        let none: Uri = "/v1/chat/completions?other=1".parse().unwrap();
        assert_eq!(query_session(&none), None);
        let empty: Uri = "/v1/chat/completions?session_id=".parse().unwrap();
        assert_eq!(query_session(&empty), Some(String::new()));
    }
}
