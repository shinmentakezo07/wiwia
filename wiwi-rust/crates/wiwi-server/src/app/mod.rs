//! Port of `wiwi/server/app.py` — the axum app factory, the auth guards, the
//! shared execution pipeline (`run_chat_like`) and the session helpers.
//!
//! The Python app is a FastAPI application whose handlers live in
//! `wiwi/server/routers/`; the same split is kept here: this module owns the
//! guards, error rendering, JSON-body admission and the chat pipeline, and
//! `routers/` owns the HTTP shapes.

pub mod auth;
pub mod pipeline;
pub mod responses;
pub mod spend;

use auth::raw_session_cookie;
pub use auth::{
    authenticate, bearer_token, client_ip, key_owner_id, master_actor, peer_is_trusted,
    request_is_https, require_admin, require_user, resolve_current_user, session_cookie,
};
pub use pipeline::{run_chat_like, run_chat_like_with_query, session_id, split_frames};
pub use responses::{codec_for, json_body, json_response, ok, Codec, HistoryFn};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde_json::{json, Map, Value};

use wiwi_auth::{sign_session, verify_session, SESSION_RENEW_AFTER_S, SESSION_TTL};
use wiwi_auth::{AuthInfo, AuthService, UserInfo, UserService};
use wiwi_cache::{
    hit_rebase::rebase_cached_body, is_cacheable_request, response_cache_key,
    should_xfetch_recompute,
};
use wiwi_context::{RequestContext, Surface};
use wiwi_core::gateway::{build_log_event, Gateway, StreamItem};
use wiwi_core::telemetry::{context_of, span_to_any, Span, Tracer};
use wiwi_ir as ir;
use wiwi_streaming::deltas as dl;

use crate::errors::{render, APIError};
use crate::state::AppState;

/// Port of the synthetic master identity.
pub const SYNTHETIC_MASTER_ID: &str = "master";

pub type SharedState = Arc<AppState>;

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

/// Python `str(float)` for budget limits (`10.0` stays `"10.0"`).
fn py_float_str(v: f64) -> String {
    if v.is_nan() {
        return "nan".to_string();
    }
    if v.is_infinite() {
        return if v.is_sign_negative() { "-inf" } else { "inf" }.to_string();
    }
    if v.fract() == 0.0 && v.abs() < 1e16 {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

/// Python `:g` formatting (6 significant digits, trailing zeros stripped).
fn fmt_g(v: f64) -> String {
    if v.is_nan() {
        return "nan".to_string();
    }
    if v.is_infinite() {
        return if v.is_sign_negative() { "-inf" } else { "inf" }.to_string();
    }
    if v == 0.0 {
        return "0".to_string();
    }
    let abs = v.abs();
    if (1e-4..1e6).contains(&abs) {
        let int_digits = (abs.log10().floor() as i32 + 1).max(0);
        let decimals = (6 - int_digits).max(0) as usize;
        let s = format!("{v:.decimals$}");
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s
        }
    } else {
        let s = format!("{v:.5e}");
        if let Some((mant, exp)) = s.split_once('e') {
            let mant = mant.trim_end_matches('0').trim_end_matches('.');
            let e: i32 = exp.parse().unwrap_or(0);
            format!("{mant}e{}{:02}", if e < 0 { "-" } else { "+" }, e.abs())
        } else {
            s
        }
    }
}

/// Port of `_latin1_header_value` — latin-1 with `?` replacement, C0/DEL
/// controls mapped to spaces, leading/trailing space/tab stripped.
fn latin1_header_value(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| {
            let o = c as u32;
            if o > 0xff {
                '?'
            } else {
                char::from_u32(o).unwrap_or('?')
            }
        })
        .map(|c| {
            if (c as u32) < 0x20 || c as u32 == 0x7f {
                ' '
            } else {
                c
            }
        })
        .collect();
    cleaned.trim_matches([' ', '\t']).to_string()
}

/// Port of `_model_group_is_unpriced`: true only when the group does not
/// resolve to any deployment, or no deployment in it has a pricing row.
fn model_group_is_unpriced(state: &AppState, group: &str) -> bool {
    let (resolved, deps) = state.router.resolve_group(group);
    if resolved.is_none() || deps.is_empty() {
        return true;
    }
    let cost = state.cost.read();
    for dep in &deps {
        let key = format!("{}/{}", dep.provider.provider_type, dep.model_id);
        if cost
            .resolve(
                &key,
                Some(&dep.provider.provider_type),
                Some(&dep.provider.name),
            )
            .is_some()
        {
            return false;
        }
    }
    true
}

