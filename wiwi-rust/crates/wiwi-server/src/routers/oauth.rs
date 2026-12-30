//! The Hermes OAuth admin surface.
//!
//! Hermes is a full device-code flow on top of [`wiwi_providers::hermes_oauth`]
//! (the same module the adapter refreshes through): request a code, poll the
//! portal, and store the resulting credential as a `hermes:` pool key.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde_json::{json, Map, Value};

use wiwi_auth::mask_key;
use wiwi_providers::hermes_oauth;
use wiwi_router::{ProviderAccount, ProviderKey};

use crate::app::{json_body, json_response, require_admin, SharedState};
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

/// Create the placeholder Hermes account for a device-code login.
///
/// Persists the provider row and its placeholder pool key BEFORE the account
/// enters the live router, matching `POST /admin/providers` (AUDIT #364):
/// adding a provider must never be runtime-only. A failed DB write rolls the
/// provider row back and answers 500, so no ghost account is left in memory
/// to silently vanish on the next restart. Port of the bootstrap in
/// `wiwi/server/routers/hermes_oauth.py`.
// `Response` is ~128 bytes on the Err arm — box it so the Result stays
// cheap to move (clippy::result_large_err).
async fn bootstrap_hermes_provider(
    state: &SharedState,
    provider: &str,
) -> Result<(), Box<Response>> {
    let base_url = wiwi_router::default_base_url("hermes");
    if let Some(store) = state.config_store().await {
        if let Err(e) = store
            .add_provider(
                provider,
                "hermes",
                &base_url,
                120.0,
                &Map::new(),
                true,
                true,
                None,
            )
            .await
        {
            return Err(Box::new(err(500, "api_error", e.to_string())));
        }
        if let Err(e) = store
            .add_key(
                provider,
                "default",
                hermes_oauth::HERMES_PLACEHOLDER_SECRET,
                1,
                true,
            )
            .await
        {
            // Do not leave a keyless provider row behind either.
            let _ = store.delete_provider(provider).await;
            return Err(Box::new(err(500, "api_error", e.to_string())));
        }
    }
    let acct = Arc::new(ProviderAccount::new(
        provider,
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
    state.router.upsert_provider(acct);
    Ok(())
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
        if let Err(resp) = bootstrap_hermes_provider(&state, &provider).await {
            return *resp;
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
    // gateway 401 hook share one per-account lock and one circuit. Calling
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

#[cfg(test)]
mod hermes_bootstrap_tests {
    //! The device-code bootstrap must write the provider row and its
    //! placeholder key to the DB BEFORE the account goes live: adding a
    //! provider is never runtime-only, and a failed write leaves no ghost.

    use super::bootstrap_hermes_provider;
    use crate::app::SharedState;
    use crate::state::AppState;

    fn unique_db(tag: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!(
                "wiwi-oauth-bootstrap-{tag}-{}-{nanos}.db",
                std::process::id()
            ))
            .to_string_lossy()
            .into_owned()
    }

    async fn state_for(db_path: &str) -> SharedState {
        let raw = format!(
            "general_settings:\n\
             \x20\x20master_key: 'sk-wiwi-master-test'\n\
             \x20\x20database_url: 'sqlite+aiosqlite:///{db_path}'\n"
        );
        let config = wiwi_config::load_config_from_string(&raw).expect("config parses");
        let state = AppState::new(config).expect("state builds");
        state.init_db().await.expect("db initialises");
        state
    }

    async fn names(state: &SharedState, sql: &str) -> Vec<String> {
        let db = state.db().await.expect("db open");
        db.fetch_all(sql, &[])
            .await
            .expect("query succeeds")
            .into_iter()
            .filter_map(|r| r.opt_text(0).ok().flatten())
            .collect()
    }

    #[tokio::test]
    async fn bootstrap_persists_provider_and_key_before_going_live() {
        let db = unique_db("ok");
        let state = state_for(&db).await;
        bootstrap_hermes_provider(&state, "hermes-new")
            .await
            .expect("bootstrap succeeds");

        // Live immediately...
        let acct = state
            .router
            .provider("hermes-new")
            .expect("account is routable");
        assert_eq!(acct.provider_type, "hermes");
        assert_eq!(
            acct.keys()[0].secret,
            wiwi_providers::hermes_oauth::HERMES_PLACEHOLDER_SECRET
        );

        // ...and durable immediately — the rows exist without any restart.
        assert_eq!(
            names(
                &state,
                "SELECT name FROM providers WHERE name = 'hermes-new'"
            )
            .await,
            vec!["hermes-new".to_string()]
        );
        assert_eq!(
            names(
                &state,
                "SELECT label FROM provider_keys WHERE provider_name = 'hermes-new'"
            )
            .await,
            vec!["default".to_string()]
        );

        // A fresh process over the same DB restores the account from those rows.
        let restarted = state_for(&db).await;
        let restored = restarted
            .router
            .provider("hermes-new")
            .expect("restored after restart");
        assert_eq!(restored.provider_type, "hermes");
        assert_eq!(
            restored.keys()[0].secret,
            wiwi_providers::hermes_oauth::HERMES_PLACEHOLDER_SECRET
        );
    }

    #[tokio::test]
    async fn bootstrap_db_failure_leaves_no_ghost_provider() {
        let db = unique_db("fail");
        let state = state_for(&db).await;
        state
            .db()
            .await
            .expect("db open")
            .execute(
                "CREATE TRIGGER fail_provider_ins BEFORE INSERT ON providers \
                 BEGIN SELECT RAISE(ABORT, 'forced provider insert failure'); END",
                &[],
            )
            .await
            .expect("trigger installs");

        let status = bootstrap_hermes_provider(&state, "hermes-ghost")
            .await
            .expect_err("DB failure must be surfaced, not swallowed")
            .status();
        assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            state.router.provider("hermes-ghost").is_none(),
            "a failed persist must not leave a runtime-only provider behind"
        );

        state
            .db()
            .await
            .expect("db open")
            .execute("DROP TRIGGER fail_provider_ins", &[])
            .await
            .expect("trigger drops");
        bootstrap_hermes_provider(&state, "hermes-ghost")
            .await
            .expect("retry succeeds");
        assert!(state.router.provider("hermes-ghost").is_some());
        assert_eq!(
            names(
                &state,
                "SELECT name FROM providers WHERE name = 'hermes-ghost'"
            )
            .await
            .len(),
            1
        );
    }
}
