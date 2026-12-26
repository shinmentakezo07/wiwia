//! Port of `wiwi/server/app.py` — the axum app factory, the auth guards, the
//! shared execution pipeline (`run_chat_like`) and the session helpers.
//!
//! The Python app is a FastAPI application whose handlers live in
//! `wiwi/server/routers/`; the same split is kept here: this module owns the
//! guards, error rendering, JSON-body admission and the chat pipeline, and
//! `routers/` owns the HTTP shapes.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde_json::{json, Map, Value};

use wiwi_auth::verify_session;
use wiwi_auth::{AuthInfo, AuthService, UserInfo, UserService};
use wiwi_cache::{
    hit_rebase::rebase_cached_body, is_cacheable_request, response_cache_key,
    should_xfetch_recompute,
};
use wiwi_context::{RequestContext, Surface};
use wiwi_core::gateway::{build_log_event, Gateway, StreamItem};
use wiwi_ir as ir;
use wiwi_streaming::deltas as dl;

use crate::errors::{render, APIError};
use crate::state::AppState;

/// Port of the synthetic master identity.
pub const SYNTHETIC_MASTER_ID: &str = "master";

/// Header names the gateway forwards verbatim to an upstream that reads them
/// (Anthropic's Messages dialect is header-and-body coupled).
const FORWARDABLE_HEADERS: &[&str] = &["anthropic-beta", "anthropic-version"];

pub type SharedState = Arc<AppState>;

/// Port of `bearer_token`.
pub fn bearer_token(headers: &HeaderMap) -> String {
    if let Some(authz) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if authz.len() >= 7 && authz[..7].eq_ignore_ascii_case("bearer ") {
            return authz[7..].trim().to_string();
        }
    }
    headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Port of `master_actor`.
pub fn master_actor() -> UserInfo {
    UserInfo {
        id: SYNTHETIC_MASTER_ID.to_string(),
        username: SYNTHETIC_MASTER_ID.to_string(),
        role: "admin".to_string(),
        disabled: false,
    }
}

/// Port of `key_owner_id`.
pub fn key_owner_id(actor: &UserInfo) -> Option<String> {
    if actor.id == SYNTHETIC_MASTER_ID {
        None
    } else {
        Some(actor.id.clone())
    }
}

/// Port of `_parse_session_cookie`.
pub fn session_cookie(headers: &HeaderMap) -> String {
    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        for part in raw.split(';') {
            let part = part.trim();
            if let Some(rest) = part.strip_prefix("wiwi_session=") {
                if !rest.is_empty() {
                    return rest.to_string();
                }
            }
        }
    }
    String::new()
}

/// Port of `peer_is_trusted` — true when the direct peer falls inside any
/// trusted-proxy CIDR / address.
pub fn peer_is_trusted(peer: Option<std::net::SocketAddr>, trusted: &[String]) -> bool {
    let Some(peer) = peer else {
        return false;
    };
    let ip = peer.ip();
    trusted.iter().any(|entry| {
        let entry = entry.trim();
        if entry.is_empty() {
            return false;
        }
        if let Ok(net) = entry.parse::<ipnet::IpNet>() {
            net.contains(&ip)
        } else if let Ok(addr) = entry.parse::<std::net::IpAddr>() {
            addr == ip
        } else {
            false
        }
    })
}

/// Port of `client_ip` — the peer address, honouring `X-Forwarded-For` only
/// when the direct peer is in *trusted* (AUDIT #73): an unconditional trust
/// lets any client mint a fresh throttle bucket by rotating the header.
pub fn client_ip(
    headers: &HeaderMap,
    peer: Option<std::net::SocketAddr>,
    trusted: &[String],
) -> String {
    if peer_is_trusted(peer, trusted) {
        if let Some(fwd) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            if let Some(first) = fwd.split(',').next() {
                let first = first.trim();
                if !first.is_empty() {
                    return first.to_string();
                }
            }
        }
    }
    peer.map(|p| p.ip().to_string()).unwrap_or_default()
}

/// Port of `request_is_https` — `X-Forwarded-Proto` is believed only when
/// the direct peer is in *trusted*, matching Python's peer gate (AUDIT #73).
pub fn request_is_https(
    headers: &HeaderMap,
    peer: Option<std::net::SocketAddr>,
    trusted: &[String],
) -> bool {
    if !peer_is_trusted(peer, trusted) {
        return false;
    }
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|fwd| fwd.split(',').next())
        .map(str::trim)
        .is_some_and(|proto| proto.eq_ignore_ascii_case("https"))
}

/// Port of `resolve_current_user` — master bearer first, then the signed
/// session cookie, then anonymous.
pub async fn resolve_current_user(state: &AppState, headers: &HeaderMap) -> Option<UserInfo> {
    let master_key = state
        .config
        .read()
        .await
        .general_settings
        .master_key
        .clone();
    let token = bearer_token(headers);
    if !master_key.is_empty() && !token.is_empty() && token == master_key {
        return Some(master_actor());
    }
    let cookie = session_cookie(headers);
    if cookie.is_empty() {
        return None;
    }
    let users = state.users.read().await.clone()?;
    let parsed = verify_session(users.session_secret(), &cookie)?;
    let (uid, _role, _exp) = parsed;
    if uid == SYNTHETIC_MASTER_ID {
        if master_key.is_empty() {
            return None;
        }
        return Some(master_actor());
    }
    let info = users.get(&uid).await.ok().flatten()?;
    if info.disabled {
        return None;
    }
    Some(info)
}

/// Port of `require_user` — 401 when anonymous.
pub async fn require_user(state: &AppState, headers: &HeaderMap) -> Result<UserInfo, APIError> {
    resolve_current_user(state, headers).await.ok_or_else(|| {
        APIError::new(
            401,
            "authentication_error",
            "not authenticated",
            Surface::Chat,
        )
    })
}