fn rewritten_v1_path(path: &str) -> Option<String> {
    if path == "/V1" || path.starts_with("/V1/") {
        Some(format!("/v1{}", &path[3..]))
    } else {
        None
    }
}

/// Sliding session cookie renewal (`RequestIdMiddleware._maybe_renew_session_cookie`):
/// re-sign a verified cookie once it is past half its TTL.
async fn renewal_token_for(state: &AppState, raw_cookie: &str) -> Option<String> {
    if raw_cookie.is_empty() {
        return None;
    }
    let users_secret = state
        .users
        .read()
        .await
        .as_ref()
        .map(|u| u.session_secret().to_string());
    let secret = match users_secret {
        Some(s) if !s.is_empty() => s,
        _ => {
            let env_secret = std::env::var("WIWI_SESSION_SECRET")
                .ok()
                .filter(|s| !s.is_empty());
            match env_secret {
                Some(s) => s,
                None => state
                    .config
                    .read()
                    .await
                    .general_settings
                    .master_key
                    .clone(),
            }
        }
    };
    if secret.is_empty() {
        return None;
    }
    let (uid, role, expires) = verify_session(&secret, raw_cookie)?;
    let now = wiwi_recovery::wall_clock();
    if expires - now > SESSION_RENEW_AFTER_S {
        return None;
    }
    Some(sign_session(&secret, &uid, &role, now + SESSION_TTL))
}

/// Pure-ASGI `RequestIdMiddleware` counterpart: `/V1` normalization, request
/// id, early Content-Length 413, streamed byte cap, sliding cookie renewal,
/// `x-wiwi-request-id` and `x-wiwi-latency-ms` on every response.
async fn pipeline_middleware(
    State(state): State<SharedState>,
    req: Request,
    next: Next,
) -> Response {
    let t0 = std::time::Instant::now();
    let (max_body_mb, trusted_proxies) = {
        let cfg = state.config.read().await;
        (
            cfg.wiwi_settings.max_request_body_mb as f64,
            cfg.general_settings.trusted_proxies.clone(),
        )
    };
    let max_body_bytes = (max_body_mb * 1024.0 * 1024.0) as i128;
    let orig_path = req.uri().path().to_string();
    let exempt = orig_path == "/admin/backup/import";
    let rid = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();

    if !exempt {
        let cl = req
            .headers()
            .get_all(header::CONTENT_LENGTH)
            .iter()
            .next()
            .map(|v| v.as_bytes());
        if let Some(bytes) = cl {
            // Python `cl.isdigit()`: non-empty ASCII decimal digits only.
            if !bytes.is_empty() && bytes.iter().all(|b| b.is_ascii_digit()) {
                let cl_val = std::str::from_utf8(bytes)
                    .ok()
                    .and_then(|s| s.parse::<u128>().ok())
                    .unwrap_or(u128::MAX);
                let too_big = if max_body_bytes < 0 {
                    true
                } else {
                    cl_val > max_body_bytes as u128
                };
                if too_big {
                    let path = rewritten_v1_path(&orig_path).unwrap_or(orig_path.clone());
                    let surface = surface_for_path(&path);
                    let exc = APIError::new(
                        413,
                        "invalid_request_error",
                        format!("request body exceeds {} MiB", fmt_g(max_body_mb)),
                        surface,
                    );
                    let body = render(&exc, &rid);
                    return json_response(413, Value::Object(body), &[("x-wiwi-request-id", rid)]);
                }
            }
        }
    }

    let mut secure_cookie = req.uri().scheme_str() == Some("https");
    if !secure_cookie && !trusted_proxies.is_empty() {
        let peer = req
            .extensions()
            .get::<ConnectInfo<std::net::SocketAddr>>()
            .map(|c| c.0);
        if peer_is_trusted(peer, &trusted_proxies) {
            if let Some(v) = req.headers().get_all("x-forwarded-proto").iter().next() {
                if let Ok(s) = v.to_str() {
                    if s.split(',')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .eq_ignore_ascii_case("https")
                    {
                        secure_cookie = true;
                    }
                }
            }
        }
    }

    let (mut parts, body) = req.into_parts();
    let raw_cookie = raw_session_cookie(&parts.headers);
    if let Some(new_path) = rewritten_v1_path(parts.uri.path()) {
        let pq_str = match parts.uri.query() {
            Some(q) => format!("{new_path}?{q}"),
            None => new_path,
        };
        if let Ok(pq) = pq_str.parse::<axum::http::uri::PathAndQuery>() {
            let mut uri_parts = parts.uri.clone().into_parts();
            uri_parts.path_and_query = Some(pq);
            if let Ok(uri) = axum::http::Uri::from_parts(uri_parts) {
                parts.uri = uri;
            }
        }
    }
    // `spa_static` reads the request's x-wiwi-request-id for its API 404 body.
    if let Ok(hv) = HeaderValue::from_str(&rid) {
        parts.headers.insert("x-wiwi-request-id", hv);
    }

    let capped_body = if exempt {
        body
    } else {
        // Bounded streamed/chunked cap: yield bytes up to the cap plus one
        // trailing byte past it and then end the body, so `json_body`'s own
        // length measurement (`body_too_large` equivalent) always trips.
        let cap_limit = max_body_bytes.max(0) as u64;
        let stream = futures::stream::unfold(
            (body.into_data_stream(), 0u64, false),
            move |(mut data_stream, mut seen, mut done)| async move {
                if done {
                    return None;
                }
                match futures::StreamExt::next(&mut data_stream).await {
                    Some(Ok(bytes)) => {
                        let len = bytes.len() as u64;
                        seen = seen.saturating_add(len);
                        if seen > cap_limit {
                            let prev = seen - len;
                            let remaining = cap_limit.saturating_sub(prev);
                            let take = (remaining as usize).saturating_add(1).min(bytes.len());
                            done = true;
                            return Some((Ok(bytes.slice(..take)), (data_stream, seen, done)));
                        }
                        Some((Ok(bytes), (data_stream, seen, done)))
                    }
                    Some(Err(e)) => {
                        done = true;
                        Some((Err(e), (data_stream, seen, done)))
                    }
                    None => None,
                }
            },
        );
        Body::from_stream(stream)
    };

    let mut resp = next.run(Request::from_parts(parts, capped_body)).await;
    if !resp.headers().contains_key("x-wiwi-request-id") {
        if let Ok(hv) = HeaderValue::from_str(&rid) {
            resp.headers_mut().insert("x-wiwi-request-id", hv);
        }
    }
    if let Ok(hv) = HeaderValue::from_str(&format!("{:.1}", t0.elapsed().as_secs_f64() * 1000.0)) {
        resp.headers_mut().insert("x-wiwi-latency-ms", hv);
    }

    let has_session_cookie = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .any(|v| v.as_bytes().starts_with(b"wiwi_session="));
    if !has_session_cookie && !raw_cookie.is_empty() {
        if let Some(token) = renewal_token_for(&state, &raw_cookie).await {
            let cookie = format!(
                "wiwi_session={token}; Max-Age={}; Path=/; HttpOnly; SameSite=lax{}",
                SESSION_TTL as i64,
                if secure_cookie { "; Secure" } else { "" }
            );
            if let Ok(hv) = HeaderValue::from_str(&cookie) {
                resp.headers_mut().append(header::SET_COOKIE, hv);
            }
        }
    }
    resp
}

