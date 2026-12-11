//! The Cline and Hermes OAuth admin surfaces.
//!
//! Hermes is a full device-code flow on top of [`wiwi_providers::hermes_oauth`]
//! (the same module the adapter refreshes through): request a code, poll the
//! portal, and store the resulting credential as a `hermes:` pool key.
//!
//! Cline's browser OAuth login runs on the vendor's hosted page and the port
//! keeps the dashboard's contract — status / connect / login-url /
//! disconnect / refresh — while accepting the token material the connect step
//! is handed. The stored record lives under the same
//! `cline_oauth:<provider>` settings key the Python uses.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use axum::Router;
use serde_json::{json, Map, Value};

use wiwi_auth::mask_key;
use wiwi_providers::{cline_oauth, hermes_oauth};
use wiwi_router::{Deployment, ProviderAccount, ProviderKey};

use crate::app::{json_body, json_response, require_admin, SharedState};
use crate::errors::APIError;

fn err(status: u16, etype: &str, msg: impl Into<String>) -> Response {
    APIError::new(status, etype, msg, wiwi_context::Surface::Chat).into_response()
}

async fn audit(state: &SharedState, actor: &str, action: &str, target: &str, diff: Value) {
    let map = diff.as_object().cloned().unwrap_or_default();
    state.logs.log_audit(actor, action, target, map).await;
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
    let Some(acct) = state.router.provider(&provider) else {
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{provider}'"),
        );
    };
    let record = cline_record(&state, &provider).await;
    let connected = record
        .as_ref()
        .and_then(|r| r.get("access_token"))
        .and_then(Value::as_str)
        .is_some_and(|t| !t.is_empty());
    let masked = record
        .as_ref()
        .and_then(|r| r.get("access_token"))
        .and_then(Value::as_str)
        .map(mask_key)
        .unwrap_or_default();
    json_response(
        200,
        json!({
            "connected": connected,
            "provider": provider,
            "provider_type": acct.provider_type,
            "access_token_masked": masked,
            "expires_at": record.as_ref().and_then(|r| r.get("expires_at")).cloned().unwrap_or(Value::Null),
            "key_labels": acct.keys().iter().map(|k| k.label.clone()).collect::<Vec<_>>(),
        }),
        &[],
    )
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
    if provider.is_empty() {
        return err(400, "invalid_request_error", "provider is required");
    }
    let access = body
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if access.trim().is_empty() {
        return err(
            400,
            "invalid_request_error",
            "access_token is required (complete the Cline sign-in and paste the token)",
        );
    }
    let refresh = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::to_string);
    let expires_at = body.get("expires_at").and_then(Value::as_f64);
    // Bootstrap the provider account when this is the first connect.
    let acct = match state.router.provider(&provider) {
        Some(a) => a,
        None => {
            let acct = Arc::new(ProviderAccount::new(
                &provider,
                "cline",
                wiwi_router::default_base_url("cline"),
                state.router.settings.timeout,
                Default::default(),
                true,
                true,
                vec![ProviderKey::new("default", "", 1, true)],
                None,
            ));
            state.router.upsert_provider(acct.clone());
            if let Some(store) = state.config_store().await {
                let _ = store
                    .add_provider(
                        &provider,
                        "cline",
                        &acct.base_url,
                        acct.timeout_s,
                        &Map::new(),
                        true,
                        true,
                        None,
                    )
                    .await;
            }
            acct
        }
    };
    if acct.provider_type != "cline" {
        return err(
            400,
            "invalid_request_error",
            format!("provider '{provider}' is not a Cline account"),
        );
    }
    let label = cline_store_token(
        &state,
        &acct,
        &provider,
        &access,
        refresh.as_deref(),
        expires_at,
    )
    .await;
    audit(
        &state,
        &actor.username,
        "cline_oauth.connect",
        &provider,
        Value::Null,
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

/// Shared persist path for a freshly obtained Cline access token: writes it
/// onto the account's `default` pool key (creating the key if absent,
/// re-enabling and recovering it if present) and, when a config store is
/// attached, mirrors it onto the `cline_oauth:<provider>` settings record.
/// Both `cline_connect` (paste-code) and the browser-redirect callback land
/// their token through this one path so the two flows cannot drift apart.
/// Returns the pool-key label the token was written to.
async fn cline_store_token(
    state: &SharedState,
    acct: &Arc<ProviderAccount>,
    provider: &str,
    access: &str,
    refresh: Option<&str>,
    expires_at: Option<f64>,
) -> String {
    let label = "default".to_string();
    let mut keys = acct.keys();
    match keys.iter_mut().find(|k| k.label == label) {
        Some(k) => {
            k.secret = access.to_string();
            k.enabled = true;
            k.recover(true);
        }
        None => keys.push(ProviderKey::new(&label, access, 1, true)),
    }
    acct.set_keys(keys);
    if let Some(store) = state.config_store().await {
        let _ = store
            .update_key(provider, &label, Some(access), None, Some(true))
            .await;
        let record = json!({
            "access_token": access,
            "refresh_token": refresh,
            "expires_at": expires_at,
            "connected_at": wiwi_recovery::wall_clock(),
            "label": label,
        });
        let _ = store
            .set_setting(&cline_setting_key(provider), &record)
            .await;
    }
    label
}

pub async fn cline_auto_connect(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Auto-connect is the connect path driven by the record the console
    // already holds — re-inject the stored credential into the pool.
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
    if provider.is_empty() {
        return err(400, "invalid_request_error", "provider is required");
    }
    let Some(record) = cline_record(&state, &provider).await else {
        return err(
            400,
            "invalid_request_error",
            format!("provider '{provider}' has no stored Cline tokens; connect first"),
        );
    };
    let access = record
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    if access.is_empty() {
        return err(
            400,
            "invalid_request_error",
            "stored Cline record has no access token",
        );
    }
    let Some(acct) = state.router.provider(&provider) else {
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{provider}'"),
        );
    };
    let label = record
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    let mut keys = acct.keys();
    match keys.iter_mut().find(|k| k.label == label) {
        Some(k) => {
            k.secret = access.to_string();
            k.recover(true);
        }
        None => keys.push(ProviderKey::new(&label, access, 1, true)),
    }
    acct.set_keys(keys);
    audit(
        &state,
        &actor.username,
        "cline_oauth.auto_connect",
        &provider,
        Value::Null,
    )
    .await;
    json_response(
        200,
        json!({"provider": provider, "connected": true, "key_label": label}),
        &[],
    )
}

