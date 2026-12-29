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

use wiwi_auth::mask_key;
use wiwi_config::models::alias_value_to_json;
use wiwi_context::Surface;
use wiwi_providers::base::ProviderKeyRef;
use wiwi_providers::registry::fresh_adapter;
use wiwi_router::{Deployment, ProviderAccount, ProviderKey};

use crate::app::{json_body, json_response, require_admin, require_user, SharedState};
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
    wiwi_cost::py_round(v, 1)
}
fn round3(v: f64) -> f64 {
    wiwi_cost::py_round(v, 3)
}
fn round6(v: f64) -> f64 {
    wiwi_cost::py_round(v, 6)
}
fn round12(v: f64) -> f64 {
    wiwi_cost::py_round(v, 12)
}

pub fn router() -> Router<SharedState> {
    Router::new()
        // -- providers -------------------------------------------------------
        .route("/admin/provider-catalog", get(provider_catalog))
        .route("/admin/providers", get(list_providers).post(add_provider))
        .route("/admin/providers/export", get(export_providers))
        .route("/admin/providers/import", post(import_providers))
        .route(
            "/admin/providers/{name}",
            delete(delete_provider).patch(patch_provider),
        )
        .route("/admin/providers/{name}/models", get(provider_models))
        .route("/admin/providers/{name}/keys", post(add_provider_key))
        .route(
            "/admin/providers/{name}/keys/{label}",
            delete(delete_provider_key).patch(patch_provider_key),
        )
        .route(
            "/admin/providers/{name}/keys/{label}/secret",
            get(reveal_provider_key),
        )
        .route(
            "/admin/providers/{name}/keys/{label}/test",
            post(test_provider_key),
        )
        // -- virtual keys ----------------------------------------------------
        .route("/admin/keys", get(list_keys))
        .route("/admin/keys/generate", post(generate_key))
        .route("/admin/keys/{key_id}", delete(delete_key).patch(patch_key))
        .route("/admin/keys/{key_id}/disable", post(disable_key))
        // -- models / deployments / aliases ----------------------------------
        .route("/admin/models", get(admin_models))
        .route(
            "/admin/model-groups/{*rest}",
            patch(patch_model_group_path)
                .post(add_deployment_path)
                .delete(delete_deployment_path),
        )
        .route("/admin/aliases", post(update_aliases))
        // -- logs ------------------------------------------------------------
        .route("/admin/logs/requests", get(request_logs))
        .route(
            "/admin/logs/requests/{request_id}/metrics",
            get(request_metrics),
        )
        .route("/admin/stream", get(admin_stream))
        .route("/admin/logs/proxy", get(proxy_logs))
        .route("/admin/logs/audit", get(audit_logs))
        // -- stats -----------------------------------------------------------
        .route("/admin/stats/overview", get(stats_overview))
        .route("/admin/stats/timeseries", get(stats_timeseries))
        .route("/admin/stats/keys-usage", get(stats_keys_usage))
        // -- response cache (admin_cache.py) ---------------------------------
        .route("/admin/cache/stats", get(cache_stats))
        .route("/admin/cache/invalidate", post(cache_invalidate))
        // -- pricing ---------------------------------------------------------
        .route("/admin/pricing", get(list_pricing))
        .route(
            "/admin/pricing/{*model_id}",
            put(put_pricing).delete(delete_pricing),
        )
        .route(
            "/admin/alert-rules",
            get(get_alert_rules).put(put_alert_rules),
        )
        // -- users -----------------------------------------------------------
        .route("/admin/users", get(list_users))
        .route("/admin/users/{uid}", patch(patch_user))
        // -- backup ----------------------------------------------------------
        .route("/admin/backup", get(export_backup))
        .route("/admin/backup/import", post(import_backup))
        // -- cline settings --------------------------------------------------
        .route("/admin/cline/models", get(cline_models))
        .route(
            "/admin/cline/settings",
            get(get_cline_settings).put(put_cline_settings),
        )
        .route(
            "/admin/cline/settings/default-models/{*model_id}",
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
            delete(crate::routers::oauth::cline_disconnect),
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
            delete(crate::routers::oauth::hermes_disconnect),
        )
        .method_not_allowed_fallback(admin_method_not_allowed)
}

async fn admin_method_not_allowed() -> Response {
    method_not_allowed_json()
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
        "alias_id": acct.alias_id.lock().clone(),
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
    crate::observability::audit_admin(state, actor, action, target, diff, Map::new()).await;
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
fn py_str_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(b) => (if *b { "True" } else { "False" }).to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// Python `str(v or "")` — falsy values become `""`, truthy ones `str()`.
fn py_truthy_str(v: Option<&Value>) -> String {
    match v {
        None => String::new(),
        Some(v) if is_py_falsy(v) => String::new(),
        Some(v) => py_str_of(v),
    }
}

/// Python `repr(str)` for the common cases (`'abc'`, or `"a'b"` when the
/// string carries single but not double quotes).
fn py_str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `sorted(lanes) or 'none'` rendered like Python's list of `repr` strings.
fn py_sorted_lanes_repr(mut names: Vec<String>) -> String {
    if names.is_empty() {
        return "'none'".to_string();
    }
    names.sort();
    let items: Vec<String> = names.iter().map(|s| py_str_repr(s)).collect();
    format!("[{}]", items.join(", "))
}

fn map_auth_err(e: wiwi_auth::AuthError) -> Response {
    match e {
        wiwi_auth::AuthError::Invalid(msg) => err(400, "invalid_request_error", msg),
        other => err(500, "api_error", other.to_string()),
    }
}

fn map_db_err(e: impl std::fmt::Display) -> Response {
    err(500, "api_error", e.to_string())
}

fn eh_to_map(h: &std::collections::HashMap<String, String>) -> Map<String, Value> {
    h.iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect()
}

fn eh_to_hm(m: &Map<String, Value>) -> std::collections::HashMap<String, String> {
    m.iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect()
}

/// Resolve Python `_interpolate` for a scalar credential/URL field.
enum Interp {
    Str(String),
    Null,
    NonStr,
}

fn interp_field(v: Option<&Value>) -> Interp {
    match v {
        None | Some(Value::Null) => Interp::Null,
        Some(Value::String(s)) => {
            if let Some(var) = s.strip_prefix("os.environ/") {
                Interp::Str(std::env::var(var).unwrap_or_default())
            } else {
                Interp::Str(s.clone())
            }
        }
        Some(_) => Interp::NonStr,
    }
}

/// Pydantic lax `int` parsing of a query string value (accepts surrounding
/// whitespace, `_` separators between digits, integral `.0` decimals and
/// saturating integers beyond i64).
fn parse_py_int_str(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let unsigned = t.strip_prefix(['+', '-']).unwrap_or(t);
    if unsigned.is_empty() {
        return None;
    }
    let b = unsigned.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        if c == b'_'
            && (i == 0
                || i + 1 == b.len()
                || !b[i - 1].is_ascii_digit()
                || !b[i + 1].is_ascii_digit())
        {
            return None;
        }
    }
    let clean: String = t.chars().filter(|c| *c != '_').collect();
    if let Ok(v) = clean.parse::<i64>() {
        return Some(v);
    }
    let core = clean.strip_prefix(['+', '-']).unwrap_or(&clean);
    if !core.is_empty() && core.bytes().all(|c| c.is_ascii_digit()) {
        return Some(if clean.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        });
    }
    if core.contains('.') && !core.contains(['e', 'E']) {
        if let Ok(f) = clean.parse::<f64>() {
            if f.is_finite() && f.fract() == 0.0 {
                if f >= 9_223_372_036_854_775_808.0 {
                    return Some(i64::MAX);
                }
                if f <= -9_223_372_036_854_775_808.0 {
                    return Some(i64::MIN);
                }
                return Some(f as i64);
            }
        }
    }
    None
}

/// FastAPI `int = default` query parameter parsing with wiwi's 400 body.
#[allow(clippy::result_large_err)]
fn query_i64(
    q: &std::collections::HashMap<String, String>,
    key: &str,
    default: i64,
) -> Result<i64, Response> {
    match q.get(key) {
        None => Ok(default),
        Some(s) => parse_py_int_str(s).ok_or_else(|| {
            err(
                400,
                "invalid_request_error",
                format!(
                    "{key}: Input should be a valid integer, unable to parse string as an integer"
                ),
            )
        }),
    }
}

/// FastAPI `bool = default` query parameter parsing (pydantic's exact string set).
#[allow(clippy::result_large_err)]
fn query_bool(
    q: &std::collections::HashMap<String, String>,
    key: &str,
    default: bool,
) -> Result<bool, Response> {
    match q.get(key) {
        None => Ok(default),
        Some(s) => match s.to_ascii_lowercase().as_str() {
            "1" | "true" | "t" | "yes" | "y" | "on" => Ok(true),
            "0" | "false" | "f" | "no" | "n" | "off" => Ok(false),
            _ => Err(err(
                400,
                "invalid_request_error",
                format!("{key}: Input should be a valid boolean, unable to interpret input"),
            )),
        },
    }
}

fn reqwest_exc_name(e: &reqwest::Error) -> &'static str {
    if e.is_connect() {
        "ConnectError"
    } else if e.is_timeout() {
        "ReadTimeout"
    } else {
        "RequestError"
    }
}

fn text_300(s: &str) -> String {
    s.chars().take(300).collect()
}

fn probe_client(total_secs: u64) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(total_secs))
        .connect_timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap_or_default()
}

/// Port of `app.py::_redact_url_secret` — masks credential query params.
fn redact_url_secret(raw: &str) -> String {
    let Some(qpos) = raw.find('?') else {
        return raw.to_string();
    };
    let before_q = &raw[..qpos];
    let after_q = &raw[qpos + 1..];
    let (query, frag) = match after_q.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (after_q, None),
    };
    if query.is_empty() {
        return raw.to_string();
    }
    const SECRET_KEYS: &[&str] = &["key", "api_key", "apikey", "access_token", "token", "auth"];
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if SECRET_KEYS.contains(&k.to_ascii_lowercase().as_str()) {
            ser.append_pair(&k, "***");
        } else {
            ser.append_pair(&k, &v);
        }
    }
    let mut out = format!("{before_q}?{}", ser.finish());
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    out
}

fn provider_models_url(provider_type: &str, base_url: &str) -> String {
    let base = if base_url.is_empty() {
        wiwi_router::default_base_url(provider_type)
    } else {
        base_url.to_string()
    };
    format!("{}/models", base.trim_end_matches('/'))
}

/// Port of `app.py::_parse_models_response` — malformed JSON or an unexpected
/// shape yields an empty list (never an error).
fn parse_models_response(provider_type: &str, body: &[u8]) -> Vec<String> {
    let Ok(data) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    let Some(obj) = data.as_object() else {
        return Vec::new();
    };
    if provider_type == "gemini" {
        let Some(models) = obj.get("models").and_then(Value::as_array) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for m in models {
            let Some(name) = m.get("name").and_then(Value::as_str) else {
                continue;
            };
            let mid = name.rsplit('/').next().unwrap_or("");
            if !mid.is_empty() {
                out.push(mid.to_string());
            }
        }
        return out;
    }
    let Some(entries) = obj.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|m| m.as_object().and_then(|o| o.get("id")))
        .map(py_str_of)
        .collect()
}

// -- providers ---------------------------------------------------------------