/// Port of `require_admin` — 401 when anonymous, 403 when not an admin.
pub async fn require_admin(state: &AppState, headers: &HeaderMap) -> Result<UserInfo, APIError> {
    let actor = require_user(state, headers).await?;
    if actor.role != "admin" {
        return Err(APIError::new(
            403,
            "permission_error",
            "admin role required",
            Surface::Chat,
        ));
    }
    Ok(actor)
}

/// Port of `authenticate` (the execution-path credential check). Does NOT
/// reserve rate-limit slots.
pub async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
    model: &str,
    surface: Surface,
    bearer_override: Option<&str>,
) -> Result<AuthInfo, APIError> {
    let auth = state.auth.read().await.clone();
    let Some(auth) = auth else {
        return Err(APIError::new(
            500,
            "api_error",
            "gateway not initialized",
            surface,
        ));
    };
    let token = match bearer_override {
        Some(t) => t.to_string(),
        None => bearer_token(headers),
    };
    if token.is_empty() {
        return Err(APIError::new(
            401,
            "authentication_error",
            "missing API key",
            surface,
        ));
    }
    let info = auth
        .authenticate(&token)
        .await
        .map_err(|e| APIError::new(500, "api_error", e.to_string(), surface))?;
    let Some(info) = info else {
        return Err(APIError::new(
            401,
            "authentication_error",
            "invalid API key",
            surface,
        ));
    };
    let now = wiwi_recovery::wall_clock();
    if info.disabled || info.expires_at.is_some_and(|e| now > e) {
        return Err(APIError::new(
            401,
            "authentication_error",
            "key disabled or expired",
            surface,
        ));
    }
    if info.over_budget() {
        return Err(APIError::new(
            402,
            "budget_exceeded",
            format!(
                "budget exhausted ({:.4}/{})",
                info.spend_to_date,
                info.max_budget.unwrap_or(0.0)
            ),
            surface,
        ));
    }
    if !info.models.is_empty()
        && !model.is_empty()
        && model != "*"
        && !info.models.iter().any(|m| m == model)
    {
        return Err(APIError::new(
            403,
            "permission_error",
            format!("key not allowed for model '{model}'"),
            surface,
        ));
    }
    Ok(info)
}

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
    let limit = (cap_mb * 1024.0 * 1024.0) as usize;
    if body.len() > limit {
        return Err(APIError::new(
            413,
            "invalid_request_error",
            format!("request body exceeds {cap_mb} MiB"),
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

/// Port of `_surface_for_path`.
pub fn surface_for_path(path: &str) -> Surface {
    if path.starts_with("/v1/messages") {
        Surface::Messages
    } else if path.starts_with("/v1/responses") {
        Surface::Responses
    } else if path.starts_with("/v1/completions") {
        Surface::Completions
    } else if path.starts_with("/v1/playground") {
        Surface::Playground
    } else {
        Surface::Chat
    }
}

/// A JSON response with optional extra headers.
pub fn json_response(status: u16, value: Value, headers: &[(&str, String)]) -> Response {
    let body = serde_json::to_vec(&value).unwrap_or_default();
    let mut b = Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::OK))
        .header(header::CONTENT_TYPE, "application/json");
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

/// Port of `_stored_input_items`.
fn stored_input_items(body: &Map<String, Value>) -> Vec<Value> {
    match body.get("input") {
        Some(Value::String(s)) => vec![json!({"type": "message", "role": "user", "content": s})],
        Some(Value::Array(items)) => items.iter().filter(|i| i.is_object()).cloned().collect(),
        _ => Vec::new(),
    }
}

/// Port of `estimate_request_tokens` at the granularity the count_tokens
/// surface needs: text and tool schemas through the shared estimator, plus
/// binary media sized from its base64 payload.
pub fn estimate_request_tokens(req: &ir::Request) -> i64 {
    let mut total: i64 = 2;
    for m in &req.messages {
        total += 4;
        for part in &m.parts {
            match part {
                ir::Part::Text(t) => total += wiwi_cost::estimate_tokens(&t.text, Some(&req.model)),
                ir::Part::Thinking(t) => {
                    total += wiwi_cost::estimate_tokens(&t.text, Some(&req.model))
                }
                ir::Part::ToolResult(t) => {
                    total += wiwi_cost::estimate_tokens(&t.content, Some(&req.model));
                    for img in &t.images {
                        let bytes = img
                            .b64
                            .as_ref()
                            .map(|d| (d.len() as i64 * 3) / 4)
                            .unwrap_or(0);
                        total += wiwi_cost::estimate_media_tokens(bytes, &img.mime);
                    }
                }
                ir::Part::Image(img) => {
                    let bytes = img
                        .b64
                        .as_ref()
                        .map(|d| (d.len() as i64 * 3) / 4)
                        .unwrap_or(0);
                    total += wiwi_cost::estimate_media_tokens(bytes, &img.mime);
                }
                _ => {}
            }
        }
    }
    for tool in &req.tools {
        total += wiwi_cost::estimate_tokens(&tool.name, Some(&req.model));
        total += wiwi_cost::estimate_tokens(&tool.description, Some(&req.model));
        total += wiwi_cost::estimate_tokens(
            &Value::Object(tool.parameters_json_schema.clone()).to_string(),
            Some(&req.model),
        );
    }
    total
}

/// Port of `run_chat_like` (non-streaming + streaming).
pub async fn run_chat_like(
    state: &SharedState,
    surface: Surface,
    body: Map<String, Value>,
    bearer_override: Option<String>,
    headers: &HeaderMap,
    body_len: usize,
) -> Result<Response, APIError> {
    // TTFT/latency are measured from handler entry, so they include decode,
    // auth, rate-limit and budget admission — the same origin the Python
    // `_chat_like` uses after the admission-boundary fix.
    let request_started = std::time::Instant::now();
    let codec = codec_for(surface);
    let surf = surface;
    // Server-held Responses history (key-scoped; an id is never a capability).
    let mut body = body;
    if let Some(history) = codec.history {
        // Presence, not truthiness: a falsy non-string (`0`, `false`, `[]`,
        // `{}`) is still a typed-wrong value and must take the 400 below
        // rather than falling through as though the field were absent
        // (AUDIT #626). An explicit `null` is the absent value.
        let prev_raw = body.get("previous_response_id").cloned();
        if let Some(prev_val) = prev_raw.filter(|v| !v.is_null()) {
            let info0 = authenticate(
                state,
                headers,
                body.get("model").and_then(Value::as_str).unwrap_or(""),
                surf,
                bearer_override.as_deref(),
            )
            .await?;
            // An id is a string. A list or object used to escape as a driver
            // error (a 500), and a number was looked up as though it named a
            // response (AUDIT #626).
            let Some(prev_id) = prev_val.as_str() else {
                return Err(APIError::new(
                    400,
                    "invalid_request_error",
                    "'previous_response_id' must be a string",
                    surf,
                ));
            };
            let store = state.response_store().await;
            let prev = match store {
                Some(s) => s.get(prev_id, &info0.key_id).await.ok().flatten(),
                None => None,
            };
            let Some(prev) = prev else {
                return Err(APIError::new(
                    404,
                    "not_found_error",
                    format!("response '{prev_id}' not found"),
                    surf,
                ));
            };
            let output_items: Vec<Value> = prev
                .output
                .get("output")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            body = history(&body, &output_items, Some(&prev.input));
        }
    }
    let ir_req = (codec.decode)(&body).map_err(|e| {
        let _ = e;
        APIError::new(400, "invalid_request_error", e.0, surf)
    })?;
    let info = authenticate(
        state,
        headers,
        &ir_req.model,
        surf,
        bearer_override.as_deref(),
    )
    .await?;
    let group = state.router.resolve_group(&ir_req.model).0;
    let Some(group) = group else {
        return Err(APIError::new(
            404,
            "not_found_error",
            format!("model '{}' not found", ir_req.model),
            surf,
        ));
    };
    let resp_model = ir_req.model.clone();
    let est = if body_len > 0 {
        (body_len / 4) as i64
    } else {
        estimate_request_tokens(&ir_req)
    };
    let request_id = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
    // Admission: rate limit, then budget reservation.
    let (allowed, retry_after) = state
        .limiter
        .check(&info.key_id, info.rpm, info.tpm, est, &request_id)
        .await;
    if !allowed {
        let mut resp = APIError::new(
            429,
            "rate_limit_error",
            format!("rate limit exceeded, retry in {retry_after}s"),
            surf,
        )
        .into_response();
        resp.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&retry_after.to_string()).unwrap(),
        );
        return Ok(resp);
    }
    let mut reserved = 0.0;
    if info.key_type != wiwi_auth::KeyType::Master && info.max_budget.is_some() {
        let est_spend = est as f64 / 4.0 * 1e-6 + 0.000_1;
        let ok = match state.auth.read().await.clone() {
            Some(auth) => auth
                .reserve_budget(&info.key_id, est_spend)
                .await
                .unwrap_or(false),
            None => false,
        };
        if !ok {
            state.limiter.release(&info.key_id, &request_id).await;
            let mut refused = RequestContext::new(surf, ir_req.clone());
            refused.started = request_started;
            refused.request_id = request_id.clone();
            refused.auth = Some(Arc::new(info.clone()));
            refused.group = Some(group.clone());
            refused.status = 402;
            state.logs.log_request(build_log_event(&refused));
            return Err(APIError::new(
                402,
                "budget_exceeded",
                format!(
                    "budget exhausted ({:.4}/{})",
                    info.spend_to_date,
                    info.max_budget.unwrap_or(0.0)
                ),
                surf,
            ));
        }
        reserved = est_spend;
    }
    let mut ctx = RequestContext::new(surf, ir_req.clone());
    ctx.started = request_started;
    ctx.request_id = request_id.clone();
    ctx.auth = Some(Arc::new(info.clone()));
    ctx.group = Some(group.clone());
    ctx.budget_reserved = reserved;
    ctx.est_tokens = est;
    ctx.session_id = session_id(headers, None);
    ctx.forward_headers = forward_headers(headers);
    if state
        .config
        .read()
        .await
        .wiwi_settings
        .store_prompts_in_spend_logs
    {
        ctx.metadata
            .insert("request_body".to_string(), Value::Object(body.clone()));
    }
    let gateway = state.gateway.read().await.clone();
    let success_headers = vec![("x-wiwi-request-id", request_id.clone())];

    if ir_req.stream {
        return start_stream(state, gateway, ctx, surf, resp_model, info, codec, body).await;
    }

    // ---- response cache lookup (exact-match, non-streaming) ----------------
    // Admission is gated on determinism and the bypass header, exactly as on
    // the Python path: cached answers are only served for requests that would
    // reproduce the same response, scoped to key + surface + group + model.
    let cs = state.config.read().await.cache_settings.clone();
    let cache = state.response_cache.clone();
    let cache_bypass = cache.is_some()
        && headers
            .get(cs.bypass_header.as_str())
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !matches!(v, "" | "0" | "false"));
    let anthropic_beta = headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let has_builtin_tools = ir_req.tools.iter().any(|t| t.builtin.is_some());
    let cacheable = !ir_req.stream && !has_builtin_tools && is_cacheable_request(&ir_req);
    let mut cache_key = String::new();
    let mut cache_tags: Vec<String> = Vec::new();
    let mut cached_body: Option<Value> = None;
    let mut cached_kind = "HIT";
    if let Some(c) = cache.as_ref() {
        if !cache_bypass && cacheable {
            cache_key = response_cache_key(
                &ir_req,
                &group,
                surf.as_str(),
                &info.key_id,
                &anthropic_beta,
            );
            let mut tags = BTreeSet::new();
            tags.insert(format!("model:{}", ir_req.model));
            tags.insert(format!("model:{resp_model}"));
            if !group.is_empty() {
                tags.insert(format!("group:{group}"));
            }
            cache_tags = tags.into_iter().collect();
            let grace = if cs.stale_grace_s > 0.0 {
                cs.stale_grace_s
            } else {
                0.0
            };
            let (mut entry, freshness) = if grace > 0.0 {
                c.get_for_freshness(&cache_key, Some(grace)).await
            } else {
                match c.get(&cache_key).await {
                    Some(e) => (Some(e), "fresh"),
                    None => (None, "miss"),
                }
            };
            // XFetch probabilistic early refresh: on a hot key, occasionally
            // treat a still-fresh entry as a miss so the refresh happens
            // before every caller hits expiry at once.
            let recompute = match entry.as_ref() {
                Some(e) if freshness == "fresh" && cs.xfetch_enabled && cs.xfetch_beta > 0.0 => {
                    let remaining = if e.stored_at > 0.0 {
                        e.stored_at + cs.ttl_s - wiwi_cache::now_epoch_s()
                    } else {
                        cs.ttl_s
                    };
                    let avg_fill = c
                        .stats_snapshot()
                        .get("avg_fill_s")
                        .and_then(Value::as_f64)
                        .unwrap_or(1.0);
                    should_xfetch_recompute(remaining, avg_fill, cs.xfetch_beta, None)
                }
                _ => false,
            };
            if recompute {
                entry = None;
                ctx.metadata
                    .insert("xfetch_revalidate".to_string(), Value::Bool(true));
            }
            if let Some(entry) = entry {
                // A cache is advisory: a backend that stored something that is
                // not a JSON object must degrade to a miss, never a 500.
                match serde_json::from_slice::<Value>(&entry.payload) {
                    Ok(Value::Object(parsed)) => {
                        cached_kind = if freshness == "stale" { "STALE" } else { "HIT" };
                        cached_body = Some(Value::Object(parsed));
                    }
                    _ => {
                        tracing::warn!(
                            request_id = %ctx.request_id,
                            "response_cache_corrupt_entry"
                        );
                        c.delete(&cache_key).await;
                    }
                }
            }
        }
    }
    if let Some(mut served) = cached_body {
        // Served locally: the upstream consumed zero tokens, so the estimated
        // reservation taken at admission is refunded.
        rebase_cached_body(&mut served, &ctx.request_id);
        ctx.status = 200;
        // `cache_hit` stays false: that field means a provider prompt-cache
        // hit; a gateway response-cache hit is `response_cache_hit` and must
        // not inflate the prompt-cache counter.
        ctx.metadata
            .insert("response_cache_hit".to_string(), Value::Bool(true));
        if cached_kind == "STALE" {
            ctx.metadata
                .insert("response_cache_stale".to_string(), Value::Bool(true));
        }
        state.logs.log_proxy(
            wiwi_logging::events::ProxyLevel::Info,
            format!("response cache {} served", cached_kind.to_ascii_lowercase()),
            ctx.request_id.clone(),
        );
        if codec.store_response && body.get("store") != Some(&Value::Bool(false)) {
            if let Some(store) = state.response_store().await {
                let _ = store
                    .put(
                        &format!("resp_{}", ctx.request_id),
                        &info.key_id,
                        &group,
                        &stored_input_items(&body),
                        &served,
                    )
                    .await;
            }
        }
        state.logs.log_request(build_log_event(&ctx));
        release_reservation(state, &info, &mut ctx).await;
        if cached_kind == "STALE" && !cache_key.is_empty() {
            schedule_stale_refresh(
                state,
                &gateway,
                &info,
                &ctx,
                &cache_key,
                &cache_tags,
                codec,
                &resp_model,
            );
        }
        return Ok(json_response(
            200,
            served,
            &[
                ("x-wiwi-request-id", request_id.clone()),
                ("x-wiwi-cache", cached_kind.to_string()),
            ],
        ));
    }

    // ---- singleflight identity ---------------------------------------------
    // Reuse the cache key when the cache computed one; otherwise derive the
    // same digest, which is exactly the request-equivalence relation (and
    // includes key_id, so different virtual keys never share a result).
    let mut flight_key = String::new();
    if state.singleflight.is_some() && !cache_bypass && cacheable {
        flight_key = if !cache_key.is_empty() {
            cache_key.clone()
        } else {
            response_cache_key(
                &ir_req,
                &group,
                surf.as_str(),
                &info.key_id,
                &anthropic_beta,
            )
        };
    }
    let dispatch_t0 = std::time::Instant::now();
    let mut ctx = ctx;
    let (result, joined, mut ctx) = if !flight_key.is_empty() {
        let sf = state
            .singleflight
            .as_ref()
            .expect("flight_key is set only when singleflight is on");
        let gw = gateway.clone();
        let rm = resp_model.clone();
        sf.run_owned(&flight_key, ctx, move |mut ctx| {
            let gw = gw.clone();
            let rm = rm.clone();
            async move {
                let outcome = gw.complete(&mut ctx).await;
                let result = outcome.map(|turn| {
                    let payload = (codec.encode)(&turn, &rm, &ctx.request_id);
                    wiwi_cache::FlightResult {
                        payload: Value::Object(payload),
                        usage: ctx.usage.clone(),
                        cost: ctx.cost,
                        turn: Some(turn),
                    }
                });
                (result, ctx)
            }
        })
        .await
    } else {
        let outcome = gateway.complete(&mut ctx).await;
        let result = outcome.map(|turn| {
            let payload = (codec.encode)(&turn, &resp_model, &ctx.request_id);
            wiwi_cache::FlightResult {
                payload: Value::Object(payload),
                usage: ctx.usage.clone(),
                cost: ctx.cost,
                turn: Some(turn),
            }
        });
        (result, false, ctx)
    };

    match (result, joined) {
        (Ok(flight), true) => {
            // Served from the leader's upstream call: charge nothing, refund
            // the admission reservation, and log the request with the shared
            // usage — the same accounting as a response-cache hit.
            release_reservation(state, &info, &mut ctx).await;
            ctx.usage = flight.usage;
            ctx.cost = 0.0;
            ctx.status = 200;
            ctx.metadata
                .insert("singleflight_joined".to_string(), Value::Bool(true));
            let mut served = flight.payload;
            rebase_cached_body(&mut served, &ctx.request_id);
            if codec.store_response && body.get("store") != Some(&Value::Bool(false)) {
                if let Some(store) = state.response_store().await {
                    let _ = store
                        .put(
                            &format!("resp_{}", ctx.request_id),
                            &info.key_id,
                            &group,
                            &stored_input_items(&body),
                            &served,
                        )
                        .await;
                }
            }
            state.logs.log_request(build_log_event(&ctx));
            Ok(json_response(
                200,
                served,
                &[
                    ("x-wiwi-request-id", request_id.clone()),
                    ("x-wiwi-singleflight", "JOINED".to_string()),
                ],
            ))
        }
        (Ok(flight), false) => {
            let payload = match flight.payload {
                Value::Object(m) => m,
                // `codec.encode` always returns an object; an unexpected shape
                // is still served as an empty object rather than a 500.
                _ => Map::new(),
            };
            ctx.status = 200;
            record_tpm_usage(state, &info, &ctx).await;
            if info.key_type != wiwi_auth::KeyType::Master
                && !record_spend(state, &info, &mut ctx).await
            {
                ctx.status = 402;
                state.logs.log_request(build_log_event(&ctx));
                return Err(APIError::new(
                    402,
                    "budget_exceeded",
                    "virtual key budget exhausted",
                    surf,
                ));
            }
            // Cache only AFTER the budget decision (AUDIT #116): caching above
            // this point stored the payload of a request that is about to be
            // refused with 402, and the hit path serves it as a free 200 with
            // zero spend recorded for the whole TTL.
            if let Some(c) = cache.as_ref() {
                if !cache_key.is_empty() && ctx.status == 200 && ctx.error.is_none() {
                    let bytes =
                        serde_json::to_vec(&Value::Object(payload.clone())).unwrap_or_default();
                    c.set(
                        &cache_key,
                        wiwi_cache::CacheEntry {
                            payload: bytes,
                            media_headers: HashMap::from([(
                                "content-type".to_string(),
                                "application/json".to_string(),
                            )]),
                            stored_at: wiwi_cache::now_epoch_s(),
                            request_id: ctx.request_id.clone(),
                            model: resp_model.clone(),
                            tags: cache_tags,
                        },
                    )
                    .await;
                    c.record_fill(dispatch_t0.elapsed().as_secs_f64());
                }
            }
            if codec.store_response && body.get("store") != Some(&Value::Bool(false)) {
                if let Some(store) = state.response_store().await {
                    let _ = store
                        .put(
                            &format!("resp_{}", ctx.request_id),
                            &info.key_id,
                            &group,
                            &stored_input_items(&body),
                            &Value::Object(payload.clone()),
                        )
                        .await;
                }
            }
            state.logs.log_request(build_log_event(&ctx));
            Ok(json_response(200, Value::Object(payload), &success_headers))
        }
        (Err(e), _) => {
            let (status, etype, message, retry_after) =
                (e.status, e.etype.clone(), e.message.clone(), e.retry_after);
            ctx.status = status;
            ctx.error = Some(Arc::new(e));
            state.logs.log_request(build_log_event(&ctx));
            release_reservation(state, &info, &mut ctx).await;
            let mut resp = APIError::new(status, etype, message, surf).into_response();
            if let Some(r) = retry_after {
                let _ = r;
            }
            resp.headers_mut().insert(
                "x-wiwi-request-id",
                HeaderValue::from_str(&ctx.request_id).unwrap(),
            );
            // The window the upstream stated rides along, as on the stream
            // path: `int(max(1.0, retry_after))`, never a fractional second.
            if let Some(r) = retry_after {
                if let Ok(v) = HeaderValue::from_str(&format!("{}", r.max(1.0) as u64)) {
                    resp.headers_mut().insert(header::RETRY_AFTER, v);
                }
            }
            Ok(resp)
        }
    }
}