/// Build the axum application: the API routes, then the SPA fallback.
pub fn create_app(state: SharedState) -> Router {
    let metrics_path = state.metrics_path.clone();
    let mut app = Router::new()
        .merge(crate::routers::v1::router())
        .merge(crate::routers::system::router(&metrics_path))
        .merge(crate::routers::public::router())
        .merge(crate::routers::auth::router())
        .merge(crate::routers::admin::router())
        .merge(crate::routers::realtime::router());

    if let Some(dir) = crate::spa_static::resolve_static_dir() {
        let spa = Arc::new(crate::spa_static::SpaStatic::new(dir).with_metrics_path(metrics_path));
        app = app.fallback_service(tower::service_fn(move |req: axum::extract::Request| {
            let spa = spa.clone();
            async move { Ok::<_, std::convert::Infallible>(spa.serve(req).await) }
        }));
    } else {
        app = app.fallback(get(|| async {
            json_response(404, serde_json::json!({"detail": "Not Found"}), &[])
        }));
    }
    // axum's `Router::layer` runs after route matching, so wrapping the real
    // router as a service behind an outer fallback lets `pipeline_middleware`
    // normalize `/V1` paths BEFORE inner route matching (and run once for
    // every route, fallback, 404 and 405). axum's 2 MiB extractor default is
    // disabled on the inner router so the dialect 413 cap owns the refusal.
    let inner: Router = app
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(state.clone());
    let outer: Router = Router::new().fallback_service(tower::service_fn(move |req: Request| {
        let inner = inner.clone();
        async move {
            match tower::ServiceExt::oneshot(inner, req).await {
                Ok(resp) => Ok::<_, std::convert::Infallible>(resp),
                Err(never) => match never {},
            }
        }
    }));
    outer.layer(middleware::from_fn_with_state(state, pipeline_middleware))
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