async fn provider_catalog(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let configured: BTreeSet<String> = state
        .router
        .providers_snapshot()
        .iter()
        .map(|p| p.provider_type.clone())
        .collect();
    let out: Vec<Value> = wiwi_router::builtin_provider_types()
        .into_iter()
        .map(|mut p| {
            if let Some(m) = p.as_object_mut() {
                m.insert("builtin".to_string(), Value::Bool(true));
                let pt = m
                    .get("provider_type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                m.insert(
                    "configured".to_string(),
                    Value::Bool(configured.contains(&pt)),
                );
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
    json_response(
        200,
        json!({"providers": out, "alias_to_provider": aliases}),
        &[],
    )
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
        return err(
            404,
            "not_found_error",
            format!("unknown key '{label}' on provider '{name}'"),
        );
    };
    audit_extra(
        &state,
        &actor.username,
        "provider_key.reveal",
        &format!("{name}/{label}"),
        json!({}),
        extra_map(json!({"provider": name, "label": label})),
    )
    .await;
    json_response(200, json!({"label": label, "secret": key.secret}), &[])
}

async fn test_provider_key(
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
    let Some(key) = acct.get_key(&label) else {
        return err(
            404,
            "not_found_error",
            format!("unknown key '{label}' on provider '{name}'"),
        );
    };
    if key.secret.trim().is_empty() {
        return err(
            409,
            "invalid_request_error",
            format!("key '{label}' has no secret"),
        );
    }
    let body = match json_body(&state, &headers, "/admin/providers", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if model.is_empty() {
        return err(400, "invalid_request_error", "'model' is required");
    }
    let Some(mut adapter) = fresh_adapter(&acct.provider_type) else {
        return err(
            400,
            "invalid_request_error",
            "could not build test request: ValueError",
        );
    };
    let stream = adapter.force_stream();
    let kref = ProviderKeyRef::new(&key.label, &key.secret);
    let mut params = Map::new();
    params.insert("max_tokens".into(), json!(wiwi_recovery::PROBE_MAX_TOKENS));
    params.insert("extra_body".into(), json!({}));
    params.insert("drop_params".into(), json!(true));
    params.insert("provider_type".into(), json!(acct.provider_type));
    let payload = adapter.encode_request(
        &wiwi_recovery::probe_request(stream, &model),
        &model,
        &params,
    );
    let url = wiwi_providers::base::build_request_url(
        adapter.as_ref(),
        &acct.base_url,
        &model,
        &acct.provider_type,
        stream,
        &kref,
    );
    let mut hmap = reqwest::header::HeaderMap::new();
    for (k, v) in adapter
        .headers(&kref)
        .into_iter()
        .chain(acct.extra_headers.clone())
    {
        if let (Ok(hk), Ok(hv)) = (
            reqwest::header::HeaderName::from_bytes(k.as_bytes()),
            reqwest::header::HeaderValue::from_str(&v),
        ) {
            hmap.insert(hk, hv);
        }
    }
    let client = probe_client(30);
    let started = std::time::Instant::now();
    let resp = client
        .post(&url)
        .headers(hmap)
        .json(&Value::Object(payload))
        .send()
        .await;
    let allow_unframed = matches!(acct.provider_type.as_str(), "cline" | "opencode");
    let (verdict, status_val, detail): (&str, Value, String) = match resp {
        Ok(r) => {
            let status = r.status().as_u16();
            let bytes = r.bytes().await.unwrap_or_default();
            let v = wiwi_recovery::probe_verdict(Some(status), Some(&bytes), allow_unframed);
            use wiwi_recovery::ProbeVerdict as V;
            let verdict = match v {
                V::Healthy => "healthy",
                V::AliveThrottled => "alive_throttled",
                V::CredsValidModelBad => "creds_valid_model_bad",
                V::CredsRejected => "creds_rejected",
                V::Unreachable => "unreachable",
            };
            let detail = if v == V::Healthy {
                String::new()
            } else if status != 200 {
                text_300(&String::from_utf8_lossy(&bytes))
            } else {
                "error envelope in 200 body".to_string()
            };
            (verdict, json!(status), detail)
        }
        Err(e) => ("unreachable", Value::Null, reqwest_exc_name(&e).to_string()),
    };
    let latency_ms = wiwi_cost::py_round(started.elapsed().as_secs_f64() * 1000.0, 0) as i64;
    audit_extra(
        &state,
        &actor.username,
        "provider_key.test",
        &format!("{name}/{label}"),
        json!({"model": model, "verdict": verdict}),
        extra_map(json!({"model": model, "verdict": verdict, "status": status_val, "latency_ms": latency_ms})),
    )
    .await;
    json_response(
        200,
        json!({
            "ok": verdict == "healthy",
            "verdict": verdict,
            "status": status_val,
            "latency_ms": latency_ms,
            "model": model,
            "detail": detail,
        }),
        &[],
    )
}

async fn patch_provider_key(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path((name, label)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    use crate::validation::integer;

    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let Some(acct) = state.router.provider(&name) else {
        return err(404, "not_found_error", format!("unknown provider '{name}'"));
    };
    if acct.get_key(&label).is_none() {
        return err(
            404,
            "not_found_error",
            format!("unknown key '{label}' on provider '{name}'"),
        );
    }
    let body = match json_body(&state, &headers, "/admin/providers", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if body.contains_key("reset_status") && body.get("reset_status").is_none_or(|v| !v.is_boolean())
    {
        return err(
            400,
            "invalid_request_error",
            "reset_status must be a boolean",
        );
    }
    let new_enabled = if body.contains_key("enabled") {
        match body.get("enabled").and_then(Value::as_bool) {
            Some(b) => Some(b),
            None => return err(400, "invalid_request_error", "enabled must be a boolean"),
        }
    } else {
        None
    };
    let new_weight = if body.contains_key("weight") {
        match body.get("weight") {
            Some(v) => match integer(v, "weight", None, None, true) {
                Ok(w) => Some(w.max(1)),
                Err(msg) => return err(400, "invalid_request_error", msg),
            },
            None => None,
        }
    } else {
        None
    };
    let new_secret = if body.contains_key("secret") {
        match interp_field(body.get("secret")) {
            Interp::Str(s) if !s.trim().is_empty() => Some(s),
            _ => {
                return err(
                    400,
                    "invalid_request_error",
                    "secret must be a non-empty string",
                )
            }
        }
    } else {
        None
    };
    let reset_requested = body.get("reset_status").and_then(Value::as_bool) == Some(true);
    let mut diff = Map::new();
    acct.update_key(&label, |k| {
        if let Some(v) = new_enabled {
            k.enabled = v;
            diff.insert("enabled".into(), json!(v));
        }
        if let Some(w) = new_weight {
            k.weight = w;
            diff.insert("weight".into(), json!(w));
        }
        if let Some(s) = &new_secret {
            k.secret = s.clone();
            diff.insert("secret_updated".into(), json!(true));
            k.recover(true);
            diff.insert("reset_status".into(), json!(true));
        }
        if reset_requested {
            k.recover(true);
            diff.insert("reset_status".into(), json!(true));
        }
    });
    let updated_key = acct.get_key(&label);
    if let Some(store) = store_of(&state).await {
        let weight = diff.get("weight").and_then(Value::as_i64);
        let enabled = diff.get("enabled").and_then(Value::as_bool);
        let secret = updated_key.as_ref().map(|k| k.secret.as_str());
        if let Err(e) = store
            .update_key(&name, &label, secret, weight, enabled)
            .await
        {
            return map_db_err(e);
        }
    }
    let changed = diff.len();
    audit_extra(
        &state,
        &actor.username,
        "provider_key.update",
        &format!("{name}/{label}"),
        Value::Object(diff),
        extra_map(json!({"provider": name, "label": label, "changed": changed})),
    )
    .await;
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
    let label = py_truthy_str(body.get("label")).trim().to_string();
    let secret = match interp_field(body.get("key")) {
        Interp::Str(s) => s,
        Interp::Null => String::new(),
        Interp::NonStr => return err(400, "invalid_request_error", "key must be a string"),
    };
    if label.is_empty() || secret.is_empty() {
        return err(400, "invalid_request_error", "label and key are required");
    }
    if acct.get_key(&label).is_some() {
        return err(
            409,
            "invalid_request_error",
            format!("key label '{label}' already exists"),
        );
    }
    let Ok(weight) = py_weight_int(body.get("weight")) else {
        return err(400, "invalid_request_error", "weight must be an integer");
    };
    if let Some(store) = store_of(&state).await {
        if let Err(e) = store.add_key(&name, &label, &secret, weight, true).await {
            return map_db_err(e);
        }
    }
    let mut keys = acct.keys();
    keys.push(ProviderKey::new(&label, &secret, weight, true));
    acct.set_keys(keys);
    audit_extra(
        &state,
        &actor.username,
        "provider_key.create",
        &format!("{name}/{label}"),
        json!({"weight": weight}),
        extra_map(json!({"provider": name, "label": label, "weight": weight})),
    )
    .await;
    let (mono, wall) = now();
    match acct.get_key(&label) {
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
        return err(
            404,
            "not_found_error",
            format!("unknown key '{label}' on provider '{name}'"),
        );
    }
    if let Some(store) = store_of(&state).await {
        if let Err(e) = store.delete_key(&name, &label).await {
            return map_db_err(e);
        }
    }
    let keys: Vec<ProviderKey> = acct
        .keys()
        .into_iter()
        .filter(|k| k.label != label)
        .collect();
    acct.set_keys(keys);
    if acct.provider_type == "cline" {
        if let Some(worker) = state.cline_refresh.read().await.clone() {
            worker.forget(&name).await;
        }
    }
    audit_extra(
        &state,
        &actor.username,
        "provider_key.delete",
        &format!("{name}/{label}"),
        Value::Null,
        extra_map(json!({"provider": name, "label": label})),
    )
    .await;
    json_response(200, json!({"deleted": true, "label": label}), &[])
}

async fn add_provider(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/providers", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let name = py_truthy_str(body.get("name")).trim().to_string();
    let ptype = py_truthy_str(body.get("provider_type"));
    let ptype = if ptype.is_empty() {
        "openai-compatible".to_string()
    } else {
        ptype
    };
    let raw_url = match interp_field(body.get("base_url")) {
        Interp::Str(s) => Some(s),
        Interp::Null => None,
        Interp::NonStr => return err(400, "invalid_request_error", "'base_url' must be a string"),
    };
    let base_url = raw_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| wiwi_router::default_base_url(&ptype));
    let label = py_truthy_str(body.get("label"));
    let label = if label.is_empty() {
        "default".to_string()
    } else {
        label
    };
    let secret = match interp_field(body.get("key")) {
        Interp::Str(s) => s,
        Interp::Null => String::new(),
        Interp::NonStr => return err(400, "invalid_request_error", "key must be a string"),
    };
    let alias_id: Option<String> = match body.get("alias_id") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = py_str_of(v).trim().to_string();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        }
    };
    if let Some(a) = &alias_id {
        if a.chars().any(char::is_whitespace) {
            return err(
                400,
                "invalid_request_error",
                "alias_id must not contain whitespace",
            );
        }
    }
    if name.is_empty() || secret.is_empty() {
        return err(400, "invalid_request_error", "name and key are required");
    }
    {
        let _guard = state.provider_create_lock.lock().await;
        if state.router.provider(&name).is_some() {
            return err(
                409,
                "invalid_request_error",
                format!("provider '{name}' already exists"),
            );
        }
        if !wiwi_config::PROVIDER_TYPES.contains(&ptype.as_str()) {
            return err(
                400,
                "invalid_request_error",
                format!("unsupported provider type '{ptype}'"),
            );
        }
        if base_url.is_empty() {
            return err(
                400,
                "invalid_request_error",
                format!("base_url is required for provider type '{ptype}'"),
            );
        }
        let alias_map = state.router.alias_map();
        if let Some(a) = &alias_id {
            if let Some(owner) = alias_map.get(a) {
                return err(
                    409,
                    "invalid_request_error",
                    format!("alias_id '{a}' already used by provider '{owner}'"),
                );
            }
            if a != &name && state.router.provider(a).is_some() {
                return err(
                    409,
                    "invalid_request_error",
                    format!(
                        "alias_id '{a}' is the name of an existing provider — pick a different alias"
                    ),
                );
            }
        }
        // Persist before exposing a routable account (AUDIT #364).
        if let Some(store) = store_of(&state).await {
            if let Err(e) = store
                .add_provider(
                    &name,
                    &ptype,
                    &base_url,
                    120.0,
                    &Map::new(),
                    true,
                    true,
                    alias_id.as_deref(),
                )
                .await
            {
                return map_db_err(e);
            }
            if let Err(e) = store.add_key(&name, &label, &secret, 1, true).await {
                let _ = store.delete_provider(&name).await;
                return map_db_err(e);
            }
        }
        let acct = Arc::new(ProviderAccount::new(
            &name,
            &ptype,
            &base_url,
            120.0,
            std::collections::HashMap::new(),
            true,
            true,
            vec![ProviderKey::new(&label, &secret, 1, true)],
            alias_id.clone(),
        ));
        state.router.upsert_provider(acct);
    }
    if ptype == "cline" {
        if let Some(store) = store_of(&state).await {
            if let Ok(Some(Value::Array(defaults))) =
                store.get_setting("cline_settings:default_models").await
            {
                let ids: Vec<String> = defaults
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                if !ids.is_empty() {
                    apply_cline_defaults(&state, &ids).await;
                }
            }
        }
    }
    audit_extra(
        &state,
        &actor.username,
        "provider.create",
        &name,
        json!({"provider_type": ptype, "base_url": base_url, "alias_id": alias_id}),
        extra_map(json!({"provider": name, "provider_type": ptype, "alias_id": alias_id})),
    )
    .await;
    json_response(
        200,
        json!({
            "name": name,
            "provider_type": ptype,
            "base_url": base_url,
            "alias_id": alias_id,
        }),
        &[],
    )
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
    let Some(acct) = state.router.provider(&name) else {
        return err(404, "not_found_error", format!("unknown provider '{name}'"));
    };
    let mut detached: Vec<(String, String)> = Vec::new();
    for (gname, deps) in state.router.groups_snapshot() {
        for d in deps {
            if d.provider.name == name {
                detached.push((gname.clone(), d.model_id.clone()));
            }
        }
    }
    // Persist FIRST, then mutate in-memory routing (AUDIT #181).
    if let Some(store) = store_of(&state).await {
        if let Err(e) = store.delete_provider(&name).await {
            return map_db_err(e);
        }
        if let Err(e) = store.delete_setting(&format!("cline_oauth:{name}")).await {
            return map_db_err(e);
        }
        let old_alias = acct.alias_id.lock().clone();
        if let Err(e) = store
            .upsert_provider_row(
                &name,
                &acct.provider_type,
                &acct.base_url,
                acct.timeout_s,
                &eh_to_map(&acct.extra_headers),
                acct.round_robin,
                acct.enabled,
                old_alias.as_deref(),
                true,
            )
            .await
        {
            return map_db_err(e);
        }
    }
    if acct.provider_type == "cline" {
        if let Some(worker) = state.cline_refresh.read().await.clone() {
            worker.forget(&name).await;
        }
    }
    {
        let model_ids: Vec<String> = state.cost.read().prices().keys().cloned().collect();
        let mut cost = state.cost.write();
        for mid in model_ids {
            cost.remove_scope(&mid, &name);
        }
    }
    state.router.remove_provider(&name);
    if let Some(store) = store_of(&state).await {
        for (gname, model_id) in &detached {
            if let Err(e) = store.delete_deployment(gname, &name, model_id).await {
                return map_db_err(e);
            }
        }
    }
    let detached_json: Vec<Value> = detached
        .iter()
        .map(|(g, m)| json!({"group": g, "model_id": m}))
        .collect();
    audit_extra(
        &state,
        &actor.username,
        "provider.delete",
        &name,
        json!({"detached_deployments": detached_json}),
        extra_map(json!({"provider": name, "detached_deployments": detached.len()})),
    )
    .await;
    json_response(
        200,
        json!({
            "deleted": true,
            "name": name,
            "detached_deployments": detached_json,
        }),
        &[],
    )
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
    let mut new_name: Option<String> = None;
    if let Some(v) = body.get("name") {
        let nn = py_str_of(v).trim().to_string();
        if nn.is_empty() {
            return err(400, "invalid_request_error", "name must be non-empty");
        }
        if nn != name && state.router.provider(&nn).is_some() {
            return err(
                409,
                "invalid_request_error",
                format!("provider '{nn}' already exists"),
            );
        }
        let alias_map = state.router.alias_map();
        if nn != name {
            if let Some(owner) = alias_map.get(&nn) {
                if owner != &name {
                    return err(
                        409,
                        "invalid_request_error",
                        format!("name '{nn}' is already an alias of another provider"),
                    );
                }
            }
        }
        diff.insert("name".into(), json!(nn));
        new_name = Some(nn);
    }
    let mut new_ptype: Option<String> = None;
    if let Some(v) = body.get("provider_type") {
        let pt = py_str_of(v);
        if !wiwi_config::PROVIDER_TYPES.contains(&pt.as_str()) {
            return err(
                400,
                "invalid_request_error",
                format!("unsupported provider type '{pt}'"),
            );
        }
        diff.insert("provider_type".into(), json!(pt));
        new_ptype = Some(pt);
    }
    let mut new_base_url: Option<String> = None;
    if body.contains_key("base_url") {
        match interp_field(body.get("base_url")) {
            Interp::Str(s) => {
                let b = s.trim().to_string();
                if b.is_empty() {
                    return err(400, "invalid_request_error", "base_url must be non-empty");
                }
                diff.insert("base_url".into(), json!(b));
                new_base_url = Some(b);
            }
            _ => return err(400, "invalid_request_error", "base_url must be a string"),
        }
    }
    let mut new_rr: Option<bool> = None;
    if body.contains_key("round_robin") {
        match body.get("round_robin").and_then(Value::as_bool) {
            Some(b) => {
                diff.insert("round_robin".into(), json!(b));
                new_rr = Some(b);
            }
            None => {
                return err(
                    400,
                    "invalid_request_error",
                    "round_robin must be a boolean",
                )
            }
        }
    }
    let mut new_enabled: Option<bool> = None;
    if body.contains_key("enabled") {
        match body.get("enabled").and_then(Value::as_bool) {
            Some(b) => {
                diff.insert("enabled".into(), json!(b));
                new_enabled = Some(b);
            }
            None => return err(400, "invalid_request_error", "enabled must be a boolean"),
        }
    }
    let alias_map = state.router.alias_map();
    let mut alias_change: Option<Option<String>> = None;
    if body.contains_key("alias_id") {
        let raw = body.get("alias_id").unwrap_or(&Value::Null);
        let new_alias = if raw.is_null() || raw.as_str().is_some_and(|s| s.trim().is_empty()) {
            None
        } else {
            let a = py_str_of(raw).trim().to_string();
            if a.chars().any(char::is_whitespace) {
                return err(
                    400,
                    "invalid_request_error",
                    "alias_id must not contain whitespace",
                );
            }
            Some(a)
        };
        if let Some(a) = &new_alias {
            if let Some(prior) = alias_map.get(a) {
                if prior != &name {
                    return err(
                        409,
                        "invalid_request_error",
                        format!("alias_id '{a}' already used by provider '{prior}'"),
                    );
                }
            }
            if a != &name && state.router.provider(a).is_some() {
                return err(
                    409,
                    "invalid_request_error",
                    format!(
                        "alias_id '{a}' is the name of an existing provider — pick a different alias"
                    ),
                );
            }
        }
        diff.insert(
            "alias_id".into(),
            new_alias.clone().map(Value::String).unwrap_or(Value::Null),
        );
        alias_change = Some(new_alias);
    }

    // Persist first, mutate second (AUDIT #181).
    let final_ptype = new_ptype
        .clone()
        .unwrap_or_else(|| old.provider_type.clone());
    let final_base_url = new_base_url.clone().unwrap_or_else(|| old.base_url.clone());
    let final_rr = new_rr.unwrap_or(old.round_robin);
    let final_enabled = new_enabled.unwrap_or(old.enabled);
    let old_alias = old.alias_id.lock().clone();
    let final_alias = match &alias_change {
        Some(a) => a.clone(),
        None => old_alias.clone(),
    };
    if let Some(store) = store_of(&state).await {
        let mut fields = Map::new();
        if let Some(pt) = &new_ptype {
            fields.insert("provider_type".into(), json!(pt));
        }
        if let Some(bu) = &new_base_url {
            fields.insert("base_url".into(), json!(bu));
        }
        if let Some(rr) = new_rr {
            fields.insert("round_robin".into(), json!(rr));
        }
        if let Some(en) = new_enabled {
            fields.insert("enabled".into(), json!(en));
        }
        if let Some(ac) = &alias_change {
            fields.insert(
                "alias_id".into(),
                ac.clone().map(Value::String).unwrap_or(Value::Null),
            );
        }
        let db_new_name = new_name.as_deref().filter(|nn| *nn != name);
        match store
            .update_provider_renamed(&name, &fields, db_new_name)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                // YAML-defined account without a DB row: write an override row
                // and tombstone the old name on rename (AUDIT #319).
                let final_name = new_name.clone().unwrap_or_else(|| name.clone());
                let res = store
                    .add_provider(
                        &final_name,
                        &final_ptype,
                        &final_base_url,
                        old.timeout_s,
                        &eh_to_map(&old.extra_headers),
                        final_rr,
                        final_enabled,
                        final_alias.as_deref(),
                    )
                    .await;
                if let Err(e) = res {
                    return map_db_err(e);
                }
                if final_name != name {
                    if let Err(e) = store
                        .upsert_provider_row(
                            &name,
                            &old.provider_type,
                            &old.base_url,
                            old.timeout_s,
                            &eh_to_map(&old.extra_headers),
                            old.round_robin,
                            old.enabled,
                            old_alias.as_deref(),
                            true,
                        )
                        .await
                    {
                        return map_db_err(e);
                    }
                }
            }
            Err(e) => return map_db_err(e),
        }
    }

    let target_name = new_name
        .as_deref()
        .filter(|nn| *nn != name)
        .unwrap_or(&name)
        .to_string();
    if target_name != name {
        if let Err(msg) = state.router.rename_provider(&name, &target_name) {
            return err(409, "invalid_request_error", msg);
        }
        // Rewrite in-memory price scopes keyed by the old provider name (AUDIT #149).
        let mut cost = state.cost.write();
        let entries: Vec<(String, Map<String, Value>)> = cost
            .prices()
            .iter()
            .filter(|(_, e)| {
                e.get("providers")
                    .and_then(Value::as_object)
                    .is_some_and(|m| m.contains_key(&name))
            })
            .map(|(mid, e)| (mid.clone(), e.clone()))
            .collect();
        for (mid, mut entry) in entries {
            if let Some(scopes) = entry.get_mut("providers").and_then(Value::as_object_mut) {
                if let Some(v) = scopes.remove(&name) {
                    scopes.insert(target_name.clone(), v);
                }
            }
            cost.insert_entry(&mid, entry);
        }
    }

    let keys = state
        .router
        .provider(&target_name)
        .map(|a| a.keys())
        .unwrap_or_else(|| old.keys());
    let updated_acct = Arc::new(ProviderAccount::new(
        &target_name,
        &final_ptype,
        &final_base_url,
        old.timeout_s,
        old.extra_headers.clone(),
        final_rr,
        final_enabled,
        keys,
        final_alias,
    ));
    state.router.upsert_provider(updated_acct.clone());

    let target = if target_name != name {
        format!("{name}→{target_name}")
    } else {
        name.clone()
    };
    let changed = diff.len();
    audit_extra(
        &state,
        &actor.username,
        "provider.update",
        &target,
        Value::Object(diff),
        extra_map(json!({"provider": target, "changed": changed})),
    )
    .await;
    let (mono, wall) = now();
    let acct_now = state.router.provider(&target_name).unwrap_or(updated_acct);
    json_response(200, provider_view(&acct_now, mono, wall), &[])
}