pub async fn cline_login_url(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let url = std::env::var("WIWI_CLINE_LOGIN_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://app.cline.bot/".to_string());
    json_response(
        200,
        json!({
            "url": url,
            "note": "complete the sign-in in the browser and paste the resulting access token into /admin/cline/oauth/connect",
        }),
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
    cline_store_token(
        &state,
        &acct,
        &provider,
        &tokens.access_token,
        tokens.refresh_token.as_deref(),
        cline_oauth::parse_expires_at(tokens.expires_at.as_deref()),
    )
    .await;
    audit(
        &state,
        "master",
        "cline_oauth.connect",
        &provider,
        json!({"email": tokens.email, "flow": "auto"}),
    )
    .await;
    cline_callback_redirect(&return_path, &provider, tokens.email.as_deref(), None)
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
    let Some(acct) = state.router.provider(&provider) else {
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{provider}'"),
        );
    };
    let target = body.get("key_label").and_then(Value::as_str);
    let mut removed = Vec::new();
    let keys: Vec<ProviderKey> = acct
        .keys()
        .into_iter()
        .filter(|k| {
            let matches = target.is_none_or(|t| t == k.label);
            if matches {
                removed.push(k.label.clone());
                false
            } else {
                true
            }
        })
        .collect();
    acct.set_keys(keys);
    if let Some(store) = state.config_store().await {
        for label in &removed {
            let _ = store.delete_key(&provider, label).await;
        }
        let _ = store
            .set_setting(&cline_setting_key(&provider), &Value::Null)
            .await;
    }
    audit(
        &state,
        &actor.username,
        "cline_oauth.disconnect",
        &provider,
        Value::Null,
    )
    .await;
    json_response(
        200,
        json!({"provider": provider, "disconnected": removed.len()}),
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
    let Some(record) = cline_record(&state, &provider).await else {
        return err(
            400,
            "invalid_request_error",
            format!("provider '{provider}' has no stored Cline tokens; connect first"),
        );
    };
    let access = record
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    if access.is_empty() {
        return err(
            400,
            "invalid_request_error",
            "stored Cline record has no access token",
        );
    }
    audit(
        &state,
        &actor.username,
        "cline_oauth.refresh",
        &provider,
        Value::Null,
    )
    .await;
    json_response(
        200,
        json!({
            "provider": provider,
            "access_token_masked": mask_key(access),
            "expires_at": record.get("expires_at").cloned().unwrap_or(Value::Null),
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
    let provider = q.get("provider").cloned().unwrap_or_default();
    let Some(acct) = state.router.provider(&provider) else {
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
    let acct = match state.router.provider(&provider) {
        Some(a) => a,
        None => {
            let acct = Arc::new(ProviderAccount::new(
                &provider,
                "hermes",
                wiwi_router::default_base_url("hermes"),
                state.router.settings.timeout,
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
                        &acct.base_url,
                        acct.timeout_s,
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
            acct
        }
    };
    if acct.provider_type != "hermes" {
        return err(
            400,
            "invalid_request_error",
            format!("provider '{provider}' is not a Hermes account"),
        );
    }
    if acct.keys().is_empty() {
        return err(
            400,
            "invalid_request_error",
            format!("provider '{provider}' has no keys — add a pool key first, then connect"),
        );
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
    let token = uuid::Uuid::new_v4().simple().to_string();
    state.oauth_pending.write().await.insert(
        token.clone(),
        json!({
            "kind": "hermes_device_code",
            "provider": provider,
            "device_code": device.get("device_code").cloned().unwrap_or(Value::Null),
            "interval": device.get("interval").and_then(Value::as_i64).unwrap_or(5),
            "created_at": wiwi_recovery::wall_clock(),
            "ttl_s": 600.0,
        }),
    );
    json_response(
        200,
        json!({
            "state": token,
            "provider": provider,
            "user_code": device.get("user_code").cloned().unwrap_or(Value::Null),
            "verification_uri": device.get("verification_uri").cloned().unwrap_or(Value::Null),
            "verification_uri_complete": device.get("verification_uri_complete").cloned().unwrap_or(Value::Null),
            "expires_in": device.get("expires_in").and_then(Value::as_i64).unwrap_or(0),
            "interval": device.get("interval").and_then(Value::as_i64).unwrap_or(5),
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
    let Some(sess) = sess else {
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
    if wiwi_recovery::wall_clock() - created_at > 600.0 {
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
            state.oauth_pending.write().await.remove(&token);
            if e.relogin_required {
                return err(401, "authentication_error", e.message);
            }
            return err(400, "invalid_request_error", e.message);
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
                let _ = store.delete_key(&provider, label).await;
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
                    .update_key(&provider, &label, Some(&secret), None, None)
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
    audit(
        &state,
        &actor,
        "hermes_oauth.connect",
        &provider,
        Value::Null,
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
    let Some((label, cred)) = chosen else {
        return err(
            400,
            "invalid_request_error",
            format!("provider '{provider}' has no stored Hermes tokens; connect first"),
        );
    };
    let refresh_token = cred
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let tokens = match hermes_oauth::refresh_access_token(&refresh_token, None).await {
        Ok(t) => t,
        Err(e) => {
            if e.relogin_required {
                return err(
                    401,
                    "authentication_error",
                    "Nous refresh token rejected — re-login required",
                );
            }
            return err(502, "upstream_error", e.message);
        }
    };
    let access = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let expires_at = hermes_oauth::compute_expires_at(
        tokens.get("expires_in").unwrap_or(&Value::Null),
        Some(wiwi_recovery::wall_clock()),
    );
    let account_label = cred
        .get("label")
        .and_then(Value::as_str)
        .map(str::to_string);
    let new_secret = hermes_oauth::encode_credential(
        &access,
        Some(&refresh_token),
        Some(expires_at),
        account_label.as_deref(),
    );
    acct.update_key(&label, |k| {
        k.secret = new_secret.clone();
        k.recover(true);
    });
    if let Some(store) = state.config_store().await {
        let _ = store
            .update_key(&provider, &label, Some(&new_secret), None, None)
            .await;
    }
    audit(
        &state,
        &actor.username,
        "hermes_oauth.refresh",
        &provider,
        Value::Null,
    )
    .await;
    json_response(
        200,
        json!({
            "provider": provider,
            "key_label": label,
            "access_token_masked": mask_key(&access),
            "expires_at": expires_at,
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
        for label in &removed {
            let _ = store.delete_key(&provider, label).await;
        }
    }
    audit(
        &state,
        &actor.username,
        "hermes_oauth.disconnect",
        &provider,
        Value::Null,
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
    Router::new().route(
        "/cline/oauth/callback",
        axum::routing::get(cline_oauth_callback),
    )
}
