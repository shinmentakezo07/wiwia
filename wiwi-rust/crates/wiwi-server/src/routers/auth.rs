//! Port of `wiwi/server/routers/auth.py` — signup / login / logout / me /
//! playground-key.

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, State};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};

use wiwi_auth::{sign_session, SESSION_TTL};

use crate::app::{
    bearer_token, client_ip, json_body, json_response, request_is_https, require_user,
    resolve_current_user, SharedState, SYNTHETIC_MASTER_ID,
};
use crate::errors::APIError;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/auth/signup", post(signup))
        .route("/auth/login", post(login))
        .route("/auth/logout", post(logout))
        .route("/auth/me", get(me))
        .route("/auth/playground-key", post(playground_key))
}

fn set_session_cookie(
    mut resp: Response,
    secret: &str,
    uid: &str,
    role: &str,
    secure: bool,
) -> Response {
    let token = sign_session(secret, uid, role, wiwi_recovery::wall_clock() + SESSION_TTL);
    let cookie = format!(
        "wiwi_session={token}; Max-Age={}; Path=/; HttpOnly; SameSite=Lax{}",
        SESSION_TTL as i64,
        if secure { "; Secure" } else { "" }
    );
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

fn clear_session_cookie(mut resp: Response) -> Response {
    if let Ok(v) = HeaderValue::from_str("wiwi_session=; Max-Age=0; Path=/; HttpOnly; SameSite=Lax")
    {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

async fn signup(
    State(state): State<SharedState>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<std::net::SocketAddr>>>,
    body: Bytes,
) -> Response {
    let peer_addr = peer.as_ref().map(|e| e.0 .0);
    let body = match json_body(&state, &headers, "/auth/signup", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let users = match state.users.read().await.clone() {
        Some(u) => u,
        None => {
            return APIError::new(
                500,
                "api_error",
                "user service not initialized",
                wiwi_context::Surface::Chat,
            )
            .into_response()
        }
    };
    let (Some(username), Some(password)) = (
        body.get("username").and_then(Value::as_str),
        body.get("password").and_then(Value::as_str),
    ) else {
        return APIError::new(
            400,
            "invalid_request_error",
            "username and password must be strings",
            wiwi_context::Surface::Chat,
        )
        .into_response();
    };
    let trusted = state
        .config
        .read()
        .await
        .general_settings
        .trusted_proxies
        .clone();
    let scope = client_ip(&headers, peer_addr, &trusted);
    let (allowed, retry_after) = state.signup_throttle.try_consume(&scope);
    if !allowed {
        let mut resp = APIError::new(
            429,
            "rate_limit_error",
            format!("too many signups from this address, retry in {retry_after}s"),
            wiwi_context::Surface::Chat,
        )
        .into_response();
        resp.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&retry_after.to_string()).unwrap(),
        );
        return resp;
    }
    let user = match users.create_user(username, password).await {
        Ok(u) => u,
        Err(e) => {
            let msg = e.to_string();
            let status = if msg.contains("already taken") {
                409
            } else {
                400
            };
            let etype = if status == 409 {
                "conflict"
            } else {
                "invalid_request_error"
            };
            return APIError::new(status, etype, msg, wiwi_context::Surface::Chat).into_response();
        }
    };
    let anon = resolve_current_user(&state, &headers).await.is_none();
    let body = json!({"user": {"id": user.id, "username": user.username, "role": user.role}});
    let resp = json_response(201, body, &[]);
    if anon {
        let secure = request_is_https(&headers, peer_addr, &trusted);
        let secret = users.session_secret().to_string();
        return set_session_cookie(resp, &secret, &user.id, &user.role, secure);
    }
    resp
}

async fn login(
    State(state): State<SharedState>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<std::net::SocketAddr>>>,
    body: Bytes,
) -> Response {
    let peer_addr = peer.as_ref().map(|e| e.0 .0);
    let body = match json_body(&state, &headers, "/auth/login", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let users = match state.users.read().await.clone() {
        Some(u) => u,
        None => {
            return APIError::new(
                500,
                "api_error",
                "user service not initialized",
                wiwi_context::Surface::Chat,
            )
            .into_response()
        }
    };
    let raw_user = body.get("username").and_then(Value::as_str).unwrap_or("");
    let norm_user = raw_user.trim().to_lowercase();
    let trusted = state
        .config
        .read()
        .await
        .general_settings
        .trusted_proxies
        .clone();
    let ip = client_ip(&headers, peer_addr, &trusted);
    let mk = body.get("master_key").and_then(Value::as_str).unwrap_or("");
    let scope = if !mk.is_empty() {
        format!("{ip}:master")
    } else {
        format!("{ip}:{norm_user}")
    };
    let (allowed, retry_after) = state.login_throttle.try_consume(&scope);
    if !allowed {
        let mut resp = APIError::new(
            429,
            "rate_limit_error",
            format!("too many failed login attempts, retry in {retry_after}s"),
            wiwi_context::Surface::Chat,
        )
        .into_response();
        resp.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&retry_after.to_string()).unwrap(),
        );
        return resp;
    }
    if !mk.is_empty() {
        let configured = state
            .config
            .read()
            .await
            .general_settings
            .master_key
            .clone();
        if mk == configured {
            state.login_throttle.reset(&scope);
            let secret = users.session_secret().to_string();
            let resp = json_response(
                200,
                json!({"user": {"id": SYNTHETIC_MASTER_ID, "username": SYNTHETIC_MASTER_ID, "role": "admin"}}),
                &[],
            );
            let secure = request_is_https(&headers, peer_addr, &trusted);
            return set_session_cookie(resp, &secret, SYNTHETIC_MASTER_ID, "admin", secure);
        }
        return APIError::new(
            401,
            "authentication_error",
            "invalid master key",
            wiwi_context::Surface::Chat,
        )
        .into_response();
    }
    let Some(password) = body.get("password").and_then(Value::as_str) else {
        return APIError::new(
            401,
            "authentication_error",
            "invalid credentials",
            wiwi_context::Surface::Chat,
        )
        .into_response();
    };
    let Some(user) = users
        .verify(&norm_user, password)
        .await
        .unwrap_or(None)
        .filter(|u| !u.disabled)
    else {
        return APIError::new(
            401,
            "authentication_error",
            "invalid credentials",
            wiwi_context::Surface::Chat,
        )
        .into_response();
    };
    state.login_throttle.reset(&scope);
    let secret = users.session_secret().to_string();
    let body = json!({"user": {"id": user.id, "username": user.username, "role": user.role}});
    let resp = json_response(200, body, &[]);
    let secure = request_is_https(&headers, peer_addr, &trusted);
    set_session_cookie(resp, &secret, &user.id, &user.role, secure)
}

async fn logout(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Some(who) = resolve_current_user(&state, &headers).await {
        state.pg_bearers.write().await.remove(&who.id);
    }
    clear_session_cookie(json_response(200, json!({"ok": true}), &[]))
}

async fn me(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    match resolve_current_user(&state, &headers).await {
        None => json_response(200, json!({"user": null}), &[]),
        Some(u) => json_response(
            200,
            json!({"user": {"id": u.id, "username": u.username, "role": u.role}}),
            &[],
        ),
    }
}

async fn playground_key(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    if state.auth.read().await.is_none() {
        return APIError::new(
            500,
            "api_error",
            "gateway not initialized",
            wiwi_context::Surface::Chat,
        )
        .into_response();
    }
    match crate::playground::playground_bearer(&state, &actor).await {
        Ok(key) => json_response(200, json!({"key": key}), &[]),
        Err(_) => APIError::new(
            500,
            "api_error",
            "could not prepare the playground key",
            wiwi_context::Surface::Chat,
        )
        .into_response(),
    }
}

#[allow(dead_code)]
fn _unused(_: &HeaderMap, _: fn(&HeaderMap) -> String) {
    let _ = bearer_token;
}