async fn export_providers(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let provider_filter = q
        .get("provider")
        .map(String::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let mut dep_index: std::collections::HashMap<String, Vec<Value>> =
        std::collections::HashMap::new();
    for (gname, deps) in state.router.groups_snapshot() {
        for d in deps {
            dep_index
                .entry(d.provider.name.clone())
                .or_default()
                .push(json!({
                    "group_name": gname,
                    "model_id": d.model_id,
                    "weight": d.weight,
                }));
        }
    }
    for v in dep_index.values_mut() {
        v.sort_by(|a, b| {
            let ka = (
                a.get("group_name").and_then(Value::as_str).unwrap_or(""),
                a.get("model_id").and_then(Value::as_str).unwrap_or(""),
            );
            let kb = (
                b.get("group_name").and_then(Value::as_str).unwrap_or(""),
                b.get("model_id").and_then(Value::as_str).unwrap_or(""),
            );
            ka.cmp(&kb)
        });
    }
    let mut names = state.router.provider_names();
    names.sort();
    let mut out: Vec<Value> = Vec::new();
    for name in names {
        if !provider_filter.is_empty() && name != provider_filter {
            continue;
        }
        let Some(acct) = state.router.provider(&name) else {
            continue;
        };
        let deps = dep_index.get(&name).cloned().unwrap_or_default();
        let keys: Vec<Value> = acct
            .keys()
            .iter()
            .map(|k| {
                json!({
                    "label": k.label,
                    "secret": k.secret,
                    "weight": k.weight,
                    "enabled": k.enabled,
                })
            })
            .collect();
        out.push(json!({
            "name": acct.name,
            "provider_type": acct.provider_type,
            "base_url": acct.base_url,
            "timeout_s": acct.timeout_s,
            "extra_headers": acct.extra_headers,
            "round_robin": acct.round_robin,
            "enabled": acct.enabled,
            "alias_id": acct.alias_id.lock().clone(),
            "keys": keys,
            "deployments": deps,
        }));
    }
    audit_extra(
        &state,
        &actor.username,
        "provider.export",
        &provider_filter,
        json!({"providers": out.len()}),
        extra_map(json!({"providers": out.len()})),
    )
    .await;
    if !provider_filter.is_empty() && out.is_empty() {
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{provider_filter}'"),
        );
    }
    json_response(
        200,
        json!({
            "version": 1,
            "exported_at": wiwi_recovery::wall_clock(),
            "providers": out,
        }),
        &[],
    )
}

struct ImportProviderPlan {
    name: String,
    ptype: String,
    base_url: Option<String>,
    timeout_s: Option<f64>,
    extra_headers: Option<std::collections::HashMap<String, String>>,
    rr: Option<bool>,
    enabled: Option<bool>,
    alias_id: Option<String>,
    alias_id_set: bool,
    eff_alias: Option<String>,
    keys: Vec<(String, String, i64, bool)>,
    deps: Vec<(String, String, i64)>,
}

fn parse_import_weight(v: Option<&Value>) -> Result<i64, String> {
    let raw = v.filter(|v| !is_py_falsy(v)).unwrap_or(&Value::Null);
    if raw.is_null() {
        return Ok(1);
    }
    crate::validation::integer(
        raw,
        "weight",
        None,
        Some(crate::validation::MAX_INT64),
        true,
    )
    .map(|w| w.max(1))
}

