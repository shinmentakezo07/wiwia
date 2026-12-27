//! The Cline and Hermes OAuth admin surfaces.
//!
//! Hermes is a full device-code flow on top of [`wiwi_providers::hermes_oauth`]
//! (the same module the adapter refreshes through): request a code, poll the
//! portal, and store the resulting credential as a `hermes:` pool key.
//!
//! Cline's OAuth surfaces port `wiwi/server/routers/cline_oauth.py`
//! contract-for-contract: paste-code `connect` (offline `exchange_code`
//! with the record-merge semantics for truncated codes), redirect-based
//! `auto-connect` (mints a single-use pending session and returns Cline's
//! `auth_url`), `login-url`, `status` (with the AUDIT #411 credential
//! fallback), `refresh` (delegating to the shared auto-refresh worker) and
//! `disconnect` (clearing the record and the refresh worker's per-provider
//! state). The stored record lives under the same
//! `cline_oauth:<provider>` settings key the Python uses, with the same
//! fingerprint-based pool-key ownership on rotation.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use axum::Router;
use serde_json::{json, Map, Value};

use wiwi_auth::mask_key;
use wiwi_providers::{cline_oauth, hermes_oauth};
use wiwi_router::{Deployment, ProviderAccount, ProviderKey};

use crate::app::{json_body, json_response, request_is_https, require_admin, SharedState};
use crate::errors::APIError;

fn err(status: u16, etype: &str, msg: impl Into<String>) -> Response {
    APIError::new(status, etype, msg, wiwi_context::Surface::Chat).into_response()
}

async fn audit_extra(
    state: &SharedState,
    actor: &str,
    action: &str,
    target: &str,
    diff: Value,
    extra: Map<String, Value>,
) {
    crate::observability::audit_admin(state, actor, action, target, diff, extra).await;
}

fn extra_map(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

// -- Cline -------------------------------------------------------------------

fn cline_setting_key(provider: &str) -> String {
    format!("cline_oauth:{provider}")
}

async fn cline_record(state: &SharedState, provider: &str) -> Option<Map<String, Value>> {
    let store = state.config_store().await?;
    store
        .get_setting(&cline_setting_key(provider))
        .await
        .ok()
        .flatten()
        .and_then(|v| v.as_object().cloned())
}

/// Absolute base URL (scheme + host) for building the browser-callback URL
/// Port of `_cline_callback_redirect`: redirect the browser back to the
/// SPA's `return_path` with query params signalling success/failure. This
/// is a browser-navigation endpoint, not an API call, so every outcome —
/// including failure — is a redirect, never a bare JSON error body.
fn cline_callback_redirect(
    return_path: &str,
    provider: &str,
    email: Option<&str>,
    error: Option<&str>,
) -> Response {
    let mut params: Vec<(String, String)> =
        vec![("cline_provider".to_string(), provider.to_string())];
    if let Some(email) = email {
        params.push(("cline_connected".to_string(), "1".to_string()));
        params.push(("cline_email".to_string(), email.to_string()));
    }
    if let Some(error) = error {
        params.push(("cline_error".to_string(), error.to_string()));
    }
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .finish();
    let sep = if return_path.contains('?') { '&' } else { '?' };
    Redirect::to(&format!("{return_path}{sep}{query}")).into_response()
}

/// Port of `_cline_callback_error` — the missing-code/state 400. Every
/// OTHER failure after the pending session is resolved is a browser
/// redirect (see `cline_callback_redirect`); this one bare JSON 400 is the
/// one case Python's own handler uses it for too (code/state entirely
/// absent, before any session — and thus any `return_path` — is known).
fn cline_callback_error(message: impl Into<String>) -> Response {
    err(400, "invalid_request_error", message)
}

pub async fn cline_status(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let provider = q.get("provider").cloned().unwrap_or_default();
    let provider = provider.trim().to_string();
    let Some(acct) = state.router.provider(&provider) else {
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{provider}'"),
        );
    };
    let record = cline_record(&state, &provider).await.unwrap_or_default();
    if record.is_empty() {
        // AUDIT #411: an account provisioned by pasting a credential file
        // never creates the `cline_oauth:<name>` settings row, but its JWT
        // lives on the pool key. Fall back to decoding that so the console
        // says "expired credential, still deployed" instead of reporting a
        // serving account as disconnected.
        let mut claims = Map::new();
        for k in acct.keys() {
            claims = cline_oauth::jwt_credential_claims(&k.secret);
            if !claims.is_empty() {
                break;
            }
        }
        if claims.is_empty() {
            return json_response(200, json!({"connected": false}), &[]);
        }
        let exp_epoch = claims.get("exp").and_then(Value::as_f64);
        let exp_iso = exp_epoch.map(|e| {
            chrono::DateTime::from_timestamp(e as i64, 0)
                .unwrap_or_default()
                .to_rfc3339()
        });
        let needs_refresh = exp_epoch
            .is_some_and(|e| e - wiwi_recovery::wall_clock() <= cline_oauth::REFRESH_LEAD_S as f64);
        return json_response(
            200,
            json!({
                "connected": true,
                "email": claims.get("email").cloned().unwrap_or(Value::Null),
                "expires_at": exp_iso,
                "needs_refresh": needs_refresh,
                "source": "credential",
            }),
            &[],
        );
    }
    let expires_epoch = record
        .get("expires_at")
        .and_then(Value::as_str)
        .and_then(|s| cline_oauth::parse_expires_at(Some(s)));
    json_response(
        200,
        json!({
            "connected": true,
            "email": record.get("email").cloned().unwrap_or(Value::Null),
            "expires_at": record.get("expires_at").cloned().unwrap_or(Value::Null),
            "needs_refresh": expires_epoch
                .is_some_and(|e| cline_oauth::expires_within_lead(e, None)),
        }),
        &[],
    )
}

