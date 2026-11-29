//! Port of the `/admin/*` routers: providers, virtual keys, models,
//! deployments, aliases, logs, stats, pricing, users, backup, Cline settings
//! and the Cline/Hermes OAuth surfaces.
//!
//! The route set and response shapes are the dashboard's contract; see
//! `crate::route_inventory` for the binding inventory.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::Router;
use serde_json::{json, Map, Value};

use wiwi_auth::{mask_key, AuthInfo};
use wiwi_config::models::alias_value_to_json;
use wiwi_context::Surface;
use wiwi_providers::base::{ProviderKeyRef, WiwiError};
use wiwi_providers::registry::fresh_adapter;
use wiwi_router::{Deployment, ProviderAccount, ProviderKey};

use crate::app::{json_body, json_response, ok, require_admin, require_user, SharedState};
use crate::errors::APIError;
use crate::state::ConfigStore;


fn surface() -> Surface {
    Surface::Chat
}

fn err(status: u16, etype: &str, msg: impl Into<String>) -> Response {
    APIError::new(status, etype, msg, surface()).into_response()
}

fn now() -> (f64, f64) {
    (wiwi_router::monotonic(), wiwi_recovery::wall_clock())
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}
fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}
fn round6(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}
fn round12(v: f64) -> f64 {
    (v * 1e12).round() / 1e12
}

pub fn router() -> Router<SharedState> {
    Router::new()
        // -- providers -------------------------------------------------------
        .route("/admin/provider-catalog", get(provider_catalog))
        .route("/admin/providers", get(list_providers).post(add_provider))
        .route("/admin/providers/export", get(export_providers))
        .route("/admin/providers/import", post(import_providers))
        .route("/admin/providers/{name}", delete(delete_provider).patch(patch_provider))
        .route("/admin/providers/{name}/models", get(provider_models))
        .route("/admin/providers/{name}/keys", post(add_provider_key))
        .route(
            "/admin/providers/{name}/keys/{label}",
            delete(delete_provider_key).patch(patch_provider_key),
        )
        .route("/admin/providers/{name}/keys/{label}/secret", get(reveal_provider_key))
        .route("/admin/providers/{name}/keys/{label}/test", post(test_provider_key))
        // -- virtual keys ----------------------------------------------------
        .route("/admin/keys", get(list_keys))
        .route("/admin/keys/generate", post(generate_key))
        .route("/admin/keys/{key_id}", delete(delete_key).patch(patch_key))
        .route("/admin/keys/{key_id}/disable", post(disable_key))
        // -- models / deployments / aliases ----------------------------------
        .route("/admin/models", get(admin_models))
        .route(
            "/admin/model-groups/{name}",
            patch(patch_model_group),
        )
        .route(
            "/admin/model-groups/{name}/deployments",
            post(add_deployment).delete(delete_deployment),
        )
        .route("/admin/aliases", post(update_aliases))
        // -- logs ------------------------------------------------------------
        .route("/admin/logs/requests", get(request_logs))
        .route("/admin/logs/requests/{request_id}/metrics", get(request_metrics))
        .route("/admin/stream", get(admin_stream))
        .route("/admin/logs/proxy", get(proxy_logs))
        .route("/admin/logs/audit", get(audit_logs))
        // -- stats -----------------------------------------------------------
        .route("/admin/stats/overview", get(stats_overview))
        .route("/admin/stats/timeseries", get(stats_timeseries))
        // -- pricing ---------------------------------------------------------
        .route("/admin/pricing", get(list_pricing))
        .route("/admin/pricing/{model_id}", put(put_pricing).delete(delete_pricing))
        .route("/admin/alert-rules", get(get_alert_rules).put(put_alert_rules))
        // -- users -----------------------------------------------------------
        .route("/admin/users", get(list_users))
        .route("/admin/users/{uid}", patch(patch_user))
        // -- backup ----------------------------------------------------------
        .route("/admin/backup", get(export_backup))
        .route("/admin/backup/import", post(import_backup))
        // -- cline settings --------------------------------------------------
        .route("/admin/cline/models", get(cline_models))
        .route("/admin/cline/settings", get(get_cline_settings).put(put_cline_settings))
        .route(
            "/admin/cline/settings/default-models/{model_id}",
            delete(delete_cline_default),
        )
        // -- oauth (status/connect live in `oauth.rs`; these are the settings
        //    surfaces the dashboard calls on the same router) ----------------
        .route(
            "/admin/cline/oauth/status",
            get(crate::routers::oauth::cline_status),
        )
        .route(
            "/admin/cline/oauth/connect",
            post(crate::routers::oauth::cline_connect),
        )
        .route(
            "/admin/cline/oauth/auto-connect",
            post(crate::routers::oauth::cline_auto_connect),
        )
        .route(
            "/admin/cline/oauth/login-url",
            post(crate::routers::oauth::cline_login_url),
        )
        .route(
            "/admin/cline/oauth/disconnect",
            post(crate::routers::oauth::cline_disconnect),
        )
        .route(
            "/admin/cline/oauth/refresh",
            post(crate::routers::oauth::cline_refresh),
        )
        .route(
            "/admin/hermes/oauth/status",
            get(crate::routers::oauth::hermes_status),
        )
        .route(
            "/admin/hermes/oauth/device-code",
            post(crate::routers::oauth::hermes_device_code),
        )
        .route(
            "/admin/hermes/oauth/poll",
            post(crate::routers::oauth::hermes_poll),
        )
        .route(
            "/admin/hermes/oauth/refresh",
            post(crate::routers::oauth::hermes_refresh),
        )
        .route(
            "/admin/hermes/oauth/disconnect",
            post(crate::routers::oauth::hermes_disconnect),
        )
}

// -- views -------------------------------------------------------------------

fn key_view(k: &ProviderKey, mono: f64, wall: f64) -> Value {
    let cooling = k.status == "cooling" && mono < k.cooldown_until;
    let status = if !k.enabled {
        "disabled"
    } else if cooling {
        "cooling"
    } else {
        k.status.as_str()
    };
    json!({
        "label": k.label,
        "masked": mask_key(&k.secret),
        "has_secret": !k.secret.trim().is_empty(),
        "weight": k.weight,
        "enabled": k.enabled,
        "status": status,
        "cooldown_remaining_s": round1((k.cooldown_until - mono).max(0.0)),
        "req_count": k.req_count,
        "err_count": k.err_count,
        "last_used_ts": if k.last_used > 0.0 { Value::from(round3(wall - (mono - k.last_used))) } else { Value::Null },
    })
}

fn provider_view(acct: &ProviderAccount, mono: f64, wall: f64) -> Value {
    json!({
        "name": acct.name,
        "provider_type": acct.provider_type,
        "base_url": acct.base_url,
        "round_robin": acct.round_robin,
        "enabled": acct.enabled,
        "alias_id": acct.alias_id.lock().unwrap().clone(),
        "healthy": acct.healthy(),
        "keys": acct.keys().iter().map(|k| key_view(k, mono, wall)).collect::<Vec<_>>(),
    })
}

fn dep_view(d: &Deployment, mono: f64) -> Value {
    json!({
        "provider": d.provider.name,
        "model_id": d.model_id,
        "weight": d.weight,
        "available": d.available(),
        "probation": d.probation(),
        "inflight": d.inflight(),
        "p95_latency_ms": round1(d.p95_latency()),
        "cooldown_remaining_s": round1((d.cooldown_until() - mono).max(0.0)),
    })
}

async fn store_of(state: &SharedState) -> Option<Arc<ConfigStore>> {
    state.config_store().await
}

async fn audit(state: &SharedState, actor: &str, action: &str, target: &str, diff: Value) {
    let map = diff.as_object().cloned().unwrap_or_default();
    state.logs.log_audit(actor, action, target, map).await;
}

// -- providers ---------------------------------------------------------------

async fn provider_catalog(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let configured: BTreeSet<String> = state.router.providers_snapshot().iter().map(|p| p.provider_type.clone()).collect();
    let out: Vec<Value> = wiwi_router::builtin_provider_types()
        .into_iter()
        .map(|mut p| {
            if let Some(m) = p.as_object_mut() {
                m.insert("builtin".to_string(), Value::Bool(true));
                let pt = m.get("provider_type").and_then(Value::as_str).unwrap_or("").to_string();
                m.insert("configured".to_string(), Value::Bool(configured.contains(&pt)));
            }
            p
        })
        .collect();
    json_response(200, Value::Array(out), &[])
}

async fn list_providers(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let (mono, wall) = now();
    let mut names: Vec<String> = state.router.provider_names();
    names.sort();
    let out: Vec<Value> = names
        .iter()
        .filter_map(|n| state.router.provider(n))
        .map(|a| provider_view(&a, mono, wall))
        .collect();
    let aliases: Map<String, Value> = state
        .router
        .alias_map()
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    json_response(200, json!({"providers": out, "alias_to_provider": aliases}), &[])
}

async fn reveal_provider_key(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path((name, label)): Path<(String, String)>,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let Some(acct) = state.router.provider(&name) else {
        return err(404, "not_found_error", format!("unknown provider '{name}'"));
    };
    let Some(key) = acct.get_key(&label) else {
        return err(404, "not_found_error", format!("unknown key '{label}' on provider '{name}'"));
    };
    audit(&state, &actor.username, "provider_key.reveal", &format!("{name}/{label}"), json!({})).await;
    json_response(200, json!({"label": label, "secret": key.secret}), &[])
}