/// Recompute an expired-but-served stale cache entry once in the background.
/// One refresh per key: `state.cache_refreshing` holds the in-flight keys.
#[allow(clippy::too_many_arguments)]
fn schedule_stale_refresh(
    state: &SharedState,
    gateway: &Arc<Gateway>,
    info: &AuthInfo,
    source_ctx: &RequestContext,
    cache_key: &str,
    cache_tags: &[String],
    codec: Codec,
    resp_model: &str,
) {
    if !state.cache_refreshing.lock().insert(cache_key.to_string()) {
        return;
    }
    let Some(cache) = state.response_cache.clone() else {
        state.cache_refreshing.lock().remove(cache_key);
        return;
    };
    let state = state.clone();
    let gateway = gateway.clone();
    let info = info.clone();
    let cache_key = cache_key.to_string();
    let key_for_task = cache_key.clone();
    let cache_tags = cache_tags.to_vec();
    let resp_model = resp_model.to_string();
    let mut refresh_ctx = RequestContext::new(source_ctx.surface, source_ctx.ir_req.clone());
    refresh_ctx.auth = Some(Arc::new(info.clone()));
    refresh_ctx.group = source_ctx.group.clone();
    refresh_ctx.forward_headers = source_ctx.forward_headers.clone();
    refresh_ctx.session_id = source_ctx.session_id.clone();
    refresh_ctx
        .metadata
        .insert("cache_background_refresh".to_string(), Value::Bool(true));
    tokio::spawn(async move {
        let t0 = std::time::Instant::now();
        let mut refresh_ctx = refresh_ctx;
        let outcome = gateway.complete(&mut refresh_ctx).await;
        match outcome {
            Ok(turn) => {
                let payload = (codec.encode)(&turn, &resp_model, &refresh_ctx.request_id);
                refresh_ctx.status = 200;
                if info.key_type != wiwi_auth::KeyType::Master {
                    let _ = record_spend(&state, &info, &mut refresh_ctx).await;
                }
                record_tpm_usage(&state, &info, &refresh_ctx).await;
                let bytes = serde_json::to_vec(&Value::Object(payload.clone())).unwrap_or_default();
                cache
                    .set(
                        &cache_key,
                        wiwi_cache::CacheEntry {
                            payload: bytes,
                            media_headers: HashMap::from([(
                                "content-type".to_string(),
                                "application/json".to_string(),
                            )]),
                            stored_at: wiwi_cache::now_epoch_s(),
                            request_id: refresh_ctx.request_id.clone(),
                            model: resp_model,
                            tags: cache_tags,
                        },
                    )
                    .await;
                cache.record_fill(t0.elapsed().as_secs_f64());
                state.logs.log_request(build_log_event(&refresh_ctx));
            }
            Err(e) => {
                // Keep serving the old entry next TTL; the failure is logged.
                tracing::warn!(
                    request_id = %refresh_ctx.request_id,
                    detail = %e,
                    "cache_background_refresh_failed"
                );
            }
        }
        state.cache_refreshing.lock().remove(&key_for_task);
    });
}