/// Port of `_cline_connect_record`: the OAuth record to persist for a
/// freshly exchanged auth code. `exchange_code` returns `None` for fields
/// a truncated Google-OAuth code has swallowed, so every field the exchange
/// omits falls back to what is already stored — writing `None` over a
/// working record silently disarmed auto-refresh (the sweep skips any
/// record with no refresh_token). A missing `expires_at` is resolved to a
/// fresh forward window rather than preserved: keeping the stale one would
/// leave the record permanently due and re-present the single-use grant on
/// every tick. The fingerprint of the token this record issues is stamped
/// so a later rotation knows which pool keys it owns.
async fn cline_connect_record(
    state: &SharedState,
    provider: &str,
    tokens: &cline_oauth::ClineTokens,
) -> Map<String, Value> {
    let existing = cline_record(state, provider).await.unwrap_or_default();
    let pick = |fresh: Option<String>, old: Option<&Value>| -> Value {
        fresh
            .filter(|s| !s.is_empty())
            .map(Value::String)
            .or_else(|| old.filter(|v| !v.is_null()).cloned())
            .unwrap_or(Value::Null)
    };
    let mut record = Map::new();
    record.insert(
        "refresh_token".to_string(),
        pick(tokens.refresh_token.clone(), existing.get("refresh_token")),
    );
    record.insert(
        "email".to_string(),
        pick(tokens.email.clone(), existing.get("email")),
    );
    record.insert(
        "expires_at".to_string(),
        Value::String(resolve_record_expires_at(tokens.expires_at.as_deref())),
    );
    record.insert(
        "access_fingerprint".to_string(),
        Value::String(cline_oauth::access_fingerprint(&tokens.access_token)),
    );
    record
}

/// Non-empty fresh `expires_at` wins; missing or empty falls forward to a
/// fresh window (Python: `tokens.get("expires_at") or resolve_expires_at(None)`).
fn resolve_record_expires_at(fresh: Option<&str>) -> String {
    fresh
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| cline_oauth::resolve_expires_at(&Value::Null, None))
}

/// The `access_fingerprint` the record carried *before* a new token
/// replaced it — what tells `store_access_token` which pool keys the new
/// token may overwrite.
async fn cline_owned_fingerprint(state: &SharedState, provider: &str) -> Option<String> {
    cline_record(state, provider).await.and_then(|r| {
        r.get("access_fingerprint")
            .and_then(Value::as_str)
            .map(str::to_string)
    })
}

pub async fn cline_connect(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/cline/oauth", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let code = body
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if provider.is_empty() || code.is_empty() {
        return err(
            400,
            "invalid_request_error",
            "provider and code are required",
        );
    }
    let Some(acct) = state.router.provider(&provider) else {
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{provider}'"),
        );
    };
    if acct.provider_type != "cline" {
        return err(
            400,
            "invalid_request_error",
            format!("provider '{provider}' is not a Cline account"),
        );
    }
    let tokens = match cline_oauth::exchange_code(&code) {
        Ok(t) => t,
        Err(e) => {
            return err(
                400,
                "invalid_request_error",
                format!("invalid Cline code: {e}"),
            );
        }
    };
    // Reject an empty pool BEFORE persisting anything: the OAuth state must
    // not survive a connect that had nowhere to land the token.
    if acct.keys().is_empty() {
        return err(
            400,
            "invalid_request_error",
            format!("provider '{provider}' has no keys — add a pool key first, then connect"),
        );
    }
    let owned = cline_owned_fingerprint(&state, &provider).await;
    let record = cline_connect_record(&state, &provider, &tokens).await;
    let email = record.get("email").cloned().unwrap_or(Value::Null);
    // The record (the only copy of the replacement single-use grant) is
    // persisted first, the pool keys second — the same ordering the refresh
    // worker uses.
    if let Some(store) = state.config_store().await {
        if let Err(e) = store
            .set_setting(&cline_setting_key(&provider), &Value::Object(record))
            .await
        {
            return err(500, "api_error", e.to_string());
        }
    }
    let written = state
        .cline_worker()
        .await
        .store_access_token(&provider, &tokens.access_token, owned.as_deref())
        .await;
    if written == 0 {
        return err(
            400,
            "invalid_request_error",
            format!("provider '{provider}' has no keys — add a pool key first, then connect"),
        );
    }
    audit_extra(
        &state,
        &actor.username,
        "cline_oauth.connect",
        &provider,
        json!({"email": email}),
        extra_map(json!({"provider": provider})),
    )
    .await;
    json_response(
        200,
        json!({
            "provider": provider,
            "email": email,
            "access_token_masked": mask_key(&tokens.access_token),
        }),
        &[],
    )
}