async fn import_providers(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/providers", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let Some(entries) = body.get("providers").and_then(Value::as_array) else {
        return err(
            400,
            "invalid_request_error",
            "'providers' must be a non-empty list",
        );
    };
    if entries.is_empty() {
        return err(
            400,
            "invalid_request_error",
            "'providers' must be a non-empty list",
        );
    }
    // Validate the whole batch before touching live state.
    let mut parsed: Vec<ImportProviderPlan> = Vec::with_capacity(entries.len());
    let mut seen_names: BTreeSet<String> = BTreeSet::new();
    for (i, raw) in entries.iter().enumerate() {
        let Some(robj) = raw.as_object() else {
            return err(
                400,
                "invalid_request_error",
                format!("providers[{i}] is not a JSON object"),
            );
        };
        let name = py_truthy_str(robj.get("name")).trim().to_string();
        if name.is_empty() {
            return err(
                400,
                "invalid_request_error",
                format!("providers[{i}].name is required"),
            );
        }
        if seen_names.contains(&name) {
            return err(
                400,
                "invalid_request_error",
                format!("duplicate provider '{name}' in import"),
            );
        }
        seen_names.insert(name.clone());
        let ptype = py_truthy_str(robj.get("provider_type")).trim().to_string();
        if !wiwi_config::PROVIDER_TYPES.contains(&ptype.as_str()) {
            return err(
                400,
                "invalid_request_error",
                format!("providers[{i}]: unsupported provider type '{ptype}'"),
            );
        }
        let base_url: Option<String> =
            if robj.contains_key("base_url") || state.router.provider(&name).is_none() {
                let raw_url = match interp_field(robj.get("base_url")) {
                    Interp::Str(s) => Some(s),
                    Interp::Null => None,
                    Interp::NonStr => {
                        return err(400, "invalid_request_error", "'base_url' must be a string");
                    }
                };
                let bu = raw_url
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| wiwi_router::default_base_url(&ptype));
                if bu.is_empty() {
                    return err(
                        400,
                        "invalid_request_error",
                        format!("base_url is required for provider type '{ptype}'"),
                    );
                }
                Some(bu)
            } else {
                None
            };
        let timeout_s = if robj.get("timeout_s").is_some_and(|v| !v.is_null()) {
            match crate::validation::finite_float(
                robj.get("timeout_s")
                    .expect("checked with is_some_and above"),
                "timeout_s",
                Some(0.0),
                true,
                true,
            ) {
                Ok(v) => Some(v),
                Err(_) => {
                    return err(
                        400,
                        "invalid_request_error",
                        "timeout_s must be a positive number",
                    );
                }
            }
        } else {
            None
        };
        let extra_headers = if robj.get("extra_headers").is_some_and(|v| !v.is_null()) {
            let Some(obj) = robj.get("extra_headers").and_then(Value::as_object) else {
                return err(
                    400,
                    "invalid_request_error",
                    "extra_headers must map strings to strings",
                );
            };
            if !obj.values().all(Value::is_string) {
                return err(
                    400,
                    "invalid_request_error",
                    "extra_headers must map strings to strings",
                );
            }
            Some(eh_to_hm(obj))
        } else {
            None
        };
        let rr = if robj.get("round_robin").is_some_and(|v| !v.is_null()) {
            match robj.get("round_robin").and_then(Value::as_bool) {
                Some(b) => Some(b),
                None => {
                    return err(
                        400,
                        "invalid_request_error",
                        "round_robin must be a boolean",
                    )
                }
            }
        } else {
            None
        };
        let enabled = if robj.get("enabled").is_some_and(|v| !v.is_null()) {
            match robj.get("enabled").and_then(Value::as_bool) {
                Some(b) => Some(b),
                None => return err(400, "invalid_request_error", "enabled must be a boolean"),
            }
        } else {
            None
        };
        let alias_id_set = robj.contains_key("alias_id");
        let mut alias_id: Option<String> = None;
        if alias_id_set {
            if let Some(ar) = robj.get("alias_id").filter(|v| !v.is_null()) {
                let a = py_str_of(ar).trim().to_string();
                if !a.is_empty() {
                    if a.chars().any(char::is_whitespace) {
                        return err(
                            400,
                            "invalid_request_error",
                            "alias_id must not contain whitespace",
                        );
                    }
                    alias_id = Some(a);
                }
            }
        }
        let Some(raw_keys) = robj.get("keys").and_then(Value::as_array) else {
            return err(
                400,
                "invalid_request_error",
                format!("providers[{i}].keys must be a non-empty list"),
            );
        };
        if raw_keys.is_empty() {
            return err(
                400,
                "invalid_request_error",
                format!("providers[{i}].keys must be a non-empty list"),
            );
        }
        let mut keys: Vec<(String, String, i64, bool)> = Vec::new();
        let mut seen_labels: BTreeSet<String> = BTreeSet::new();
        for (j, rk) in raw_keys.iter().enumerate() {
            let Some(rko) = rk.as_object() else {
                return err(
                    400,
                    "invalid_request_error",
                    format!("providers[{i}].keys[{j}] is not an object"),
                );
            };
            let label = py_truthy_str(rko.get("label")).trim().to_string();
            if label.is_empty() {
                return err(
                    400,
                    "invalid_request_error",
                    format!("providers[{i}].keys[{j}].label is required"),
                );
            }
            if !seen_labels.insert(label.clone()) {
                return err(
                    400,
                    "invalid_request_error",
                    format!("duplicate key label '{label}' on provider '{name}'"),
                );
            }
            let secret_raw = if rko.contains_key("secret") {
                rko.get("secret")
            } else {
                rko.get("key")
            };
            let secret = match interp_field(secret_raw) {
                Interp::Str(s) => s,
                Interp::Null => String::new(),
                Interp::NonStr => {
                    return err(
                        400,
                        "invalid_request_error",
                        format!("providers[{i}].keys[{j}]: secret must be a string"),
                    );
                }
            };
            if secret.is_empty() {
                return err(
                    400,
                    "invalid_request_error",
                    format!("providers[{i}].keys[{j}]: secret is required"),
                );
            }
            let weight = match parse_import_weight(rko.get("weight")) {
                Ok(w) => w,
                Err(msg) => return err(400, "invalid_request_error", msg),
            };
            let k_enabled = if rko.contains_key("enabled") {
                match rko.get("enabled").and_then(Value::as_bool) {
                    Some(b) => b,
                    None => return err(400, "invalid_request_error", "enabled must be a boolean"),
                }
            } else {
                true
            };
            keys.push((label, secret, weight, k_enabled));
        }
        let raw_deps: Vec<Value> = match robj.get("deployments") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.clone(),
            Some(_) => {
                return err(
                    400,
                    "invalid_request_error",
                    format!("providers[{i}].deployments must be a list"),
                );
            }
        };
        let mut deps: Vec<(String, String, i64)> = Vec::new();
        let mut seen_deps: BTreeSet<(String, String)> = BTreeSet::new();
        for (j, rd) in raw_deps.iter().enumerate() {
            let Some(rdo) = rd.as_object() else {
                return err(
                    400,
                    "invalid_request_error",
                    format!("providers[{i}].deployments[{j}] is not an object"),
                );
            };
            let gn_raw = rdo
                .get("group_name")
                .filter(|v| !is_py_falsy(v))
                .or_else(|| rdo.get("group"));
            let gname = py_truthy_str(gn_raw).trim().to_string();
            let model_id = py_truthy_str(rdo.get("model_id")).trim().to_string();
            if gname.is_empty() || model_id.is_empty() {
                return err(
                    400,
                    "invalid_request_error",
                    format!(
                        "providers[{i}].deployments[{j}]: group_name and model_id are required"
                    ),
                );
            }
            if model_id.chars().any(char::is_whitespace) {
                return err(
                    400,
                    "invalid_request_error",
                    "model_id must not contain whitespace",
                );
            }
            let dweight = match parse_import_weight(rdo.get("weight")) {
                Ok(w) => w,
                Err(msg) => return err(400, "invalid_request_error", msg),
            };
            if !seen_deps.insert((gname.clone(), model_id.clone())) {
                return err(
                    400,
                    "invalid_request_error",
                    format!("duplicate deployment {gname}/{model_id} on provider '{name}'"),
                );
            }
            deps.push((gname, model_id, dweight));
        }
        let eff_alias = if alias_id_set {
            alias_id.clone()
        } else {
            state
                .router
                .provider(&name)
                .and_then(|c| c.alias_id.lock().clone())
        };
        parsed.push(ImportProviderPlan {
            name,
            ptype,
            base_url,
            timeout_s,
            extra_headers,
            rr,
            enabled,
            alias_id,
            alias_id_set,
            eff_alias,
            keys,
            deps,
        });
    }
    let future_aliases: Map<String, Value> = state
        .router
        .alias_map()
        .into_iter()
        .filter(|(_, n)| !seen_names.contains(n))
        .map(|(a, n)| (a, Value::String(n)))
        .collect();
    let mut seen_alias: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for p in &parsed {
        let Some(a) = &p.eff_alias else { continue };
        if let Some(prev) = seen_alias.get(a) {
            return err(
                400,
                "invalid_request_error",
                format!(
                    "alias_id '{a}' is used by both provider '{prev}' and '{}'",
                    p.name
                ),
            );
        }
        seen_alias.insert(a.clone(), p.name.clone());
        if let Some(owner) = future_aliases.get(a).and_then(Value::as_str) {
            return err(
                409,
                "invalid_request_error",
                format!("alias_id '{a}' already used by provider '{owner}'"),
            );
        }
    }

    // Apply (validation already passed) — persist before live per unit (AUDIT #181).
    let store = store_of(&state).await;
    let mut n_keys = 0usize;
    let mut n_deps = 0usize;
    for p in &parsed {
        let existing = state.router.provider(&p.name);
        let eff_base_url = p
            .base_url
            .clone()
            .unwrap_or_else(|| wiwi_router::default_base_url(&p.ptype));
        let eff_timeout_s = p.timeout_s.unwrap_or(120.0);
        let eff_extra_headers = p.extra_headers.clone().unwrap_or_default();
        let eff_rr = p.rr.unwrap_or(true);
        let eff_enabled = p.enabled.unwrap_or(true);
        if let Some(store) = &store {
            if existing.is_none() {
                if let Err(e) = store
                    .add_provider(
                        &p.name,
                        &p.ptype,
                        &eff_base_url,
                        eff_timeout_s,
                        &eh_to_map(&eff_extra_headers),
                        eff_rr,
                        eff_enabled,
                        p.alias_id.as_deref(),
                    )
                    .await
                {
                    return map_db_err(e);
                }
            } else if let Some(cur) = &existing {
                let mut fields = Map::new();
                fields.insert("provider_type".into(), json!(p.ptype));
                if let Some(bu) = &p.base_url {
                    fields.insert("base_url".into(), json!(bu));
                }
                if let Some(t) = p.timeout_s {
                    fields.insert("timeout_s".into(), json!(t));
                }
                if let Some(eh) = &p.extra_headers {
                    fields.insert("extra_headers".into(), Value::Object(eh_to_map(eh)));
                }
                if let Some(rr) = p.rr {
                    fields.insert("round_robin".into(), json!(rr));
                }
                if let Some(en) = p.enabled {
                    fields.insert("enabled".into(), json!(en));
                }
                if p.alias_id_set {
                    fields.insert(
                        "alias_id".into(),
                        p.alias_id.clone().map(Value::String).unwrap_or(Value::Null),
                    );
                }
                match store.update_provider(&p.name, &fields).await {
                    Ok(true) => {}
                    Ok(false) => {
                        let cur_alias = cur.alias_id.lock().clone();
                        let eff_db_alias = if p.alias_id_set {
                            p.alias_id.clone()
                        } else {
                            cur_alias
                        };
                        if let Err(e) = store
                            .add_provider(
                                &p.name,
                                &p.ptype,
                                p.base_url.as_deref().unwrap_or(&cur.base_url),
                                p.timeout_s.unwrap_or(cur.timeout_s),
                                &eh_to_map(
                                    &p.extra_headers
                                        .clone()
                                        .unwrap_or_else(|| cur.extra_headers.clone()),
                                ),
                                p.rr.unwrap_or(cur.round_robin),
                                p.enabled.unwrap_or(cur.enabled),
                                eff_db_alias.as_deref(),
                            )
                            .await
                        {
                            return map_db_err(e);
                        }
                    }
                    Err(e) => return map_db_err(e),
                }
            }
        }
        let acct = if let Some(cur) = &existing {
            let live_alias = if p.alias_id_set {
                p.alias_id.clone()
            } else {
                cur.alias_id.lock().clone()
            };
            let updated = Arc::new(ProviderAccount::new(
                &p.name,
                &p.ptype,
                p.base_url.clone().unwrap_or_else(|| cur.base_url.clone()),
                p.timeout_s.unwrap_or(cur.timeout_s),
                p.extra_headers
                    .clone()
                    .unwrap_or_else(|| cur.extra_headers.clone()),
                p.rr.unwrap_or(cur.round_robin),
                p.enabled.unwrap_or(cur.enabled),
                cur.keys(),
                live_alias,
            ));
            state.router.upsert_provider(updated.clone());
            updated
        } else {
            let created = Arc::new(ProviderAccount::new(
                &p.name,
                &p.ptype,
                &eff_base_url,
                eff_timeout_s,
                eff_extra_headers,
                eff_rr,
                eff_enabled,
                Vec::new(),
                p.alias_id.clone(),
            ));
            state.router.upsert_provider(created.clone());
            created
        };
        for (label, secret, weight, enabled) in &p.keys {
            if let Some(store) = &store {
                if let Err(e) = store
                    .add_key(&p.name, label, secret, *weight, *enabled)
                    .await
                {
                    return map_db_err(e);
                }
            }
            if acct.get_key(label).is_some() {
                acct.update_key(label, |ek| {
                    ek.secret = secret.clone();
                    ek.weight = *weight;
                    ek.enabled = *enabled;
                });
            } else {
                let mut ks = acct.keys();
                ks.push(ProviderKey::new(label, secret, *weight, *enabled));
                acct.set_keys(ks);
            }
            n_keys += 1;
        }
        for (gname, model_id, weight) in &p.deps {
            if let Some(store) = &store {
                if let Err(e) = store
                    .add_deployment(
                        gname, &p.name, model_id, *weight, None, None, None, None, None,
                    )
                    .await
                {
                    return map_db_err(e);
                }
            }
            if state
                .router
                .group(gname)
                .iter()
                .any(|x| x.provider.name == p.name && &x.model_id == model_id)
            {
                state
                    .router
                    .update_deployment_weight(gname, &p.name, model_id, *weight);
            } else {
                state.router.add_deployment(Arc::new(Deployment::new(
                    gname,
                    acct.clone(),
                    model_id,
                    *weight,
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
                )));
            }
            n_deps += 1;
        }
    }
    state.router.rebuild_cross_provider_pools();
    let provider_names: Vec<Value> = parsed.iter().map(|p| json!(p.name)).collect();
    audit_extra(
        &state,
        &actor.username,
        "provider.import",
        "",
        json!({
            "providers": parsed.len(),
            "keys": n_keys,
            "deployments": n_deps,
        }),
        extra_map(json!({
            "providers": parsed.len(),
            "keys": n_keys,
            "deployments": n_deps,
        })),
    )
    .await;
    json_response(
        200,
        json!({
            "imported_providers": parsed.len(),
            "imported_keys": n_keys,
            "imported_deployments": n_deps,
            "providers": provider_names,
        }),
        &[],
    )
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
    let keys = acct.keys();
    let Some(key) = keys.iter().find(|k| k.available()) else {
        let blank = keys.iter().filter(|k| k.secret.trim().is_empty()).count();
        let off = keys
            .iter()
            .filter(|k| !k.enabled && !k.secret.trim().is_empty())
            .count();
        let mut parts: Vec<String> = Vec::new();
        if blank > 0 {
            parts.push(format!(
                "{blank} without a secret (PATCH .../keys/<label> {{\"secret\": ...}} to fill one in)"
            ));
        }
        if off > 0 {
            parts.push(format!("{off} disabled"));
        }
        let detail = if parts.is_empty() {
            String::new()
        } else {
            format!(" ({})", parts.join("; "))
        };
        return err(
            409,
            "invalid_request_error",
            format!("no available key on provider '{name}' to fetch models{detail}"),
        );
    };
    let Some(adapter) = fresh_adapter(&acct.provider_type) else {
        return err(400, "invalid_request_error", "unknown provider type");
    };
    let mut url = provider_models_url(&acct.provider_type, &acct.base_url);
    if acct.provider_type == "gemini" {
        url.push_str(&format!("?key={}", key.secret));
    }
    let safe_url = redact_url_secret(&url);
    let client = probe_client(15);
    let mut rb = client.get(&url);
    for (k, v) in adapter.headers(&ProviderKeyRef::new(&key.label, &key.secret)) {
        rb = rb.header(k, v);
    }
    let r = match rb.send().await {
        Ok(r) => r,
        Err(e) => {
            return err(
                502,
                "api_connection_error",
                format!(
                    "could not reach '{name}' ({safe_url}): {}",
                    reqwest_exc_name(&e)
                ),
            );
        }
    };
    let status = r.status().as_u16();
    let bytes = r.bytes().await.unwrap_or_default();
    if status != 200 {
        let etype = if status == 429 {
            "rate_limit_error"
        } else if status == 401 || status == 403 {
            "authentication_error"
        } else if status == 404 {
            "not_found_error"
        } else {
            "api_error"
        };
        return err(
            if status < 500 { status } else { 502 },
            etype,
            format!(
                "{name} returned HTTP {status}: {}",
                text_300(&String::from_utf8_lossy(&bytes))
            ),
        );
    }
    let mut ids = parse_models_response(&acct.provider_type, &bytes);
    ids.sort();
    let models: Vec<Value> = ids.into_iter().map(|id| json!({"id": id})).collect();
    json_response(200, json!({"models": models}), &[])
}

// -- virtual keys ------------------------------------------------------------

fn key_json(k: &wiwi_auth::KeyRecord) -> Value {
    // VirtualKeyResponse declares rpm/tpm as `float | None` so Pydantic emits
    // floats (`60.0`), and `response_model_exclude_unset=True` keeps every
    // field the `list_keys` dict carries.
    let mut v = serde_json::to_value(k).unwrap_or(Value::Null);
    if let Some(o) = v.as_object_mut() {
        if let Some(rpm) = k.rpm {
            o.insert("rpm".into(), json!(rpm as f64));
        }
        if let Some(tpm) = k.tpm {
            o.insert("tpm".into(), json!(tpm as f64));
        }
    }
    v
}

fn owner_key_json(k: &wiwi_auth::OwnerKeyRecord) -> Value {
    let mut v = serde_json::to_value(k).unwrap_or(Value::Null);
    if let Some(o) = v.as_object_mut() {
        if let Some(rpm) = k.rpm {
            o.insert("rpm".into(), json!(rpm as f64));
        }
        if let Some(tpm) = k.tpm {
            o.insert("tpm".into(), json!(tpm as f64));
        }
    }
    v
}

#[allow(clippy::result_large_err)]
async fn auth_or_err(state: &SharedState) -> Result<Arc<wiwi_auth::AuthService>, Response> {
    state
        .auth
        .read()
        .await
        .clone()
        .ok_or_else(|| err(500, "api_error", "gateway not initialized"))
}

#[allow(clippy::result_large_err)]
async fn owner_of(state: &SharedState, key_id: &str) -> Result<Option<String>, Response> {
    let auth = auth_or_err(state).await?;
    auth.key_owner(key_id).await.map_err(map_auth_err)
}

#[allow(clippy::result_large_err)]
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

/// `KeyGenerateRequest` / `KeyPatchRequest` `models` validator.
#[allow(clippy::result_large_err)]
fn validate_models_field(body: &Map<String, Value>) -> Result<(), Response> {
    if let Some(v) = body.get("models") {
        if !v.is_null()
            && !v
                .as_array()
                .is_some_and(|arr| arr.iter().all(Value::is_string))
        {
            return Err(err(
                400,
                "invalid_request_error",
                "'models' must be a list of strings",
            ));
        }
    }
    Ok(())
}

/// `priority` field validator: must be str|null; stripped, and whitespace-only
/// becomes `None` (key present in `exclude_unset` dumps with value `null`).
#[allow(clippy::result_large_err)]
fn validate_priority_field(body: &Map<String, Value>) -> Result<Option<Value>, Response> {
    match body.get("priority") {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(Value::Null)),
        Some(Value::String(s)) => {
            let t = s.trim();
            Ok(Some(if t.is_empty() {
                Value::Null
            } else {
                Value::String(t.to_string())
            }))
        }
        Some(_) => Err(err(
            400,
            "invalid_request_error",
            "'priority' must be a string",
        )),
    }
}