async fn test_provider_key(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path((name, label)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let Some(acct) = state.router.provider(&name) else {
        return err(404, "not_found_error", format!("unknown provider '{name}'"));
    };
    let Some(key) = acct.get_key(&label) else {
        return err(404, "not_found_error", format!("unknown key '{label}' on provider '{name}'"));
    };
    let body = match json_body(&state, &headers, "/admin/providers", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let model = body.get("model").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if model.is_empty() {
        return err(400, "invalid_request_error", "model is required");
    }
    let Some(mut adapter) = fresh_adapter(&acct.provider_type) else {
        return err(400, "invalid_request_error", format!("unknown provider type '{}'", acct.provider_type));
    };
    let kref = ProviderKeyRef::new(&label, &key.secret);
    let url = wiwi_providers::base::build_request_url(
        adapter.as_ref(),
        &acct.base_url,
        &model,
        &acct.provider_type,
        false,
        &kref,
    );
    let mut req = wiwi_ir::Request::new(&model);
    req.messages.push(wiwi_ir::Message {
        role: wiwi_ir::Role::User,
        parts: vec![wiwi_ir::Part::Text(wiwi_ir::TextPart { text: "ping".into(), cache_control: None })],
    });
    req.gen_params.max_tokens = Some(1);
    let payload = adapter.encode_request(&req, &model, &Map::new());
    let started = std::time::Instant::now();
    let client = reqwest::Client::new();
    let mut rb = client.post(&url);
    for (k, v) in adapter.headers(&kref) {
        rb = rb.header(k, v);
    }
    let resp = rb.json(&Value::Object(payload)).send().await;
    let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
    match resp {
        Ok(r) => {
            let status = r.status().as_u16();
            let text = r.text().await.unwrap_or_default();
            let verdict = if status == 200 {
                "healthy"
            } else if status == 401 || status == 403 {
                "invalid"
            } else if status == 429 {
                "rate_limited"
            } else {
                "error"
            };
            let detail = if status == 200 { String::new() } else { text.chars().take(300).collect() };
            json_response(
                200,
                json!({
                    "ok": verdict == "healthy",
                    "verdict": verdict,
                    "status": status,
                    "latency_ms": round1(latency_ms),
                    "model": model,
                    "detail": detail,
                }),
                &[],
            )
        }
        Err(e) => json_response(
            200,
            json!({
                "ok": false,
                "verdict": "unreachable",
                "status": 0,
                "latency_ms": round1(latency_ms),
                "model": model,
                "detail": e.to_string(),
            }),
            &[],
        ),
    }
}

async fn patch_provider_key(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path((name, label)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let Some(acct) = state.router.provider(&name) else {
        return err(404, "not_found_error", format!("unknown provider '{name}'"));
    };
    if acct.get_key(&label).is_none() {
        return err(404, "not_found_error", format!("unknown key '{label}' on provider '{name}'"));
    }
    let body = match json_body(&state, &headers, "/admin/providers", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let mut diff = Map::new();
    if let Some(v) = body.get("enabled") {
        if !v.is_boolean() {
            return err(400, "invalid_request_error", "enabled must be a boolean");
        }
    }
    if let Some(secret) = body.get("secret") {
        let Some(s) = secret.as_str() else {
            return err(400, "invalid_request_error", "secret must be a non-empty string");
        };
        if s.trim().is_empty() {
            return err(400, "invalid_request_error", "secret must be a non-empty string");
        }
    }
    let mut updated_key = None;
    acct.update_key(&label, |k| {
        if let Some(v) = body.get("enabled").and_then(Value::as_bool) {
            k.enabled = v;
            diff.insert("enabled".into(), json!(v));
        }
        if let Some(v) = body.get("weight") {
            if let Some(w) = v.as_i64() {
                k.weight = w.max(1);
                diff.insert("weight".into(), json!(w.max(1)));
            }
        }
        if let Some(s) = body.get("secret").and_then(Value::as_str) {
            k.secret = s.to_string();
            k.recover(true);
            diff.insert("secret_updated".into(), json!(true));
            diff.insert("reset_status".into(), json!(true));
        }
        if body.get("reset_status").and_then(Value::as_bool) == Some(true) {
            k.recover(true);
            diff.insert("reset_status".into(), json!(true));
        }
        updated_key = Some(k.clone());
    });
    if let Some(store) = store_of(&state).await {
        let weight = diff.get("weight").and_then(Value::as_i64);
        let enabled = diff.get("enabled").and_then(Value::as_bool);
        let secret = updated_key.as_ref().map(|k| k.secret.clone());
        let _ = store.update_key(&name, &label, secret.as_deref(), weight, enabled).await;
    }
    audit(&state, &actor.username, "provider_key.update", &format!("{name}/{label}"), Value::Object(diff)).await;
    let (mono, wall) = now();
    match updated_key {
        Some(k) => json_response(200, json!({"key": key_view(&k, mono, wall)}), &[]),
        None => err(404, "not_found_error", "unknown key"),
    }
}

async fn add_provider_key(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let Some(acct) = state.router.provider(&name) else {
        return err(404, "not_found_error", format!("unknown provider '{name}'"));
    };
    let body = match json_body(&state, &headers, "/admin/providers", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let label = body.get("label").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let secret = match body.get("key") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        _ => return err(400, "invalid_request_error", "key must be a string"),
    };
    if label.is_empty() || secret.is_empty() {
        return err(400, "invalid_request_error", "label and key are required");
    }
    if acct.get_key(&label).is_some() {
        return err(409, "invalid_request_error", format!("key label '{label}' already exists"));
    }
    let weight = body.get("weight").and_then(Value::as_i64).unwrap_or(1).max(1);
    let mut keys = acct.keys();
    keys.push(ProviderKey::new(&label, &secret, weight, true));
    acct.set_keys(keys);
    if let Some(store) = store_of(&state).await {
        let _ = store.add_key(&name, &label, &secret, weight, true).await;
    }
    audit(&state, &actor.username, "provider_key.create", &format!("{name}/{label}"), json!({"weight": weight})).await;
    let (mono, wall) = now();
    let k = acct.get_key(&label);
    match k {
        Some(k) => json_response(200, json!({"key": key_view(&k, mono, wall)}), &[]),
        None => err(500, "api_error", "key not added"),
    }
}

async fn delete_provider_key(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path((name, label)): Path<(String, String)>,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let Some(acct) = state.router.provider(&name) else {
        return err(404, "not_found_error", format!("unknown provider '{name}'"));
    };
    if acct.get_key(&label).is_none() {
        return err(404, "not_found_error", format!("unknown key '{label}' on provider '{name}'"));
    }
    let keys: Vec<ProviderKey> = acct.keys().into_iter().filter(|k| k.label != label).collect();
    acct.set_keys(keys);
    if let Some(store) = store_of(&state).await {
        let _ = store.delete_key(&name, &label).await;
    }
    audit(&state, &actor.username, "provider_key.delete", &format!("{name}/{label}"), json!({})).await;
    json_response(200, json!({"deleted": true, "label": label}), &[])
}

async fn add_provider(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/providers", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if name.is_empty() {
        return err(400, "invalid_request_error", "'name' is required");
    }
    let ptype = body
        .get("provider_type")
        .and_then(Value::as_str)
        .unwrap_or("openai-compatible")
        .to_string();
    if wiwi_providers::registry::fresh_adapter(&ptype).is_none() {
        return err(400, "invalid_request_error", format!("unknown provider_type '{ptype}'"));
    }
    if let Some(v) = body.get("base_url") {
        if !v.is_null() && !v.is_string() {
            return err(400, "invalid_request_error", "'base_url' must be a string");
        }
    }
    let base_url = body
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| wiwi_router::default_base_url(&ptype));
    let label = body.get("label").and_then(Value::as_str).unwrap_or("default").to_string();
    let secret = match body.get("key") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        _ => return err(400, "invalid_request_error", "key must be a string"),
    };
    if secret.is_empty() {
        return err(400, "invalid_request_error", "key is required");
    }
    if state.router.provider(&name).is_some() {
        return err(409, "invalid_request_error", format!("provider '{name}' already exists"));
    }
    let keys = vec![ProviderKey::new(&label, &secret, 1, true)];
    let acct = Arc::new(ProviderAccount::new(
        &name,
        &ptype,
        &base_url,
        state.router.settings.timeout,
        Default::default(),
        true,
        true,
        keys,
        None,
    ));
    state.router.upsert_provider(acct.clone());
    if let Some(store) = store_of(&state).await {
        let _ = store
            .add_provider(&name, &ptype, &base_url, state.router.settings.timeout, &Map::new(), true, true, None)
            .await;
        let _ = store.add_key(&name, &label, &secret, 1, true).await;
    }
    audit(&state, &actor.username, "provider.create", &name, json!({"provider_type": ptype})).await;
    let (mono, wall) = now();
    let acct = state.router.provider(&name).unwrap_or(acct);
    json_response(201, json!({"provider": provider_view(&acct, mono, wall)}), &[])
}

async fn delete_provider(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let groups: Vec<String> = state
        .router
        .groups_snapshot()
        .into_iter()
        .filter(|(_, deps)| deps.iter().any(|d| d.provider.name == name))
        .map(|(g, _)| g)
        .collect();
    let removed = state.router.remove_provider(&name);
    if !removed {
        return err(404, "not_found_error", format!("unknown provider '{name}'"));
    }
    if let Some(store) = store_of(&state).await {
        let _ = store.delete_provider(&name).await;
    }
    audit(&state, &actor.username, "provider.delete", &name, json!({"groups_touched": groups})).await;
    json_response(200, json!({"deleted": true, "name": name}), &[])
}

async fn patch_provider(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let Some(old) = state.router.provider(&name) else {
        return err(404, "not_found_error", format!("unknown provider '{name}'"));
    };
    let body = match json_body(&state, &headers, "/admin/providers", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let mut diff = Map::new();
    let ptype = body
        .get("provider_type")
        .and_then(Value::as_str)
        .unwrap_or(&old.provider_type)
        .to_string();
    if wiwi_providers::registry::fresh_adapter(&ptype).is_none() {
        return err(400, "invalid_request_error", format!("unknown provider_type '{ptype}'"));
    }
    if let Some(v) = body.get("base_url") {
        if !v.is_null() && !v.is_string() {
            return err(400, "invalid_request_error", "'base_url' must be a string");
        }
    }
    let base_url = body
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| old.base_url.clone());
    let round_robin = body
        .get("round_robin")
        .and_then(Value::as_bool)
        .unwrap_or(old.round_robin);
    let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(old.enabled);
    if body.contains_key("alias_id") {
        diff.insert("alias_id".into(), body.get("alias_id").cloned().unwrap_or(Value::Null));
    }
    if body.contains_key("base_url") {
        diff.insert("base_url".into(), json!(base_url));
    }
    if body.contains_key("enabled") {
        diff.insert("enabled".into(), json!(enabled));
    }
    if body.contains_key("round_robin") {
        diff.insert("round_robin".into(), json!(round_robin));
    }
    let alias = if body.contains_key("alias_id") {
        body.get("alias_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    } else {
        old.alias_id.lock().unwrap().clone()
    };
    let rebuilt = Arc::new(ProviderAccount::new(
        &name,
        &ptype,
        &base_url,
        old.timeout_s,
        old.extra_headers.clone(),
        round_robin,
        enabled,
        old.keys(),
        alias.clone(),
    ));
    state.router.upsert_provider(rebuilt);
    let mut fields = Map::new();
    fields.insert("provider_type".into(), json!(ptype));
    fields.insert("base_url".into(), json!(base_url));
    fields.insert("round_robin".into(), json!(round_robin));
    fields.insert("enabled".into(), json!(enabled));
    fields.insert("alias_id".into(), alias.map(Value::String).unwrap_or(Value::Null));
    if let Some(store) = store_of(&state).await {
        let _ = store.update_provider(&name, &fields).await;
    }
    audit(&state, &actor.username, "provider.update", &name, Value::Object(diff)).await;
    let (mono, wall) = now();
    match state.router.provider(&name) {
        Some(a) => json_response(200, json!({"provider": provider_view(&a, mono, wall)}), &[]),
        None => err(404, "not_found_error", "provider vanished"),
    }
}

async fn export_providers(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let (mono, wall) = now();
    let mut providers = Vec::new();
    for name in state.router.provider_names() {
        if let Some(a) = state.router.provider(&name) {
            providers.push(provider_view(&a, mono, wall));
        }
    }
    let mut deployments = Vec::new();
    for (gname, deps) in state.router.groups_snapshot() {
        for d in deps {
            deployments.push(json!({
                "group": gname,
                "provider": d.provider.name,
                "model_id": d.model_id,
                "weight": d.weight,
            }));
        }
    }
    json_response(
        200,
        json!({"version": 1, "providers": providers, "deployments": deployments}),
        &[],
    )
}

async fn import_providers(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/providers", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let providers = match body.get("providers").and_then(Value::as_array) {
        Some(p) => p.clone(),
        None => return err(400, "invalid_request_error", "'providers' must be a list"),
    };
    let mut imported = 0;
    for p in &providers {
        let name = p.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let ptype = p.get("provider_type").and_then(Value::as_str).unwrap_or("").to_string();
        if name.is_empty() || wiwi_providers::registry::fresh_adapter(&ptype).is_none() {
            continue;
        }
        let base_url = p
            .get("base_url")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| wiwi_router::default_base_url(&ptype));
        let keys: Vec<ProviderKey> = p
            .get("keys")
            .and_then(Value::as_array)
            .map(|ks| {
                ks.iter()
                    .filter_map(|k| {
                        Some(ProviderKey::new(
                            k.get("label")?.as_str()?,
                            k.get("secret").and_then(Value::as_str).unwrap_or(""),
                            k.get("weight").and_then(Value::as_i64).unwrap_or(1),
                            k.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let acct = Arc::new(ProviderAccount::new(
            &name,
            &ptype,
            &base_url,
            state.router.settings.timeout,
            Default::default(),
            p.get("round_robin").and_then(Value::as_bool).unwrap_or(true),
            p.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            keys,
            p.get("alias_id").and_then(Value::as_str).map(str::to_string),
        ));
        state.router.upsert_provider(acct);
        imported += 1;
        if let Some(store) = store_of(&state).await {
            let _ = store
                .add_provider(&name, &ptype, &base_url, state.router.settings.timeout, &Map::new(), true, true, None)
                .await;
        }
    }
    if let Some(deps) = body.get("deployments").and_then(Value::as_array) {
        for d in deps {
            let gname = d.get("group").and_then(Value::as_str).unwrap_or("").to_string();
            let pname = d.get("provider").and_then(Value::as_str).unwrap_or("").to_string();
            let model = d.get("model_id").and_then(Value::as_str).unwrap_or("").to_string();
            if gname.is_empty() || pname.is_empty() || model.is_empty() {
                continue;
            }
            let Some(acct) = state.router.provider(&pname) else { continue };
            if state
                .router
                .group(&gname)
                .iter()
                .any(|x| x.provider.name == pname && x.model_id == model)
            {
                continue;
            }
            let dep = Deployment::new(
                &gname,
                acct,
                &model,
                d.get("weight").and_then(Value::as_i64).unwrap_or(1),
                None,
                None,
                None,
                None,
                Default::default(),
                Map::new(),
                false,
                None,
                true,
                None,
            );
            state.router.add_deployment(Arc::new(dep));
        }
    }
    audit(&state, &actor.username, "provider.import", "", json!({"providers": imported})).await;
    json_response(200, json!({"imported": imported}), &[])
}

async fn provider_models(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let Some(acct) = state.router.provider(&name) else {
        return err(404, "not_found_error", format!("unknown provider '{name}'"));
    };
    let Some(key) = acct.keys().into_iter().find(|k| k.available()) else {
        return err(409, "invalid_request_error", format!("no available key on provider '{name}'"));
    };
    let Some(adapter) = fresh_adapter(&acct.provider_type) else {
        return err(400, "invalid_request_error", "unknown provider type");
    };
    let url = format!("{}/models", acct.base_url.trim_end_matches('/'));
    let mut rb = reqwest::Client::new().get(&url);
    for (k, v) in adapter.headers(&ProviderKeyRef::new(&key.label, &key.secret)) {
        rb = rb.header(k, v);
    }
    match rb.send().await {
        Ok(r) if r.status().is_success() => {
            let body: Value = r.json().await.unwrap_or(Value::Null);
            let models: Vec<Value> = body
                .get("data")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.get("id").and_then(Value::as_str))
                        .map(|id| json!({"id": id}))
                        .collect()
                })
                .unwrap_or_default();
            json_response(200, json!({"models": models}), &[])
        }
        Ok(r) => {
            let status = r.status().as_u16();
            let text = r.text().await.unwrap_or_default();
            err(
                if status < 500 { status } else { 502 },
                if status == 401 || status == 403 { "authentication_error" } else { "api_error" },
                format!("provider returned HTTP {status}: {}", &text[..text.len().min(300)]),
            )
        }
        Err(e) => err(502, "api_connection_error", format!("could not reach provider: {e}")),
    }
}

// -- virtual keys ------------------------------------------------------------

fn key_json(k: &wiwi_auth::KeyRecord) -> Value {
    serde_json::to_value(k).unwrap_or(Value::Null)
}

async fn auth_or_err(state: &SharedState) -> Result<Arc<wiwi_auth::AuthService>, Response> {
    state
        .auth
        .read()
        .await
        .clone()
        .ok_or_else(|| err(500, "api_error", "gateway not initialized"))
}

async fn owner_of(state: &SharedState, key_id: &str) -> Result<Option<String>, Response> {
    let auth = auth_or_err(state).await?;
    auth.key_owner(key_id).await.map_err(|e| err(500, "api_error", e.to_string()))
}

async fn require_owner(
    state: &SharedState,
    actor: &wiwi_auth::UserInfo,
    key_id: &str,
) -> Result<(), Response> {
    if actor.role == "admin" {
        return Ok(());
    }
    match owner_of(state, key_id).await? {
        Some(o) if o == actor.id => Ok(()),
        _ => Err(err(403, "permission_error", "not your key")),
    }
}

async fn generate_key(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/keys", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let auth = match auth_or_err(&state).await {
        Ok(a) => a,
        Err(e) => return e,
    };
    let lanes = state.config.read().await.router_settings.priority_lanes.clone();
    if let Some(p) = body.get("priority").and_then(Value::as_str) {
        if !lanes.keys().any(|l| l == p) {
            return err(
                400,
                "invalid_request_error",
                format!("unknown priority lane '{p}'; configured lanes: {lanes:?}"),
            );
        }
    }
    let alias = body
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| body.get("alias").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let params = wiwi_auth::CreateKeyParams {
        alias,
        models: body.get("models").cloned(),
        max_budget: body.get("max_budget").cloned(),
        rpm: body.get("rpm").cloned(),
        tpm: body.get("tpm").cloned(),
        ttl_seconds: body.get("ttl_seconds").cloned(),
        custom_key: body.get("custom_key").and_then(Value::as_str).map(str::to_string),
        owner_id: crate::app::key_owner_id(&actor),
        priority: body.get("priority").cloned(),
    };
    match auth.create_key(params).await {
        Ok((plaintext, kid)) => {
            audit(
                &state,
                &actor.username,
                "key.generate",
                &kid,
                json!({"source": if body.get("custom_key").is_some() { "custom" } else { "standard" }}),
            )
            .await;
            json_response(200, json!({"key": plaintext, "id": kid}), &[])
        }
        Err(e) => err(400, "invalid_request_error", e.to_string()),
    }
}

async fn list_keys(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let auth = match auth_or_err(&state).await {
        Ok(a) => a,
        Err(e) => return e,
    };
    let lanes = state.config.read().await.router_settings.priority_lanes.clone();
    let keys: Vec<Value> = if actor.role == "admin" {
        match auth.list_keys().await {
            Ok(rows) => rows.iter().map(key_json).collect(),
            Err(e) => return err(500, "api_error", e.to_string()),
        }
    } else {
        match auth.list_keys_for_owner(&actor.id).await {
            Ok(rows) => rows
                .iter()
                .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
                .collect(),
            Err(e) => return err(500, "api_error", e.to_string()),
        }
    };
    json_response(200, json!({"keys": keys, "priority_lanes": lanes}), &[])
}

async fn delete_key(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(key_id): Path<String>,
) -> Response {
    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = require_owner(&state, &actor, &key_id).await {
        return e;
    }
    let auth = match auth_or_err(&state).await {
        Ok(a) => a,
        Err(e) => return e,
    };
    let ok = auth.delete_key(&key_id).await.unwrap_or(false);
    audit(&state, &actor.username, "key.delete", &key_id, Value::Null).await;
    json_response(200, json!({"deleted": ok}), &[])
}

async fn disable_key(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(key_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = require_owner(&state, &actor, &key_id).await {
        return e;
    }
    let body = match json_body(&state, &headers, "/admin/keys", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let disabled = body.get("disabled").and_then(Value::as_bool).unwrap_or(false);
    let auth = match auth_or_err(&state).await {
        Ok(a) => a,
        Err(e) => return e,
    };
    if !auth.set_disabled(&key_id, disabled).await.unwrap_or(false) {
        return err(404, "not_found_error", format!("unknown key '{key_id}'"));
    }
    audit(
        &state,
        &actor.username,
        if disabled { "key.disable" } else { "key.enable" },
        &key_id,
        Value::Null,
    )
    .await;
    json_response(200, json!({"key_id": key_id, "disabled": disabled}), &[])
}

async fn patch_key(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(key_id): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/keys", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let allow: Option<&[&str]> = if actor.role == "admin" {
        None
    } else {
        if let Err(e) = require_owner(&state, &actor, &key_id).await {
            return e;
        }
        Some(wiwi_auth::OWNER_FACING_FIELDS)
    };
    let auth = match auth_or_err(&state).await {
        Ok(a) => a,
        Err(e) => return e,
    };
    match auth.update_key(&key_id, &body, allow).await {
        Ok(Some(updated)) => {
            audit(&state, &actor.username, "key.update", &key_id, Value::Null).await;
            json_response(200, json!({"key": key_json(&updated)}), &[])
        }
        Ok(None) => err(404, "not_found_error", format!("unknown key '{key_id}'")),
        Err(e) => err(400, "invalid_request_error", e.to_string()),
    }
}

// -- models / deployments / aliases -------------------------------------------

async fn admin_models(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_user(&state, &headers).await {
        return e.into_response();
    }
    let mono = wiwi_router::monotonic();
    let mut names = state.router.group_names();
    names.sort();
    let groups: Vec<Value> = names
        .iter()
        .map(|g| {
            json!({
                "name": g,
                "deployments": state.router.group(g).iter().map(|d| dep_view(d, mono)).collect::<Vec<_>>(),
            })
        })
        .collect();
    let aliases: Map<String, Value> = state
        .router
        .settings
        .model_group_alias
        .iter()
        .map(|(k, v)| (k.clone(), alias_value_to_json(v)))
        .collect();
    let provider_aliases: Map<String, Value> = state
        .router
        .alias_map()
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    json_response(
        200,
        json!({
            "groups": groups,
            "aliases": aliases,
            "provider_aliases": provider_aliases,
            "strategy": state.router.settings.routing_strategy,
        }),
        &[],
    )
}

async fn add_deployment(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/models", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let gname = body
        .get("group")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&name)
        .trim()
        .to_string();
    let pname = body.get("provider").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let model_id = body.get("model_id").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if gname.is_empty() || pname.is_empty() || model_id.is_empty() {
        return err(400, "invalid_request_error", "group, provider and model_id are required");
    }
    if model_id.chars().any(char::is_whitespace) {
        return err(400, "invalid_request_error", "model_id must not contain whitespace");
    }
    let Some(acct) = state.router.provider(&pname) else {
        return err(404, "not_found_error", format!("unknown provider '{pname}'"));
    };
    let weight = body.get("weight").and_then(Value::as_i64).unwrap_or(1).max(1);
    if state
        .router
        .group(&gname)
        .iter()
        .any(|d| d.provider.name == pname && d.model_id == model_id)
    {
        return err(
            409,
            "invalid_request_error",
            format!("deployment {pname}/{model_id} is already attached to group '{gname}'"),
        );
    }
    let dep = Deployment::new(
        &gname,
        acct,
        &model_id,
        weight,
        None,
        None,
        None,
        None,
        Default::default(),
        Map::new(),
        false,
        None,
        true,
        None,
    );
    state.router.add_deployment(Arc::new(dep));
    state.router.rebuild_cross_provider_pools();
    if let Some(store) = store_of(&state).await {
        let _ = store
            .add_deployment(&gname, &pname, &model_id, weight, None, None, None, None, None)
            .await;
    }
    audit(
        &state,
        &actor.username,
        "deployment.create",
        &format!("{gname}/{pname}/{model_id}"),
        json!({"weight": weight}),
    )
    .await;
    let mono = wiwi_router::monotonic();
    match state
        .router
        .group(&gname)
        .into_iter()
        .find(|d| d.provider.name == pname && d.model_id == model_id)
    {
        Some(d) => json_response(201, json!({"deployment": dep_view(&d, mono)}), &[]),
        None => err(500, "api_error", "deployment not added"),
    }
}

async fn delete_deployment(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let gname = resolve_group_name(&state, &name);
    let Some(gname) = gname else {
        return err(404, "not_found_error", format!("unknown model group '{name}'"));
    };
    let pname = q.get("provider").cloned().unwrap_or_default();
    let model_id = q.get("model_id").cloned().unwrap_or_default();
    let pname = pname.trim().to_string();
    let model_id = model_id.trim().to_string();
    if pname.is_empty() || model_id.is_empty() {
        return err(400, "invalid_request_error", "provider and model_id query params are required");
    }
    let deps = state.router.group(&gname);
    let Some(match_dep) = deps
        .iter()
        .find(|d| d.provider.name == pname && d.model_id == model_id)
        .cloned()
    else {
        return err(
            404,
            "not_found_error",
            format!("no deployment {pname}/{model_id} on group '{gname}'"),
        );
    };
    state.router.remove_deployments(&gname, |d| d.id == match_dep.id);
    state.router.rebuild_cross_provider_pools();
    let remaining = !state.router.group(&gname).is_empty();
    if let Some(store) = store_of(&state).await {
        let _ = store.delete_deployment(&gname, &pname, &model_id).await;
    }
    audit(
        &state,
        &actor.username,
        "deployment.delete",
        &format!("{gname}/{pname}/{model_id}"),
        json!({"group_emptied": !remaining}),
    )
    .await;
    json_response(
        200,
        json!({"deleted": true, "group": gname, "provider": pname, "model_id": model_id, "group_emptied": !remaining}),
        &[],
    )
}

fn resolve_group_name(state: &SharedState, name: &str) -> Option<String> {
    if !state.router.group(name).is_empty() {
        return Some(name.to_string());
    }
    let (g, deps) = state.router.resolve_group(name);
    if deps.is_empty() {
        None
    } else {
        g
    }
}

async fn patch_model_group(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    if actor.role != "admin" {
        return err(403, "permission_error", "admin role required");
    }
    let Some(gname) = resolve_group_name(&state, &name) else {
        return err(404, "not_found_error", format!("unknown model group '{name}'"));
    };
    let body = match json_body(&state, &headers, "/admin/models", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let mut result = Map::new();
    if let Some(weights) = body.get("weights").and_then(Value::as_object) {
        let deps = state.router.group(&gname);
        let mut idents: std::collections::HashMap<String, Arc<Deployment>> = deps
            .iter()
            .map(|d| (format!("{}/{}", d.provider.name, d.model_id), d.clone()))
            .collect();
        for ident in weights.keys() {
            if !idents.contains_key(ident) {
                return err(400, "invalid_request_error", format!("unknown deployments: ['{ident}']"));
            }
        }
        let mut applied = Map::new();
        for (ident, w) in weights {
            let Some(w) = w.as_i64().map(|v| v.max(1)) else {
                return err(400, "invalid_request_error", format!("weight for '{ident}' must be an integer"));
            };
            // The weight is the authoritative per-deployment rotation value;
            // the router stores it on the shared Deployment, so rebuild the
            // group object to carry it.
            if let Some(dep) = idents.remove(ident) {
                let rebuilt = rebuild_with_weight(&dep, w);
                state.router.remove_deployments(&gname, |d| d.id == dep.id);
                state.router.add_deployment(Arc::new(rebuilt));
                applied.insert(ident.clone(), json!(w));
                if let Some(store) = store_of(&state).await {
                    let (p, m) = ident.split_once('/').unwrap_or(("", ""));
                    let _ = store.update_deployment_weight(&gname, p, m, w).await;
                }
            }
        }
        state.router.rebuild_cross_provider_pools();
        result.insert("weights".into(), Value::Object(applied));
    }
    if let Some(strategy) = body.get("strategy").and_then(Value::as_str) {
        if !matches!(strategy, "simple-shuffle" | "least-busy" | "latency-based") {
            return err(400, "invalid_request_error", format!("invalid strategy '{strategy}'"));
        }
        // RouterSettings is cloned into the Router, so the strategy override
        // is persisted in the settings table and applied on restart.
        if let Some(store) = store_of(&state).await {
            let _ = store.set_setting("routing_strategy", &json!(strategy)).await;
        }
        result.insert("strategy".into(), json!(strategy));
    }
    audit(&state, &actor.username, "model_group.update", &gname, Value::Object(result.clone())).await;
    let mut out = Map::new();
    out.insert("group".into(), json!(gname));
    out.extend(result);
    json_response(200, Value::Object(out), &[])
}

fn rebuild_with_weight(dep: &Deployment, weight: i64) -> Deployment {
    Deployment::new(
        dep.group.clone(),
        dep.provider.clone(),
        dep.model_id.clone(),
        weight,
        dep.rpm,
        dep.tpm,
        dep.timeout,
        dep.max_tokens,
        dep.extra_headers.clone(),
        dep.extra_body.clone(),
        dep.prompt_cache,
        dep.prompt_cache_min_tokens,
        dep.opencode_free_tier_cloak,
        dep.max_inflight,
    )
}

async fn update_aliases(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    if actor.role != "admin" {
        return err(403, "permission_error", "admin only");
    }
    let body = match json_body(&state, &headers, "/admin/aliases", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let set_map = body.get("set").and_then(Value::as_object).cloned().unwrap_or_default();
    let unset: Vec<String> = body
        .get("unset")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    // Validation mirrors `_validate_alias_batch`: names must not collide with
    // a provider alias, and every target must resolve to a live group.
    let alias_conflicts = state.router.alias_map();
    let mut live = state.router.settings.model_group_alias.clone();
    for key in &unset {
        live.remove(key);
    }
    for (key, value) in &set_map {
        if alias_conflicts.contains_key(key) {
            return err(
                400,
                "invalid_request_error",
                format!("'{key}' is a provider alias_id, not an alias name"),
            );
        }
        let target = match value {
            Value::String(s) => s.clone(),
            Value::Object(m) => m.get("model").and_then(Value::as_str).unwrap_or("").to_string(),
            _ => String::new(),
        };
        if target.is_empty() {
            return err(400, "invalid_request_error", format!("alias '{key}' has no target"));
        }
        if resolve_group_name(&state, &target).is_none() {
            return err(400, "invalid_request_error", format!("alias '{key}' targets unknown group '{target}'"));
        }
        let parsed: wiwi_config::models::AliasValue = serde_json::from_value(value.clone())
            .map_err(|_| ())
            .unwrap_or(wiwi_config::models::AliasValue::Str(target.clone()));
        live.insert(key.clone(), parsed);
    }
    let overlay: Map<String, Value> = live
        .iter()
        .map(|(k, v)| (k.clone(), alias_value_to_json(v)))
        .collect();
    if let Some(store) = store_of(&state).await {
        let _ = store.set_setting("model_group_alias", &Value::Object(overlay)).await;
    }
    audit(
        &state,
        &actor.username,
        "aliases.update",
        "model_group_alias",
        json!({"set": set_map, "unset": unset}),
    )
    .await;
    // Live update: the router's alias table is rebuilt from the same map.
    state.router.set_aliases(live.clone());
    let dumped: Map<String, Value> = live.iter().map(|(k, v)| (k.clone(), alias_value_to_json(v))).collect();
    json_response(200, json!({"aliases": dumped, "set": set_map, "unset": unset}), &[])
}

// -- logs --------------------------------------------------------------------

fn request_metrics_view(e: &wiwi_logging::events::LogEvent) -> Value {
    json!({
        "request_id": e.request_id,
        "prompt_tokens": e.tok_in,
        "completion_tokens": e.tok_out,
        "tps": e.tps,
        "ttft_ms": e.ttft_ms,
        "latency_ms": e.latency_ms,
        "usage_estimated": e.usage_estimated,
        "total_tokens": e.tok_in + e.tok_out,
    })
}

async fn restricted_key_ids(
    state: &SharedState,
    actor: &wiwi_auth::UserInfo,
) -> Option<Vec<String>> {
    if actor.role == "admin" {
        return None;
    }
    let auth = state.auth.read().await.clone()?;
    Some(
        auth.list_keys_for_owner(&actor.id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|k| k.id)
            .collect(),
    )
}

async fn request_logs(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let limit: i64 = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(10000).clamp(1, 50000);
    let minutes: i64 = q.get("minutes").and_then(|v| v.parse().ok()).unwrap_or(0).max(0);
    let offset: i64 = q.get("offset").and_then(|v| v.parse().ok()).unwrap_or(0).max(0);
    let kids = restricted_key_ids(&state, &actor).await;
    let logs: Vec<Value> = if let Some(sink) = state.logs.db_sink() {
        match sink
            .read_requests(limit, kids.as_deref(), minutes, offset)
            .await
        {
            Ok(rows) => rows.into_iter().map(Value::Object).collect(),
            Err(e) => return err(500, "api_error", e.to_string()),
        }
    } else {
        let ring = state
            .logs
            .sse
            .replay(wiwi_logging::events::LogStream::Request, 0)
            .await;
        let mut evs: Vec<_> = ring.into_iter().map(|(_, e)| e).filter(|e| kids.as_ref().is_none_or(|k| k.contains(&e.key_id))).collect();
        evs.reverse();
        if minutes > 0 {
            let cutoff = wiwi_recovery::wall_clock() - minutes as f64 * 60.0;
            evs.retain(|e| e.ts >= cutoff);
        }
        evs.into_iter()
            .skip(offset as usize)
            .take(limit as usize)
            .map(|e| Value::Object(wiwi_logging::subsystem::public_dict(&e)))
            .collect()
    };
    json_response(200, json!({"logs": logs}), &[("Cache-Control", "no-store".to_string())])
}

async fn request_metrics(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(request_id): Path<String>,
) -> Response {
    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let kids = restricted_key_ids(&state, &actor).await;
    if let Some(sink) = state.logs.db_sink() {
        if let Ok(Some(row)) = sink.read_request_by_id(&request_id, kids.as_deref()).await {
            return json_response(
                200,
                json!({
                    "request_id": row.get("request_id").cloned().unwrap_or(Value::Null),
                    "prompt_tokens": row.get("tok_in").cloned().unwrap_or(Value::from(0)),
                    "completion_tokens": row.get("tok_out").cloned().unwrap_or(Value::from(0)),
                    "tps": row.get("tps").cloned().unwrap_or(Value::from(0.0)),
                    "ttft_ms": row.get("ttft_ms").cloned().unwrap_or(Value::from(0.0)),
                    "latency_ms": row.get("latency_ms").cloned().unwrap_or(Value::from(0.0)),
                    "usage_estimated": row.get("usage_estimated").cloned().unwrap_or(Value::Bool(false)),
                    "total_tokens": row.get("tok_in").and_then(Value::as_i64).unwrap_or(0)
                        + row.get("tok_out").and_then(Value::as_i64).unwrap_or(0),
                }),
                &[("Cache-Control", "no-store".to_string())],
            );
        }
    }
    let ring = state
        .logs
        .sse
        .replay(wiwi_logging::events::LogStream::Request, 0)
        .await;
    for (_, e) in ring.iter().rev() {
        if e.request_id == request_id && kids.as_ref().is_none_or(|k| k.contains(&e.key_id)) {
            return json_response(
                200,
                request_metrics_view(e),
                &[("Cache-Control", "no-store".to_string())],
            );
        }
    }
    err(404, "not_found_error", "request metrics not found")
}

async fn admin_stream(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let last_id: u64 = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let logs = state.logs.clone();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(64);
    tokio::spawn(async move {
        let mut req_sub = logs.sse.subscribe(wiwi_logging::events::LogStream::Request).await;
        let mut proxy_sub = logs.sse.subscribe(wiwi_logging::events::LogStream::Proxy).await;
        if tx.send(Ok(b": connected\n\n".to_vec())).await.is_err() {
            return;
        }
        let mut last_sent = last_id;
        for (seq, evt) in logs
            .sse
            .replay(wiwi_logging::events::LogStream::Request, last_id)
            .await
        {
            if tx.send(Ok(wiwi_logging::subsystem::encode_sse(seq, &evt))).await.is_err() {
                return;
            }
            last_sent = last_sent.max(seq);
        }
        loop {
            let next = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                futures::future::select(
                    Box::pin(req_sub.rx.recv()),
                    Box::pin(proxy_sub.rx.recv()),
                ),
            )
            .await;
            match next {
                Err(_) => {
                    if tx.send(Ok(b": ping\n\n".to_vec())).await.is_err() {
                        return;
                    }
                }
                Ok(futures::future::Either::Left((msg, _))) => {
                    let Some(item) = msg else { return };
                    if item.seq <= last_sent {
                        continue;
                    }
                    last_sent = item.seq;
                    if tx.send(Ok(item.frame.as_ref().clone())).await.is_err() {
                        return;
                    }
                }
                Ok(futures::future::Either::Right((msg, _))) => {
                    let Some(item) = msg else { return };
                    if tx.send(Ok(item.frame.as_ref().clone())).await.is_err() {
                        return;
                    }
                }
            }
        }
    });
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("x-accel-buffering", "no")
        .body(axum::body::Body::from_stream(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
        .unwrap_or_else(|_| Response::new(axum::body::Body::empty()))
}

async fn proxy_logs(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let ring = state
        .logs
        .sse
        .replay(wiwi_logging::events::LogStream::Proxy, 0)
        .await;
    let start = ring.len().saturating_sub(500);
    let logs: Vec<Value> = ring[start..]
        .iter()
        .rev()
        .map(|(_, e)| Value::Object(wiwi_logging::subsystem::public_dict(e)))
        .collect();
    json_response(200, json!({"logs": logs}), &[("Cache-Control", "no-store".to_string())])
}

async fn audit_logs(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let limit: i64 = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(200).clamp(1, 5000);
    let logs = if let Some(sink) = state.logs.db_sink() {
        sink.read_audit(limit).await.unwrap_or_default()
    } else {
        state.logs.read_audit(limit as usize).await
    };
    json_response(200, json!({"logs": logs}), &[("Cache-Control", "no-store".to_string())])
}

// -- stats -------------------------------------------------------------------

async fn stats_overview(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let minutes: i64 = q
        .get("minutes")
        .and_then(|v| v.parse().ok())
        .unwrap_or(60)
        .clamp(0, 43200);
    let kids = restricted_key_ids(&state, &actor).await;
    if let Some(sink) = state.logs.db_sink() {
        match sink.read_overview(minutes, kids.as_deref()).await {
            Ok(v) => return json_response(200, Value::Object(v), &[]),
            Err(e) => return err(500, "api_error", e.to_string()),
        }
    }
    let ring = state
        .logs
        .sse
        .replay(wiwi_logging::events::LogStream::Request, 0)
        .await;
    let evs: Vec<wiwi_logging::events::LogEvent> = ring
        .into_iter()
        .map(|(_, e)| e)
        .filter(|e| kids.as_ref().is_none_or(|k| k.contains(&e.key_id)))
        .collect();
    json_response(200, crate::stats::overview(&evs, minutes, wiwi_recovery::wall_clock()), &[])
}

async fn stats_timeseries(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let bucket = q.get("bucket").cloned().unwrap_or_else(|| "minute".to_string());
    let metric = q.get("metric").cloned().unwrap_or_else(|| "tokens".to_string());
    let minutes: i64 = q
        .get("minutes")
        .and_then(|v| v.parse().ok())
        .unwrap_or(60)
        .clamp(0, 43200);
    let kids = restricted_key_ids(&state, &actor).await;
    if let Some(sink) = state.logs.db_sink() {
        let bs = crate::stats::bucket_size_for(minutes);
        match sink.read_timeseries(bs, &metric, minutes, kids.as_deref()).await {
            Ok(v) => return json_response(200, Value::Object(v), &[]),
            Err(e) => return err(500, "api_error", e.to_string()),
        }
    }
    let ring = state
        .logs
        .sse
        .replay(wiwi_logging::events::LogStream::Request, 0)
        .await;
    let evs: Vec<wiwi_logging::events::LogEvent> = ring
        .into_iter()
        .map(|(_, e)| e)
        .filter(|e| kids.as_ref().is_none_or(|k| k.contains(&e.key_id)))
        .collect();
    match crate::stats::timeseries(&evs, &bucket, &metric, minutes, wiwi_recovery::wall_clock()) {
        Ok(v) => json_response(200, v, &[]),
        Err(e) => err(400, "invalid_request_error", e),
    }
}

// -- pricing -----------------------------------------------------------------

fn entry_to_per_1m(model_id: &str, p: &Map<String, Value>, scope: Option<&str>) -> Value {
    let mut entry = Map::new();
    entry.insert("model_id".into(), json!(model_id));
    entry.insert(
        "input_per_1m".into(),
        json!(round6(p.get("input_cost_per_token").and_then(Value::as_f64).unwrap_or(0.0) * 1_000_000.0)),
    );
    entry.insert(
        "output_per_1m".into(),
        json!(round6(p.get("output_cost_per_token").and_then(Value::as_f64).unwrap_or(0.0) * 1_000_000.0)),
    );
    if let Some(scope) = scope {
        entry.insert("provider".into(), json!(scope));
    }
    if let Some(v) = p.get("cache_read_input_cost_per_token").and_then(Value::as_f64) {
        entry.insert("cache_read_per_1m".into(), json!(round6(v * 1_000_000.0)));
    }
    if let Some(v) = p.get("cache_creation_input_cost_per_token").and_then(Value::as_f64) {
        entry.insert("cache_creation_per_1m".into(), json!(round6(v * 1_000_000.0)));
    }
    for k in ["max_input_tokens", "max_output_tokens", "mode"] {
        if let Some(v) = p.get(k) {
            entry.insert(k.to_string(), v.clone());
        }
    }
    Value::Object(entry)
}

async fn list_pricing(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let prices = state.cost.read().prices().clone();
    let mut models: Vec<Value> = Vec::new();
    let mut ids: Vec<&String> = prices.keys().collect();
    ids.sort();
    for model_id in ids {
        let p = &prices[model_id];
        let mut entry = entry_to_per_1m(model_id, p, None);
        if let Some(scopes) = p.get("providers").and_then(Value::as_object) {
            let list: Vec<Value> = scopes
                .iter()
                .map(|(scope, rates)| {
                    entry_to_per_1m(model_id, rates.as_object().unwrap_or(&Map::new()), Some(scope))
                })
                .collect();
            if !list.is_empty() {
                entry.as_object_mut().unwrap().insert("scopes".into(), Value::Array(list));
            }
        }
        models.push(entry);
    }
    json_response(200, json!({"models": models}), &[])
}

async fn put_pricing(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(model_id): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let scope = q.get("provider").cloned();
    if let Some(scope) = &scope {
        let mut valid: BTreeSet<String> = state.router.provider_names().into_iter().collect();
        for p in wiwi_provider_types() {
            valid.insert(p);
        }
        if !valid.contains(scope) {
            return err(400, "invalid_request_error", format!("unknown provider scope '{scope}'"));
        }
    }
    let body = match json_body(&state, &headers, "/admin/pricing", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let Some(ipt) = body.get("input_per_1m").and_then(Value::as_f64) else {
        return err(400, "invalid_request_error", "'input_per_1m' and 'output_per_1m' are required numbers");
    };
    let Some(opt) = body.get("output_per_1m").and_then(Value::as_f64) else {
        return err(400, "invalid_request_error", "'input_per_1m' and 'output_per_1m' are required numbers");
    };
    let mut entry = Map::new();
    entry.insert("input_cost_per_token".into(), json!(round12(ipt / 1_000_000.0)));
    entry.insert("output_cost_per_token".into(), json!(round12(opt / 1_000_000.0)));
    if let Some(v) = body.get("cache_read_per_1m").and_then(Value::as_f64) {
        entry.insert("cache_read_input_cost_per_token".into(), json!(round12(v / 1_000_000.0)));
    }
    if let Some(v) = body.get("cache_creation_per_1m").and_then(Value::as_f64) {
        entry.insert("cache_creation_input_cost_per_token".into(), json!(round12(v / 1_000_000.0)));
    }
    if let Some(v) = body.get("max_input_tokens").and_then(Value::as_i64) {
        entry.insert("max_input_tokens".into(), json!(v));
    }
    if let Some(v) = body.get("max_output_tokens").and_then(Value::as_i64) {
        entry.insert("max_output_tokens".into(), json!(v));
    }
    if let Some(v) = body.get("mode").and_then(Value::as_str) {
        entry.insert("mode".into(), json!(v));
    }
    {
        let mut cost = state.cost.write();
        if let Some(scope) = &scope {
            // Scoped rate tables are stored beside the base row exactly as the
            // Python's `providers` sub-map.
            let mut all = cost.prices().clone();
            let mut target = all.remove(&model_id).unwrap_or_default();
            let mut scopes = target
                .remove("providers")
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            scopes.insert(scope.clone(), Value::Object(entry.clone()));
            target.insert("providers".into(), Value::Object(scopes));
            for (k, v) in entry.iter() {
                target.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let mut new_cost = wiwi_cost::CostEngine::new(Some(all));
            new_cost.register(
                &model_id,
                target.get("input_cost_per_token").and_then(Value::as_f64).unwrap_or(0.0),
                target.get("output_cost_per_token").and_then(Value::as_f64).unwrap_or(0.0),
            );
            *cost = new_cost;
        } else {
            cost.register(
                &model_id,
                ipt / 1_000_000.0,
                opt / 1_000_000.0,
            );
        }
    }
    if let Some(store) = store_of(&state).await {
        let _ = store.upsert_price(&model_id, &Value::Object(entry.clone())).await;
    }
    audit(
        &state,
        &actor.username,
        "pricing.update",
        &model_id,
        json!({"input_per_1m": ipt, "output_per_1m": opt, "provider": scope}),
    )
    .await;
    let mut result = entry_to_per_1m(&model_id, &entry, scope.as_deref());
    result
        .as_object_mut()
        .unwrap()
        .insert("retroactive".into(), json!({"applied": false, "keys": 0, "total_delta": 0.0}));
    json_response(200, result, &[])
}

fn wiwi_provider_types() -> Vec<String> {
    wiwi_config::PROVIDER_TYPES.iter().map(|s| s.to_string()).collect()
}

async fn delete_pricing(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(model_id): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let scope = q.get("provider").cloned();
    if let Some(scope) = scope {
        let existed = state
            .cost
            .read()
            .prices()
            .get(&model_id)
            .and_then(|p| p.get("providers"))
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key(&scope));
        if let Some(store) = store_of(&state).await {
            let _ = store.delete_price(&model_id).await;
        }
        audit(
            &state,
            &actor.username,
            "pricing.delete",
            &model_id,
            json!({"provider": scope}),
        )
        .await;
        return json_response(200, json!({"deleted": existed, "model_id": model_id, "provider": scope}), &[]);
    }
    let existed = state.cost.read().prices().contains_key(&model_id);
    if existed {
        let all = state.cost.read().prices().clone();
        let mut new_cost = wiwi_cost::CostEngine::new(Some(all));
        new_cost.remove(&model_id);
        *state.cost.write() = new_cost;
    }
    if let Some(store) = store_of(&state).await {
        let _ = store.delete_price(&model_id).await;
    }
    audit(&state, &actor.username, "pricing.delete", &model_id, Value::Null).await;
    json_response(200, json!({"deleted": existed, "model_id": model_id}), &[])
}

async fn get_alert_rules(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    json_response(200, json!({"rules": *state.alert_rules.read().await}), &[])
}

async fn put_alert_rules(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/alert-rules", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let Some(rules) = body.get("rules").and_then(Value::as_array) else {
        return err(400, "invalid_request_error", "'rules' must be a list");
    };
    *state.alert_rules.write().await = rules.clone();
    if let Some(store) = store_of(&state).await {
        let _ = store.set_setting("alert_rules", &Value::Array(rules.clone())).await;
    }
    audit(
        &state,
        &actor.username,
        "alert_rules.update",
        "*",
        json!({"count": rules.len()}),
    )
    .await;
    json_response(200, json!({"rules": rules}), &[])
}

// -- users -------------------------------------------------------------------

async fn list_users(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let Some(users) = state.users.read().await.clone() else {
        return err(500, "api_error", "user service not initialized");
    };
    match users.list_users().await {
        Ok(rows) => json_response(200, json!({"users": rows}), &[]),
        Err(e) => err(500, "api_error", e.to_string()),
    }
}

async fn patch_user(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(uid): Path<String>,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let Some(users) = state.users.read().await.clone() else {
        return err(500, "api_error", "user service not initialized");
    };
    let body = match json_body(&state, &headers, "/admin/users", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let role = body.get("role").and_then(Value::as_str);
    let disabled = body.get("disabled").and_then(Value::as_bool);
    if body.get("disabled").is_some() && disabled.is_none() {
        return err(400, "invalid_request_error", "disabled must be a boolean");
    }
    if role == Some("user") || disabled == Some(true) {
        let cur = users.get(&uid).await.ok().flatten();
        if cur.is_some_and(|c| c.role == "admin" && !c.disabled) {
            let count = users.count_admins().await.unwrap_or(0);
            if count <= 1 {
                return err(400, "invalid_request_error", "cannot demote or disable the last admin");
            }
        }
    }
    let updated = match users.patch(&uid, role, disabled).await {
        Ok(u) => u,
        Err(e) => return err(400, "invalid_request_error", e.to_string()),
    };
    let Some(updated) = updated else {
        return err(404, "not_found_error", "user not found");
    };
    let mut revoked = 0usize;
    if disabled == Some(true) {
        if let Some(auth) = state.auth.read().await.clone() {
            revoked = auth.expire_keys(Some(&uid), None, 0).await.unwrap_or(0);
        }
        state.pg_bearers.write().await.remove(&uid);
    }
    audit(
        &state,
        &actor.username,
        "user.update",
        &uid,
        json!({"role": role, "disabled": disabled, "revoked_keys": revoked}),
    )
    .await;
    let mut out = serde_json::to_value(&updated).unwrap_or_else(|_| json!({}));
    out.as_object_mut()
        .unwrap()
        .insert("revoked_keys".into(), json!(revoked));
    json_response(200, out, &[])
}

// -- backup ------------------------------------------------------------------

const SECTIONS: &[&str] = &[
    "providers", "keys", "deployments", "aliases", "settings", "prices", "users", "vkeys",
    "logs", "rollups", "audit", "responses",
];
const DEFAULT_SECTIONS: &[&str] = &[
    "providers", "keys", "deployments", "aliases", "settings", "prices", "users", "vkeys",
];

fn parse_sections(raw: Option<&String>, default: &[&str]) -> Result<Vec<String>, Response> {
    let Some(raw) = raw.filter(|r| !r.trim().is_empty()) else {
        return Ok(default.iter().map(|s| s.to_string()).collect());
    };
    let wanted: Vec<String> = raw.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    for s in &wanted {
        if !SECTIONS.contains(&s.as_str()) {
            return Err(err(
                400,
                "invalid_request_error",
                format!("unknown backup section(s): {s}; valid sections are {}", SECTIONS.join(", ")),
            ));
        }
    }
    Ok(SECTIONS
        .iter()
        .filter(|s| wanted.iter().any(|w| w == *s))
        .map(|s| s.to_string())
        .collect())
}

fn truthy(raw: Option<&String>) -> bool {
    raw.map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

async fn export_backup(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let sections = match parse_sections(q.get("sections"), DEFAULT_SECTIONS) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let include_secrets = truthy(q.get("include_secrets"));
    let mut doc = Map::new();
    doc.insert("version".into(), json!(1));
    doc.insert("sections".into(), json!(sections));
    let db = state.db().await;
    let (mono, wall) = now();
    if sections.iter().any(|s| s == "providers") {
        let mut providers = Vec::new();
        for name in state.router.provider_names() {
            if let Some(a) = state.router.provider(&name) {
                let mut v = provider_view(&a, mono, wall);
                if let Some(obj) = v.as_object_mut() {
                    obj.remove("healthy");
                    obj.remove("keys");
                }
                providers.push(v);
            }
        }
        doc.insert("providers".into(), Value::Array(providers));
    }
    if sections.iter().any(|s| s == "keys") {
        let mut keys = Vec::new();
        for name in state.router.provider_names() {
            if let Some(a) = state.router.provider(&name) {
                for k in a.keys() {
                    keys.push(json!({
                        "provider": name,
                        "label": k.label,
                        "secret": if include_secrets { k.secret.clone() } else { String::new() },
                        "weight": k.weight,
                        "enabled": k.enabled,
                    }));
                }
            }
        }
        doc.insert("keys".into(), Value::Array(keys));
    }
    if sections.iter().any(|s| s == "deployments") {
        let mut deps = Vec::new();
        for (gname, list) in state.router.groups_snapshot() {
            for d in list {
                deps.push(json!({
                    "group": gname,
                    "provider": d.provider.name,
                    "model_id": d.model_id,
                    "weight": d.weight,
                    "rpm": d.rpm,
                    "tpm": d.tpm,
                    "timeout": d.timeout,
                    "max_tokens": d.max_tokens,
                }));
            }
        }
        doc.insert("deployments".into(), Value::Array(deps));
    }
    if sections.iter().any(|s| s == "aliases") {
        let aliases: Map<String, Value> = state
            .router
            .settings
            .model_group_alias
            .iter()
            .map(|(k, v)| (k.clone(), alias_value_to_json(v)))
            .collect();
        doc.insert("aliases".into(), Value::Object(aliases));
    }
    if let Some(db) = &db {
        let store = ConfigStore::new(db.clone());
        if sections.iter().any(|s| s == "settings") {
            let mut settings = Map::new();
            if let Ok(rows) = db.fetch_all("SELECT key, value FROM settings", &[]).await {
                for r in rows {
                    let key = r.text(0).unwrap_or_default();
                    let value = r
                        .text(1)
                        .ok()
                        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                        .unwrap_or(Value::Null);
                    let secret = key.starts_with("cline_oauth:") || key.starts_with("hermes_oauth:");
                    settings.insert(
                        key,
                        if secret && !include_secrets { Value::Null } else { value },
                    );
                }
            }
            doc.insert("settings".into(), Value::Object(settings));
        }
        if sections.iter().any(|s| s == "prices") {
            let prices = store.load_prices().await.unwrap_or_default();
            let mut out = Map::new();
            for (id, entry) in prices {
                out.insert(id, entry);
            }
            doc.insert("prices".into(), Value::Object(out));
        }
        if sections.iter().any(|s| s == "users") {
            if let Ok(rows) = db
                .fetch_all(
                    "SELECT id, username, role, disabled, created_at, password_hash FROM users",
                    &[],
                )
                .await
            {
                let users: Vec<Value> = rows
                    .iter()
                    .map(|r| {
                        json!({
                            "id": r.text(0).unwrap_or_default(),
                            "username": r.text(1).unwrap_or_default(),
                            "role": r.text(2).unwrap_or_default(),
                            "disabled": r.int(3).unwrap_or(0) != 0,
                            "created_at": r.real(4).unwrap_or(0.0),
                            "password_hash": if include_secrets { r.text(5).unwrap_or_default() } else { String::new() },
                        })
                    })
                    .collect();
                doc.insert("users".into(), Value::Array(users));
            }
        }
        if sections.iter().any(|s| s == "vkeys") {
            if let Ok(rows) = db
                .fetch_all(
                    "SELECT id, key_hash, key_alias, models, max_budget, spend_to_date, rpm, tpm, \
                     expires_at, disabled, owner_id, priority FROM vkeys",
                    &[],
                )
                .await
            {
                let vkeys: Vec<Value> = rows
                    .iter()
                    .map(|r| {
                        json!({
                            "id": r.text(0).unwrap_or_default(),
                            "key_hash": r.text(1).unwrap_or_default(),
                            "alias": r.text(2).unwrap_or_default(),
                            "models": serde_json::from_str::<Value>(&r.text(3).unwrap_or_else(|_| "[]".into())).unwrap_or(json!([])),
                            "max_budget": r.opt_real(4).unwrap_or(None),
                            "spend_to_date": r.real(5).unwrap_or(0.0),
                            "rpm": r.opt_int(6).unwrap_or(None),
                            "tpm": r.opt_int(7).unwrap_or(None),
                            "expires_at": r.opt_real(8).unwrap_or(None),
                            "disabled": r.int(9).unwrap_or(0) != 0,
                            "owner_id": r.opt_text(10).unwrap_or(None),
                            "priority": r.opt_text(11).unwrap_or(None),
                        })
                    })
                    .collect();
                doc.insert("vkeys".into(), Value::Array(vkeys));
            }
        }
        if sections.iter().any(|s| s == "logs") {
            if let Some(sink) = state.logs.db_sink() {
                if let Ok(rows) = sink.read_requests(1_000_000, None, 0, 0).await {
                    doc.insert(
                        "logs".into(),
                        Value::Array(rows.into_iter().map(Value::Object).collect()),
                    );
                }
            }
        }
        if sections.iter().any(|s| s == "audit") {
            if let Some(sink) = state.logs.db_sink() {
                let rows = sink.read_audit(1_000_000).await.unwrap_or_default();
                doc.insert(
                    "audit".into(),
                    Value::Array(rows.into_iter().map(Value::Object).collect()),
                );
            }
        }
    }
    let counts: Map<String, Value> = doc
        .iter()
        .filter(|(k, _)| k.as_str() != "version" && k.as_str() != "sections")
        .map(|(k, v)| {
            let n = match v {
                Value::Array(a) => a.len(),
                Value::Object(m) => m.len(),
                _ => 0,
            };
            (k.clone(), json!(n))
        })
        .collect();
    doc.insert("counts".into(), Value::Object(counts.clone()));
    audit(&state, &actor.username, "backup.export", &sections.join(","), Value::Object(counts)).await;
    json_response(200, Value::Object(doc), &[("Cache-Control", "no-store".to_string())])
}

/// A validated import plan: the parsed sections plus their row counts.
struct Plan {
    sections: Vec<String>,
    doc: Map<String, Value>,
    counts: Map<String, Value>,
}

fn validate_backup(doc: &Map<String, Value>, sections: Vec<String>) -> Result<Plan, Response> {
    let mut counts = Map::new();
    for s in &sections {
        let n = match doc.get(s) {
            Some(Value::Array(a)) => a.len() as i64,
            Some(Value::Object(m)) => m.len() as i64,
            Some(Value::Null) | None => 0,
            _ => return Err(err(400, "invalid_request_error", format!("section '{s}' has the wrong type"))),
        };
        counts.insert(s.clone(), json!(n));
    }
    Ok(Plan { sections, doc: doc.clone(), counts })
}

async fn import_backup(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/backup/import", body, Some(200.0)).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    // No `?sections` means "merge what the document carries".
    let sections = match parse_sections(
        q.get("sections"),
        &SECTIONS.iter().filter(|s| body.contains_key(**s)).copied().collect::<Vec<_>>(),
    ) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let plan = match validate_backup(&body, sections) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if truthy(q.get("dry_run")) {
        return json_response(
            200,
            json!({"dry_run": true, "sections": plan.sections, "counts": plan.counts}),
            &[],
        );
    }
    let mut result = Map::new();
    if plan.sections.iter().any(|s| s == "providers") {
        if let Some(list) = body.get("providers").and_then(Value::as_array) {
            let mut n = 0;
            for p in list {
                let name = p.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
                let ptype = p.get("provider_type").and_then(Value::as_str).unwrap_or("").to_string();
                if name.is_empty() || fresh_adapter(&ptype).is_none() {
                    continue;
                }
                if state.router.provider(&name).is_some() {
                    continue; // merge-only: existing accounts are left alone
                }
                let base_url = p
                    .get("base_url")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| wiwi_router::default_base_url(&ptype));
                let acct = Arc::new(ProviderAccount::new(
                    &name,
                    &ptype,
                    &base_url,
                    state.router.settings.timeout,
                    Default::default(),
                    p.get("round_robin").and_then(Value::as_bool).unwrap_or(true),
                    p.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                    Vec::new(),
                    p.get("alias_id").and_then(Value::as_str).map(str::to_string),
                ));
                state.router.upsert_provider(acct);
                n += 1;
            }
            result.insert("providers".into(), json!(n));
        }
    }
    if plan.sections.iter().any(|s| s == "keys") {
        if let Some(list) = body.get("keys").and_then(Value::as_array) {
            let mut n = 0;
            for k in list {
                let pname = k.get("provider").and_then(Value::as_str).unwrap_or("");
                let label = k.get("label").and_then(Value::as_str).unwrap_or("");
                let secret = k.get("secret").and_then(Value::as_str).unwrap_or("");
                let Some(acct) = state.router.provider(pname) else { continue };
                if label.is_empty() || acct.get_key(label).is_some() {
                    continue;
                }
                let mut keys = acct.keys();
                keys.push(ProviderKey::new(
                    label,
                    secret,
                    k.get("weight").and_then(Value::as_i64).unwrap_or(1),
                    k.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                ));
                acct.set_keys(keys);
                n += 1;
            }
            result.insert("keys".into(), json!(n));
        }
    }
    if plan.sections.iter().any(|s| s == "deployments") {
        if let Some(list) = body.get("deployments").and_then(Value::as_array) {
            let mut n = 0;
            for d in list {
                let gname = d.get("group").and_then(Value::as_str).unwrap_or("").to_string();
                let pname = d.get("provider").and_then(Value::as_str).unwrap_or("").to_string();
                let model = d.get("model_id").and_then(Value::as_str).unwrap_or("").to_string();
                if gname.is_empty() || pname.is_empty() || model.is_empty() {
                    continue;
                }
                let Some(acct) = state.router.provider(&pname) else { continue };
                if state.router.group(&gname).iter().any(|x| x.provider.name == pname && x.model_id == model) {
                    continue;
                }
                let dep = Deployment::new(
                    &gname,
                    acct,
                    &model,
                    d.get("weight").and_then(Value::as_i64).unwrap_or(1),
                    d.get("rpm").and_then(Value::as_i64),
                    d.get("tpm").and_then(Value::as_i64),
                    d.get("timeout").and_then(Value::as_f64),
                    d.get("max_tokens").and_then(Value::as_i64),
                    Default::default(),
                    Map::new(),
                    true,
                    None,
                    false,
                    None,
                );
                state.router.add_deployment(Arc::new(dep));
                n += 1;
            }
            state.router.rebuild_cross_provider_pools();
            result.insert("deployments".into(), json!(n));
        }
    }
    if plan.sections.iter().any(|s| s == "settings") {
        if let Some(settings) = body.get("settings").and_then(Value::as_object) {
            if let Some(store) = store_of(&state).await {
                let mut n = 0;
                for (k, v) in settings {
                    if v.is_null() {
                        continue;
                    }
                    if store.set_setting(k, v).await.is_ok() {
                        n += 1;
                    }
                }
                result.insert("settings".into(), json!(n));
            }
        }
    }
    if plan.sections.iter().any(|s| s == "prices") {
        if let Some(prices) = body.get("prices").and_then(Value::as_object) {
            if let Some(store) = store_of(&state).await {
                let mut n = 0;
                for (model, entry) in prices {
                    if store.upsert_price(model, entry).await.is_ok() {
                        n += 1;
                    }
                }
                result.insert("prices".into(), json!(n));
            }
        }
    }
    result.insert("sections".into(), json!(plan.sections));
    audit(&state, &actor.username, "backup.import", "", Value::Object(result.clone())).await;
    json_response(200, Value::Object(result), &[])
}

// -- cline settings ----------------------------------------------------------

#[derive(Default, Clone)]
pub struct ClineModelsCache {
    models: Vec<Value>,
    ts: f64,
}

async fn cline_models(State(state): State<SharedState>, headers: HeaderMap, Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let want_refresh = truthy(q.get("refresh"));
    if !want_refresh {
        if let Some(c) = state.cline_models_cache.read().await.clone() {
            if wiwi_recovery::wall_clock() - c.ts < 300.0 {
                return json_response(200, json!({"models": c.models}), &[]);
            }
        }
    }
    let mut chosen = None;
    for name in state.router.provider_names() {
        let Some(acct) = state.router.provider(&name) else { continue };
        if acct.provider_type != "cline" {
            continue;
        }
        if let Some(key) = acct.keys().into_iter().find(|k| k.available()) {
            chosen = Some((acct, key));
            break;
        }
    }
    let Some((acct, key)) = chosen else {
        return err(409, "invalid_request_error", "no available Cline key — connect a Cline account first");
    };
    let Some(adapter) = fresh_adapter("cline") else {
        return err(500, "api_error", "cline adapter unavailable");
    };
    let url = format!("{}/models", acct.base_url.trim_end_matches('/'));
    let mut rb = reqwest::Client::new().get(&url);
    for (k, v) in adapter.headers(&ProviderKeyRef::new(&key.label, &key.secret)) {
        rb = rb.header(k, v);
    }
    match rb.send().await {
        Ok(r) if r.status().is_success() => {
            let body: Value = r.json().await.unwrap_or(Value::Null);
            let models: Vec<Value> = body
                .get("data")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.get("id").and_then(Value::as_str))
                        .map(|id| json!({"id": id}))
                        .collect()
                })
                .unwrap_or_default();
            *state.cline_models_cache.write().await = Some(ClineModelsCache {
                models: models.clone(),
                ts: wiwi_recovery::wall_clock(),
            });
            json_response(200, json!({"models": models}), &[])
        }
        Ok(r) => {
            let status = r.status().as_u16();
            let text = r.text().await.unwrap_or_default();
            let etype = if status == 429 {
                "rate_limit_error"
            } else if status == 401 || status == 403 {
                "authentication_error"
            } else {
                "api_error"
            };
            err(
                if status < 500 { status } else { 502 },
                etype,
                format!("Cline returned HTTP {status}: {}", &text[..text.len().min(300)]),
            )
        }
        Err(e) => err(502, "api_connection_error", format!("could not reach Cline: {e}")),
    }
}

async fn cline_default_models(state: &SharedState) -> Vec<String> {
    match state.config_store().await {
        Some(store) => match store.get_setting("cline_settings:default_models").await {
            Ok(Some(Value::Array(a))) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            _ => Vec::new(),
        },
        None => Vec::new(),
    }
}

async fn get_cline_settings(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    json_response(200, json!({"default_models": cline_default_models(&state).await}), &[])
}

async fn put_cline_settings(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/cline/settings", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let Some(raw) = body.get("default_models").and_then(Value::as_array) else {
        return err(400, "invalid_request_error", "default_models must be a list");
    };
    let mut cleaned: Vec<String> = Vec::new();
    for x in raw {
        let Some(s) = x.as_str() else {
            return err(400, "invalid_request_error", "default_models entries must be strings");
        };
        let mid = s.trim();
        if !mid.is_empty() && !cleaned.iter().any(|c| c == mid) {
            cleaned.push(mid.to_string());
        }
    }
    if cleaned.len() > 32 {
        return err(400, "invalid_request_error", "default_models is capped at 32 entries");
    }
    if let Some(store) = state.config_store().await {
        let _ = store.set_setting("cline_settings:default_models", &json!(cleaned)).await;
    }
    let applied = apply_cline_defaults(&state, &cleaned).await;
    audit(
        &state,
        &actor.username,
        "cline_settings.apply",
        "default_models",
        json!({"applied": applied, "models": cleaned}),
    )
    .await;
    json_response(200, json!({"default_models": cleaned, "applied": applied, "skipped": 0}), &[])
}

async fn apply_cline_defaults(state: &SharedState, models: &[String]) -> usize {
    let mut applied = 0;
    for mid in models {
        let group = format!("cline:{mid}");
        let mut cline_acct = None;
        for name in state.router.provider_names() {
            if let Some(a) = state.router.provider(&name) {
                if a.provider_type == "cline" {
                    cline_acct = Some(a);
                    break;
                }
            }
        }
        let Some(acct) = cline_acct else { break };
        if state
            .router
            .group(&group)
            .iter()
            .any(|d| d.provider.name == acct.name && d.model_id == *mid)
        {
            continue;
        }
        let dep = Deployment::new(
            &group,
            acct,
            mid,
            1,
            None,
            None,
            None,
            None,
            Default::default(),
            Map::new(),
            true,
            None,
            false,
            None,
        );
        state.router.add_deployment(Arc::new(dep));
        applied += 1;
    }
    if applied > 0 {
        state.router.rebuild_cross_provider_pools();
    }
    applied
}

async fn delete_cline_default(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(model_id): Path<String>,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let mid = model_id.trim().to_string();
    if mid.is_empty() {
        return err(400, "invalid_request_error", "model_id is required");
    }
    if let Some(store) = state.config_store().await {
        let current = cline_default_models(&state).await;
        let remaining: Vec<&String> = current.iter().filter(|x| x.trim() != mid).collect();
        let _ = store
            .set_setting("cline_settings:default_models", &json!(remaining))
            .await;
    }
    let group = format!("cline:{mid}");
    let mut removed = 0;
    let cline_ids: Vec<u64> = state
        .router
        .group(&group)
        .iter()
        .filter(|d| d.provider.provider_type == "cline")
        .map(|d| d.id)
        .collect();
    if !cline_ids.is_empty() {
        removed = cline_ids.len();
        state.router.remove_deployments(&group, |d| cline_ids.contains(&d.id));
        if let Some(store) = state.config_store().await {
            for (i, d) in state.router.group(&group).iter().enumerate() {
                let _ = store
                    .delete_deployment(&group, &d.provider.name, &format!("{}-{i}", d.model_id))
                    .await;
            }
        }
        state.router.rebuild_cross_provider_pools();
    }
    audit(
        &state,
        &actor.username,
        "cline_settings.default_models.delete",
        &mid,
        json!({"removed_deployments": removed}),
    )
    .await;
    json_response(200, json!({"deleted": mid, "removed_deployments": removed}), &[])
}