/// Port of `_request_base`: absolute base URL (scheme + host) for building
/// callback URLs. `wiwi_settings.public_url` wins when configured — it is
/// trusted operator config. Otherwise the request's own `Host` header is
/// used, with the scheme from `request_is_https`: behind an external TLS
/// terminator the scheme is http, so a callback URL built from it would send
/// the authorization code back over plaintext. `X-Forwarded-Host` is
/// deliberately NOT honoured: it is client controlled, and trusting it
/// would let an attacker point the OAuth callback (and thus the
/// authorization code) at their own origin.
async fn cline_request_base(
    state: &SharedState,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> String {
    let cfg = state.config.read().await;
    let cfg_url = cfg.wiwi_settings.public_url.trim().trim_end_matches('/');
    if !cfg_url.is_empty() {
        return cfg_url.to_string();
    }
    let trusted = cfg.general_settings.trusted_proxies.clone();
    drop(cfg);
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost")
        .to_string();
    let scheme = if request_is_https(headers, peer, &trusted) {
        "https"
    } else {
        "http"
    };
    format!("{scheme}://{host}")
}

/// Port of `cline_oauth_auto_connect`: initiate the redirect-based flow.
/// Unlike paste-code connect, this returns a Cline auth URL whose callback
/// points back to wiwi's own `/cline/oauth/callback`; after the admin logs
/// in at Cline, the browser is redirected there with `?code=...`, and the
/// callback decodes the tokens and persists them.
pub async fn cline_auto_connect(
    State(state): State<SharedState>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let body = match json_body(&state, &headers, "/admin/cline/oauth", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let mut return_path = body
        .get("return_path")
        .and_then(Value::as_str)
        .unwrap_or("/console/oauth")
        .trim()
        .to_string();
    if return_path.is_empty() {
        return_path = "/console/oauth".to_string();
    }
    if provider.is_empty() {
        return err(400, "invalid_request_error", "provider is required");
    }
    let Some(acct) = state.router.provider(&provider) else {
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{provider}'"),
        );
    };
    if acct.provider_type != "cline" {
        return err(
            400,
            "invalid_request_error",
            format!("provider '{provider}' is not a Cline account"),
        );
    }
    // Guard against open redirect: only allow relative /console paths.
    if !return_path.starts_with("/console/") && return_path != "/console" {
        return_path = "/console/oauth".to_string();
    }
    // Evict every expired pending session, whichever flow owns it.
    state.evict_expired_pending().await;
    let state_token = uuid::Uuid::new_v4().simple().to_string();
    state.oauth_pending.write().await.insert(
        state_token.clone(),
        json!({
            "kind": "cline_redirect",
            "provider": provider,
            "return_path": return_path,
            "created_at": wiwi_recovery::wall_clock(),
            "ttl_s": 600.0,
        }),
    );
    // The callback Cline redirects to after login. It carries the state
    // token so the callback can match the pending session on return.
    let cb = format!(
        "{}/cline/oauth/callback?state={state_token}",
        cline_request_base(&state, &headers, peer.as_ref().map(|e| e.0 .0)).await
    );
    json_response(
        200,
        json!({
            "auth_url": cline_oauth::build_auth_url(&cb),
            "state": state_token,
            "provider": provider,
        }),
        &[],
    )
}

pub async fn cline_login_url(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let body = match json_body(&state, &headers, "/admin/cline/oauth", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let callback = body
        .get("callback_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if callback.is_empty() {
        return err(400, "invalid_request_error", "callback_url is required");
    }
    json_response(
        200,
        json!({"auth_url": cline_oauth::build_auth_url(&callback)}),
        &[],
    )
}

/// `GET /cline/oauth/callback` — Cline redirects the browser here with
/// `?code=[REDACTED_PARAM]&state=[REDACTED_PARAM] after a successful login. Port of
/// `cline_oauth.py`'s `cline_oauth_callback`.
///
/// Deliberately NOT admin-gated: the admin auth already happened when the
/// pending session was created (there is no such minting path wired up in
/// this port today — see the module doc comment on `cline_oauth_pending`
/// below). The single-use `state` token is itself the secret that
/// authorizes this one callback, exactly as it is in the Python reference.
///
/// Every outcome after the code/state presence check is a browser redirect
/// to the session's `return_path`, never a bare JSON error: this endpoint
/// is a browser-navigation target, not an API call.
pub async fn cline_oauth_callback(
    State(state): State<SharedState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let code = q
        .get("code")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let state_token = q
        .get("state")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if code.is_empty() || state_token.is_empty() {
        return cline_callback_error("missing code or state");
    }
    // Single-use: popped on read, not just on success — a leaked or retried
    // token must not authorize a second callback.
    let sess = state.oauth_pending.write().await.remove(&state_token);
    let Some(sess) = sess else {
        return cline_callback_error("invalid or expired session");
    };
    // Enforce the pending session's own TTL on the read path (mirrors
    // `hermes_poll`'s handling of its own `oauth_pending` entries): expiry
    // must not depend solely on a sweep that runs when some *other* flow
    // starts, or a leaked/unused token never ages out.
    let created_at = sess
        .get("created_at")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let ttl_s = sess.get("ttl_s").and_then(Value::as_f64).unwrap_or(600.0);
    if wiwi_recovery::wall_clock() - created_at > ttl_s {
        return cline_callback_error("invalid or expired session");
    }
    let provider = sess
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let return_path = sess
        .get("return_path")
        .and_then(Value::as_str)
        .unwrap_or("/console/oauth")
        .to_string();
    let Some(acct) = state.router.provider(&provider) else {
        return cline_callback_redirect(
            &return_path,
            &provider,
            None,
            Some("provider no longer exists"),
        );
    };
    if acct.provider_type != "cline" {
        return cline_callback_redirect(
            &return_path,
            &provider,
            None,
            Some("provider is not a Cline account"),
        );
    }
    let tokens = match cline_oauth::exchange_code(&code) {
        Ok(t) => t,
        Err(e) => {
            return cline_callback_redirect(
                &return_path,
                &provider,
                None,
                Some(&format!("invalid code: {e}")),
            );
        }
    };
    if acct.keys().is_empty() {
        return cline_callback_redirect(
            &return_path,
            &provider,
            None,
            Some("provider has no pool keys"),
        );
    }
    let owned = cline_owned_fingerprint(&state, &provider).await;
    let record = cline_connect_record(&state, &provider, &tokens).await;
    let email = record
        .get("email")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(store) = state.config_store().await {
        if let Err(e) = store
            .set_setting(&cline_setting_key(&provider), &Value::Object(record))
            .await
        {
            return err(500, "api_error", e.to_string());
        }
    }
    let written = state
        .cline_worker()
        .await
        .store_access_token(&provider, &tokens.access_token, owned.as_deref())
        .await;
    if written == 0 {
        return cline_callback_redirect(
            &return_path,
            &provider,
            None,
            Some("provider has no pool keys"),
        );
    }
    audit_extra(
        &state,
        "master",
        "cline_oauth.connect",
        &provider,
        json!({"email": email, "flow": "auto"}),
        extra_map(json!({"provider": provider, "flow": "auto"})),
    )
    .await;
    cline_callback_redirect(&return_path, &provider, email.as_deref(), None)
}

pub async fn cline_disconnect(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/cline/oauth", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if state.router.provider(&provider).is_none() {
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{provider}'"),
        );
    }
    if let Some(store) = state.config_store().await {
        if let Err(e) = store.delete_setting(&cline_setting_key(&provider)).await {
            return err(500, "api_error", e.to_string());
        }
    }
    // Reclaim the per-provider lock / generation counter / dead-code entry
    // and — the point of this call — clear the refresh circuit. Nothing
    // else ever pops them, so the circuit would otherwise survive forever:
    // the operator disconnects, re-pastes a valid code, and the sweeper
    // still reports "blocked by the refresh circuit breaker" because the
    // new credential inherited the *old* grant's death.
    state.cline_worker().await.forget(&provider).await;
    audit_extra(
        &state,
        &actor.username,
        "cline_oauth.disconnect",
        &provider,
        Value::Null,
        extra_map(json!({"provider": provider})),
    )
    .await;
    json_response(
        200,
        json!({"provider": provider, "disconnected": true}),
        &[],
    )
}