async fn generate_key(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    use crate::validation::{integer, MAX_INT64};

    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/keys", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    // Pydantic `KeyGenerateRequest` field order: name, alias, custom_key,
    // models, max_budget, rpm, tpm, ttl_seconds, priority.
    for field in ["name", "alias", "custom_key"] {
        if let Some(v) = body.get(field) {
            if !v.is_null() && !v.is_string() {
                return err(
                    400,
                    "invalid_request_error",
                    format!("{field}: Input should be a valid string"),
                );
            }
        }
    }
    if let Err(e) = validate_models_field(&body) {
        return e;
    }
    let priority = match validate_priority_field(&body) {
        Ok(p) => p.and_then(|v| v.as_str().map(str::to_string)),
        Err(e) => return e,
    };

    if priority.is_some() && actor.role != "admin" {
        return err(
            403,
            "permission_error",
            "field 'priority' may only be set by an admin",
        );
    }
    let lanes = state
        .config
        .read()
        .await
        .router_settings
        .priority_lanes
        .clone();
    if let Some(p) = &priority {
        if !lanes.contains_key(p.as_str()) {
            return err(
                400,
                "invalid_request_error",
                format!(
                    "unknown priority lane {}; configured lanes: {}",
                    py_str_repr(p),
                    py_sorted_lanes_repr(lanes.keys().cloned().collect())
                ),
            );
        }
    }
    let mut rpm_val = body.get("rpm").cloned();
    let mut tpm_val = body.get("tpm").cloned();
    for (name, slot) in [("rpm", &mut rpm_val), ("tpm", &mut tpm_val)] {
        if let Some(v) = slot.as_ref() {
            if !v.is_null() {
                match integer(v, name, None, Some(MAX_INT64), true) {
                    Ok(n) => *slot = Some(json!(n)),
                    Err(msg) => return err(400, "invalid_request_error", msg),
                }
            }
        }
    }
    let alias = body
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            body.get("alias")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string();
    let custom_key = body
        .get("custom_key")
        .and_then(Value::as_str)
        .map(str::to_string);
    let auth = match auth_or_err(&state).await {
        Ok(a) => a,
        Err(e) => return e,
    };
    let params = wiwi_auth::CreateKeyParams {
        alias,
        models: body.get("models").cloned(),
        max_budget: body.get("max_budget").cloned(),
        rpm: rpm_val,
        tpm: tpm_val,
        ttl_seconds: body.get("ttl_seconds").cloned(),
        custom_key: custom_key.clone(),
        owner_id: crate::app::key_owner_id(&actor),
        priority: priority.map(Value::String),
    };
    match auth.create_key(params).await {
        Ok((plaintext, kid)) => {
            let diff = if custom_key.as_deref().is_some_and(|s| !s.is_empty()) {
                json!({"source": "custom"})
            } else {
                Value::Null
            };
            audit(&state, &actor.username, "key.generate", &kid, diff).await;
            json_response(
                200,
                json!({
                    "key": plaintext,
                    "id": kid,
                    "note": "store this key now; it is not shown again",
                }),
                &[],
            )
        }
        Err(e) => map_auth_err(e),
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
    let lanes = state
        .config
        .read()
        .await
        .router_settings
        .priority_lanes
        .clone();
    let lane_names: Vec<String> = lanes.keys().cloned().collect();
    let keys: Vec<Value> = if actor.role == "admin" {
        match auth.list_keys().await {
            Ok(rows) => rows.iter().map(key_json).collect(),
            Err(e) => return map_auth_err(e),
        }
    } else {
        match auth.list_keys_for_owner(&actor.id).await {
            Ok(rows) => rows.iter().map(owner_key_json).collect(),
            Err(e) => return map_auth_err(e),
        }
    };
    json_response(
        200,
        json!({"keys": keys, "priority_lanes": lane_names}),
        &[],
    )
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
    match auth.delete_key(&key_id).await {
        Ok(ok) => {
            audit(&state, &actor.username, "key.delete", &key_id, Value::Null).await;
            json_response(200, json!({"deleted": ok}), &[])
        }
        Err(e) => map_auth_err(e),
    }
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
    // FastAPI `body: KeyDisableRequest | None = None`: omitted/empty/`null`
    // bodies yield the default `disabled=True`, and `disabled` is validated
    // by Pydantic BEFORE the service's ownership check.
    let body = if body.iter().all(|b| b.is_ascii_whitespace())
        || serde_json::from_slice::<Value>(&body)
            .ok()
            .is_some_and(|v| v.is_null())
    {
        Map::new()
    } else {
        match json_body(&state, &headers, "/admin/keys", body, None).await {
            Ok(b) => b,
            Err(e) => return e.into_response(),
        }
    };
    let disabled = match body.get("disabled") {
        None => true,
        Some(v) => match v.as_bool() {
            Some(b) => b,
            None => return err(400, "invalid_request_error", "disabled must be a boolean"),
        },
    };
    if let Err(e) = require_owner(&state, &actor, &key_id).await {
        return e;
    }
    let auth = match auth_or_err(&state).await {
        Ok(a) => a,
        Err(e) => return e,
    };
    match auth.set_disabled(&key_id, disabled).await {
        Ok(true) => {}
        Ok(false) => return err(404, "not_found_error", format!("unknown key '{key_id}'")),
        Err(e) => return map_auth_err(e),
    }
    audit(
        &state,
        &actor.username,
        if disabled {
            "key.disable"
        } else {
            "key.enable"
        },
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
    use crate::validation::{integer, MAX_INT64};

    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/keys", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = validate_models_field(&body) {
        return e;
    }
    let priority_val = match validate_priority_field(&body) {
        Ok(p) => p,
        Err(e) => return e,
    };
    // `body.model_dump(exclude_unset=True)` projected onto UPDATABLE_FIELDS.
    let mut fields = Map::new();
    for &name in wiwi_auth::UPDATABLE_FIELDS {
        if !body.contains_key(name) {
            continue;
        }
        let val = if name == "priority" {
            priority_val.clone().unwrap_or(Value::Null)
        } else {
            body.get(name).cloned().unwrap_or(Value::Null)
        };
        fields.insert(name.to_string(), val);
    }
    let allow: Option<&[&str]> = if actor.role == "admin" {
        None
    } else {
        if let Err(e) = require_owner(&state, &actor, &key_id).await {
            return e;
        }
        let allow = wiwi_auth::OWNER_FACING_FIELDS;
        let refused: Vec<&str> = wiwi_auth::UPDATABLE_FIELDS
            .iter()
            .copied()
            .filter(|k| fields.contains_key(*k) && !allow.contains(k))
            .collect();
        if let Some(first) = refused.first() {
            return err(
                403,
                "permission_error",
                format!("field '{first}' may only be set by an admin"),
            );
        }
        Some(allow)
    };
    for name in ["rpm", "tpm"] {
        if let Some(v) = fields.get(name) {
            if !v.is_null() {
                match integer(v, name, None, Some(MAX_INT64), true) {
                    Ok(n) => {
                        fields.insert(name.to_string(), json!(n));
                    }
                    Err(msg) => return err(400, "invalid_request_error", msg),
                }
            }
        }
    }
    let auth = match auth_or_err(&state).await {
        Ok(a) => a,
        Err(e) => return e,
    };
    match auth.update_key(&key_id, &fields, allow).await {
        Ok(Some(updated)) => {
            audit(&state, &actor.username, "key.update", &key_id, Value::Null).await;
            json_response(200, json!({"key": key_json(&updated)}), &[])
        }
        Ok(None) => err(404, "not_found_error", format!("unknown key '{key_id}'")),
        Err(e) => map_auth_err(e),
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
    let live_aliases = state.router.effective_aliases();
    let aliases: Map<String, Value> = live_aliases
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
            "strategy": state.router.current_strategy(),
        }),
        &[],
    )
}

fn method_not_allowed_json() -> Response {
    json_response(405, json!({"detail": "Method Not Allowed"}), &[])
}

/// Port of `_alias_name_conflict` — explain why `name` is a provider alias_id
/// rather than a model group.
fn alias_name_conflict(state: &SharedState, name: &str) -> Option<String> {
    let map = state.router.alias_map();
    map.get(name).map(|prov| {
        format!(
            "'{name}' is a provider alias_id (of provider '{prov}'), not a model group — pick a different group name"
        )
    })
}

/// Port of `_admin_group` — resolve a group name (direct or via
/// `model_group_alias`, never via provider `alias_id`), returning the exact
/// Python 404 message on failure.
fn resolve_admin_group(state: &SharedState, name: &str) -> Result<String, String> {
    if !state.router.group(name).is_empty() {
        return Ok(name.to_string());
    }
    if let Some(conflict) = alias_name_conflict(state, name) {
        return Err(conflict);
    }
    let (gname, adeps) = state.router.resolve_group(name);
    if let Some(g) = gname.filter(|_| !adeps.is_empty()) {
        return Ok(g);
    }
    Err(format!("unknown model group '{name}'"))
}

fn is_py_falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !*b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f == 0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

/// Port of `max(1, int(raw or 1))` — Python `int()` coercion (accepts integer
/// strings with whitespace/sign and truncates floats), `max(1, ...)` clamp.
fn py_weight_int(raw: Option<&Value>) -> Result<i64, ()> {
    let v = raw.filter(|v| !is_py_falsy(v)).unwrap_or(&Value::Null);
    match v {
        Value::Null => Ok(1),
        Value::Bool(_) => Ok(1),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i.max(1))
            } else if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                Ok((f.trunc() as i64).max(1))
            } else {
                Err(())
            }
        }
        Value::String(s) => {
            let t = s.trim();
            let digits = t
                .strip_prefix('+')
                .or_else(|| t.strip_prefix('-'))
                .unwrap_or(t);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(());
            }
            t.parse::<i64>().map(|i| i.max(1)).map_err(|_| ())
        }
        _ => Err(()),
    }
}