#[allow(clippy::too_many_arguments)]
async fn start_stream(
    state: &SharedState,
    gateway: Arc<Gateway>,
    ctx: RequestContext,
    surface: Surface,
    model: String,
    info: AuthInfo,
    codec: Codec,
    body: Map<String, Value>,
) -> Result<Response, APIError> {
    let req_id = ctx.request_id.clone();
    let include_usage = ctx.ir_req.stream_options_include_usage;
    let _store_prompts = state
        .config
        .read()
        .await
        .wiwi_settings
        .store_prompts_in_spend_logs;
    let event_ids = state.config.read().await.router_settings.stream_event_ids;
    let _ = codec;
    let mut out = gateway.stream(ctx);
    // Pull the first item before committing to a streaming response: a
    // connect-time failure is still a real JSON error.
    let first = out.rx.recv().await;
    let first_is_error = matches!(
        &first,
        Some(StreamItem::Delta(dl::IRStreamDelta::StreamError(_)))
    );
    if first_is_error {
        if let Some(StreamItem::Delta(dl::IRStreamDelta::StreamError(e))) = &first {
            // Join the pump for its context: the refused turn is logged and
            // its reservations (TPM window, budget) are handed back, exactly
            // like a refused non-streaming request. Dropping the context here
            // leaked both on every connect-time failure.
            drop(out.rx);
            if let Ok(mut ctx) = out.handle.await {
                ctx.status = 502;
                ctx.error = Some(Arc::new(wiwi_providers::base::WiwiError::new(
                    502,
                    "api_error",
                    e.message.clone(),
                )));
                state.logs.log_request(build_log_event(&ctx));
                if ctx.usage.is_some() {
                    record_spend(state, &info, &mut ctx).await;
                } else {
                    release_reservation(state, &info, &mut ctx).await;
                }
            }
            let mut err = APIError::new(502, "api_error", e.message.clone(), surface);
            err.surface = surface;
            return Err(err);
        }
    }
    let encoder = Encoder::new(surface, &model, &req_id, include_usage);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(64);
    let state2 = state.clone();
    let body2 = body;
    let info2 = info.clone();
    let model2 = model.clone();
    tokio::spawn(async move {
        let mut encoder = encoder;
        let mut seq: i64 = 0;
        let mut chunks: i64 = 0;
        let mut completed = false;
        let mut errored = false;
        let mut first_opt = first;
        // Only a Responses turn that may be stored replays its deltas into a
        // stored object, so the other surfaces do no per-delta work.
        let capture =
            surface == Surface::Responses && body2.get("store") != Some(&Value::Bool(false));
        let mut stream_deltas: Vec<dl::IRStreamDelta> = Vec::new();
        // Forward items live as the pump produces them. Awaiting the pump's
        // handle first buffered the whole turn (no streaming) and deadlocked
        // once the bounded channel filled (Playground stuck on loading). The
        // request context is collected after the receiver drains.
        loop {
            let item = match first_opt.take() {
                Some(i) => Some(i),
                None => out.rx.recv().await,
            };
            let Some(item) = item else { break };
            match item {
                StreamItem::Delta(d) => {
                    if capture {
                        stream_deltas.push(d.clone());
                    }
                    if let dl::IRStreamDelta::StreamEnd = d {
                        completed = true;
                    }
                    if let dl::IRStreamDelta::StreamError(_) = d {
                        errored = true;
                    }
                    if let Some(chunk) = encoder.feed(&d) {
                        if !chunk.is_empty() {
                            chunks += 1;
                            seq += split_frames(&chunk).len() as i64;
                            let chunk = if event_ids {
                                inject_id(&chunk, seq)
                            } else {
                                chunk
                            };
                            if tx.send(Ok(chunk)).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                StreamItem::Frame(frame) => {
                    chunks += 1;
                    seq += split_frames(&frame).len() as i64;
                    let frame = if event_ids {
                        inject_id(&frame, seq)
                    } else {
                        frame
                    };
                    if tx.send(Ok(frame)).await.is_err() {
                        break;
                    }
                }
            }
        }
        // Drop the receiver so a pump still sending (client disconnected)
        // unblocks, then collect its context for logging/spend.
        drop(out.rx);
        let mut ctx = match out.handle.await {
            Ok(c) => c,
            Err(_) => return,
        };
        if errored {
            ctx.status = 502;
        }
        // Terminal frames, in the dialect's required order.
        if errored {
            if surface == Surface::Messages {
                let tail = encoder.terminal();
                if !tail.is_empty() {
                    let _ = tx.send(Ok(tail)).await;
                }
                let _ = tx
                    .send(Ok(
                        b"event: message_stop\ndata: {\"type\": \"message_stop\"}\n\n".to_vec(),
                    ))
                    .await;
            }
        } else if surface == Surface::Chat || surface == Surface::Playground {
            let tail = encoder.terminal();
            if !tail.is_empty() {
                let _ = tx.send(Ok(tail)).await;
            }
            let _ = tx.send(Ok(b"data: [DONE]\n\n".to_vec())).await;
        } else if surface == Surface::Messages {
            let tail = encoder.terminal();
            if !tail.is_empty() {
                let _ = tx.send(Ok(tail)).await;
            }
            let _ = tx
                .send(Ok(
                    b"event: message_stop\ndata: {\"type\": \"message_stop\"}\n\n".to_vec(),
                ))
                .await;
        } else {
            let tail = encoder.terminal();
            if !tail.is_empty() {
                let _ = tx.send(Ok(tail)).await;
            }
        }
        let _ = chunks;
        // Teardown bookkeeping: log, settle usage/spend, persist the stored
        // Responses object when the turn completed cleanly.
        state2.logs.log_request(build_log_event(&ctx));
        record_tpm_usage(&state2, &info2, &ctx).await;
        if ctx.usage.is_some() {
            if ctx.auth.is_some() {
                record_spend(&state2, &info2, &mut ctx).await;
            }
        } else {
            release_reservation(&state2, &info2, &mut ctx).await;
        }
        if surface == Surface::Responses
            && completed
            && !errored
            && body2.get("store") != Some(&Value::Bool(false))
        {
            if let Some(store) = state2.response_store().await {
                // Rebuilt from the turn's own IR deltas, so the stored copy
                // carries the same output items the client saw (text, tool
                // calls, encrypted reasoning). A bare usage-only turn stored
                // an empty `output`, and the next `previous_response_id`
                // replayed none of the assistant's answer.
                let payload =
                    wiwi_wire::openai_responses::ResponsesStreamEncoder::rebuild_stored_payload(
                        model2.clone(),
                        ctx.request_id.clone(),
                        &stream_deltas,
                    );
                let _ = store
                    .put(
                        &format!("resp_{}", ctx.request_id),
                        &info2.key_id,
                        ctx.group.as_deref().unwrap_or(""),
                        &stored_input_items(&body2),
                        &Value::Object(payload),
                    )
                    .await;
            }
        }
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .header("x-wiwi-request-id", req_id)
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    let _ = &mut resp;
    Ok(resp)
}

enum Encoder {
    Chat(wiwi_wire::openai_chat::ChatStreamEncoder),
    Completions(wiwi_wire::openai_completions::CompletionStreamEncoder),
    Messages(wiwi_wire::anthropic_messages::AnthropicStreamEncoder),
    Responses(wiwi_wire::openai_responses::ResponsesStreamEncoder),
}

impl Encoder {
    fn new(surface: Surface, model: &str, req_id: &str, include_usage: bool) -> Self {
        match surface {
            Surface::Messages => Encoder::Messages(
                wiwi_wire::anthropic_messages::AnthropicStreamEncoder::new(model, req_id),
            ),
            Surface::Responses => Encoder::Responses(
                wiwi_wire::openai_responses::ResponsesStreamEncoder::new(model, req_id),
            ),
            Surface::Completions => {
                Encoder::Completions(wiwi_wire::openai_completions::CompletionStreamEncoder::new(
                    model,
                    req_id,
                    include_usage,
                ))
            }
            _ => Encoder::Chat(wiwi_wire::openai_chat::ChatStreamEncoder::new(
                model,
                req_id,
                include_usage,
            )),
        }
    }

    fn feed(&mut self, d: &dl::IRStreamDelta) -> Option<Vec<u8>> {
        match self {
            Encoder::Chat(e) => e.feed(d),
            Encoder::Completions(e) => e.feed(d),
            Encoder::Messages(e) => e.feed(d),
            Encoder::Responses(e) => Some(e.feed(d)),
        }
    }

    fn terminal(&mut self) -> Vec<u8> {
        match self {
            Encoder::Chat(e) => e.final_frame(None, None),
            Encoder::Completions(e) => e.final_frame(None, None),
            Encoder::Messages(e) => e.final_frame(),
            Encoder::Responses(e) => e.completed(),
        }
    }
}

/// Split a chunk into its complete SSE frames (blank-line delimited).
pub fn split_frames(chunk: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i + 1 < chunk.len() {
        if &chunk[i..i + 2] == b"\n\n" {
            out.push(&chunk[start..i + 2]);
            i += 2;
            start = i;
            continue;
        }
        i += 1;
    }
    if start < chunk.len() {
        out.push(&chunk[start..]);
    }
    out
}

/// Port of `_inject_id`: retag every frame with the running sequence id.
fn inject_id(chunk: &[u8], last_id: i64) -> Vec<u8> {
    let mut out = Vec::with_capacity(chunk.len() + 32);
    let frames = split_frames(chunk);
    if frames.is_empty() {
        return chunk.to_vec();
    }
    let first_id = last_id - frames.len() as i64 + 1;
    for (id, frame) in (first_id..).zip(frames) {
        out.extend_from_slice(format!("id: {id}\n").as_bytes());
        out.extend_from_slice(frame);
    }
    out
}

async fn record_tpm_usage(state: &AppState, info: &AuthInfo, ctx: &RequestContext) {
    if let Some(u) = &ctx.usage {
        state
            .limiter
            .record_tokens(
                &info.key_id,
                u.prompt_tokens + u.completion_tokens,
                &ctx.request_id,
            )
            .await;
    }
}

/// Port of `_release_tpm_reservation`.
async fn release_reservation(state: &AppState, info: &AuthInfo, ctx: &mut RequestContext) {
    state.limiter.release(&info.key_id, &ctx.request_id).await;
    if ctx.budget_reserved > 0.0 {
        if let Some(auth) = state.auth.read().await.clone() {
            let _ = auth
                .release_budget_reservation(&info.key_id, ctx.budget_reserved)
                .await;
        }
        ctx.budget_reserved = 0.0;
    }
}

/// Port of `record_spend` (conditional charge + unconditional true-up).
async fn record_spend(state: &AppState, info: &AuthInfo, ctx: &mut RequestContext) -> bool {
    let cost = ctx.cost;
    let Some(auth) = state.auth.read().await.clone() else {
        return true;
    };
    if ctx.budget_reserved > 0.0 {
        let _ = auth
            .release_budget_reservation(&info.key_id, ctx.budget_reserved)
            .await;
        ctx.budget_reserved = 0.0;
    }
    match auth.update_spend(&info.key_id, cost).await {
        Ok(recorded) => {
            if !recorded {
                // Crossing the cap: the money is real, so record it
                // unconditionally; the caller still refuses this response.
                let _ = auth.apply_spend_trueup(&info.key_id, cost).await;
            }
            recorded
        }
        Err(_) => {
            state
                .spend_charge_failures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _ = auth.apply_spend_trueup(&info.key_id, cost).await;
            false
        }
    }
}

fn forward_headers(headers: &HeaderMap) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for name in FORWARDABLE_HEADERS {
        if let Some(v) = headers.get(*name).and_then(|v| v.to_str().ok()) {
            if !v.is_empty() {
                out.insert((*name).to_string(), v.to_string());
            }
        }
    }
    out
}

/// Port of `_session_id`: a header is authoritative, the query parameter is
/// the header-less fallback. Truncated to 128 chars.
pub fn session_id(headers: &HeaderMap, query_session: Option<&str>) -> Option<String> {
    let raw = headers
        .get("x-wiwi-session-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| query_session.map(|s| s.to_string()))?;
    let raw = raw.trim();
    if raw.is_empty() {
        None
    } else {
        Some(raw.chars().take(128).collect())
    }
}

// -- app factory ------------------------------------------------------------

/// Build the axum application: the API routes, then the SPA fallback.
pub fn create_app(state: SharedState) -> Router {
    let mut app = Router::new()
        .merge(crate::routers::v1::router())
        .merge(crate::routers::system::router())
        .merge(crate::routers::public::router())
        .merge(crate::routers::auth::router())
        .merge(crate::routers::admin::router())
        .merge(crate::routers::oauth::router())
        .merge(crate::routers::realtime::router());

    if let Some(dir) = crate::spa_static::resolve_static_dir() {
        let spa = Arc::new(crate::spa_static::SpaStatic::new(dir));
        app = app.fallback_service(tower::service_fn(move |req: axum::extract::Request| {
            let spa = spa.clone();
            async move { Ok::<_, std::convert::Infallible>(spa.serve(req).await) }
        }));
    } else {
        app = app.fallback(get(|| async { StatusCode::NOT_FOUND }));
    }
    // The request-body cap is enforced once, in `json_body`, against the
    // configured `max_request_body_mb` (a 413 in the caller's dialect). axum's
    // extractor default (2 MiB) would sit in front of it and answer an
    // oversized body with a plain-text rejection before that check ran.
    app.layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(state)
}

/// Helper so a handler can turn an `APIError` into the dialect body with the
/// request id header the Python middleware adds.
pub fn render_error(exc: APIError) -> Response {
    let rid = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
    let body = render(&exc, &rid);
    json_response(
        exc.status,
        Value::Object(body),
        &[("x-wiwi-request-id", rid)],
    )
}

/// Expose the shared `AuthService`/`UserService` clones routes need.
pub async fn auth_service(state: &AppState) -> Option<Arc<AuthService>> {
    state.auth.read().await.clone()
}

pub async fn user_service(state: &AppState) -> Option<Arc<UserService>> {
    state.users.read().await.clone()
}

/// `State` convenience for router modules.
pub type St<'a> = State<SharedState>;

/// Re-exported so routers can take a raw request when they need the peer IP.
pub async fn peer_of(req: &Request) -> Option<std::net::SocketAddr> {
    req.extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0)
}

#[cfg(test)]
mod proxy_tests {
    use super::{client_ip, peer_is_trusted, request_is_https};
    use axum::http::{HeaderMap, HeaderValue};
    use std::net::SocketAddr;

    fn peer(addr: &str) -> Option<SocketAddr> {
        Some(addr.parse().unwrap())
    }

    fn headers(name: &'static str, value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(name, HeaderValue::from_str(value).unwrap());
        h
    }

    #[test]
    fn trusted_peer_parses_cidrs_and_exact_ips() {
        let trusted = vec!["127.0.0.1/32".to_string(), "10.0.0.0/8".to_string()];
        assert!(peer_is_trusted(peer("10.1.2.3:1234"), &trusted));
        assert!(peer_is_trusted(peer("127.0.0.1:1234"), &trusted));
        assert!(!peer_is_trusted(peer("192.168.0.1:1234"), &trusted));
        assert!(!peer_is_trusted(None, &trusted));
        assert!(!peer_is_trusted(peer("10.0.0.1:1"), &[]));
    }

    #[test]
    fn forwarded_headers_are_ignored_from_untrusted_peers() {
        let trusted = vec!["10.0.0.0/8".to_string()];
        let h = headers("x-forwarded-for", "203.0.113.9, 10.0.0.2");
        assert_eq!(
            client_ip(&h, peer("198.51.100.4:1"), &trusted),
            "198.51.100.4"
        );
        assert_eq!(client_ip(&h, peer("10.0.0.2:1"), &trusted), "203.0.113.9");

        let proto = headers("x-forwarded-proto", "https, http");
        assert!(!request_is_https(&proto, peer("198.51.100.4:1"), &trusted));
        assert!(request_is_https(&proto, peer("10.0.0.2:1"), &trusted));
        assert!(!request_is_https(&proto, peer("10.0.0.2:1"), &[]));
    }
}