pub async fn cline_refresh(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/cline/oauth", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if state.router.provider(&provider).is_none() {
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{provider}'"),
        );
    }
    let record = cline_record(&state, &provider).await;
    let has_refresh = record
        .as_ref()
        .and_then(|r| r.get("refresh_token"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if record.is_none() || !has_refresh {
        return err(
            400,
            "invalid_request_error",
            format!("provider '{provider}' has no stored Cline tokens; connect first"),
        );
    }
    // Delegate to the shared auto-refresh worker so this admin path and the
    // 60s sweeper / gateway 401 hook share one per-provider lock and one
    // circuit breaker — the same convention as the Hermes admin refresh.
    // Calling cline_oauth::refresh_token itself was a fourth rotation path
    // with no lock and no circuit: an operator clicking "Refresh" while the
    // sweeper held the wire made both present the same single-use grant, and
    // the loser's invalid_grant marked the provider permanently dead.
    let result = state.cline_worker().await.refresh_key_now(&provider).await;
    if !result.ok {
        // A permanently rejected grant needs a human re-login — surface it
        // as 401, not a generic 502.
        if result.relogin_required {
            return err(401, "authentication_error", result.error);
        }
        return err(502, "upstream_error", result.error);
    }
    audit_extra(
        &state,
        &actor.username,
        "cline_oauth.refresh",
        &provider,
        Value::Null,
        extra_map(json!({"provider": provider})),
    )
    .await;
    let first_secret = state
        .router
        .provider(&provider)
        .and_then(|acct| acct.keys().into_iter().next())
        .map(|k| k.secret)
        .unwrap_or_default();
    let fresh = cline_record(&state, &provider).await.unwrap_or_default();
    json_response(
        200,
        json!({
            "provider": provider,
            "access_token_masked": mask_key(&first_secret),
            "expires_at": fresh.get("expires_at").cloned().unwrap_or(Value::Null),
        }),
        &[],
    )
}

// -- Hermes ------------------------------------------------------------------

fn hermes_account_label(access: &str) -> String {
    use base64::Engine;
    let parts: Vec<&str> = access.split('.').collect();
    if parts.len() > 1 {
        let mut payload = parts[1].to_string();
        while !payload.len().is_multiple_of(4) {
            payload.push('=');
        }
        if let Ok(bytes) = base64::engine::general_purpose::URL_SAFE.decode(payload) {
            if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(email) = v.get("email").and_then(Value::as_str) {
                    if !email.is_empty() {
                        return email.to_string();
                    }
                }
            }
        }
    }
    mask_key(access)
}