fn py_str_list(items: &std::collections::BTreeSet<String>) -> String {
    let inner: Vec<String> = items
        .iter()
        .map(|s| format!("'{}'", s.replace('\'', "\\'")))
        .collect();
    format!("[{}]", inner.join(", "))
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
        .filter(|v| !is_py_falsy(v))
        .and_then(Value::as_str)
        .unwrap_or(&name)
        .trim()
        .to_string();
    let pname = body
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let model_id = body
        .get("model_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if gname.is_empty() || pname.is_empty() || model_id.is_empty() {
        return err(
            400,
            "invalid_request_error",
            "group, provider and model_id are required",
        );
    }
    if !state.router.group_names().contains(&gname) {
        if let Some(conflict) = alias_name_conflict(&state, &gname) {
            return err(400, "invalid_request_error", conflict);
        }
        if state.router.effective_aliases().contains_key(&gname) {
            return err(
                400,
                "invalid_request_error",
                format!(
                    "'{gname}' is a model_group_alias, not a model group — pick a different group name"
                ),
            );
        }
    }
    if model_id.chars().any(char::is_whitespace) {
        return err(
            400,
            "invalid_request_error",
            "model_id must not contain whitespace",
        );
    }
    let Some(acct) = state.router.provider(&pname) else {
        return err(
            404,
            "not_found_error",
            format!("unknown provider '{pname}'"),
        );
    };
    let Ok(weight) = py_weight_int(body.get("weight")) else {
        return err(400, "invalid_request_error", "weight must be an integer");
    };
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
    let dep = Arc::new(dep);
    if let Some(store) = store_of(&state).await {
        if let Err(e) = store
            .add_deployment(
                &gname, &pname, &model_id, weight, None, None, None, None, None,
            )
            .await
        {
            return map_db_err(e);
        }
    }
    state.router.add_deployment(dep.clone());
    state.router.rebuild_cross_provider_pools();
    audit_extra(
        &state,
        &actor.username,
        "deployment.create",
        &format!("{gname}/{pname}/{model_id}"),
        json!({"weight": weight}),
        extra_map(
            json!({"group": gname, "provider": pname, "model_id": model_id, "weight": weight}),
        ),
    )
    .await;
    json_response(
        201,
        json!({"deployment": dep_view(&dep, wiwi_router::monotonic())}),
        &[],
    )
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
    let gname = match resolve_admin_group(&state, &name) {
        Ok(g) => g,
        Err(msg) => return err(404, "not_found_error", msg),
    };
    let pname = q
        .get("provider")
        .map(String::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let model_id = q
        .get("model_id")
        .map(String::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if pname.is_empty() || model_id.is_empty() {
        return err(
            400,
            "invalid_request_error",
            "provider and model_id query params are required",
        );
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
    if let Some(store) = store_of(&state).await {
        if let Err(e) = store.delete_deployment(&gname, &pname, &model_id).await {
            return map_db_err(e);
        }
    }
    state
        .router
        .remove_deployments(&gname, |d| d.id == match_dep.id);
    state.router.rebuild_cross_provider_pools();
    let remaining_nonempty = !state.router.group(&gname).is_empty();
    audit_extra(
        &state,
        &actor.username,
        "deployment.delete",
        &format!("{gname}/{pname}/{model_id}"),
        json!({"group_emptied": !remaining_nonempty}),
        extra_map(json!({"group": gname, "provider": pname, "model_id": model_id, "group_emptied": !remaining_nonempty})),
    )
    .await;
    json_response(
        200,
        json!({"deleted": true, "group": gname, "provider": pname, "model_id": model_id, "group_emptied": !remaining_nonempty}),
        &[],
    )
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
    let gname = match resolve_admin_group(&state, &name) {
        Ok(g) => g,
        Err(msg) => return err(404, "not_found_error", msg),
    };
    let body = match json_body(&state, &headers, "/admin/models", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let strategy_raw = body.get("strategy").filter(|v| !v.is_null());
    let strategy: Option<&str> = match strategy_raw {
        Some(sv) => match sv.as_str() {
            Some(s) if matches!(s, "simple-shuffle" | "least-busy" | "latency-based") => Some(s),
            Some(s) => {
                return err(
                    400,
                    "invalid_request_error",
                    format!("invalid strategy '{s}'"),
                )
            }
            None => {
                return err(
                    400,
                    "invalid_request_error",
                    format!("invalid strategy '{sv}'"),
                )
            }
        },
        None => None,
    };
    let weights_raw = body.get("weights").filter(|v| !v.is_null());
    if let Some(wv) = weights_raw {
        if !wv.is_object() {
            return err(
                400,
                "invalid_request_error",
                "'weights' must be an object mapping deployment ids to weights",
            );
        }
    }

    let mut result = Map::new();
    if let Some(wmap) = weights_raw.and_then(Value::as_object) {
        let deps = state.router.group(&gname);
        let idents: std::collections::HashMap<String, Arc<Deployment>> = deps
            .iter()
            .map(|d| (format!("{}/{}", d.provider.name, d.model_id), d.clone()))
            .collect();
        let unknown: std::collections::BTreeSet<String> = wmap
            .keys()
            .filter(|k| !idents.contains_key(*k))
            .cloned()
            .collect();
        if !unknown.is_empty() {
            return err(
                400,
                "invalid_request_error",
                format!("unknown deployments: {}", py_str_list(&unknown)),
            );
        }
        // Atomic: parse every weight BEFORE any DB or live mutation.
        let mut parsed: Vec<(String, String, String, i64)> = Vec::new();
        for (ident, w) in wmap {
            let Ok(wi) = py_weight_int(Some(w)) else {
                return err(
                    400,
                    "invalid_request_error",
                    format!("weight for '{ident}' must be an integer"),
                );
            };
            let Some(dep) = idents.get(ident) else {
                continue;
            };
            parsed.push((
                ident.clone(),
                dep.provider.name.clone(),
                dep.model_id.clone(),
                wi,
            ));
        }
        // Persist every weight before touching live routing state.
        if let Some(store) = store_of(&state).await {
            for (_, p, m, w) in &parsed {
                if let Err(e) = store.update_deployment_weight(&gname, p, m, *w).await {
                    return err(500, "api_error", format!("failed to persist weight: {e}"));
                }
            }
        }
        let mut applied = Map::new();
        for (ident, p, m, w) in &parsed {
            state.router.update_deployment_weight(&gname, p, m, *w);
            applied.insert(ident.clone(), json!(w));
        }
        result.insert("weights".into(), Value::Object(applied));
    }
    if let Some(strategy) = strategy {
        if let Some(store) = store_of(&state).await {
            if let Err(e) = store
                .set_setting("routing_strategy", &json!(strategy))
                .await
            {
                return err(500, "api_error", format!("failed to persist strategy: {e}"));
            }
        }
        if let Ok(parsed) =
            serde_json::from_value::<wiwi_config::models::RoutingStrategy>(json!(strategy))
        {
            state.router.set_strategy(parsed);
        }
        result.insert("strategy".into(), json!(strategy));
    }
    let weights_updated = result
        .get("weights")
        .and_then(Value::as_object)
        .map_or(0, Map::len);
    audit_extra(
        &state,
        &actor.username,
        "model_group.update",
        &gname,
        Value::Object(result.clone()),
        extra_map(json!({"strategy": strategy, "weights_updated": weights_updated})),
    )
    .await;
    let mut out = Map::new();
    out.insert("group".into(), json!(gname));
    out.extend(result);
    json_response(200, Value::Object(out), &[])
}

// FastAPI `{name:path}` / `{model_id:path}` wrappers on axum `{*rest}` catch-alls:
// group names and model ids routinely contain slashes.

async fn patch_model_group_path(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(rest): Path<String>,
    body: Bytes,
) -> Response {
    // Python `{name:path}` matches `foo/deployments` as group `foo/deployments`.
    patch_model_group(State(state), headers, Path(rest), body).await
}

async fn add_deployment_path(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(rest): Path<String>,
    body: Bytes,
) -> Response {
    let Some(group) = rest.strip_suffix("/deployments").filter(|g| !g.is_empty()) else {
        // Path matched `{name:path}` on the PATCH route with a POST method.
        return method_not_allowed_json();
    };
    add_deployment(State(state), headers, Path(group.to_string()), body).await
}

async fn delete_deployment_path(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(rest): Path<String>,
    q: Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(group) = rest.strip_suffix("/deployments").filter(|g| !g.is_empty()) else {
        return method_not_allowed_json();
    };
    delete_deployment(State(state), headers, Path(group.to_string()), q).await
}

type AliasBatchOutcome = (
    indexmap::IndexMap<String, wiwi_config::models::AliasValue>,
    Map<String, Value>,
    Vec<String>,
);

/// Pure port of `_validate_alias_batch` — atomic validate-then-mutate on the
/// merged alias map. Exact Python validation order and error messages.
fn validate_alias_batch(
    current: &indexmap::IndexMap<String, wiwi_config::models::AliasValue>,
    set_val: Option<&Value>,
    unset_val: Option<&Value>,
    groups: &std::collections::HashSet<String>,
    provider_aliases: &Map<String, Value>,
) -> Result<AliasBatchOutcome, String> {
    use wiwi_config::models::{coerce_alias_value, AliasValue};

    let mut live = current.clone();
    let mut unset_out: Vec<String> = Vec::new();
    if let Some(uv) = unset_val.filter(|v| !is_py_falsy(v)) {
        let Some(arr) = uv.as_array() else {
            return Err("'unset' must be an array of alias keys".to_string());
        };
        for item in arr {
            let Some(k) = item.as_str().filter(|s| !s.is_empty()) else {
                return Err("alias keys must be non-empty strings".to_string());
            };
            if !live.contains_key(k) {
                return Err(format!("unknown alias '{k}'"));
            }
            live.shift_remove(k);
            unset_out.push(k.to_string());
        }
    }

    let empty_map = Map::new();
    let set_map: &Map<String, Value> = match set_val.filter(|v| !is_py_falsy(v)) {
        None => &empty_map,
        Some(v) => v
            .as_object()
            .ok_or_else(|| "'set' must be an object mapping alias -> target".to_string())?,
    };

    let mut coerced: Vec<(String, AliasValue)> = Vec::new();
    for (k, raw) in set_map {
        if k.trim().is_empty() {
            return Err("alias keys must be non-empty strings".to_string());
        }
        if groups.contains(k) {
            return Err(format!(
                "alias '{k}' shadows model group '{k}' — pick a different alias name"
            ));
        }
        if let Some(prov) = provider_aliases.get(k).and_then(Value::as_str) {
            return Err(format!(
                "alias '{k}' collides with provider alias_id '{prov}' — provider aliases win in resolve_group, so this entry would be dead"
            ));
        }
        if let Some(s) = raw.as_str() {
            if s.trim().is_empty() {
                return Err("alias targets must be non-empty strings".to_string());
            }
            if s == k {
                return Err(format!("alias '{k}' points to itself"));
            }
            coerced.push((k.clone(), AliasValue::Str(s.to_string())));
            continue;
        }
        if let Some(m) = raw.as_object() {
            if !m.contains_key("target") {
                return Err(format!("alias '{k}' is missing required 'target'"));
            }
            if let Some(fm) = m.get("force_mapping") {
                if !fm.is_boolean() {
                    return Err(format!("alias '{k}'.force_mapping must be a boolean"));
                }
            }
            if let Some(dn) = m.get("display_name") {
                if !dn.is_null() && !dn.is_string() {
                    return Err(format!("alias '{k}'.display_name must be a string or null"));
                }
            }
            if let Some(fk) = m.get("fork") {
                if !fk.is_boolean() {
                    return Err(format!("alias '{k}'.fork must be a boolean"));
                }
            }
        }
        let Some(entry) = coerce_alias_value(raw) else {
            return Err(format!(
                "alias '{k}' has an invalid value; expected a string or {{target, force_mapping?, display_name?, fork?}}"
            ));
        };
        match &entry {
            AliasValue::Entry(e) => {
                if e.target.trim().is_empty() {
                    return Err(format!("alias '{k}' has empty target"));
                }
                if e.target == *k {
                    return Err(format!("alias '{k}' points to itself"));
                }
                if e.fork {
                    return Err(format!(
                        "alias '{k}' uses fork=true, which is not implemented yet"
                    ));
                }
            }
            AliasValue::Str(s) => {
                if s.trim().is_empty() {
                    return Err("alias targets must be non-empty strings".to_string());
                }
                if s == k {
                    return Err(format!("alias '{k}' points to itself"));
                }
            }
        }
        coerced.push((k.clone(), entry));
    }
    for (k, v) in coerced {
        live.insert(k, v);
    }
    for k in set_map.keys() {
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut name = k.clone();
        loop {
            if !seen.insert(name.clone()) {
                return Err(format!("alias cycle detected starting at '{k}'"));
            }
            let Some(entry) = live.get(&name) else {
                break;
            };
            let nxt = match entry {
                AliasValue::Entry(e) => e.target.clone(),
                AliasValue::Str(s) => s.clone(),
            };
            if nxt == name {
                break;
            }
            name = nxt;
        }
    }
    Ok((live, set_map.clone(), unset_out))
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
    let groups: std::collections::HashSet<String> =
        state.router.group_names().into_iter().collect();
    let provider_aliases: Map<String, Value> = state
        .router
        .alias_map()
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    let (new_live, set_out, unset_out) = match validate_alias_batch(
        &state.router.effective_aliases(),
        body.get("set"),
        body.get("unset"),
        &groups,
        &provider_aliases,
    ) {
        Ok(t) => t,
        Err(msg) => return err(400, "invalid_request_error", msg),
    };

    // Recompute overlay = diff(live vs alias_yaml_base); null = tombstone
    // removing a YAML-defined alias so the unset survives a restart.
    let mut overlay = Map::new();
    {
        let base = state.alias_yaml_base.read().await;
        for (k, v) in base.iter() {
            match new_live.get(k) {
                None => {
                    overlay.insert(k.clone(), Value::Null);
                }
                Some(nv) if !wiwi_config::models::alias_value_eq(nv, v) => {
                    overlay.insert(k.clone(), alias_value_to_json(nv));
                }
                _ => {}
            }
        }
        for (k, v) in new_live.iter() {
            if !base.contains_key(k) {
                overlay.insert(k.clone(), alias_value_to_json(v));
            }
        }
    }

    if let Some(store) = store_of(&state).await {
        if let Err(e) = store
            .set_setting("model_group_alias", &Value::Object(overlay))
            .await
        {
            return err(500, "api_error", format!("failed to persist aliases: {e}"));
        }
    }
    state.router.set_aliases(new_live.clone());
    audit_extra(
        &state,
        &actor.username,
        "aliases.update",
        "model_group_alias",
        json!({"set": set_out, "unset": unset_out}),
        extra_map(json!({"aliases_set": set_out.len(), "aliases_unset": unset_out.len()})),
    )
    .await;
    let dumped: Map<String, Value> = new_live
        .iter()
        .map(|(k, v)| (k.clone(), alias_value_to_json(v)))
        .collect();
    json_response(
        200,
        json!({"aliases": dumped, "set": set_out, "unset": unset_out}),
        &[],
    )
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
    let limit = match query_i64(&q, "limit", 10000) {
        Ok(v) => v.clamp(1, 50000),
        Err(e) => return e,
    };
    let minutes = match query_i64(&q, "minutes", 0) {
        Ok(v) => v.max(0),
        Err(e) => return e,
    };
    let offset = match query_i64(&q, "offset", 0) {
        Ok(v) => v.max(0),
        Err(e) => return e,
    };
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
        let mut evs: Vec<_> = ring
            .into_iter()
            .map(|(_, e)| e)
            .filter(|e| kids.as_ref().is_none_or(|k| k.contains(&e.key_id)))
            .collect();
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
    json_response(
        200,
        json!({"logs": logs}),
        &[("Cache-Control", "no-store".to_string())],
    )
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
        let mut req_sub = logs
            .sse
            .subscribe(wiwi_logging::events::LogStream::Request)
            .await;
        let mut proxy_sub = logs
            .sse
            .subscribe(wiwi_logging::events::LogStream::Proxy)
            .await;
        if tx.send(Ok(b": connected\n\n".to_vec())).await.is_err() {
            return;
        }
        let (mut last_sent, replay_items) = logs
            .sse
            .replay_cursor(wiwi_logging::events::LogStream::Request, last_id)
            .await;
        for (seq, evt) in replay_items {
            if tx
                .send(Ok(wiwi_logging::subsystem::encode_sse(seq, &evt)))
                .await
                .is_err()
            {
                return;
            }
            last_sent = last_sent.max(seq);
        }
        loop {
            // Python `admin_logs.py` races the SSE wait against `state.shutdown_event`
            // so open admin streams close as soon as shutdown begins.
            if state.shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let next = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                futures::future::select(Box::pin(req_sub.rx.recv()), Box::pin(proxy_sub.rx.recv())),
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
    json_response(
        200,
        json!({"logs": logs}),
        &[("Cache-Control", "no-store".to_string())],
    )
}

async fn audit_logs(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let limit: i64 = match query_i64(&q, "limit", 200) {
        Ok(v) => v.clamp(1, 5000),
        Err(e) => return e,
    };
    let logs = if let Some(sink) = state.logs.db_sink() {
        sink.read_audit(limit).await.unwrap_or_default()
    } else {
        state.logs.read_audit(limit as usize).await
    };
    json_response(
        200,
        json!({"logs": logs}),
        &[("Cache-Control", "no-store".to_string())],
    )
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
    let minutes: i64 = match query_i64(&q, "minutes", 60) {
        Ok(v) => v.clamp(0, 43200),
        Err(e) => return e,
    };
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
    json_response(
        200,
        crate::stats::overview(&evs, minutes, wiwi_recovery::wall_clock()),
        &[],
    )
}

/// Port of admin_stats_keys_usage — hourly per-key spend/request series.
async fn stats_keys_usage(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let actor = match require_user(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let hours: i64 = match query_i64(&q, "hours", 24) {
        Ok(v) => v.clamp(1, 720),
        Err(e) => return e,
    };
    let kids = restricted_key_ids(&state, &actor).await;
    if let Some(sink) = state.logs.db_sink() {
        return match sink.read_key_usage(hours, kids.as_deref()).await {
            Ok(v) => json_response(200, Value::Object(v), &[]),
            Err(e) => err(500, "api_error", e.to_string()),
        };
    }
    json_response(
        200,
        serde_json::json!({"bucket_seconds": 3600, "start": 0, "buckets": hours, "keys": {}}),
        &[],
    )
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
    let bucket = q
        .get("bucket")
        .cloned()
        .unwrap_or_else(|| "minute".to_string());
    let metric = q
        .get("metric")
        .cloned()
        .unwrap_or_else(|| "tokens".to_string());
    let minutes: i64 = match query_i64(&q, "minutes", 60) {
        Ok(v) => v.clamp(0, 43200),
        Err(e) => return e,
    };
    if !crate::stats::valid_buckets().contains(&bucket.as_str()) {
        return err(
            400,
            "invalid_request_error",
            format!("unsupported bucket {}", py_str_repr(&bucket)),
        );
    }
    if !crate::stats::VALID_METRICS.contains(&metric.as_str()) {
        return err(
            400,
            "invalid_request_error",
            format!("unsupported metric {}", py_str_repr(&metric)),
        );
    }
    let kids = restricted_key_ids(&state, &actor).await;
    if let Some(sink) = state.logs.db_sink() {
        let bs = crate::stats::bucket_size_for(minutes);
        match sink
            .read_timeseries(bs, &metric, minutes, kids.as_deref())
            .await
        {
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

// -- response cache (admin_cache.py) -----------------------------------------
//
// Stats come from the backend's lifetime counters, never the request-log ring
// buffer. Invalidate validates its scope BEFORE consulting the cache, so a
// scope-less request is a 400 even when caching is off (same as Python).

async fn cache_stats(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let cache = state.response_cache.as_ref();
    let stats = cache.map(|c| c.stats_snapshot()).unwrap_or(Value::Null);
    let singleflight = match state.singleflight.as_ref() {
        Some(sf) => json!({
            "enabled": true,
            "leaders": sf.leaders.load(std::sync::atomic::Ordering::Relaxed),
            "joined": sf.joined.load(std::sync::atomic::Ordering::Relaxed),
            "bypassed": sf.bypassed.load(std::sync::atomic::Ordering::Relaxed),
            "active_flights": sf.active_flights(),
        }),
        None => json!({"enabled": false}),
    };
    json_response(
        200,
        json!({
            "enabled": cache.is_some(),
            "backend": cache.map(|c| c.kind()).unwrap_or("none"),
            "stats": stats,
            "semantic": state.semantic_cache.as_ref()
                .map(|sc| sc.stats_snapshot())
                .unwrap_or_else(|| json!({"enabled": false})),
            "singleflight": singleflight,
        }),
        &[],
    )
}

async fn cache_invalidate(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let tag = q.get("tag").filter(|s| !s.is_empty()).cloned();
    let model = q.get("model").filter(|s| !s.is_empty()).cloned();
    let all = match query_bool(&q, "all", false) {
        Ok(b) => b,
        Err(e) => return e,
    };
    if !all && tag.is_none() && model.is_none() {
        return err(
            400,
            "invalid_request_error",
            "specify tag=<label>, model=<model_name>, or all=true",
        );
    }
    let Some(cache) = state.response_cache.as_ref() else {
        return json_response(
            200,
            json!({"enabled": false, "invalidated": 0, "backend": "none"}),
            &[],
        );
    };
    let (scope, removed) = if all || tag.as_deref() == Some("*") {
        ("all".to_string(), cache.clear().await)
    } else {
        let effective = tag.unwrap_or_else(|| format!("model:{}", model.unwrap_or_default()));
        let removed = cache.delete_by_tag(&effective).await;
        (effective, removed)
    };
    // Semantic vectors reference exact cache keys; dropping the in-memory
    // index on any purge guarantees no dangling semantic pointer.
    if let Some(sc) = state.semantic_cache.as_ref() {
        sc.clear_index();
    }
    audit(
        &state,
        &actor.username,
        "cache.invalidate",
        &scope,
        json!({"removed": removed}),
    )
    .await;
    json_response(
        200,
        json!({
            "enabled": true,
            "backend": cache.kind(),
            "scope": scope,
            "invalidated": removed,
        }),
        &[],
    )
}

// -- pricing -----------------------------------------------------------------

fn entry_to_per_1m(model_id: &str, p: &Map<String, Value>, scope: Option<&str>) -> Value {
    let mut entry = Map::new();
    entry.insert("model_id".into(), json!(model_id));
    entry.insert(
        "input_per_1m".into(),
        json!(round6(
            p.get("input_cost_per_token")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                * 1_000_000.0
        )),
    );
    entry.insert(
        "output_per_1m".into(),
        json!(round6(
            p.get("output_cost_per_token")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                * 1_000_000.0
        )),
    );
    if let Some(scope) = scope {
        entry.insert("provider".into(), json!(scope));
    }
    if let Some(v) = p
        .get("cache_read_input_cost_per_token")
        .and_then(Value::as_f64)
    {
        entry.insert("cache_read_per_1m".into(), json!(round6(v * 1_000_000.0)));
    }
    if let Some(v) = p
        .get("cache_creation_input_cost_per_token")
        .and_then(Value::as_f64)
    {
        entry.insert(
            "cache_creation_per_1m".into(),
            json!(round6(v * 1_000_000.0)),
        );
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
            let mut scope_keys: Vec<&String> = scopes.keys().collect();
            scope_keys.sort();
            let list: Vec<Value> = scope_keys
                .into_iter()
                .map(|scope| {
                    entry_to_per_1m(
                        model_id,
                        scopes
                            .get(scope.as_str())
                            .and_then(Value::as_object)
                            .unwrap_or(&Map::new()),
                        Some(scope),
                    )
                })
                .collect();
            if !list.is_empty() {
                entry
                    .as_object_mut()
                    .expect("entry_to_per_1m returns an object")
                    .insert("scopes".into(), Value::Array(list));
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
    use crate::validation::{finite_float, integer, MAX_INT64};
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
            let mut ptypes = wiwi_provider_types();
            ptypes.sort();
            return err(
                400,
                "invalid_request_error",
                format!(
                    "unknown provider scope {}; expected a configured provider account or one of: {}",
                    py_str_repr(scope),
                    ptypes.join(", ")
                ),
            );
        }
    }
    let body = match json_body(&state, &headers, "/admin/pricing", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let ipt = match finite_float(
        body.get("input_per_1m").unwrap_or(&Value::Null),
        "'input_per_1m'",
        Some(0.0),
        false,
        false,
    ) {
        Ok(v) => v,
        Err(msg) => return err(400, "invalid_request_error", msg),
    };
    let opt = match finite_float(
        body.get("output_per_1m").unwrap_or(&Value::Null),
        "'output_per_1m'",
        Some(0.0),
        false,
        false,
    ) {
        Ok(v) => v,
        Err(msg) => return err(400, "invalid_request_error", msg),
    };

    // Build `entry` from the supplied fields (Python's `entry` dict).
    let mut entry = Map::new();
    entry.insert(
        "input_cost_per_token".into(),
        json!(round12(ipt / 1_000_000.0)),
    );
    entry.insert(
        "output_cost_per_token".into(),
        json!(round12(opt / 1_000_000.0)),
    );
    for (field, target) in [
        ("cache_read_per_1m", "cache_read_input_cost_per_token"),
        (
            "cache_creation_per_1m",
            "cache_creation_input_cost_per_token",
        ),
    ] {
        if let Some(raw) = body.get(field).filter(|v| !v.is_null()) {
            let fname = format!("'{field}'");
            match finite_float(raw, &fname, Some(0.0), false, false) {
                Ok(rate) => {
                    entry.insert(target.into(), json!(round12(rate / 1_000_000.0)));
                }
                Err(msg) => return err(400, "invalid_request_error", msg),
            }
        }
    }
    for field in ["max_input_tokens", "max_output_tokens"] {
        if let Some(raw) = body.get(field).filter(|v| !v.is_null()) {
            let fname = format!("'{field}'");
            match integer(raw, &fname, Some(1), Some(MAX_INT64), false) {
                Ok(v) => {
                    entry.insert(field.into(), json!(v));
                }
                Err(msg) => return err(400, "invalid_request_error", msg),
            }
        }
    }
    if let Some(m) = body.get("mode").and_then(Value::as_str) {
        entry.insert("mode".into(), json!(m));
    }

    let existing: Map<String, Value> = state
        .cost
        .read()
        .prices()
        .get(&model_id)
        .cloned()
        .unwrap_or_default();
    // Python's `was_unpriced` check: a model counts as priced once ANY price
    // exists for it (including a scoped-only one).
    let was_unpriced = match &scope {
        None => !state.cost.read().prices().contains_key(&model_id),
        Some(sc) => !existing
            .get("providers")
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key(sc.as_str())),
    };

    let updated_entry = match &scope {
        None => {
            // Merge rather than replace: keep scoped prices and any base
            // fields not in this update (e.g. prior cache rates).
            let mut merged = existing.clone();
            for (k, v) in &entry {
                merged.insert(k.clone(), v.clone());
            }
            merged
        }
        Some(sc) => {
            let mut updated = existing.clone();
            let mut scopes = existing
                .get("providers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            scopes.insert(sc.clone(), Value::Object(entry.clone()));
            updated.insert("providers".into(), Value::Object(scopes));
            updated
        }
    };

    // Persist BEFORE mutating the live price map (AUDIT #181 rule in Python).
    if let Some(store) = store_of(&state).await {
        let res = match &scope {
            None => {
                let mut base = updated_entry.clone();
                base.remove("providers");
                store.upsert_price(&model_id, &Value::Object(base)).await
            }
            Some(sc) => store.upsert_price_scope(&model_id, sc, &entry).await,
        };
        if let Err(e) = res {
            return err(500, "api_error", format!("failed to persist price: {e}"));
        }
    }

    {
        let mut cost = state.cost.write();
        cost.insert_entry(&model_id, updated_entry);
    }
    let mut diff = Map::new();
    diff.insert("input_per_1m".into(), json!(ipt));
    diff.insert("output_per_1m".into(), json!(opt));
    if scope.as_deref().is_some_and(|s| !s.is_empty()) {
        diff.insert("provider".into(), json!(scope));
    }
    audit_extra(
        &state,
        &actor.username,
        "pricing.update",
        &model_id,
        Value::Object(diff),
        extra_map(json!({
            "model_id": model_id,
            "provider": scope,
            "input_per_1m": ipt,
            "output_per_1m": opt,
        })),
    )
    .await;

    // Retroactive true-up on FIRST pricing of a model or provider scope.
    let mut key_deltas: Vec<(String, f64)> = Vec::new();
    if was_unpriced {
        if let Some(db_sink) = state.logs.db_sink() {
            let rate_for = |provider_name: &str| -> Option<wiwi_logging::RateEntry> {
                let acct = state.router.provider(provider_name);
                let ptype = acct.as_ref().map(|a| a.provider_type.as_str());
                let resolved = state
                    .cost
                    .read()
                    .resolve(&model_id, ptype, Some(provider_name));
                resolved.and_then(|p| {
                    Some(wiwi_logging::RateEntry {
                        input_cost_per_token: p.get("input_cost_per_token")?.as_f64()?,
                        output_cost_per_token: p.get("output_cost_per_token")?.as_f64()?,
                        cache_read_input_cost_per_token: p
                            .get("cache_read_input_cost_per_token")
                            .and_then(Value::as_f64),
                        cache_creation_input_cost_per_token: p
                            .get("cache_creation_input_cost_per_token")
                            .and_then(Value::as_f64),
                    })
                })
            };
            let includes_cached = |provider_type: &str, mid: &str| -> bool {
                !wiwi_providers::registry::speaks_messages(provider_type, mid)
            };
            match db_sink
                .reprice_unpriced_history(&model_id, &rate_for, &includes_cached)
                .await
            {
                Ok(map) => {
                    key_deltas = map.into_iter().collect();
                }
                Err(e) => {
                    state.logs.log_proxy(
                        wiwi_logging::ProxyLevel::Error,
                        format!("retroactive pricing true-up failed: {e}"),
                        "",
                    );
                }
            }
        }
        if !key_deltas.is_empty() {
            if let Some(auth) = state.auth.read().await.clone() {
                for (key_id, delta) in &key_deltas {
                    let _ = auth.apply_spend_trueup(key_id, *delta).await;
                }
            }
            let total: f64 = key_deltas.iter().map(|(_, d)| d).sum();
            state.logs.log_proxy(
                wiwi_logging::ProxyLevel::Info,
                format!(
                    "retroactive pricing applied model_id={model_id} keys={} total_delta={:.6}",
                    key_deltas.len(),
                    total
                ),
                "",
            );
        }
    }

    let mut result = entry_to_per_1m(&model_id, &entry, scope.as_deref());
    let total_delta: f64 = key_deltas.iter().map(|(_, d)| d).sum();
    result
        .as_object_mut()
        .expect("entry_to_per_1m returns an object")
        .insert(
            "retroactive".into(),
            json!({
                "applied": !key_deltas.is_empty(),
                "keys": key_deltas.len(),
                "total_delta": round6(total_delta),
            }),
        );
    json_response(200, result, &[])
}

fn wiwi_provider_types() -> Vec<String> {
    wiwi_config::PROVIDER_TYPES
        .iter()
        .map(|s| s.to_string())
        .collect()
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
            if let Err(e) = store.delete_price_scope(&model_id, &scope).await {
                return err(
                    500,
                    "api_error",
                    format!("failed to delete price scope: {e}"),
                );
            }
        }
        if existed {
            let mut cost = state.cost.write();
            cost.remove_scope(&model_id, &scope);
        }
        audit_extra(
            &state,
            &actor.username,
            "pricing.delete",
            &model_id,
            json!({"provider": scope}),
            extra_map(json!({"model_id": model_id, "provider": scope, "existed": existed})),
        )
        .await;
        return json_response(
            200,
            json!({"deleted": existed, "model_id": model_id, "provider": scope}),
            &[],
        );
    }
    let existed = state.cost.read().prices().contains_key(&model_id);
    if let Some(store) = store_of(&state).await {
        if let Err(e) = store.delete_price(&model_id).await {
            return err(500, "api_error", format!("failed to delete price: {e}"));
        }
    }
    if existed {
        let mut new_cost = wiwi_cost::CostEngine::new(Some(state.cost.read().prices().clone()));
        new_cost.remove(&model_id);
        *state.cost.write() = new_cost;
    }
    audit_extra(
        &state,
        &actor.username,
        "pricing.delete",
        &model_id,
        Value::Null,
        extra_map(json!({"model_id": model_id, "existed": existed})),
    )
    .await;
    json_response(200, json!({"deleted": existed, "model_id": model_id}), &[])
}

async fn get_alert_rules(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    json_response(200, json!({"rules": *state.alert_rules.read().await}), &[])
}

async fn put_alert_rules(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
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
    if let Some(store) = store_of(&state).await {
        if let Err(e) = store
            .set_setting("alert_rules", &Value::Array(rules.clone()))
            .await
        {
            return map_db_err(e);
        }
    }
    *state.alert_rules.write().await = rules.clone();
    audit_extra(
        &state,
        &actor.username,
        "alert_rules.update",
        "*",
        json!({"count": rules.len()}),
        extra_map(json!({"count": rules.len()})),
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
    if let Some(dv) = body.get("disabled") {
        if !dv.is_null() && !dv.is_boolean() {
            return err(400, "invalid_request_error", "disabled must be a boolean");
        }
    }
    let role_val = body.get("role").filter(|v| !v.is_null());
    let role: Option<&str> = role_val.and_then(Value::as_str);
    let disabled = body.get("disabled").and_then(Value::as_bool);
    // Guard + write are one critical section under `user_mutation_lock`.
    let updated = {
        let _guard = state.user_mutation_lock.lock().await;
        if role == Some("user") || disabled == Some(true) {
            let cur = users.get(&uid).await.ok().flatten();
            if cur.is_some_and(|c| c.role == "admin" && !c.disabled) {
                let count = users.count_admins().await.unwrap_or(0);
                if count <= 1 {
                    return err(
                        400,
                        "invalid_request_error",
                        "cannot demote or disable the last admin",
                    );
                }
            }
        }
        if let Some(rv) = role_val {
            if !rv.is_string() {
                return err(
                    400,
                    "invalid_request_error",
                    "role must be 'user' or 'admin'",
                );
            }
        }
        match users.patch(&uid, role, disabled).await {
            Ok(u) => u,
            Err(e) => return map_auth_err(e),
        }
    };
    let Some(updated) = updated else {
        return err(404, "not_found_error", "user not found");
    };
    let mut revoked = 0usize;
    if disabled == Some(true) {
        if let Some(auth) = state.auth.read().await.clone() {
            revoked = auth.expire_keys(Some(&uid), None, 0).await.unwrap_or(0);
        }
        state.pg_bearers.drop_key(&uid);
    }
    audit_extra(
        &state,
        &actor.username,
        "user.update",
        &uid,
        json!({"role": role, "disabled": disabled, "revoked_keys": revoked}),
        extra_map(
            json!({"user_id": uid, "role": role, "disabled": disabled, "revoked_keys": revoked}),
        ),
    )
    .await;
    let mut out = serde_json::to_value(&updated).unwrap_or_else(|_| json!({}));
    out.as_object_mut()
        .expect("UserRecord serializes to an object")
        .insert("revoked_keys".into(), json!(revoked));
    json_response(200, out, &[])
}

// -- backup ------------------------------------------------------------------

fn parse_py_int_literal(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let u = t.strip_prefix(['+', '-']).unwrap_or(t);
    if u.is_empty() {
        return None;
    }
    let b = u.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        if c == b'_'
            && (i == 0
                || i + 1 == b.len()
                || !b[i - 1].is_ascii_digit()
                || !b[i + 1].is_ascii_digit())
        {
            return None;
        }
    }
    let clean: String = t.chars().filter(|c| *c != '_').collect();
    if let Ok(v) = clean.parse::<i64>() {
        return Some(v);
    }
    let core = clean.strip_prefix(['+', '-']).unwrap_or(&clean);
    if !core.is_empty() && core.bytes().all(|c| c.is_ascii_digit()) {
        return Some(if clean.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        });
    }
    None
}

#[allow(clippy::result_large_err)]
fn backup_int_param(
    q: &std::collections::HashMap<String, String>,
    key: &str,
    default: i64,
) -> Result<i64, Response> {
    // Python `int(qp.get(key) or default)` — `""` is falsy so falls to default.
    match q.get(key).filter(|s| !s.is_empty()) {
        None => Ok(default),
        Some(s) => parse_py_int_literal(s).ok_or_else(|| {
            err(
                400,
                "invalid_request_error",
                format!("invalid literal for int() with base 10: {}", py_str_repr(s)),
            )
        }),
    }
}

/// `GET /admin/backup` — whole-gateway JSON export.
///
/// The document shape, section set, redaction and counts all live in
/// `crate::backup`; this handler only owns auth, query parsing and the
/// `no-store` cache header (the payload carries credentials on request).
async fn export_backup(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let audit_started = std::time::Instant::now();
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    if let Some(raw) = q.get("sections").filter(|r| !r.trim().is_empty()) {
        let mut unknown: Vec<&str> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty() && !crate::backup::SECTIONS.contains(s))
            .collect();
        if !unknown.is_empty() {
            unknown.sort();
            return err(
                400,
                "invalid_request_error",
                format!(
                    "unknown backup section(s): {}; valid sections are {}",
                    unknown.join(", "),
                    crate::backup::SECTIONS.join(", ")
                ),
            );
        }
    }
    let sections = match crate::backup::parse_sections(
        q.get("sections").map(String::as_str),
        &crate::backup::default_sections(),
    ) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    let log_days = match backup_int_param(&q, "log_days", 30) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let log_limit = match backup_int_param(&q, "log_limit", 0) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let opts = crate::backup::BuildOptions {
        include_secrets: crate::backup::truthy(q.get("include_secrets")),
        include_bodies: crate::backup::truthy(q.get("include_bodies")),
        sections: sections.clone(),
        log_days,
        log_limit,
    };
    let include_secrets = opts.include_secrets;
    let include_bodies = opts.include_bodies;
    let doc = match crate::backup::build_backup(&state, opts).await {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let counts = doc.get("counts").cloned().unwrap_or_else(|| json!({}));
    audit_extra(
        &state,
        &actor.username,
        "backup.export",
        &sections.join(","),
        counts,
        extra_map(json!({
            "include_secrets": include_secrets,
            "include_bodies": include_bodies,
            "duration_ms": crate::observability::elapsed_ms(audit_started),
        })),
    )
    .await;
    json_response(200, doc, &[("Cache-Control", "no-store".to_string())])
}

/// `POST /admin/backup/import` — merge a backup document into this gateway.
///
/// Validation runs first and writes nothing, so `?dry_run=1` is the same pass
/// without the mutation. Apply is merge-only; the only deletions a document can
/// trigger are source-recorded ones (a `detached` deployment, an alias
/// tombstone). Bulk sections report `{written, failed}` per section.
async fn import_backup(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let audit_started = std::time::Instant::now();
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let limit_mb = {
        let cfg = state.config.read().await;
        (cfg.wiwi_settings.max_request_body_mb as f64 * 4.0).max(200.0)
    };
    let body = match json_body(
        &state,
        &headers,
        "/admin/backup/import",
        body,
        Some(limit_mb),
    )
    .await
    {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    // No `?sections` means "merge what the document carries" (AUDIT #510).
    let sections =
        match crate::backup::parse_import_sections(q.get("sections").map(String::as_str), &body) {
            Ok(s) => s,
            Err(e) => return e.into_response(),
        };
    let plan = match crate::backup::validate_backup(&state, &body, sections.clone()).await {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    if crate::backup::truthy(q.get("dry_run")) {
        return json_response(
            200,
            json!({
                "dry_run": true,
                "sections": plan.sections,
                "counts": plan.summary_counts(),
            }),
            &[],
        );
    }
    let mut result = match crate::backup::apply_backup(&state, &plan).await {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let cline_models = result.remove("cline_default_models");
    if let Some(models_val) = cline_models {
        if sections.iter().any(|s| s == "settings") {
            if let Some(arr) = models_val.as_array() {
                let models: Vec<String> = arr.iter().map(py_str_of).collect();
                apply_cline_defaults(&state, &models).await;
            }
        }
    }
    audit_extra(
        &state,
        &actor.username,
        "backup.import",
        "",
        Value::Object(result.clone()),
        extra_map(json!({
            "sections": sections.len(),
            "duration_ms": crate::observability::elapsed_ms(audit_started),
        })),
    )
    .await;
    json_response(200, Value::Object(result), &[])
}

// -- cline settings ----------------------------------------------------------

#[derive(Default, Clone)]
pub struct ClineModelsCache {
    models: Vec<Value>,
    ts: f64,
}

async fn cline_models(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    let want_refresh = q
        .get("refresh")
        .map(|s| matches!(s.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    if !want_refresh {
        if let Some(c) = state.cline_models_cache.read().await.clone() {
            if wiwi_recovery::wall_clock() - c.ts < 300.0 {
                return json_response(200, json!({"models": c.models}), &[]);
            }
        }
    }
    let mut chosen = None;
    for name in state.router.provider_names() {
        let Some(acct) = state.router.provider(&name) else {
            continue;
        };
        if acct.provider_type != "cline" {
            continue;
        }
        if let Some(key) = acct.keys().into_iter().find(|k| k.available()) {
            chosen = Some((acct, key));
            break;
        }
    }
    let Some((acct, key)) = chosen else {
        return err(
            409,
            "invalid_request_error",
            "no available Cline key — connect a Cline account first",
        );
    };
    let Some(adapter) = fresh_adapter("cline") else {
        return err(500, "api_error", "cline adapter unavailable");
    };
    let url = provider_models_url("cline", &acct.base_url);
    let client = probe_client(15);
    let mut rb = client.get(&url);
    for (k, v) in adapter.headers(&ProviderKeyRef::new(&key.label, &key.secret)) {
        rb = rb.header(k, v);
    }
    let r = match rb.send().await {
        Ok(r) => r,
        Err(e) => {
            return err(
                502,
                "api_connection_error",
                format!("could not reach Cline ({url}): {}", reqwest_exc_name(&e)),
            );
        }
    };
    let status = r.status().as_u16();
    let bytes = r.bytes().await.unwrap_or_default();
    if status != 200 {
        let etype = if status == 429 {
            "rate_limit_error"
        } else if status == 401 || status == 403 {
            "authentication_error"
        } else {
            "api_error"
        };
        return err(
            if status < 500 { status } else { 502 },
            etype,
            format!(
                "Cline returned HTTP {status}: {}",
                text_300(&String::from_utf8_lossy(&bytes))
            ),
        );
    }
    let mut ids = parse_models_response("cline", &bytes);
    ids.sort();
    let models: Vec<Value> = ids.into_iter().map(|id| json!({"id": id})).collect();
    *state.cline_models_cache.write().await = Some(ClineModelsCache {
        models: models.clone(),
        ts: wiwi_recovery::wall_clock(),
    });
    json_response(200, json!({"models": models}), &[])
}

async fn cline_default_models(state: &SharedState) -> Vec<String> {
    match state.config_store().await {
        Some(store) => match store.get_setting("cline_settings:default_models").await {
            Ok(Some(Value::Array(a))) => a.iter().map(py_str_of).collect(),
            _ => Vec::new(),
        },
        None => Vec::new(),
    }
}

async fn get_cline_settings(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    json_response(
        200,
        json!({"default_models": cline_default_models(&state).await}),
        &[],
    )
}

async fn put_cline_settings(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match require_admin(&state, &headers).await {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let body = match json_body(&state, &headers, "/admin/cline/settings", body, None).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let Some(raw) = body.get("default_models").and_then(Value::as_array) else {
        return err(
            400,
            "invalid_request_error",
            "default_models must be a list",
        );
    };
    let mut cleaned: Vec<String> = Vec::new();
    for x in raw {
        let Some(s) = x.as_str() else {
            return err(
                400,
                "invalid_request_error",
                "default_models entries must be strings",
            );
        };
        let mid = s.trim();
        if !mid.is_empty() && !cleaned.iter().any(|c| c == mid) {
            cleaned.push(mid.to_string());
        }
    }
    if cleaned.len() > 32 {
        return err(
            400,
            "invalid_request_error",
            "default_models is capped at 32 entries",
        );
    }
    if let Some(store) = state.config_store().await {
        if let Err(e) = store
            .set_setting("cline_settings:default_models", &json!(cleaned))
            .await
        {
            return map_db_err(e);
        }
    }
    let (applied, skipped) = apply_cline_defaults(&state, &cleaned).await;
    audit_extra(
        &state,
        &actor.username,
        "cline_settings.apply",
        "default_models",
        json!({"applied": applied, "skipped": skipped, "models": cleaned}),
        extra_map(json!({"models": cleaned.len()})),
    )
    .await;
    json_response(
        200,
        json!({
            "default_models": cleaned,
            "applied": applied,
            "skipped": skipped,
        }),
        &[],
    )
}

/// Port of `app.py::_apply_cline_default_models` — ensure a deployment in
/// `cline:<mid>` for EVERY Cline account (not just the first), persist new
/// ones, and report `(applied, skipped)` counts.
async fn apply_cline_defaults(state: &SharedState, models: &[String]) -> (usize, usize) {
    let mut applied = 0;
    let mut skipped = 0;
    let cline_accts: Vec<Arc<ProviderAccount>> = state
        .router
        .providers_snapshot()
        .into_iter()
        .filter(|a| a.provider_type == "cline")
        .collect();
    let store = state.config_store().await;
    for mid in models {
        let gname = format!("cline:{mid}");
        for acct in &cline_accts {
            if state
                .router
                .group(&gname)
                .iter()
                .any(|d| d.provider.name == acct.name && d.model_id == *mid)
            {
                skipped += 1;
                continue;
            }
            let dep = Deployment::new(
                &gname,
                acct.clone(),
                mid,
                1,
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
            if let Some(store) = &store {
                // Best-effort like Python: an existing row is logged and ignored.
                let _ = store
                    .add_deployment(&gname, &acct.name, mid, 1, None, None, None, None, None)
                    .await;
            }
            applied += 1;
        }
    }
    if applied > 0 || skipped > 0 {
        state.router.rebuild_cross_provider_pools();
    }
    (applied, skipped)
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
        let current: Vec<Value> = match store.get_setting("cline_settings:default_models").await {
            Ok(Some(Value::Array(a))) => a,
            _ => Vec::new(),
        };
        let remaining: Vec<Value> = current
            .into_iter()
            .filter(|x| py_str_of(x).trim() != mid)
            .collect();
        if let Err(e) = store
            .set_setting("cline_settings:default_models", &json!(remaining))
            .await
        {
            return map_db_err(e);
        }
    }
    let group = format!("cline:{mid}");
    let cline_deps: Vec<Arc<Deployment>> = state
        .router
        .group(&group)
        .into_iter()
        .filter(|d| d.provider.provider_type == "cline")
        .collect();
    let removed = cline_deps.len();
    if removed > 0 {
        state
            .router
            .remove_deployments(&group, |d| d.provider.provider_type == "cline");
        if let Some(store) = state.config_store().await {
            for d in &cline_deps {
                let _ = store
                    .delete_deployment(&group, &d.provider.name, &d.model_id)
                    .await;
            }
        }
        state.router.rebuild_cross_provider_pools();
    }
    audit_extra(
        &state,
        &actor.username,
        "cline_settings.default_models.delete",
        &mid,
        json!({"removed_deployments": removed}),
        extra_map(json!({"removed_deployments": removed})),
    )
    .await;
    json_response(
        200,
        json!({"deleted": mid, "removed_deployments": removed}),
        &[],
    )
}

#[cfg(test)]
mod alias_batch_tests {
    use super::validate_alias_batch;
    use serde_json::{json, Map, Value};
    use std::collections::HashSet;
    use wiwi_config::models::{AliasValue, ModelAliasEntry};

    fn current() -> indexmap::IndexMap<String, AliasValue> {
        indexmap::indexmap! {
            "yaml-a".to_string() => AliasValue::Str("gpt-4o".to_string()),
        }
    }

    #[test]
    fn unset_unknown_alias_is_rejected_without_mutating_live() {
        let cur = current();
        let err = validate_alias_batch(
            &cur,
            None,
            Some(&json!(["yaml-a", "missing"])),
            &HashSet::new(),
            &Map::new(),
        )
        .unwrap_err();
        assert_eq!(err, "unknown alias 'missing'");
        assert_eq!(cur.len(), 1);
    }

    #[test]
    fn group_shadow_and_provider_alias_collision_messages_match_python() {
        let mut groups = HashSet::new();
        groups.insert("gpt-4o".to_string());
        let err = validate_alias_batch(
            &indexmap::IndexMap::new(),
            Some(&json!({"gpt-4o": "gpt-4o"})),
            None,
            &groups,
            &Map::new(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "alias 'gpt-4o' shadows model group 'gpt-4o' — pick a different alias name"
        );

        let mut pa = Map::new();
        pa.insert("shared".to_string(), Value::String("p1".to_string()));
        let err2 = validate_alias_batch(
            &indexmap::IndexMap::new(),
            Some(&json!({"shared": "gpt-4o"})),
            None,
            &HashSet::new(),
            &pa,
        )
        .unwrap_err();
        assert_eq!(
            err2,
            "alias 'shared' collides with provider alias_id 'p1' — provider aliases win in resolve_group, so this entry would be dead"
        );
    }

    #[test]
    fn rich_entry_validation_and_cycles() {
        let err = validate_alias_batch(
            &indexmap::IndexMap::new(),
            Some(&json!({"a": {"target": "gpt-4o", "fork": true}})),
            None,
            &HashSet::new(),
            &Map::new(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "alias 'a' uses fork=true, which is not implemented yet"
        );

        let err2 = validate_alias_batch(
            &indexmap::IndexMap::new(),
            Some(&json!({"a": "b", "b": "a"})),
            None,
            &HashSet::new(),
            &Map::new(),
        )
        .unwrap_err();
        assert_eq!(err2, "alias cycle detected starting at 'a'");

        let (live, _, _) = validate_alias_batch(
            &indexmap::IndexMap::new(),
            Some(&json!({"a": {"target": "b", "force_mapping": false}})),
            None,
            &HashSet::new(),
            &Map::new(),
        )
        .unwrap();
        assert_eq!(
            live.get("a"),
            Some(&AliasValue::Entry(ModelAliasEntry {
                target: "b".to_string(),
                force_mapping: false,
                display_name: None,
                fork: false,
            }))
        );
    }

    #[test]
    fn type_errors_for_set_and_unset() {
        assert_eq!(
            validate_alias_batch(
                &current(),
                None,
                Some(&json!("x")),
                &HashSet::new(),
                &Map::new()
            )
            .unwrap_err(),
            "'unset' must be an array of alias keys"
        );
        assert_eq!(
            validate_alias_batch(
                &current(),
                Some(&json!([1])),
                None,
                &HashSet::new(),
                &Map::new()
            )
            .unwrap_err(),
            "'set' must be an object mapping alias -> target"
        );
        // Python `or {}` and `or []`: falsy empty containers pass.
        assert!(validate_alias_batch(
            &current(),
            Some(&json!([])),
            Some(&json!({})),
            &HashSet::new(),
            &Map::new()
        )
        .is_ok());
    }
}
