//! Port of `wiwi/server/routers/auth.py` — signup / login / logout / me /
//! playground-key.

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, State};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};

use wiwi_auth::{ct_eq, sign_session, AuthError, SESSION_TTL};

use crate::app::{
    client_ip, json_body, json_response, request_is_https, resolve_current_user, SharedState,
    SYNTHETIC_MASTER_ID,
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
    // Starlette's `delete_cookie(path="/")` uses its defaults: httponly=False,
    // samesite="lax", max_age=0, path="/".
    if let Ok(v) = HeaderValue::from_str("wiwi_session=; Max-Age=0; Path=/; SameSite=Lax") {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    resp
}

/// Python truthiness for a JSON `master_key` value.
fn py_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Python `str(mk)` for comparing a non-string master key.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    }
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
        Err(AuthError::Invalid(msg)) => {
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
        Err(e) => {
            // Python only catches ValueError; an underlying DB failure surfaces
            // as a 500, never a 400 validation error.
            tracing::error!(error = %e, "auth_signup_create_user_failed");
            return APIError::new(
                500,
                "api_error",
                "internal server error",
                wiwi_context::Surface::Chat,
            )
            .into_response();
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
    let raw_user = match body.get("username") {
        None => "",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => {
            return APIError::new(
                401,
                "authentication_error",
                "invalid credentials",
                wiwi_context::Surface::Chat,
            )
            .into_response();
        }
    };
    let norm_user = raw_user.trim().to_lowercase();
    let trusted = state
        .config
        .read()
        .await
        .general_settings
        .trusted_proxies
        .clone();
    let ip = client_ip(&headers, peer_addr, &trusted);
    let mk_val = body.get("master_key");
    let has_mk = py_truthy(mk_val);
    let scope = if has_mk {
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
    if has_mk {
        let configured = state
            .config
            .read()
            .await
            .general_settings
            .master_key
            .clone();
        let mk_str = mk_val.map(py_str).unwrap_or_default();
        if ct_eq(mk_str.as_bytes(), configured.as_bytes()) {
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
    let password = match body.get("password") {
        None => "",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => {
            return APIError::new(
                401,
                "authentication_error",
                "invalid credentials",
                wiwi_context::Surface::Chat,
            )
            .into_response();
        }
    };
    let verified = match users.verify(&norm_user, password).await {
        Ok(u) => u,
        Err(AuthError::Invalid(_)) => None,
        Err(e) => {
            // Python catches only ValueError here; a DB failure must surface as
            // a 500 rather than a misleading "invalid credentials" 401.
            tracing::error!(error = %e, "auth_login_verify_failed");
            return APIError::new(
                500,
                "api_error",
                "internal server error",
                wiwi_context::Surface::Chat,
            )
            .into_response();
        }
    };
    let Some(user) = verified.filter(|u| !u.disabled) else {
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
        state.pg_bearers.drop_key(&who.id);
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
    // Python's `CurrentUser` guard (dependencies.require_user) raises
    // "authentication required", distinct from app.rs's require_user text.
    let Some(actor) = resolve_current_user(&state, &headers).await else {
        return APIError::new(
            401,
            "authentication_error",
            "authentication required",
            wiwi_context::Surface::Chat,
        )
        .into_response();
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