fn unique_hermes_label(acct: &ProviderAccount, base: &str) -> String {
    let taken: std::collections::HashSet<String> =
        acct.keys().into_iter().map(|k| k.label).collect();
    if !taken.contains(base) {
        return base.to_string();
    }
    let mut n = 2;
    while taken.contains(&format!("{base}-{n}")) {
        n += 1;
    }
    format!("{base}-{n}")
}

pub async fn hermes_status(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let provider = q
        .get("provider")
        .map(String::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let acct_opt = if provider.is_empty() {
        None
    } else {
        state.router.provider(&provider)
    };
    let Some(acct) = acct_opt else {
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{provider}'"),
        );
    };
    let now = wiwi_recovery::wall_clock();
    let mut accounts = Vec::new();
    for k in acct.keys() {
        match hermes_oauth::decode_credential(&k.secret) {
            None => accounts.push(json!({"key_label": k.label, "managed": false})),
            Some(cred) => {
                let expires_at = cred.get("expires_at").and_then(Value::as_f64);
                accounts.push(json!({
                    "key_label": k.label,
                    "managed": true,
                    "label": cred.get("label").cloned().unwrap_or(Value::Null),
                    "expires_at": expires_at,
                    "needs_refresh": hermes_oauth::expires_within_lead(expires_at, now, hermes_oauth::REFRESH_LEAD_S),
                    "has_refresh_token": cred.get("refresh_token").and_then(Value::as_str).is_some_and(|s| !s.is_empty()),
                }));
            }
        }
    }
    let connected = accounts
        .iter()
        .any(|a| a.get("managed").and_then(Value::as_bool) == Some(true));
    json_response(
        200,
        json!({"connected": connected, "accounts": accounts}),
        &[],
    )
}

/// Validated fields of a Nous device-code response (`hermes_oauth_device_code`).
#[derive(Debug)]
struct ValidatedDevice {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: String,
    interval: i64,
    expires_in: i64,
}

fn device_py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(_) | Value::Null => None,
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Port of the strict `device` validation block in `hermes_oauth_device_code`.
fn validate_hermes_device(device: &Map<String, Value>) -> Result<ValidatedDevice, String> {
    let str_field = |name: &str| -> Result<String, String> {
        if !device.contains_key(name) {
            return Err(format!("'{name}'"));
        }
        match device
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(s) => Ok(s.to_string()),
            None => Err(format!("invalid or missing {name}")),
        }
    };
    let device_code = str_field("device_code")?;
    let user_code = str_field("user_code")?;
    let verification_uri = str_field("verification_uri")?;
    let verification_uri_complete = str_field("verification_uri_complete")?;
    if !device.contains_key("interval") {
        return Err("'interval'".to_string());
    }
    let interval = device
        .get("interval")
        .filter(|v| !v.is_boolean())
        .and_then(device_py_int)
        .filter(|v| *v > 0)
        .ok_or_else(|| "interval must be a positive integer".to_string())?;
    if !device.contains_key("expires_in") {
        return Err("'expires_in'".to_string());
    }
    let expires_in = device
        .get("expires_in")
        .filter(|v| !v.is_boolean())
        .and_then(device_py_int)
        .ok_or_else(|| "expires_in must be an integer".to_string())?;
    Ok(ValidatedDevice {
        device_code,
        user_code,
        verification_uri,
        verification_uri_complete,
        interval,
        expires_in,
    })
}

pub async fn hermes_device_code(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let provider = q
        .get("provider")
        .cloned()
        .unwrap_or_default()
        .trim()
        .to_string();
    if provider.is_empty() {
        return err(400, "invalid_request_error", "provider is required");
    }
    let existing = state.router.provider(&provider);
    if let Some(a) = &existing {
        if a.provider_type != "hermes" {
            return err(
                400,
                "invalid_request_error",
                format!("provider '{provider}' is not a Hermes account"),
            );
        }
        if a.keys().is_empty() {
            return err(
                400,
                "invalid_request_error",
                format!("provider '{provider}' has no keys — add a pool key first, then connect"),
            );
        }
    }
    let device = match hermes_oauth::request_device_code(None, None).await {
        Ok(d) => d,
        Err(e) => {
            return err(
                502,
                "upstream_error",
                format!("Nous Portal device-code request failed: {e}"),
            )
        }
    };
    // Validate every field BEFORE bootstrapping a placeholder provider: a
    // malformed upstream payload must never leave an enabled `hermes:pending`
    // placeholder account behind in router or DB.
    let dev = match validate_hermes_device(&device) {
        Ok(d) => d,
        Err(msg) => {
            return err(
                502,
                "upstream_error",
                format!("Invalid Nous Portal device-code response: {msg}"),
            )
        }
    };
    if existing.is_none() {
        {
            let base_url = wiwi_router::default_base_url("hermes");
            let acct = Arc::new(ProviderAccount::new(
                &provider,
                "hermes",
                &base_url,
                120.0,
                Default::default(),
                true,
                true,
                vec![ProviderKey::new(
                    "default",
                    hermes_oauth::HERMES_PLACEHOLDER_SECRET,
                    1,
                    true,
                )],
                None,
            ));
            state.router.upsert_provider(acct.clone());
            if let Some(store) = state.config_store().await {
                let _ = store
                    .add_provider(
                        &provider,
                        "hermes",
                        &base_url,
                        120.0,
                        &Map::new(),
                        true,
                        true,
                        None,
                    )
                    .await;
                let _ = store
                    .add_key(
                        &provider,
                        "default",
                        hermes_oauth::HERMES_PLACEHOLDER_SECRET,
                        1,
                        true,
                    )
                    .await;
            }
        }
    }
    // Evict every expired pending session, whichever flow owns it.
    state.evict_expired_pending().await;
    let token = uuid::Uuid::new_v4().simple().to_string();
    state.oauth_pending.write().await.insert(
        token.clone(),
        json!({
            "kind": "hermes_device_code",
            "provider": provider,
            "device_code": dev.device_code,
            "interval": dev.interval,
            "created_at": wiwi_recovery::wall_clock(),
            "ttl_s": 600.0,
        }),
    );
    json_response(
        200,
        json!({
            "state": token,
            "provider": provider,
            "user_code": dev.user_code,
            "verification_uri": dev.verification_uri,
            "verification_uri_complete": dev.verification_uri_complete,
            "expires_in": dev.expires_in,
            "interval": dev.interval,
        }),
        &[],
    )
}

pub async fn hermes_poll(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let body = match json_body(&state, &headers, "/admin/hermes/oauth", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let token = body
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let sess = state.oauth_pending.read().await.get(&token).cloned();
    let Some(sess) =
        sess.filter(|s| s.get("kind").and_then(Value::as_str) == Some("hermes_device_code"))
    else {
        return err(404, "not_found_error", "unknown or expired session");
    };
    let provider = sess
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let Some(acct) = state.router.provider(&provider) else {
        state.oauth_pending.write().await.remove(&token);
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{provider}'"),
        );
    };
    let created_at = sess
        .get("created_at")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let ttl_s = sess.get("ttl_s").and_then(Value::as_f64).unwrap_or(600.0);
    if wiwi_recovery::wall_clock() - created_at > ttl_s {
        state.oauth_pending.write().await.remove(&token);
        return err(
            410,
            "invalid_request_error",
            "device-code session expired; start a new one",
        );
    }
    let device_code = sess
        .get("device_code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let interval = sess.get("interval").and_then(Value::as_i64).unwrap_or(5);
    let tokens = match hermes_oauth::poll_token(&device_code, None, interval, 0, true).await {
        Ok(t) => t,
        Err(e) => {
            // OAuth rejections carry a `code` (or relogin_required) and end
            // the session. Transport/HTTP failures keep the pending session
            // alive and answer 502 like Python's `except httpx.HTTPError`.
            if e.relogin_required {
                state.oauth_pending.write().await.remove(&token);
                return err(401, "authentication_error", e.message);
            }
            if e.code.is_some() {
                state.oauth_pending.write().await.remove(&token);
                return err(400, "invalid_request_error", e.message);
            }
            return err(
                502,
                "upstream_error",
                format!("Nous Portal token poll failed: {}", e.message),
            );
        }
    };
    let Some(tokens) = tokens else {
        return json_response(200, json!({"pending": true}), &[]);
    };
    state.oauth_pending.write().await.remove(&token);
    let access = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let expires_at = hermes_oauth::compute_expires_at(
        tokens.get("expires_in").unwrap_or(&Value::Null),
        Some(wiwi_recovery::wall_clock()),
    );
    // Drop the placeholder pool key now that a real credential exists.
    let gone: Vec<String> = acct
        .keys()
        .into_iter()
        .filter(|k| hermes_oauth::is_placeholder(&k.secret))
        .map(|k| k.label)
        .collect();
    if !gone.is_empty() {
        acct.set_keys(
            acct.keys()
                .into_iter()
                .filter(|k| !gone.contains(&k.label))
                .collect(),
        );
        if let Some(store) = state.config_store().await {
            for label in &gone {
                let _ = store.delete_key_with_hard(&provider, label, true).await;
            }
        }
    }
    let account_label = hermes_account_label(&access);
    let refresh = tokens.get("refresh_token").and_then(Value::as_str);
    let secret =
        hermes_oauth::encode_credential(&access, refresh, Some(expires_at), Some(&account_label));
    let existing = acct.keys().into_iter().find(|k| {
        hermes_oauth::decode_credential(&k.secret)
            .and_then(|c| c.get("label").and_then(Value::as_str).map(str::to_string))
            .is_some_and(|l| l == account_label)
    });
    let label = match existing {
        Some(k) => {
            let label = k.label.clone();
            acct.update_key(&label, |k| {
                k.secret = secret.clone();
                k.recover(true);
            });
            if let Some(store) = state.config_store().await {
                let _ = store
                    .update_key_secret(&provider, &label, &secret, 1, true)
                    .await;
            }
            label
        }
        None => {
            let label = unique_hermes_label(&acct, &account_label);
            let mut keys = acct.keys();
            keys.push(ProviderKey::new(&label, &secret, 1, true));
            acct.set_keys(keys);
            if let Some(store) = state.config_store().await {
                let _ = store.add_key(&provider, &label, &secret, 1, true).await;
            }
            label
        }
    };
    let actor = require_admin(&state, &headers)
        .await
        .map(|a| a.username)
        .unwrap_or_default();
    audit_extra(
        &state,
        &actor,
        "hermes_oauth.connect",
        &provider,
        Value::Null,
        extra_map(json!({"provider": provider, "key_label": label})),
    )
    .await;
    json_response(
        200,
        json!({
            "provider": provider,
            "connected": true,
            "key_label": label,
            "access_token_masked": mask_key(&access),
            "expires_at": expires_at,
        }),
        &[],
    )
}

pub async fn hermes_refresh(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/hermes/oauth", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let Some(acct) = state.router.provider(&provider) else {
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{provider}'"),
        );
    };
    let wanted = body
        .get("key_label")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let mut chosen = None;
    for k in acct.keys() {
        if !wanted.is_empty() && k.label != wanted {
            continue;
        }
        if let Some(cred) = hermes_oauth::decode_credential(&k.secret) {
            if cred
                .get("refresh_token")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                chosen = Some((k.label.clone(), cred));
                break;
            }
        }
    }
    let Some((label, _cred)) = chosen else {
        return err(
            400,
            "invalid_request_error",
            format!("provider '{provider}' has no stored Hermes tokens; connect first"),
        );
    };
    // Delegate to the shared auto-refresh worker so this admin path and the
    // gateway 401 hook share one per-account lock and one circuit — the
    // same convention as the Cline admin refresh. Calling
    // refresh_access_token here was a second rotation path with no lock and
    // no circuit: an operator clicking "Refresh" while the sweeper held the
    // wire made both present the same single-use grant, and the loser's
    // rejection retired the account.
    let result = state
        .hermes_worker()
        .await
        .refresh_key_now(&provider, &label)
        .await;
    if !result.ok {
        // A dead grant (revoked / reused / invalid_grant) needs a human
        // re-login — surface that as 401, not a generic 502.
        if result.relogin_required {
            return err(
                401,
                "authentication_error",
                "Nous refresh token rejected — re-login required",
            );
        }
        return err(502, "upstream_error", result.error);
    }
    audit_extra(
        &state,
        &actor.username,
        "hermes_oauth.refresh",
        &provider,
        Value::Null,
        extra_map(json!({"provider": provider, "key_label": label})),
    )
    .await;
    let new_cred = state
        .router
        .provider(&provider)
        .and_then(|acct| acct.keys().into_iter().find(|k| k.label == label))
        .and_then(|k| hermes_oauth::decode_credential(&k.secret))
        .unwrap_or_default();
    json_response(
        200,
        json!({
            "provider": provider,
            "key_label": label,
            "access_token_masked": mask_key(
                new_cred.get("access_token").and_then(Value::as_str).unwrap_or("")
            ),
            "expires_at": new_cred.get("expires_at").cloned().unwrap_or(Value::Null),
        }),
        &[],
    )
}

pub async fn hermes_disconnect(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/hermes/oauth", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let Some(acct) = state.router.provider(&provider) else {
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{provider}'"),
        );
    };
    let wanted = body
        .get("key_label")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let mut removed = Vec::new();
    let keys: Vec<ProviderKey> = acct
        .keys()
        .into_iter()
        .filter(|k| {
            let removable = hermes_oauth::decode_credential(&k.secret).is_some()
                || hermes_oauth::is_placeholder(&k.secret);
            let matches = wanted.is_empty() || k.label == wanted;
            if removable && matches {
                removed.push(k.label.clone());
                false
            } else {
                true
            }
        })
        .collect();
    acct.set_keys(keys);
    if let Some(store) = state.config_store().await {
        // Every label actually removed must be deleted from the DB, not just
        // the requested one: the router is rebuilt from provider_keys at
        // startup, so a whole-pool disconnect that only filtered the
        // in-memory list would bring every account straight back after a
        // restart.
        for label in &removed {
            let _ = store.delete_key_with_hard(&provider, label, true).await;
        }
        // Clear the legacy single-account settings record too (best-effort,
        // same as Python's contextlib.suppress).
        let _ = store
            .delete_setting(&format!("hermes_oauth:{provider}"))
            .await;
    }
    // Reclaim the per-account lock / generation counter / circuit entry, or
    // they accumulate for every account ever connected (nothing else ever
    // pops them).
    if !removed.is_empty() {
        let worker = state.hermes_worker().await;
        for label in &removed {
            worker.forget(&provider, label).await;
        }
    }
    audit_extra(
        &state,
        &actor.username,
        "hermes_oauth.disconnect",
        &provider,
        Value::Null,
        extra_map(json!({
            "provider": provider,
            "key_label": if wanted.is_empty() { Value::Null } else { json!(wanted) },
            "disconnected": removed.len(),
        })),
    )
    .await;
    json_response(
        200,
        json!({"provider": provider, "disconnected": removed.len()}),
        &[],
    )
}

// Keeps the deployment type in scope for the account bootstrap above.
#[allow(dead_code)]
fn _dep(_: &Deployment) {}

/// The `/admin/*` OAuth routes are registered by `admin::router` (they share
/// the admin state and the dashboard's `/admin/*` prefix) — this factory does
/// NOT duplicate them. It carries only the one route this module uniquely
/// owns and `admin::router` cannot: the public, non-admin-gated
/// `GET /cline/oauth/callback` the browser redirects back to after a Cline
/// login. `create_app` must merge this router (see `app.rs`) or the redirect
/// flow 404s even though the paste-code flow still works.
pub fn router() -> Router<SharedState> {
    Router::new()
        .route(
            "/cline/oauth/callback",
            axum::routing::get(cline_oauth_callback),
        )
        .method_not_allowed_fallback(|| async {
            json_response(405, json!({"detail": "Method Not Allowed"}), &[])
        })
}

#[cfg(test)]
mod tests {
    use super::resolve_record_expires_at;
    use wiwi_providers::cline_oauth;

    #[test]
    fn empty_fresh_expires_at_falls_forward() {
        assert_eq!(
            resolve_record_expires_at(Some("2030-01-01T00:00:00Z")),
            "2030-01-01T00:00:00Z"
        );
        for fresh in [None, Some("")] {
            let resolved = resolve_record_expires_at(fresh);
            assert!(!resolved.is_empty());
            assert!(
                cline_oauth::parse_expires_at(Some(&resolved)).is_some(),
                "{resolved}"
            );
        }
    }
}

#[cfg(test)]
mod hermes_validation_tests {
    use super::{validate_hermes_device, Map};
    use serde_json::{json, Value};

    fn base() -> Map<String, Value> {
        json!({
            "device_code": "dc",
            "user_code": "ABCD",
            "verification_uri": "https://nous.test/verify",
            "verification_uri_complete": "https://nous.test/verify?code=ABCD",
            "interval": 5,
            "expires_in": 600,
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn rejects_missing_and_invalid_fields_with_python_messages() {
        let mut d = base();
        d.remove("device_code");
        assert_eq!(validate_hermes_device(&d).unwrap_err(), "'device_code'");

        let mut d = base();
        d.insert("user_code".into(), json!(""));
        assert_eq!(
            validate_hermes_device(&d).unwrap_err(),
            "invalid or missing user_code"
        );

        for bad in [json!(true), json!(0), json!(-1), json!("abc")] {
            let mut d = base();
            d.insert("interval".into(), bad);
            assert_eq!(
                validate_hermes_device(&d).unwrap_err(),
                "interval must be a positive integer"
            );
        }

        let mut d = base();
        d.insert("expires_in".into(), json!(false));
        assert_eq!(
            validate_hermes_device(&d).unwrap_err(),
            "expires_in must be an integer"
        );

        let mut d = base();
        d.insert("interval".into(), json!("3"));
        d.insert("expires_in".into(), json!(300.0));
        let ok = validate_hermes_device(&d).unwrap();
        assert_eq!(ok.interval, 3);
        assert_eq!(ok.expires_in, 300);
    }
}
