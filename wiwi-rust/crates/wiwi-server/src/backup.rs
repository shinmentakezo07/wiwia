//! Port of `wiwi/server/backup.py` — whole-gateway JSON backup and restore.
//!
//! One document, one pass, every table the admin UI can mutate. The section
//! set, field names, redaction rules, merge-only semantics, and per-row
//! outcome counts mirror the Python reference:
//!
//! * Export reads **live merged router state** for providers/keys/deployments
//!   and **raw DB rows** for users/vkeys/logs/rollups/audit/responses, exactly
//!   as the Python `_export_*` helpers do.
//! * `validate_backup` writes nothing and returns a parsed [`Plan`], so a
//!   rejected document leaves the gateway untouched and `?dry_run=1` is the
//!   same validation for free.
//! * Import is **merge-only**: every section upserts on its natural key and
//!   nothing is deleted — except a `detached` deployment and an `alias: null`
//!   tombstone, both of which record a *source-side* removal.
//!
//! ## Deliberate deviations from the Python
//!
//! * The Python wraps the bulk sections (`logs`/`rollups`/`responses`) in one
//!   outer transaction and each rollup/response row in a `SAVEPOINT`. The
//!   Rust `Db` abstraction has no transaction handle, so every row here is its
//!   own autocommitted statement. That preserves the requirement that matters:
//!   **per-row isolation** and `{written, failed}` counts — one bad row is
//!   rolled back alone and counted, not allowed to abort the section. What is
//!   lost is whole-pass atomicity: a hard failure mid-section does not roll
//!   back rows already written. `logs` still aborts on its first insert error
//!   (the Python raises too), but earlier rows remain committed.
//! * Bulk exports read the tables through direct SQL (`Db::fetch_all`) rather
//!   than the public `read_requests`/`read_audit` readers, which project away
//!   `id` and reshape rows to `public_dict`. Paging is keyset on `id` at 2000
//!   rows, matching `_read_all`.
//! * `model_price_scopes` is a newer table in the Rust port; the export emits
//!   the same `providers` scope map the Python does when scope rows exist.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::response::IntoResponse;
use serde_json::{json, Map, Value};

use wiwi_auth::{coerce_limit, coerce_models, Db, DbRow, SqlVal};
use wiwi_config::models::{
    alias_value_eq, alias_value_to_json, coerce_alias_value, StringMap, PROVIDER_TYPES,
};
use wiwi_router::{default_base_url, Deployment, ProviderAccount, ProviderKey};

use crate::state::{AppState, ConfigStore};

/// Bumped when a section changes shape incompatibly.
pub const BACKUP_VERSION: i64 = 1;

/// Canonical section order. Parents (providers) precede children (keys,
/// deployments, prices) so an interrupted restore still has resolvable refs.
pub const SECTIONS: &[&str] = &[
    "providers",
    "keys",
    "deployments",
    "aliases",
    "settings",
    "prices",
    "users",
    "vkeys",
    "logs",
    "rollups",
    "audit",
    "responses",
];

/// Sections that grow without bound or carry short-lived operational state.
pub const BULK_SECTIONS: &[&str] = &["logs", "rollups", "audit", "responses"];

/// The default export: everything durable, nothing unbounded.
pub fn default_sections() -> Vec<String> {
    SECTIONS
        .iter()
        .filter(|s| !BULK_SECTIONS.contains(*s))
        .map(|s| s.to_string())
        .collect()
}

const PAGE: i64 = 2000;

/// `request_logs` columns the export carries (mirrors `_REQUEST_LOG_COLUMNS`).
const REQUEST_LOG_COLUMNS: &[&str] = &[
    "ts",
    "request_id",
    "surface",
    "key_alias",
    "key_id",
    "model_group",
    "provider",
    "provider_key_label",
    "status",
    "error_code",
    "error_message",
    "tok_in",
    "tok_cached",
    "tok_cache_creation",
    "tok_reasoning",
    "tok_out",
    "usage_estimated",
    "tps",
    "ttft_ms",
    "latency_ms",
    "cost",
    "was_stream",
    "cache_hit",
    "cache_savings",
    "response_cache_hit",
    "attempts",
    "translation_warnings",
];

/// `request_rollups` columns the export carries.
const ROLLUP_COLUMNS: &[&str] = &[
    "bucket_ts",
    "key_id",
    "model_group",
    "provider",
    "serving_model",
    "requests",
    "errors",
    "estimated_requests",
    "cache_hits",
    "tok_in",
    "tok_cached",
    "tok_cache_creation",
    "tok_reasoning",
    "tok_out",
    "cost",
    "cache_savings",
    "tps_sum",
    "tps_count",
    "tps_p95",
    "ttft_p95_ms",
    "latency_p95_ms",
    "p95_hist",
    "unpriced_requests",
    "unpriced_tok_in",
    "unpriced_tok_cached",
    "unpriced_tok_cache_creation",
    "unpriced_tok_out",
];

/// Prompt/completion text columns. Never exported without `include_bodies`.
const BODY_COLUMNS: &[&str] = &["request_body", "response_body"];

/// Settings prefixes whose value is credential-bearing.
const SECRET_SETTING_PREFIXES: &[&str] = &["cline_oauth:", "hermes_oauth:"];

/// Field-name substrings inside an OAuth record that carry a credential.
const SECRET_RECORD_FIELDS: &[&str] = &[
    "refresh_token",
    "accesstoken",
    "access_token",
    "token",
    "secret",
    "password",
    "credential",
];

const ROLLUP_KEY: &[&str] = &[
    "bucket_ts",
    "key_id",
    "model_group",
    "provider",
    "serving_model",
];

const LOG_NUMERIC: &[&str] = &[
    "status",
    "tok_in",
    "tok_cached",
    "tok_cache_creation",
    "tok_reasoning",
    "tok_out",
    "tps",
    "ttft_ms",
    "latency_ms",
    "cost",
    "cache_savings",
];

const PRICE_FIELDS: &[&str] = &[
    "input_cost_per_token",
    "output_cost_per_token",
    "cache_read_input_cost_per_token",
    "cache_creation_input_cost_per_token",
    "max_input_tokens",
    "max_output_tokens",
    "mode",
];

// ---------------------------------------------------------------------------
// error
// ---------------------------------------------------------------------------

/// A backup document was rejected, or a section could not be applied.
///
/// Carries the HTTP status and error type so the thin route handler can render
/// it without this module knowing the dialect error-body shape.
#[derive(Debug, Clone)]
pub struct BackupError {
    pub message: String,
    pub status: u16,
    pub etype: String,
}

impl BackupError {
    pub fn new(message: impl Into<String>) -> Self {
        BackupError {
            message: message.into(),
            status: 400,
            etype: "invalid_request_error".into(),
        }
    }

    pub fn status(message: impl Into<String>, status: u16, etype: &str) -> Self {
        BackupError {
            message: message.into(),
            status,
            etype: etype.into(),
        }
    }
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BackupError {}

impl IntoResponse for BackupError {
    fn into_response(self) -> axum::response::Response {
        crate::errors::APIError::new(
            self.status,
            self.etype,
            self.message,
            wiwi_context::Surface::Chat,
        )
        .into_response()
    }
}

fn db_error(e: sqlx::Error) -> BackupError {
    BackupError::status(e.to_string(), 500, "api_error")
}

// ---------------------------------------------------------------------------
// section parsing / query helpers
// ---------------------------------------------------------------------------

pub fn parse_sections(raw: Option<&str>, default: &[String]) -> Result<Vec<String>, BackupError> {
    let Some(raw) = raw.filter(|r| !r.trim().is_empty()) else {
        return Ok(default.to_vec());
    };
    let wanted: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    for s in &wanted {
        if !SECTIONS.contains(&s.as_str()) {
            return Err(BackupError::new(format!(
                "unknown backup section(s): {s}; valid sections are {}",
                SECTIONS.join(", ")
            )));
        }
    }
    Ok(SECTIONS
        .iter()
        .filter(|s| wanted.iter().any(|w| w == *s))
        .map(|s| s.to_string())
        .collect())
}

/// Resolve the section selection for an IMPORT.
///
/// A named `?sections=` is the selection. With none, the selection is the
/// sections the document actually **carries** — the declared `sections` list
/// is only a hint (AUDIT #510). A document with no recognised section falls
/// back to the defaults.
pub fn parse_import_sections(
    raw: Option<&str>,
    doc: &Map<String, Value>,
) -> Result<Vec<String>, BackupError> {
    if let Some(raw) = raw.filter(|r| !r.trim().is_empty()) {
        return parse_sections(Some(raw), &[]);
    }
    let carried: Vec<String> = SECTIONS
        .iter()
        .filter(|s| match doc.get(**s) {
            None | Some(Value::Null) => false,
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::Object(m)) => !m.is_empty(),
            Some(_) => true,
        })
        .map(|s| s.to_string())
        .collect();
    if !carried.is_empty() {
        return Ok(carried);
    }
    Ok(default_sections())
}

pub fn truthy(raw: Option<&String>) -> bool {
    raw.map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// column introspection and row shaping
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColKind {
    Text,
    Real,
    Int,
}

fn kind_from_decl(decl: &str) -> ColKind {
    let d = decl.to_uppercase();
    if d.contains("INT") {
        ColKind::Int
    } else if d.contains("REAL")
        || d.contains("DOUBLE")
        || d.contains("NUMERIC")
        || d.contains("FLOAT")
        || d.contains("DECIMAL")
    {
        ColKind::Real
    } else {
        ColKind::Text
    }
}

async fn table_columns(db: &Db, table: &str) -> Result<Vec<(String, ColKind)>, BackupError> {
    if db.is_pg() {
        let rows = db
            .fetch_all(
                "SELECT column_name, data_type FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = :t",
                &[("t", SqlVal::text(table))],
            )
            .await
            .map_err(db_error)?;
        Ok(rows
            .iter()
            .map(|r| {
                let name = r.text(0).unwrap_or_default();
                let decl = r.text(1).unwrap_or_default();
                (name, kind_from_decl(&decl))
            })
            .collect())
    } else {
        let sql = format!("PRAGMA table_info({table})");
        let rows = db.fetch_all(&sql, &[]).await.map_err(db_error)?;
        Ok(rows
            .iter()
            .map(|r| {
                let name = r.text(1).unwrap_or_default();
                let decl = r.text(2).unwrap_or_default();
                (name, kind_from_decl(&decl))
            })
            .collect())
    }
}

fn row_to_json(row: &DbRow, idx: usize, kind: ColKind) -> Value {
    match kind {
        ColKind::Text => match row.opt_text(idx) {
            Ok(Some(s)) => Value::String(s),
            _ => Value::Null,
        },
        ColKind::Real => {
            if let Ok(Some(v)) = row.opt_real(idx) {
                json!(v)
            } else if let Ok(Some(v)) = row.opt_num(idx) {
                json!(v)
            } else {
                Value::Null
            }
        }
        ColKind::Int => {
            if let Ok(Some(v)) = row.opt_int(idx) {
                json!(v)
            } else if let Ok(Some(v)) = row.opt_num(idx) {
                json!(v)
            } else {
                Value::Null
            }
        }
    }
}

fn decode_json(value: &Value, default: Value) -> Value {
    match value {
        Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or(default),
        Value::Null => default,
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------------
// export
// ---------------------------------------------------------------------------

pub struct BuildOptions {
    pub include_secrets: bool,
    pub include_bodies: bool,
    pub sections: Vec<String>,
    pub log_days: i64,
    pub log_limit: i64,
}

fn cutoff(log_days: i64) -> Option<f64> {
    if log_days > 0 {
        Some(wiwi_recovery::wall_clock() - log_days as f64 * 86400.0)
    } else {
        None
    }
}

/// Build the backup document.
pub async fn build_backup(state: &AppState, opts: BuildOptions) -> Result<Value, BackupError> {
    let mut doc = Map::new();
    doc.insert("kind".into(), json!("wiwi.backup"));
    doc.insert("version".into(), json!(BACKUP_VERSION));
    doc.insert("exported_at".into(), json!(wiwi_recovery::wall_clock()));
    doc.insert(
        "sections".into(),
        Value::Array(opts.sections.iter().map(|s| json!(s)).collect()),
    );
    doc.insert("include_secrets".into(), json!(opts.include_secrets));
    doc.insert("include_bodies".into(), json!(opts.include_bodies));

    let db = state.db().await;
    let mut truncated: Map<String, Value> = Map::new();
    for section in &opts.sections {
        let value = match section.as_str() {
            "providers" => export_providers(state),
            "keys" => export_keys(state, opts.include_secrets),
            "deployments" => export_deployments(state),
            "aliases" => export_aliases(state).await,
            "settings" => export_settings(state, db.as_ref(), opts.include_secrets).await?,
            "prices" => export_prices(state).await?,
            "users" => export_users(db.as_ref()).await?,
            "vkeys" => export_vkeys(db.as_ref()).await?,
            "logs" => {
                let (rows, dropped) = export_logs(
                    db.as_ref(),
                    opts.include_bodies,
                    cutoff(opts.log_days),
                    opts.log_limit,
                )
                .await?;
                if dropped > 0 {
                    truncated.insert("request_logs".into(), json!(dropped));
                }
                let mut m = Map::new();
                m.insert("request_logs".into(), Value::Array(rows));
                Value::Object(m)
            }
            "rollups" => {
                let rows = export_rollups(db.as_ref(), cutoff(opts.log_days)).await?;
                let mut m = Map::new();
                m.insert("request_rollups".into(), Value::Array(rows));
                Value::Object(m)
            }
            "audit" => {
                let rows = export_audit(db.as_ref()).await?;
                let mut m = Map::new();
                m.insert("audit_logs".into(), Value::Array(rows));
                Value::Object(m)
            }
            "responses" => {
                let rows = export_responses(db.as_ref()).await?;
                let mut m = Map::new();
                m.insert("stored_responses".into(), Value::Array(rows));
                Value::Object(m)
            }
            _ => continue,
        };
        doc.insert(section.clone(), value);
    }
    if !truncated.is_empty() {
        doc.insert("truncated".into(), Value::Object(truncated));
    }
    let counts = section_counts(&doc);
    doc.insert("counts".into(), Value::Object(counts));
    Ok(Value::Object(doc))
}

fn section_counts(doc: &Map<String, Value>) -> Map<String, Value> {
    let mut counts = Map::new();
    for section in SECTIONS {
        let Some(value) = doc.get(*section) else {
            continue;
        };
        match value {
            Value::Object(m) => {
                let inner: Map<String, Value> = m
                    .iter()
                    .filter(|(_, v)| v.is_array())
                    .map(|(k, v)| (k.clone(), json!(v.as_array().map(|a| a.len()).unwrap_or(0))))
                    .collect();
                counts.insert((*section).to_string(), Value::Object(inner));
            }
            Value::Array(a) => {
                counts.insert((*section).to_string(), json!(a.len()));
            }
            _ => {
                counts.insert((*section).to_string(), json!(0));
            }
        }
    }
    counts
}

fn export_providers(state: &AppState) -> Value {
    let mut accts = state.router.providers_snapshot();
    accts.sort_by(|a, b| a.name.cmp(&b.name));
    let out: Vec<Value> = accts
        .iter()
        .map(|acct| {
            let headers: Map<String, Value> = acct
                .extra_headers
                .iter()
                .map(|(k, v)| (k.clone(), json!(v)))
                .collect();
            json!({
                "name": acct.name,
                "provider_type": acct.provider_type,
                "base_url": acct.base_url,
                "timeout_s": acct.timeout_s,
                "extra_headers": Value::Object(headers),
                "round_robin": acct.round_robin,
                "enabled": acct.enabled,
                "alias_id": acct.alias_id.lock().clone(),
            })
        })
        .collect();
    Value::Array(out)
}

fn export_keys(state: &AppState, include_secrets: bool) -> Value {
    let mut names = state.router.provider_names();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        let Some(acct) = state.router.provider(&name) else {
            continue;
        };
        for k in acct.keys() {
            let carries_secret = include_secrets && !k.secret.trim().is_empty();
            let mut entry = Map::new();
            entry.insert("provider_name".into(), json!(name));
            entry.insert("label".into(), json!(k.label));
            if carries_secret {
                entry.insert("secret".into(), json!(k.secret));
            }
            entry.insert("weight".into(), json!(k.weight));
            entry.insert("enabled".into(), json!(k.enabled));
            out.push(Value::Object(entry));
        }
    }
    Value::Array(out)
}

fn export_deployments(state: &AppState) -> Value {
    let mut groups = state.router.groups_snapshot();
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Vec::new();
    for (gname, deps) in groups {
        for d in deps {
            let mut entry = Map::new();
            entry.insert("group_name".into(), json!(gname));
            entry.insert("provider_name".into(), json!(d.provider.name));
            entry.insert("model_id".into(), json!(d.model_id));
            entry.insert("weight".into(), json!(d.weight));
            if let Some(v) = d.rpm {
                entry.insert("rpm".into(), json!(v));
            }
            if let Some(v) = d.tpm {
                entry.insert("tpm".into(), json!(v));
            }
            if let Some(v) = d.timeout {
                entry.insert("timeout".into(), json!(v));
            }
            if let Some(v) = d.max_tokens {
                entry.insert("max_tokens".into(), json!(v));
            }
            entry.insert("prompt_cache".into(), json!(d.prompt_cache));
            out.push(Value::Object(entry));
        }
    }
    Value::Array(out)
}

/// The admin-owned alias overlay: effective live map diffed against the
/// YAML base. A `null` is a tombstone for a YAML alias an admin removed.
async fn export_aliases(state: &AppState) -> Value {
    let base = state
        .config
        .read()
        .await
        .router_settings
        .model_group_alias
        .clone();
    let live = state.router.aliases_snapshot();
    Value::Object(alias_overlay(&base, &live))
}

fn alias_overlay(
    base: &wiwi_config::models::AliasMap,
    live: &wiwi_config::models::AliasMap,
) -> Map<String, Value> {
    let mut overlay = Map::new();
    for (k, v) in base {
        match live.get(k) {
            None => {
                overlay.insert(k.clone(), Value::Null);
            }
            Some(lv) => {
                if !alias_value_eq(lv, v) {
                    overlay.insert(k.clone(), alias_value_to_json(lv));
                }
            }
        }
    }
    for (k, v) in live {
        if !base.contains_key(k) {
            overlay.insert(k.clone(), alias_value_to_json(v));
        }
    }
    overlay
}

async fn export_settings(
    state: &AppState,
    db: Option<&Db>,
    include_secrets: bool,
) -> Result<Value, BackupError> {
    let _ = state;
    let Some(db) = db else {
        return Ok(Value::Object(Map::new()));
    };
    let rows = db
        .fetch_all("SELECT key, value FROM settings ORDER BY key", &[])
        .await
        .map_err(db_error)?;
    let mut out = Map::new();
    for r in &rows {
        let key = r.text(0).unwrap_or_default();
        if key == "model_group_alias" {
            continue;
        }
        let raw = r.opt_text(1).unwrap_or(None).unwrap_or_default();
        let value = if raw.is_empty() {
            Value::Null
        } else {
            serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null)
        };
        if is_secret_setting_key(&key) && !include_secrets {
            out.insert(key, redact_oauth(&value));
        } else {
            out.insert(key, value);
        }
    }
    Ok(Value::Object(out))
}

fn is_secret_setting_key(key: &str) -> bool {
    SECRET_SETTING_PREFIXES.iter().any(|p| key.starts_with(p))
}

fn redact_oauth(value: &Value) -> Value {
    let Some(obj) = value.as_object() else {
        // Scalar/absent record: the Python reduces it to a connection flag and
        // adds no `redacted` marker (there was nothing field-shaped to strip).
        let connected = match value {
            Value::Null | Value::Bool(false) => false,
            Value::Bool(true) => true,
            Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
        };
        return json!({ "connected": connected });
    };
    let mut redacted = Map::new();
    for (k, v) in obj {
        let lowered = k.to_lowercase();
        if SECRET_RECORD_FIELDS.iter().any(|f| lowered.contains(f)) {
            continue;
        }
        redacted.insert(k.clone(), v.clone());
    }
    redacted.insert("connected".into(), json!(true));
    redacted.insert("redacted".into(), json!(true));
    Value::Object(redacted)
}

async fn export_prices(state: &AppState) -> Result<Value, BackupError> {
    let Some(store) = state.config_store().await else {
        return Ok(Value::Array(Vec::new()));
    };
    let scopes = store.load_price_scopes().await.unwrap_or_default();
    let mut scopes_by_model: HashMap<String, Map<String, Value>> = HashMap::new();
    for (model_id, scope, rates) in scopes {
        scopes_by_model
            .entry(model_id)
            .or_default()
            .insert(scope, Value::Object(rates));
    }
    let mut out = Vec::new();
    for (model_id, entry) in store.load_prices().await.unwrap_or_default() {
        let mut obj = entry.as_object().cloned().unwrap_or_default();
        obj.insert("model_id".into(), json!(model_id));
        if let Some(scoped) = scopes_by_model.remove(&model_id) {
            obj.insert("providers".into(), Value::Object(scoped));
        }
        out.push(Value::Object(obj));
    }
    Ok(Value::Array(out))
}

async fn export_users(db: Option<&Db>) -> Result<Value, BackupError> {
    let Some(db) = db else {
        return Ok(Value::Array(Vec::new()));
    };
    let rows = db
        .fetch_all(
            "SELECT id, username, password_hash, role, disabled, created_at, updated_at \
             FROM users ORDER BY username",
            &[],
        )
        .await
        .map_err(db_error)?;
    let out: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.text(0).unwrap_or_default(),
                "username": r.text(1).unwrap_or_default(),
                "password_hash": r.text(2).unwrap_or_default(),
                "role": r.text(3).unwrap_or_default(),
                "disabled": r.int(4).unwrap_or(0) != 0,
                "created_at": r.real(5).unwrap_or(0.0),
                "updated_at": r.real(6).unwrap_or(0.0),
            })
        })
        .collect();
    Ok(Value::Array(out))
}

async fn export_vkeys(db: Option<&Db>) -> Result<Value, BackupError> {
    let Some(db) = db else {
        return Ok(Value::Array(Vec::new()));
    };
    let rows = db
        .fetch_all(
            "SELECT id, key_hash, key_alias, models, max_budget, spend_to_date, \
             budget_reserved, rpm, tpm, expires_at, disabled, owner_id, priority, \
             created_at, updated_at FROM vkeys ORDER BY created_at",
            &[],
        )
        .await
        .map_err(db_error)?;
    let out: Vec<Value> = rows
        .iter()
        .map(|r| {
            let models_raw = r.opt_text(3).unwrap_or(None).unwrap_or_default();
            let models: Value = if models_raw.is_empty() {
                json!([])
            } else {
                serde_json::from_str(&models_raw).unwrap_or(json!([]))
            };
            json!({
                "id": r.text(0).unwrap_or_default(),
                "key_hash": r.text(1).unwrap_or_default(),
                "key_alias": r.text(2).unwrap_or_default(),
                "models": models,
                "max_budget": r.opt_real(4).unwrap_or(None),
                "spend_to_date": r.real(5).unwrap_or(0.0),
                "budget_reserved": r.real(6).unwrap_or(0.0),
                "rpm": r.opt_int(7).unwrap_or(None),
                "tpm": r.opt_int(8).unwrap_or(None),
                "expires_at": r.opt_real(9).unwrap_or(None),
                "disabled": r.int(10).unwrap_or(0) != 0,
                "owner_id": r.opt_text(11).unwrap_or(None),
                "priority": r.opt_text(12).unwrap_or(None),
                "created_at": r.real(13).unwrap_or(0.0),
                "updated_at": r.real(14).unwrap_or(0.0),
            })
        })
        .collect();
    Ok(Value::Array(out))
}

async fn export_logs(
    db: Option<&Db>,
    include_bodies: bool,
    ts_cutoff: Option<f64>,
    limit: i64,
) -> Result<(Vec<Value>, i64), BackupError> {
    let Some(db) = db else {
        return Ok((Vec::new(), 0));
    };
    let present = table_columns(db, "request_logs").await?;
    let present_names: HashSet<&str> = present.iter().map(|(n, _)| n.as_str()).collect();
    let mut wanted: Vec<&str> = REQUEST_LOG_COLUMNS
        .iter()
        .copied()
        .filter(|c| present_names.contains(c))
        .collect();
    if !include_bodies {
        wanted.retain(|c| !BODY_COLUMNS.contains(c));
    }
    let (mut rows, truncated) = read_all(
        db,
        "request_logs",
        &wanted,
        &present,
        ts_cutoff,
        "ts",
        limit,
    )
    .await?;
    for row in &mut rows {
        for k in ["attempts", "translation_warnings"] {
            if let Some(v) = row.get(k).cloned() {
                row.insert(k.into(), decode_json(&v, json!([])));
            }
        }
        for k in [
            "usage_estimated",
            "was_stream",
            "cache_hit",
            "response_cache_hit",
        ] {
            if let Some(v) = row.get(k).cloned() {
                if !v.is_null() {
                    let b = v
                        .as_i64()
                        .map(|n| n != 0)
                        .unwrap_or_else(|| v.as_bool().unwrap_or(false));
                    row.insert(k.into(), json!(b));
                }
            }
        }
    }
    Ok((rows.into_iter().map(Value::Object).collect(), truncated))
}

async fn export_rollups(
    db: Option<&Db>,
    ts_cutoff: Option<f64>,
) -> Result<Vec<Value>, BackupError> {
    let Some(db) = db else { return Ok(Vec::new()) };
    let present = table_columns(db, "request_rollups").await?;
    let present_names: HashSet<&str> = present.iter().map(|(n, _)| n.as_str()).collect();
    let wanted: Vec<&str> = ROLLUP_COLUMNS
        .iter()
        .copied()
        .filter(|c| present_names.contains(c))
        .collect();
    let (mut rows, _) = read_all(
        db,
        "request_rollups",
        &wanted,
        &present,
        ts_cutoff,
        "bucket_ts",
        0,
    )
    .await?;
    for row in &mut rows {
        if let Some(v) = row.get("p95_hist").cloned() {
            row.insert("p95_hist".into(), decode_json(&v, json!({})));
        }
    }
    Ok(rows.into_iter().map(Value::Object).collect())
}

async fn export_audit(db: Option<&Db>) -> Result<Vec<Value>, BackupError> {
    let Some(db) = db else { return Ok(Vec::new()) };
    let cols = ["id", "ts", "actor", "action", "target", "diff"];
    let present = table_columns(db, "audit_logs").await?;
    let (mut rows, _) = read_all(db, "audit_logs", &cols, &present, None, "ts", 0).await?;
    for row in &mut rows {
        if let Some(v) = row.get("diff").cloned() {
            row.insert("diff".into(), decode_json(&v, json!({})));
        }
    }
    Ok(rows.into_iter().map(Value::Object).collect())
}

async fn export_responses(db: Option<&Db>) -> Result<Vec<Value>, BackupError> {
    let Some(db) = db else { return Ok(Vec::new()) };
    let cols = [
        "id",
        "created_at",
        "key_id",
        "surface",
        "model_group",
        "input_json",
        "output_json",
    ];
    let present = table_columns(db, "stored_responses").await?;
    let (rows, _) = read_all(
        db,
        "stored_responses",
        &cols,
        &present,
        None,
        "created_at",
        0,
    )
    .await?;
    Ok(rows.into_iter().map(Value::Object).collect())
}

/// Every row of *table*, one bounded page at a time, keyset on `id`.
///
/// Returns `(rows, truncated)`; *truncated* is rows dropped by *limit*.
async fn read_all(
    db: &Db,
    table: &str,
    wanted: &[&str],
    present: &[(String, ColKind)],
    ts_cutoff: Option<f64>,
    ts_col: &str,
    limit: i64,
) -> Result<(Vec<Map<String, Value>>, i64), BackupError> {
    let kind_of = |name: &str| -> ColKind {
        present
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, k)| *k)
            .unwrap_or(ColKind::Text)
    };
    let present_names: HashSet<&str> = present.iter().map(|(n, _)| n.as_str()).collect();
    let usable: Vec<(&str, ColKind)> = wanted
        .iter()
        .copied()
        .filter(|c| present_names.contains(c))
        .map(|c| (c, kind_of(c)))
        .collect();
    if usable.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let has_id = present_names.contains("id");
    let strip_id = has_id && !usable.iter().any(|(n, _)| *n == "id");
    let mut select: Vec<(&str, ColKind)> = Vec::new();
    if strip_id {
        select.push(("id", ColKind::Int));
    }
    select.extend(usable.iter().copied());
    let col_sql = select
        .iter()
        .map(|(n, _)| *n)
        .collect::<Vec<_>>()
        .join(", ");

    let mut out: Vec<Map<String, Value>> = Vec::new();
    let mut cursor: Option<i64> = None;
    let mut offset: i64 = 0;
    loop {
        let remaining = if limit > 0 {
            limit - out.len() as i64
        } else {
            i64::MAX
        };
        if remaining <= 0 {
            let total = count_where(db, table, ts_cutoff, ts_col, &present_names).await?;
            let dropped = (total - out.len() as i64).max(0);
            return Ok((out, dropped));
        }
        let page = remaining.min(PAGE);
        let mut wheres: Vec<String> = Vec::new();
        let mut params: Vec<(String, SqlVal)> = Vec::new();
        if ts_cutoff.is_some() && present_names.contains(ts_col) {
            wheres.push(format!("{ts_col} >= :cutoff"));
            params.push(("cutoff".into(), SqlVal::Real(ts_cutoff)));
        }
        if has_id {
            if let Some(c) = cursor {
                wheres.push("id > :cursor".into());
                params.push(("cursor".into(), SqlVal::Int(Some(c))));
            }
        }
        params.push(("lim".into(), SqlVal::Int(Some(page))));
        let mut sql = format!("SELECT {col_sql} FROM {table}");
        if !wheres.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&wheres.join(" AND "));
        }
        if has_id {
            sql.push_str(" ORDER BY id LIMIT :lim");
        } else {
            sql.push_str(" LIMIT :lim OFFSET :off");
            params.push(("off".into(), SqlVal::Int(Some(offset))));
        }
        let pref: Vec<(&str, SqlVal)> = params
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        let rows = db.fetch_all(&sql, &pref).await.map_err(db_error)?;
        if rows.is_empty() {
            return Ok((out, 0));
        }
        let offset_in_row = if strip_id { 1 } else { 0 };
        let mut last_id: Option<i64> = None;
        for r in &rows {
            let mut m = Map::new();
            for (i, (name, kind)) in usable.iter().enumerate() {
                m.insert(
                    (*name).to_string(),
                    row_to_json(r, i + offset_in_row, *kind),
                );
            }
            if strip_id {
                last_id = r.opt_int(0).ok().flatten();
            }
            out.push(m);
        }
        offset += rows.len() as i64;
        if rows.len() < page as usize {
            return Ok((out, 0));
        }
        match last_id {
            Some(id) => cursor = Some(id),
            None => return Ok((out, 0)),
        }
    }
}

async fn count_where(
    db: &Db,
    table: &str,
    ts_cutoff: Option<f64>,
    ts_col: &str,
    present_names: &HashSet<&str>,
) -> Result<i64, BackupError> {
    let mut sql = format!("SELECT COUNT(*) FROM {table}");
    let mut params: Vec<(&str, SqlVal)> = Vec::new();
    if ts_cutoff.is_some() && present_names.contains(ts_col) {
        sql.push_str(&format!(" WHERE {ts_col} >= :cutoff"));
        params.push(("cutoff", SqlVal::Real(ts_cutoff)));
    }
    let row = db.fetch_optional(&sql, &params).await.map_err(db_error)?;
    Ok(row
        .map(|r| r.opt_int(0).unwrap_or(None).unwrap_or(0))
        .unwrap_or(0))
}

// ---------------------------------------------------------------------------
// validation
// ---------------------------------------------------------------------------

/// Top-level document keys a restore understands.
fn known_doc_keys() -> HashSet<&'static str> {
    let mut s: HashSet<&'static str> = [
        "kind",
        "version",
        "exported_at",
        "sections",
        "include_secrets",
        "include_bodies",
        "truncated",
        "counts",
        "meta",
    ]
    .into_iter()
    .collect();
    for k in SECTIONS {
        s.insert(*k);
    }
    s
}

/// A validated import plan: parsed sections plus their row counts.
#[derive(Debug)]
pub struct Plan {
    pub sections: Vec<String>,
    pub counts: Map<String, Value>,
    pub providers: Vec<Map<String, Value>>,
    pub keys: Vec<Map<String, Value>>,
    pub deployments: Vec<Map<String, Value>>,
    pub aliases: Map<String, Value>,
    pub settings: Map<String, Value>,
    pub prices: Vec<Map<String, Value>>,
    pub users: Vec<Map<String, Value>>,
    pub vkeys: Vec<Map<String, Value>>,
    pub logs: Vec<Map<String, Value>>,
    pub rollups: Vec<Map<String, Value>>,
    pub audit: Vec<Map<String, Value>>,
    pub responses: Vec<Map<String, Value>>,
    pub cline_default_models: Option<Vec<String>>,
}

impl Plan {
    /// Per-section counts for the *selected* sections — the console's preview.
    pub fn summary_counts(&self) -> Map<String, Value> {
        self.counts
            .iter()
            .filter(|(k, _)| self.sections.contains(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

fn section_list(
    doc: &Map<String, Value>,
    key: &str,
    required: bool,
) -> Result<Vec<Value>, BackupError> {
    match doc.get(key) {
        None | Some(Value::Null) => {
            if required {
                Err(BackupError::new(format!(
                    "'{key}' must be a non-empty list"
                )))
            } else {
                Ok(Vec::new())
            }
        }
        Some(Value::Array(a)) => {
            if required && a.is_empty() {
                Err(BackupError::new(format!(
                    "'{key}' must be a non-empty list"
                )))
            } else {
                Ok(a.clone())
            }
        }
        Some(_) => Err(BackupError::new(format!("'{key}' must be a list"))),
    }
}

fn object_section(doc: &Map<String, Value>, key: &str) -> Result<Map<String, Value>, BackupError> {
    match doc.get(key) {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(m)) => Ok(m.clone()),
        Some(_) => Err(BackupError::new(format!("'{key}' must be a JSON object"))),
    }
}

fn req_str(value: Option<&Value>, field: &str) -> Result<String, BackupError> {
    match value {
        None | Some(Value::Null) => Err(BackupError::new(format!("{field} is required"))),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                Err(BackupError::new(format!("{field} is required")))
            } else {
                Ok(t.to_string())
            }
        }
        Some(_) => Err(BackupError::new(format!("{field} must be a string"))),
    }
}

fn opt_str(value: Option<&Value>, field: &str) -> Result<Option<String>, BackupError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
        Some(_) => Err(BackupError::new(format!("{field} must be a string"))),
    }
}

fn as_int(value: &Value, field: &str) -> Result<i64, BackupError> {
    match value {
        Value::Bool(_) => Err(BackupError::new(format!("{field} must be a number"))),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .ok_or_else(|| BackupError::new(format!("{field} must be an integer"))),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| BackupError::new(format!("{field} must be an integer"))),
        _ => Err(BackupError::new(format!("{field} must be a number"))),
    }
}

fn as_float(value: &Value, field: &str) -> Result<f64, BackupError> {
    match value {
        Value::Bool(_) => Err(BackupError::new(format!("{field} must be a number"))),
        Value::Number(n) => Ok(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| BackupError::new(format!("{field} must be a number"))),
        _ => Err(BackupError::new(format!("{field} must be a number"))),
    }
}

fn opt_float(value: Option<&Value>, field: &str) -> Result<Option<f64>, BackupError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(as_float(v, field)?)),
    }
}

fn opt_int_field(value: Option<&Value>, field: &str) -> Result<Option<i64>, BackupError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(as_int(v, field)?)),
    }
}

fn bool_field(value: Option<&Value>, field: &str, default: bool) -> Result<bool, BackupError> {
    match value {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(BackupError::new(format!("{field} must be a boolean"))),
    }
}

fn opt_bool_field(value: Option<&Value>, field: &str) -> Result<Option<bool>, BackupError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(BackupError::new(format!("{field} must be a boolean"))),
    }
}

fn interpolate_base_url(value: Option<&Value>) -> Option<Value> {
    match value {
        Some(Value::String(s)) if s.starts_with("os.environ/") => {
            let name = &s["os.environ/".len()..];
            Some(Value::String(std::env::var(name).unwrap_or_default()))
        }
        other => other.cloned(),
    }
}

/// Parse and check a backup document; writes nothing.
pub async fn validate_backup(
    state: &AppState,
    doc: &Map<String, Value>,
    sections: Vec<String>,
) -> Result<Plan, BackupError> {
    if let Some(kind) = doc.get("kind") {
        if !kind.is_null() && kind.as_str() != Some("wiwi.backup") {
            return Err(BackupError::new(format!(
                "not a wiwi backup document (kind={kind:?})"
            )));
        }
    }
    let version = doc.get("version").and_then(Value::as_i64);
    if version != Some(BACKUP_VERSION) {
        return Err(BackupError::new(format!(
            "unsupported backup version {}; this build reads version {}",
            doc.get("version")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "null".into()),
            BACKUP_VERSION
        )));
    }
    let known = known_doc_keys();
    let mut unknown: Vec<String> = doc
        .keys()
        .filter(|k| !known.contains(k.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(BackupError::new(format!(
            "unrecognized backup field(s): {}",
            unknown.join(", ")
        )));
    }

    let providers = validate_providers(state, doc)?;
    let keys = validate_keys(state, doc, &providers)?;
    let deployments = validate_deployments(state, doc, &providers)?;
    let aliases = validate_aliases(doc)?;
    let (settings, cline_default_models) = validate_settings(doc)?;
    let prices = validate_prices(state, doc, &providers)?;
    let users = validate_users(doc)?;
    let vkeys = validate_vkeys(state, doc).await?;
    let logs = validate_logs(doc)?;
    let rollups = validate_rollups(doc)?;
    let audit = validate_audit(doc)?;
    let responses = validate_responses(doc)?;

    let mut counts = Map::new();
    counts.insert("providers".into(), json!(providers.len()));
    counts.insert("keys".into(), json!(keys.len()));
    counts.insert("deployments".into(), json!(deployments.len()));
    counts.insert("aliases".into(), json!(aliases.len()));
    counts.insert("settings".into(), json!(settings.len()));
    counts.insert("prices".into(), json!(prices.len()));
    counts.insert("users".into(), json!(users.len()));
    counts.insert("vkeys".into(), json!(vkeys.len()));
    counts.insert("logs".into(), json!({"request_logs": logs.len()}));
    counts.insert("rollups".into(), json!({"request_rollups": rollups.len()}));
    counts.insert("audit".into(), json!({"audit_logs": audit.len()}));
    counts.insert(
        "responses".into(),
        json!({"stored_responses": responses.len()}),
    );

    Ok(Plan {
        sections,
        counts,
        providers,
        keys,
        deployments,
        aliases,
        settings,
        prices,
        users,
        vkeys,
        logs,
        rollups,
        audit,
        responses,
        cline_default_models,
    })
}

fn future_providers(state: &AppState, imported: &HashSet<String>) -> HashSet<String> {
    let mut set: HashSet<String> = state.router.provider_names().into_iter().collect();
    set.extend(imported.iter().cloned());
    set
}

fn validate_providers(
    state: &AppState,
    doc: &Map<String, Value>,
) -> Result<Vec<Map<String, Value>>, BackupError> {
    let raw = section_list(doc, "providers", false)?;
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (i, entry) in raw.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            return Err(BackupError::new(format!(
                "providers[{i}] is not a JSON object"
            )));
        };
        let name = req_str(obj.get("name"), &format!("providers[{i}].name"))?;
        if !seen.insert(name.clone()) {
            return Err(BackupError::new(format!(
                "duplicate provider {name:?} in backup"
            )));
        }
        let ptype = req_str(
            obj.get("provider_type"),
            &format!("providers[{i}].provider_type"),
        )?;
        if !PROVIDER_TYPES.contains(&ptype.as_str()) {
            return Err(BackupError::new(format!(
                "providers[{i}]: unsupported provider type {ptype:?}"
            )));
        }
        let raw_url = interpolate_base_url(obj.get("base_url"));
        if let Some(v) = &raw_url {
            if !v.is_null() && !v.is_string() {
                return Err(BackupError::new(format!(
                    "providers[{i}].base_url must be a string"
                )));
            }
        }
        let url_str = raw_url
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let base_url = if url_str.is_empty() {
            default_base_url(&ptype)
        } else {
            url_str
        };
        if base_url.is_empty() {
            return Err(BackupError::new(format!(
                "providers[{i}]: base_url is required for type {ptype:?}"
            )));
        }
        let timeout_s = match obj.get("timeout_s") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let t = as_float(v, &format!("providers[{i}].timeout_s"))?;
                if t <= 0.0 {
                    return Err(BackupError::new(format!(
                        "providers[{i}].timeout_s must be positive"
                    )));
                }
                Some(t)
            }
        };
        let extra_headers = match obj.get("extra_headers") {
            None | Some(Value::Null) => None,
            Some(Value::Object(m)) => {
                for (k, v) in m {
                    if !v.is_string() {
                        return Err(BackupError::new(format!(
                            "providers[{i}].extra_headers must map strings to strings ({k})"
                        )));
                    }
                }
                Some(Value::Object(m.clone()))
            }
            Some(_) => {
                return Err(BackupError::new(format!(
                    "providers[{i}].extra_headers must map strings to strings"
                )))
            }
        };
        let round_robin = opt_bool_field(
            obj.get("round_robin"),
            &format!("providers[{i}].round_robin"),
        )?;
        let enabled = opt_bool_field(obj.get("enabled"), &format!("providers[{i}].enabled"))?;
        let alias_id = match obj.get("alias_id") {
            None | Some(Value::Null) => None,
            Some(_) => {
                let a = req_str(obj.get("alias_id"), &format!("providers[{i}].alias_id"))?;
                if a.chars().any(char::is_whitespace) {
                    return Err(BackupError::new(format!(
                        "providers[{i}].alias_id must not contain whitespace"
                    )));
                }
                Some(a)
            }
        };
        let mut parsed = Map::new();
        parsed.insert("name".into(), json!(name));
        parsed.insert("provider_type".into(), json!(ptype));
        parsed.insert("base_url".into(), json!(base_url));
        parsed.insert(
            "timeout_s".into(),
            timeout_s.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        parsed.insert("extra_headers".into(), extra_headers.unwrap_or(Value::Null));
        parsed.insert(
            "round_robin".into(),
            round_robin.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        parsed.insert(
            "enabled".into(),
            enabled.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        parsed.insert(
            "alias_id".into(),
            alias_id.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        parsed.insert("alias_id_set".into(), json!(obj.contains_key("alias_id")));
        out.push(parsed);
    }

    // Alias claims are checked against the registry as it will look *after*
    // the import, so an alias may legitimately move between two accounts.
    let imported: HashSet<String> = seen.clone();
    let future: HashMap<String, String> = state
        .router
        .alias_map()
        .into_iter()
        .filter(|(_, provider)| !imported.contains(provider))
        .collect();
    let mut claimed: HashMap<String, String> = HashMap::new();
    for p in &out {
        if !p
            .get("alias_id_set")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(alias) = p.get("alias_id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(other) = claimed.get(alias) {
            return Err(BackupError::new(format!(
                "alias_id {alias:?} is claimed by both {other:?} and {:?}",
                p.get("name").and_then(Value::as_str).unwrap_or("")
            )));
        }
        claimed.insert(
            alias.to_string(),
            p.get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        );
        if let Some(owner) = future.get(alias) {
            return Err(BackupError::status(
                format!("alias_id {alias:?} already used by provider {owner:?}"),
                409,
                "invalid_request_error",
            ));
        }
    }
    Ok(out)
}

fn validate_keys(
    state: &AppState,
    doc: &Map<String, Value>,
    providers: &[Map<String, Value>],
) -> Result<Vec<Map<String, Value>>, BackupError> {
    let raw = section_list(doc, "keys", false)?;
    let imported: HashSet<String> = providers
        .iter()
        .filter_map(|p| p.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    let known = future_providers(state, &imported);
    let mut out = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for (i, entry) in raw.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            return Err(BackupError::new(format!("keys[{i}] is not a JSON object")));
        };
        let provider = req_str(
            obj.get("provider_name"),
            &format!("keys[{i}].provider_name"),
        )?;
        if !known.contains(&provider) {
            return Err(BackupError::new(format!(
                "keys[{i}]: no provider {provider:?} in this backup or this gateway"
            )));
        }
        let label = req_str(obj.get("label"), &format!("keys[{i}].label"))?;
        if !seen.insert((provider.clone(), label.clone())) {
            return Err(BackupError::new(format!(
                "duplicate key {label:?} on provider {provider:?}"
            )));
        }
        let secret = match obj.get("secret") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            }
            Some(_) => {
                return Err(BackupError::new(format!(
                    "keys[{i}].secret must be a string"
                )))
            }
        };
        let weight = match obj.get("weight") {
            None | Some(Value::Null) => 1,
            Some(v) => as_int(v, &format!("keys[{i}].weight"))?.max(1),
        };
        let enabled = bool_field(obj.get("enabled"), &format!("keys[{i}].enabled"), true)?;
        let mut parsed = Map::new();
        parsed.insert("provider_name".into(), json!(provider));
        parsed.insert("label".into(), json!(label));
        parsed.insert(
            "secret".into(),
            secret.map(|s| json!(s)).unwrap_or(Value::Null),
        );
        parsed.insert("weight".into(), json!(weight));
        parsed.insert("enabled".into(), json!(enabled));
        out.push(parsed);
    }
    Ok(out)
}

fn validate_deployments(
    state: &AppState,
    doc: &Map<String, Value>,
    providers: &[Map<String, Value>],
) -> Result<Vec<Map<String, Value>>, BackupError> {
    let raw = section_list(doc, "deployments", false)?;
    let imported: HashSet<String> = providers
        .iter()
        .filter_map(|p| p.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    let known = future_providers(state, &imported);
    let mut out = Vec::new();
    let mut seen: HashSet<(String, String, String)> = HashSet::new();
    for (i, entry) in raw.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            return Err(BackupError::new(format!(
                "deployments[{i}] is not a JSON object"
            )));
        };
        let group = req_str(
            obj.get("group_name"),
            &format!("deployments[{i}].group_name"),
        )?;
        let provider = req_str(
            obj.get("provider_name"),
            &format!("deployments[{i}].provider_name"),
        )?;
        if !known.contains(&provider) {
            return Err(BackupError::new(format!(
                "deployments[{i}]: no provider {provider:?} in this backup or this gateway"
            )));
        }
        let model_id = req_str(obj.get("model_id"), &format!("deployments[{i}].model_id"))?;
        if model_id.chars().any(char::is_whitespace) {
            return Err(BackupError::new(format!(
                "deployments[{i}].model_id must not contain whitespace"
            )));
        }
        if !seen.insert((group.clone(), provider.clone(), model_id.clone())) {
            return Err(BackupError::new(format!(
                "duplicate deployment {group}/{model_id} on {provider:?}"
            )));
        }
        let mut parsed = Map::new();
        parsed.insert("group_name".into(), json!(group));
        parsed.insert("provider_name".into(), json!(provider));
        parsed.insert("model_id".into(), json!(model_id));
        let weight = match obj.get("weight") {
            None | Some(Value::Null) => 1,
            Some(v) => as_int(v, &format!("deployments[{i}].weight"))?.max(1),
        };
        parsed.insert("weight".into(), json!(weight));
        for field in ["rpm", "tpm", "max_tokens"] {
            if obj.contains_key(field) {
                parsed.insert(
                    field.into(),
                    opt_int_field(obj.get(field), &format!("deployments[{i}].{field}"))?
                        .map(|v| json!(v))
                        .unwrap_or(Value::Null),
                );
            }
        }
        if obj.contains_key("timeout") {
            parsed.insert(
                "timeout".into(),
                opt_float(obj.get("timeout"), &format!("deployments[{i}].timeout"))?
                    .map(|v| json!(v))
                    .unwrap_or(Value::Null),
            );
        }
        if obj.contains_key("prompt_cache") {
            let cache = bool_field(
                obj.get("prompt_cache"),
                &format!("deployments[{i}].prompt_cache"),
                false,
            )?;
            parsed.insert("prompt_cache".into(), json!(cache));
        }
        let detached = bool_field(
            obj.get("detached"),
            &format!("deployments[{i}].detached"),
            false,
        )?;
        parsed.insert("detached".into(), json!(detached));
        out.push(parsed);
    }
    Ok(out)
}

fn validate_aliases(doc: &Map<String, Value>) -> Result<Map<String, Value>, BackupError> {
    let raw = object_section(doc, "aliases")?;
    let mut out = Map::new();
    for (name, value) in raw {
        if name.trim().is_empty() {
            return Err(BackupError::new("alias names must be non-empty strings"));
        }
        if value.is_null() {
            out.insert(name, Value::Null);
            continue;
        }
        match coerce_alias_value(&value) {
            Some(coerced) => {
                out.insert(name, alias_value_to_json(&coerced));
            }
            None => {
                return Err(BackupError::new(format!(
                    "aliases[{name:?}] is not a valid alias entry"
                )))
            }
        }
    }
    Ok(out)
}

/// `(validated settings, names of settings the import skipped)`.
type ValidatedSettings = (Map<String, Value>, Option<Vec<String>>);

fn validate_settings(doc: &Map<String, Value>) -> Result<ValidatedSettings, BackupError> {
    let raw = object_section(doc, "settings")?;
    let strategies = ["simple-shuffle", "least-busy", "latency-based"];
    let mut out = Map::new();
    let mut cline_models: Option<Vec<String>> = None;
    for (key, value) in raw {
        match key.as_str() {
            "routing_strategy" => {
                let ok = value
                    .as_str()
                    .map(|s| strategies.contains(&s))
                    .unwrap_or(false);
                if !ok {
                    return Err(BackupError::new(format!(
                        "settings.routing_strategy must be one of {}",
                        strategies.join(", ")
                    )));
                }
            }
            "alert_rules" => {
                if !value.is_array() {
                    return Err(BackupError::new("settings.alert_rules must be a list"));
                }
            }
            "cline_settings:default_models" => {
                let arr = value.as_array().ok_or_else(|| {
                    BackupError::new(
                        "settings.cline_settings:default_models must be a list of strings",
                    )
                })?;
                let mut models = Vec::new();
                for v in arr {
                    match v.as_str() {
                        Some(s) => models.push(s.to_string()),
                        None => {
                            return Err(BackupError::new(
                                "settings.cline_settings:default_models must be a list of strings",
                            ))
                        }
                    }
                }
                cline_models = Some(models);
            }
            _ => {}
        }
        out.insert(key, value);
    }
    Ok((out, cline_models))
}

fn valid_price_scopes(state: &AppState, providers: &[Map<String, Value>]) -> HashSet<String> {
    let imported: HashSet<String> = providers
        .iter()
        .filter_map(|p| p.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    let mut scopes = future_providers(state, &imported);
    for t in PROVIDER_TYPES {
        scopes.insert((*t).to_string());
    }
    scopes
}

fn validate_prices(
    state: &AppState,
    doc: &Map<String, Value>,
    providers: &[Map<String, Value>],
) -> Result<Vec<Map<String, Value>>, BackupError> {
    let raw = section_list(doc, "prices", false)?;
    let scopes = valid_price_scopes(state, providers);
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (i, entry) in raw.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            return Err(BackupError::new(format!(
                "prices[{i}] is not a JSON object"
            )));
        };
        let model_id = req_str(obj.get("model_id"), &format!("prices[{i}].model_id"))?;
        if !seen.insert(model_id.clone()) {
            return Err(BackupError::new(format!(
                "duplicate price entry for {model_id:?}"
            )));
        }
        let mut parsed = Map::new();
        parsed.insert("model_id".into(), json!(model_id));
        for field in PRICE_FIELDS {
            let Some(value) = obj.get(*field) else {
                continue;
            };
            if value.is_null() {
                continue;
            }
            if *field == "mode" {
                // The Python's `_PRICE_FIELDS` parses `mode` as a float, which
                // rejects the string modes LiteLLM actually uses. Carry it
                // through as a string (a deliberate, safe divergence).
                if let Some(s) = value.as_str() {
                    parsed.insert((*field).to_string(), json!(s));
                }
                continue;
            }
            if *field == "max_input_tokens" || *field == "max_output_tokens" {
                parsed.insert(
                    (*field).to_string(),
                    json!(as_int(value, &format!("prices[{i}].{field}"))?),
                );
            } else {
                parsed.insert(
                    (*field).to_string(),
                    json!(as_float(value, &format!("prices[{i}].{field}"))?),
                );
            }
        }
        if let Some(scope_val) = obj.get("providers") {
            if !scope_val.is_null() {
                let scopes_map = scope_val.as_object().ok_or_else(|| {
                    BackupError::new(format!(
                        "prices[{i}].providers must map a scope to its rates"
                    ))
                })?;
                let mut clean = Map::new();
                for (scope, rates) in scopes_map {
                    if !scopes.contains(scope) {
                        return Err(BackupError::new(format!(
                            "prices[{i}]: unknown price scope {scope:?}"
                        )));
                    }
                    let rates_obj = rates.as_object().ok_or_else(|| {
                        BackupError::new(format!(
                            "prices[{i}].providers[{scope:?}] must be an object"
                        ))
                    })?;
                    let mut clean_rates = Map::new();
                    for f in [
                        "input_cost_per_token",
                        "output_cost_per_token",
                        "cache_read_input_cost_per_token",
                        "cache_creation_input_cost_per_token",
                    ] {
                        if let Some(v) = rates_obj.get(f) {
                            if v.is_null() {
                                continue;
                            }
                            clean_rates.insert(
                                f.to_string(),
                                json!(as_float(
                                    v,
                                    &format!("prices[{i}].providers[{scope:?}].{f}")
                                )?),
                            );
                        }
                    }
                    clean.insert(scope.clone(), Value::Object(clean_rates));
                }
                parsed.insert("providers".into(), Value::Object(clean));
            }
        }
        out.push(parsed);
    }
    Ok(out)
}

fn validate_users(doc: &Map<String, Value>) -> Result<Vec<Map<String, Value>>, BackupError> {
    let raw = section_list(doc, "users", false)?;
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (i, entry) in raw.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            return Err(BackupError::new(format!("users[{i}] is not a JSON object")));
        };
        let username = req_str(obj.get("username"), &format!("users[{i}].username"))?;
        if !seen.insert(username.clone()) {
            return Err(BackupError::new(format!(
                "duplicate user {username:?} in backup"
            )));
        }
        let role = obj
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_string();
        if role != "user" && role != "admin" {
            return Err(BackupError::new(format!(
                "users[{i}].role must be 'user' or 'admin'"
            )));
        }
        let disabled = bool_field(obj.get("disabled"), &format!("users[{i}].disabled"), false)?;
        let password_hash = opt_str(
            obj.get("password_hash"),
            &format!("users[{i}].password_hash"),
        )?;
        let id = opt_str(obj.get("id"), &format!("users[{i}].id"))?.unwrap_or_default();
        let mut parsed = Map::new();
        parsed.insert("id".into(), json!(id));
        parsed.insert("username".into(), json!(username));
        parsed.insert(
            "password_hash".into(),
            match password_hash {
                Some(p) if !p.is_empty() => json!(p),
                _ => Value::Null,
            },
        );
        parsed.insert("role".into(), json!(role));
        parsed.insert("disabled".into(), json!(disabled));
        out.push(parsed);
    }
    Ok(out)
}

async fn validate_vkeys(
    state: &AppState,
    doc: &Map<String, Value>,
) -> Result<Vec<Map<String, Value>>, BackupError> {
    let raw = section_list(doc, "vkeys", false)?;
    let master_hash = state
        .auth
        .read()
        .await
        .as_ref()
        .map(|a| a.master_hash().to_string());
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (i, entry) in raw.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            return Err(BackupError::new(format!("vkeys[{i}] is not a JSON object")));
        };
        let key_hash = req_str(obj.get("key_hash"), &format!("vkeys[{i}].key_hash"))?;
        let lower = key_hash.to_lowercase();
        if lower.len() != 64 || !lower.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(BackupError::new(format!(
                "vkeys[{i}].key_hash must be a 64-character hex digest"
            )));
        }
        if master_hash.as_deref() == Some(lower.as_str()) {
            return Err(BackupError::status(
                "vkeys contains the master key hash; the master credential is configuration, \
                 not restorable data",
                409,
                "invalid_request_error",
            ));
        }
        if !seen.insert(lower.clone()) {
            return Err(BackupError::new(format!(
                "duplicate vkey hash at vkeys[{i}]"
            )));
        }
        let models = coerce_models(obj.get("models"))
            .map_err(|e| BackupError::new(format!("vkeys[{i}]: {e}")))?;
        let max_budget = coerce_limit(obj.get("max_budget"), "max_budget")
            .map_err(|e| BackupError::new(format!("vkeys[{i}]: {e}")))?;
        let rpm = coerce_limit(obj.get("rpm"), "rpm")
            .map_err(|e| BackupError::new(format!("vkeys[{i}]: {e}")))?;
        let tpm = coerce_limit(obj.get("tpm"), "tpm")
            .map_err(|e| BackupError::new(format!("vkeys[{i}]: {e}")))?;
        let priority = opt_str(obj.get("priority"), &format!("vkeys[{i}].priority"))?;
        let owner = opt_str(obj.get("owner_id"), &format!("vkeys[{i}].owner_id"))?;
        let disabled = bool_field(obj.get("disabled"), &format!("vkeys[{i}].disabled"), false)?;
        let expires = opt_float(obj.get("expires_at"), &format!("vkeys[{i}].expires_at"))?;
        let spend = match obj.get("spend_to_date") {
            None | Some(Value::Null) => 0.0,
            Some(v) => as_float(v, &format!("vkeys[{i}].spend_to_date"))?,
        };
        let reserved = match obj.get("budget_reserved") {
            None | Some(Value::Null) => 0.0,
            Some(v) => as_float(v, &format!("vkeys[{i}].budget_reserved"))?,
        };
        let id = opt_str(obj.get("id"), &format!("vkeys[{i}].id"))?.unwrap_or_default();
        let key_alias =
            opt_str(obj.get("key_alias"), &format!("vkeys[{i}].key_alias"))?.unwrap_or_default();
        let mut parsed = Map::new();
        parsed.insert("id".into(), json!(id));
        parsed.insert("key_hash".into(), json!(lower));
        parsed.insert("key_alias".into(), json!(key_alias));
        parsed.insert("models".into(), json!(models));
        parsed.insert(
            "max_budget".into(),
            max_budget.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        parsed.insert("spend_to_date".into(), json!(spend));
        parsed.insert("budget_reserved".into(), json!(reserved));
        parsed.insert(
            "rpm".into(),
            rpm.map(|v| json!(v as i64)).unwrap_or(Value::Null),
        );
        parsed.insert(
            "tpm".into(),
            tpm.map(|v| json!(v as i64)).unwrap_or(Value::Null),
        );
        parsed.insert(
            "expires_at".into(),
            expires.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        parsed.insert("disabled".into(), json!(disabled));
        parsed.insert(
            "owner_id".into(),
            owner.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        parsed.insert(
            "priority".into(),
            priority.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        out.push(parsed);
    }
    Ok(out)
}

fn validate_logs(doc: &Map<String, Value>) -> Result<Vec<Map<String, Value>>, BackupError> {
    let raw = object_section(doc, "logs")?;
    let rows = match raw.get("request_logs") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return Err(BackupError::new("logs.request_logs must be a list")),
    };
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (i, row) in rows.iter().enumerate() {
        let Some(obj) = row.as_object() else {
            return Err(BackupError::new(format!(
                "logs.request_logs[{i}] is not a JSON object"
            )));
        };
        let request_id = req_str(
            obj.get("request_id"),
            &format!("logs.request_logs[{i}].request_id"),
        )?;
        if !seen.insert(request_id.clone()) {
            return Err(BackupError::new(format!(
                "logs.request_logs[{i}]: duplicate request_id {request_id:?} in backup"
            )));
        }
        let mut entry = obj.clone();
        entry.insert("request_id".into(), json!(request_id));
        for field in LOG_NUMERIC {
            if let Some(v) = entry.get(*field).cloned() {
                if !v.is_null() {
                    entry.insert(
                        (*field).to_string(),
                        json!(as_float(&v, &format!("logs.request_logs[{i}].{field}"))?),
                    );
                }
            }
        }
        out.push(entry);
    }
    Ok(out)
}

fn validate_rollups(doc: &Map<String, Value>) -> Result<Vec<Map<String, Value>>, BackupError> {
    let raw = object_section(doc, "rollups")?;
    let rows = match raw.get("request_rollups") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return Err(BackupError::new("rollups.request_rollups must be a list")),
    };
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (i, row) in rows.iter().enumerate() {
        let Some(obj) = row.as_object() else {
            return Err(BackupError::new(format!(
                "rollups.request_rollups[{i}] is not a JSON object"
            )));
        };
        let ident: Vec<String> = ROLLUP_KEY
            .iter()
            .map(|f| match obj.get(*f) {
                None | Some(Value::Null) => String::new(),
                Some(v) => v.to_string(),
            })
            .collect();
        let ident_key = ident.join("\u{1f}");
        if !seen.insert(ident_key) {
            return Err(BackupError::new(format!(
                "rollups.request_rollups[{i}]: duplicate bucket {ident:?} in backup"
            )));
        }
        let bucket = obj.get("bucket_ts").ok_or_else(|| {
            BackupError::new(format!(
                "rollups.request_rollups[{i}].bucket_ts is required"
            ))
        })?;
        let mut entry = obj.clone();
        entry.insert(
            "bucket_ts".into(),
            json!(as_float(
                bucket,
                &format!("rollups.request_rollups[{i}].bucket_ts")
            )?),
        );
        out.push(entry);
    }
    Ok(out)
}

fn validate_audit(doc: &Map<String, Value>) -> Result<Vec<Map<String, Value>>, BackupError> {
    let raw = object_section(doc, "audit")?;
    let rows = match raw.get("audit_logs") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return Err(BackupError::new("audit.audit_logs must be a list")),
    };
    let mut out = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let Some(obj) = row.as_object() else {
            return Err(BackupError::new(format!(
                "audit.audit_logs[{i}] is not a JSON object"
            )));
        };
        let _ = opt_str(obj.get("action"), &format!("audit.audit_logs[{i}].action"))?;
        out.push(obj.clone());
    }
    Ok(out)
}

fn validate_responses(doc: &Map<String, Value>) -> Result<Vec<Map<String, Value>>, BackupError> {
    let raw = object_section(doc, "responses")?;
    let rows = match raw.get("stored_responses") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => {
            return Err(BackupError::new(
                "responses.stored_responses must be a list",
            ))
        }
    };
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (i, row) in rows.iter().enumerate() {
        let Some(obj) = row.as_object() else {
            return Err(BackupError::new(format!(
                "responses.stored_responses[{i}] is not a JSON object"
            )));
        };
        let rid = req_str(
            obj.get("id"),
            &format!("responses.stored_responses[{i}].id"),
        )?;
        if !seen.insert(rid.clone()) {
            return Err(BackupError::new(format!(
                "duplicate stored response id {rid:?}"
            )));
        }
        out.push(obj.clone());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// apply
// ---------------------------------------------------------------------------

/// Merge a validated plan into the gateway. Never deletes except for the two
/// source-recorded removals (a `detached` deployment, an alias tombstone).
pub async fn apply_backup(
    state: &AppState,
    plan: &Plan,
) -> Result<Map<String, Value>, BackupError> {
    let selected: HashSet<&str> = plan.sections.iter().map(String::as_str).collect();
    let mut result = Map::new();

    if selected
        .iter()
        .any(|s| matches!(*s, "logs" | "rollups" | "responses"))
    {
        let bulk = apply_bulk(state, plan, &selected).await?;
        result.extend(bulk);
    }
    if selected.contains("providers") {
        result.insert(
            "providers".into(),
            json!(apply_providers(state, &plan.providers).await),
        );
    }
    if selected.contains("keys") {
        let (applied, without) = apply_keys(state, &plan.keys).await;
        result.insert("keys".into(), json!(applied));
        if !without.is_empty() {
            result.insert(
                "keys_without_secret".into(),
                Value::Array(without.into_iter().map(Value::String).collect()),
            );
        }
    }
    if selected.contains("deployments") {
        result.insert(
            "deployments".into(),
            json!(apply_deployments(state, &plan.deployments).await),
        );
    }
    if selected.contains("aliases") {
        result.insert(
            "aliases".into(),
            json!(apply_aliases(state, &plan.aliases).await),
        );
    }
    if selected.contains("settings") {
        let (applied, skipped) = apply_settings(state, &plan.settings).await;
        result.insert("settings".into(), json!(applied));
        result.insert("settings_skipped".into(), json!(skipped));
    }
    if selected.contains("prices") {
        result.insert(
            "prices".into(),
            json!(apply_prices(state, &plan.prices).await),
        );
    }
    // Users are applied when selected, and also when only `vkeys` is: a
    // vkey's owner_id must resolve, or the auth check fails CLOSED.
    let user_id_map = if selected.contains("users") || selected.contains("vkeys") {
        apply_users(state, &plan.users).await?
    } else {
        HashMap::new()
    };
    if selected.contains("users") {
        result.insert("users".into(), json!(plan.users.len()));
    }
    if selected.contains("vkeys") {
        result.insert(
            "vkeys".into(),
            json!(apply_vkeys(state, &plan.vkeys, &user_id_map).await?),
        );
    }
    if selected.contains("audit") {
        result.insert("audit_skipped".into(), json!(plan.audit.len()));
    }
    if let Some(models) = &plan.cline_default_models {
        result.insert(
            "cline_default_models".into(),
            Value::Array(models.iter().map(|m| json!(m)).collect()),
        );
    }
    result.insert(
        "sections".into(),
        Value::Array(plan.sections.iter().map(|s| json!(s)).collect()),
    );
    Ok(result)
}

async fn apply_bulk(
    state: &AppState,
    plan: &Plan,
    selected: &HashSet<&str>,
) -> Result<Map<String, Value>, BackupError> {
    let mut out = Map::new();
    if selected.contains("logs") {
        let written = apply_logs(state, &plan.logs).await?;
        out.insert("logs".into(), json!(written));
    }
    if selected.contains("rollups") {
        out.insert(
            "rollups".into(),
            Value::Object(apply_rollups(state, &plan.rollups).await?),
        );
    }
    if selected.contains("responses") {
        out.insert(
            "responses".into(),
            Value::Object(apply_responses(state, &plan.responses).await?),
        );
    }
    Ok(out)
}

// -- SQL helpers -------------------------------------------------------------

fn bind_value(value: Option<&Value>, kind: ColKind) -> SqlVal {
    match kind {
        ColKind::Int => match value {
            Some(Value::Number(n)) => SqlVal::Int(Some(
                n.as_i64()
                    .or_else(|| n.as_f64().map(|f| f as i64))
                    .unwrap_or(0),
            )),
            Some(Value::Bool(b)) => SqlVal::Int(Some(if *b { 1 } else { 0 })),
            Some(Value::String(s)) => SqlVal::Int(s.trim().parse::<i64>().ok()),
            _ => SqlVal::Int(None),
        },
        ColKind::Real => match value {
            Some(Value::Number(n)) => SqlVal::Real(n.as_f64()),
            Some(Value::String(s)) => SqlVal::Real(s.trim().parse::<f64>().ok()),
            Some(Value::Bool(b)) => SqlVal::Real(Some(if *b { 1.0 } else { 0.0 })),
            _ => SqlVal::Real(None),
        },
        ColKind::Text => match value {
            Some(Value::String(s)) => SqlVal::Text(Some(s.clone())),
            Some(Value::Null) | None => SqlVal::Text(None),
            Some(other) => SqlVal::Text(Some(other.to_string())),
        },
    }
}

fn union_columns(rows: &[Map<String, Value>]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        for k in row.keys() {
            if seen.insert(k.clone()) {
                out.push(k.clone());
            }
        }
    }
    out
}

fn columns_for(union: &[String], present: &[(String, ColKind)]) -> Vec<(String, ColKind)> {
    union
        .iter()
        .filter_map(|name| {
            present
                .iter()
                .find(|(n, _)| n == name)
                .map(|(n, k)| (n.clone(), *k))
        })
        .collect()
}

fn build_insert_sql(table: &str, cols: &[(String, ColKind)]) -> String {
    let names = cols
        .iter()
        .map(|(n, _)| n.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let ph = (0..cols.len())
        .map(|i| format!(":p{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("INSERT INTO {table} ({names}) VALUES ({ph})")
}

fn bind_params(row: &Map<String, Value>, cols: &[(String, ColKind)]) -> Vec<(String, SqlVal)> {
    cols.iter()
        .enumerate()
        .map(|(i, (name, kind))| (format!("p{i}"), bind_value(row.get(name), *kind)))
        .collect()
}

async fn execute_row(
    db: &Db,
    sql: &str,
    row: &Map<String, Value>,
    cols: &[(String, ColKind)],
) -> Result<u64, sqlx::Error> {
    let params = bind_params(row, cols);
    let pref: Vec<(&str, SqlVal)> = params
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect();
    db.execute(sql, &pref).await
}

// -- bulk section apply ------------------------------------------------------

async fn apply_logs(state: &AppState, rows: &[Map<String, Value>]) -> Result<i64, BackupError> {
    if rows.is_empty() {
        return Ok(0);
    }
    let Some(db) = state.db().await else {
        return Ok(0);
    };
    let present = table_columns(&db, "request_logs").await?;
    let cols = columns_for(&union_columns(rows), &present);
    if !cols.iter().any(|(n, _)| n == "request_id") {
        return Ok(0);
    }
    let existing_rows = db
        .fetch_all("SELECT request_id FROM request_logs", &[])
        .await
        .map_err(db_error)?;
    let mut existing: HashSet<String> = existing_rows
        .iter()
        .map(|r| r.text(0).unwrap_or_default())
        .collect();
    let sql = build_insert_sql("request_logs", &cols);
    let mut written = 0i64;
    for row in rows {
        let Some(rid) = row.get("request_id").and_then(Value::as_str) else {
            continue;
        };
        if existing.contains(rid) {
            continue;
        }
        execute_row(&db, &sql, row, &cols).await.map_err(|e| {
            BackupError::status(
                format!(
                    "import failed while writing the log/rollup/response sections and was \
                     rolled back in full: {e}"
                ),
                500,
                "api_error",
            )
        })?;
        existing.insert(rid.to_string());
        written += 1;
    }
    Ok(written)
}

async fn apply_rollups(
    state: &AppState,
    rows: &[Map<String, Value>],
) -> Result<Map<String, Value>, BackupError> {
    let mut out = Map::new();
    let Some(db) = state.db().await else {
        out.insert("written".into(), json!(0));
        out.insert("failed".into(), json!(0));
        return Ok(out);
    };
    if rows.is_empty() {
        out.insert("written".into(), json!(0));
        out.insert("failed".into(), json!(0));
        return Ok(out);
    }
    let present = table_columns(&db, "request_rollups").await?;
    let cols = columns_for(&union_columns(rows), &present);
    if !ROLLUP_KEY
        .iter()
        .all(|k| cols.iter().any(|(n, _)| n.as_str() == *k))
    {
        out.insert("written".into(), json!(0));
        out.insert("failed".into(), json!(rows.len()));
        return Ok(out);
    }
    let sql = if db.is_pg() {
        let base = build_insert_sql("request_rollups", &cols);
        let updates = cols
            .iter()
            .filter(|(n, _)| !ROLLUP_KEY.contains(&n.as_str()))
            .map(|(n, _)| format!("{n} = EXCLUDED.{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{base} ON CONFLICT (bucket_ts, key_id, model_group, provider, serving_model) \
             DO UPDATE SET {updates}"
        )
    } else {
        let names = cols
            .iter()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let ph = (0..cols.len())
            .map(|i| format!(":p{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("INSERT OR REPLACE INTO request_rollups ({names}) VALUES ({ph})")
    };
    let mut written = 0i64;
    let mut failed = 0i64;
    for row in rows {
        match execute_row(&db, &sql, row, &cols).await {
            Ok(n) if n > 0 => written += 1,
            Ok(_) => {
                failed += 1;
                tracing::warn!("backup_rollup_row_ignored");
            }
            Err(e) => {
                failed += 1;
                tracing::warn!(error = %e, "backup_rollup_row_failed");
            }
        }
    }
    if failed > 0 {
        tracing::warn!(failed, written, "backup_rollup_rows_failed");
    }
    out.insert("written".into(), json!(written));
    out.insert("failed".into(), json!(failed));
    Ok(out)
}

async fn apply_responses(
    state: &AppState,
    rows: &[Map<String, Value>],
) -> Result<Map<String, Value>, BackupError> {
    let mut out = Map::new();
    let Some(db) = state.db().await else {
        out.insert("written".into(), json!(0));
        out.insert("failed".into(), json!(0));
        return Ok(out);
    };
    if rows.is_empty() {
        out.insert("written".into(), json!(0));
        out.insert("failed".into(), json!(0));
        return Ok(out);
    }
    let present = table_columns(&db, "stored_responses").await?;
    let cols = columns_for(&union_columns(rows), &present);
    if !cols.iter().any(|(n, _)| n == "id") {
        out.insert("written".into(), json!(0));
        out.insert("failed".into(), json!(rows.len()));
        return Ok(out);
    }
    let sql = if db.is_pg() {
        format!(
            "{} ON CONFLICT (id) DO NOTHING",
            build_insert_sql("stored_responses", &cols)
        )
    } else {
        let names = cols
            .iter()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let ph = (0..cols.len())
            .map(|i| format!(":p{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("INSERT OR IGNORE INTO stored_responses ({names}) VALUES ({ph})")
    };
    let mut written = 0i64;
    let mut failed = 0i64;
    for row in rows {
        match execute_row(&db, &sql, row, &cols).await {
            Ok(n) if n > 0 => written += 1,
            Ok(_) => {
                failed += 1;
                let rid = row.get("id").and_then(Value::as_str).unwrap_or("");
                tracing::warn!(response_id = rid, "backup_response_row_ignored");
            }
            Err(e) => {
                failed += 1;
                tracing::warn!(error = %e, "backup_response_row_failed");
            }
        }
    }
    out.insert("written".into(), json!(written));
    out.insert("failed".into(), json!(failed));
    Ok(out)
}

// -- configuration section apply --------------------------------------------

async fn apply_providers(state: &AppState, entries: &[Map<String, Value>]) -> i64 {
    let mut applied = 0;
    for p in entries {
        let name = p.get("name").and_then(Value::as_str).unwrap_or("");
        let ptype = p.get("provider_type").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() || ptype.is_empty() {
            continue;
        }
        let existing = state.router.provider(name);
        let keys = existing.as_ref().map(|a| a.keys()).unwrap_or_default();
        let base_url = p
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let timeout = p
            .get("timeout_s")
            .and_then(Value::as_f64)
            .or_else(|| existing.as_ref().map(|a| a.timeout_s))
            .unwrap_or(120.0);
        let headers: HashMap<String, String> = match p.get("extra_headers") {
            Some(Value::Object(m)) => m
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect(),
            _ => existing
                .as_ref()
                .map(|a| a.extra_headers.clone())
                .unwrap_or_default(),
        };
        let round_robin = p
            .get("round_robin")
            .and_then(Value::as_bool)
            .or_else(|| existing.as_ref().map(|a| a.round_robin))
            .unwrap_or(true);
        let enabled = p
            .get("enabled")
            .and_then(Value::as_bool)
            .or_else(|| existing.as_ref().map(|a| a.enabled))
            .unwrap_or(true);
        let alias_id = if p
            .get("alias_id_set")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            p.get("alias_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        } else {
            existing.as_ref().and_then(|a| a.alias_id.lock().clone())
        };
        let acct = Arc::new(ProviderAccount::new(
            name,
            ptype,
            &base_url,
            timeout,
            headers.clone(),
            round_robin,
            enabled,
            keys,
            alias_id.clone(),
        ));
        state.router.upsert_provider(acct);
        // `upsert_provider` only *adds* an alias mapping; a moved or cleared
        // alias needs the registry's own swap so the old owner stops claiming
        // it (parity with the Python's `set_provider_alias` call).
        if p.get("alias_id_set")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            if let Err(e) = state.router.set_provider_alias(name, alias_id.as_deref()) {
                tracing::warn!(provider = name, error = %e, "backup_alias_rejected");
            }
        }

        if let Some(store) = state.config_store().await {
            let header_map: Map<String, Value> =
                headers.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
            let mut fields = Map::new();
            fields.insert("provider_type".into(), json!(ptype));
            fields.insert("base_url".into(), json!(base_url));
            fields.insert("timeout_s".into(), json!(timeout));
            fields.insert("extra_headers".into(), Value::Object(header_map));
            fields.insert("round_robin".into(), json!(round_robin));
            fields.insert("enabled".into(), json!(enabled));
            if p.get("alias_id_set")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                fields.insert(
                    "alias_id".into(),
                    alias_id.clone().map(|a| json!(a)).unwrap_or(Value::Null),
                );
            }
            let updated = store.update_provider(name, &fields).await.unwrap_or(false);
            if !updated {
                let empty = Map::new();
                let extra = fields
                    .get("extra_headers")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty);
                let _ = store
                    .add_provider(
                        name,
                        ptype,
                        &base_url,
                        timeout,
                        extra,
                        round_robin,
                        enabled,
                        alias_id.as_deref(),
                    )
                    .await;
            }
        }
        applied += 1;
    }
    applied
}

async fn persist_key(
    store: &ConfigStore,
    provider: &str,
    label: &str,
    secret: Option<&str>,
    weight: i64,
    enabled: bool,
) {
    let exists = store
        .get_key_secret(provider, label)
        .await
        .ok()
        .flatten()
        .is_some();
    if exists {
        let _ = store
            .update_key(provider, label, secret, Some(weight), Some(enabled))
            .await;
    } else {
        let _ = store
            .add_key(provider, label, secret.unwrap_or(""), weight, enabled)
            .await;
    }
}

async fn apply_keys(state: &AppState, entries: &[Map<String, Value>]) -> (i64, Vec<String>) {
    let store = state.config_store().await;
    let mut applied = 0;
    for k in entries {
        let provider = k.get("provider_name").and_then(Value::as_str).unwrap_or("");
        let label = k.get("label").and_then(Value::as_str).unwrap_or("");
        let Some(acct) = state.router.provider(provider) else {
            continue;
        };
        let doc_secret = k.get("secret").and_then(Value::as_str).map(str::to_string);
        let weight = k.get("weight").and_then(Value::as_i64).unwrap_or(1);
        let enabled = k.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        if acct.get_key(label).is_some() {
            // weight/enabled always; secret only when the document carries one.
            acct.update_key(label, |live| {
                live.weight = weight;
                live.enabled = enabled;
                if let Some(secret) = &doc_secret {
                    live.secret = secret.clone();
                }
            });
            if let Some(store) = &store {
                persist_key(
                    store,
                    provider,
                    label,
                    doc_secret.as_deref(),
                    weight,
                    enabled,
                )
                .await;
            }
        } else {
            let mut secret = doc_secret.clone().unwrap_or_default().trim().to_string();
            if secret.is_empty() {
                if let Some(store) = &store {
                    secret = store
                        .get_key_secret(provider, label)
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                }
            }
            let placeholder = secret.is_empty();
            let enabled = enabled && !placeholder;
            let mut keys = acct.keys();
            keys.push(ProviderKey::new(label, secret.clone(), weight, enabled));
            acct.set_keys(keys);
            if let Some(store) = &store {
                let persisted = if secret.is_empty() {
                    None
                } else {
                    Some(secret.as_str())
                };
                persist_key(store, provider, label, persisted, weight, enabled).await;
            }
        }
        applied += 1;
    }

    let mut without = Vec::new();
    for k in entries {
        let provider = k.get("provider_name").and_then(Value::as_str).unwrap_or("");
        let label = k.get("label").and_then(Value::as_str).unwrap_or("");
        if let Some(acct) = state.router.provider(provider) {
            if let Some(key) = acct.get_key(label) {
                if key.secret.trim().is_empty() {
                    without.push(format!("{provider}/{label}"));
                }
            }
        }
    }
    (applied, without)
}

async fn apply_deployments(state: &AppState, entries: &[Map<String, Value>]) -> i64 {
    let store = state.config_store().await;
    let mut applied = 0;
    for d in entries {
        let group = d.get("group_name").and_then(Value::as_str).unwrap_or("");
        let provider = d.get("provider_name").and_then(Value::as_str).unwrap_or("");
        let model = d.get("model_id").and_then(Value::as_str).unwrap_or("");
        let Some(acct) = state.router.provider(provider) else {
            continue;
        };
        if group.is_empty() || model.is_empty() {
            continue;
        }
        let existing = state
            .router
            .group(group)
            .into_iter()
            .find(|x| x.provider.name == provider && x.model_id == model);
        let detached = d.get("detached").and_then(Value::as_bool).unwrap_or(false);
        if detached {
            state.router.remove_deployments(group, |x| {
                x.provider.name == provider && x.model_id == model
            });
            if let Some(store) = &store {
                let _ = store.delete_deployment(group, provider, model).await;
            }
            applied += 1;
            continue;
        }
        let weight = d.get("weight").and_then(Value::as_i64).unwrap_or(1);
        // Absent = unknown: leave the target's value; explicit null resets.
        let eff_i = |field: &str, live: Option<i64>| -> Option<i64> {
            match d.get(field) {
                None => live,
                Some(v) if v.is_null() => None,
                Some(v) => v.as_i64(),
            }
        };
        let rpm = eff_i("rpm", existing.as_ref().and_then(|e| e.rpm));
        let tpm = eff_i("tpm", existing.as_ref().and_then(|e| e.tpm));
        let max_tokens = eff_i("max_tokens", existing.as_ref().and_then(|e| e.max_tokens));
        let timeout = match d.get("timeout") {
            None => existing.as_ref().and_then(|e| e.timeout),
            Some(v) if v.is_null() => None,
            Some(v) => v.as_f64(),
        };
        let prompt_cache = match d.get("prompt_cache") {
            None => existing.as_ref().map(|e| e.prompt_cache).unwrap_or(false),
            Some(v) => v.as_bool().unwrap_or(false),
        };
        // A rebuild must not discard routing config the backup format does not
        // carry (`extra_headers`, `extra_body`, the cache/cloak knobs): the
        // Python mutates the existing deployment in place, so those survive.
        let (extra_headers, extra_body, pc_min, cloak, max_inflight) = match &existing {
            Some(e) => (
                e.extra_headers.clone(),
                e.extra_body.clone(),
                e.prompt_cache_min_tokens,
                e.opencode_free_tier_cloak,
                e.max_inflight,
            ),
            None => (StringMap::new(), Map::new(), None, false, None),
        };
        if existing.is_some() {
            state.router.remove_deployments(group, |x| {
                x.provider.name == provider && x.model_id == model
            });
        }
        let dep = Deployment::new(
            group,
            acct,
            model,
            weight,
            rpm,
            tpm,
            timeout,
            max_tokens,
            extra_headers,
            extra_body,
            prompt_cache,
            pc_min,
            cloak,
            max_inflight,
        );
        state.router.add_deployment(Arc::new(dep));
        if let Some(store) = &store {
            let _ = store
                .upsert_deployment(
                    group,
                    provider,
                    model,
                    weight,
                    rpm,
                    tpm,
                    timeout,
                    max_tokens,
                    Some(prompt_cache),
                )
                .await;
        }
        applied += 1;
    }
    state.router.rebuild_cross_provider_pools();
    applied
}

async fn apply_aliases(state: &AppState, entries: &Map<String, Value>) -> i64 {
    let base = state
        .config
        .read()
        .await
        .router_settings
        .model_group_alias
        .clone();
    let mut live = state.router.aliases_snapshot();
    for (name, value) in entries {
        if value.is_null() {
            live.shift_remove(name);
            continue;
        }
        match coerce_alias_value(value) {
            Some(coerced) => {
                live.insert(name.clone(), coerced);
            }
            None => {
                tracing::warn!(alias = %name, "backup_alias_entry_dropped");
            }
        }
    }
    state.router.set_aliases(live.clone());
    if let Some(store) = state.config_store().await {
        let overlay = alias_overlay(&base, &live);
        let _ = store
            .set_setting("model_group_alias", &Value::Object(overlay))
            .await;
    }
    entries.len() as i64
}

async fn apply_settings(state: &AppState, entries: &Map<String, Value>) -> (i64, i64) {
    let store = state.config_store().await;
    let mut applied = 0;
    let mut skipped = 0;
    for (key, value) in entries {
        if key == "model_group_alias" {
            continue;
        }
        if value
            .as_object()
            .map(|m| m.get("redacted").and_then(Value::as_bool) == Some(true))
            .unwrap_or(false)
        {
            tracing::info!(key = %key, "backup_setting_redacted_skipped");
            skipped += 1;
            continue;
        }
        if let Some(store) = &store {
            let _ = store.set_setting(key, value).await;
        }
        if key == "alert_rules" {
            if let Some(list) = value.as_array() {
                *state.alert_rules.write().await = list.clone();
            }
        } else if key == "routing_strategy" {
            if let Some(s) = value.as_str() {
                if let Ok(strategy) =
                    serde_json::from_value::<wiwi_config::models::RoutingStrategy>(json!(s))
                {
                    state.router.set_strategy(strategy);
                }
            }
        }
        applied += 1;
    }
    (applied, skipped)
}

async fn apply_prices(state: &AppState, entries: &[Map<String, Value>]) -> i64 {
    let store = state.config_store().await;
    let mut applied = 0;
    for p in entries {
        let mid = p.get("model_id").and_then(Value::as_str).unwrap_or("");
        if mid.is_empty() {
            continue;
        }
        let mut base = p.clone();
        base.remove("model_id");
        base.remove("providers");
        if let Some(store) = &store {
            let _ = store.upsert_price(mid, &Value::Object(base.clone())).await;
        }
        // Keep the live cost engine's flat rates in step.
        if let (Some(input), Some(output)) = (
            base.get("input_cost_per_token").and_then(Value::as_f64),
            base.get("output_cost_per_token").and_then(Value::as_f64),
        ) {
            let mut cost = state.cost.write();
            cost.register(mid, input, output);
        }
        if let Some(Value::Object(scopes)) = p.get("providers") {
            for (scope, rates) in scopes {
                let Some(rates_map) = rates.as_object() else {
                    continue;
                };
                if let Some(store) = &store {
                    let _ = store.upsert_price_scope(mid, scope, rates_map).await;
                }
            }
        }
        applied += 1;
    }
    applied
}

async fn apply_users(
    state: &AppState,
    entries: &[Map<String, Value>],
) -> Result<HashMap<String, String>, BackupError> {
    let mut id_map = HashMap::new();
    let Some(db) = state.db().await else {
        return Ok(id_map);
    };
    let now = wiwi_recovery::wall_clock();
    for u in entries {
        let username = u.get("username").and_then(Value::as_str).unwrap_or("");
        if username.is_empty() {
            continue;
        }
        let role = u.get("role").and_then(Value::as_str).unwrap_or("user");
        let disabled = u.get("disabled").and_then(Value::as_bool).unwrap_or(false);
        let password = u.get("password_hash").and_then(Value::as_str);
        let source_id = u.get("id").and_then(Value::as_str).unwrap_or("");
        let existing = db
            .fetch_optional(
                "SELECT id FROM users WHERE username = :u",
                &[("u", SqlVal::text(username))],
            )
            .await
            .map_err(db_error)?;
        if let Some(row) = existing {
            let existing_id = row.text(0).unwrap_or_default();
            let mut sets = vec!["role = :r", "disabled = :d", "updated_at = :t"];
            let mut params: Vec<(&str, SqlVal)> = vec![
                ("u", SqlVal::text(username)),
                ("r", SqlVal::text(role)),
                ("d", SqlVal::int(if disabled { 1 } else { 0 })),
                ("t", SqlVal::real(now)),
            ];
            if let Some(pw) = password.filter(|p| !p.is_empty()) {
                sets.push("password_hash = :h");
                params.push(("h", SqlVal::text(pw)));
            }
            let sql = format!("UPDATE users SET {} WHERE username = :u", sets.join(", "));
            db.execute(&sql, &params).await.map_err(db_error)?;
            id_map.insert(source_id.to_string(), existing_id);
        } else {
            let uid = if source_id.is_empty() {
                format!("bk{username}")
            } else {
                source_id.to_string()
            };
            db.execute(
                "INSERT INTO users (id, username, password_hash, role, disabled, \
                 created_at, updated_at) VALUES (:i,:u,:h,:r,:d,:c,:t)",
                &[
                    ("i", SqlVal::text(uid.as_str())),
                    ("u", SqlVal::text(username)),
                    ("h", SqlVal::text(password.unwrap_or(""))),
                    ("r", SqlVal::text(role)),
                    ("d", SqlVal::int(if disabled { 1 } else { 0 })),
                    ("c", SqlVal::real(now)),
                    ("t", SqlVal::real(now)),
                ],
            )
            .await
            .map_err(db_error)?;
            id_map.insert(source_id.to_string(), uid);
        }
    }
    Ok(id_map)
}

async fn user_exists(db: &Db, user_id: &str) -> bool {
    matches!(
        db.fetch_optional(
            "SELECT 1 FROM users WHERE id = :i",
            &[("i", SqlVal::text(user_id))]
        )
        .await,
        Ok(Some(_))
    )
}

async fn vkey_id_exists(db: &Db, id: &str) -> Result<bool, BackupError> {
    let row = db
        .fetch_optional(
            "SELECT id FROM vkeys WHERE id = :i",
            &[("i", SqlVal::text(id))],
        )
        .await
        .map_err(db_error)?;
    Ok(row.is_some())
}

async fn apply_vkeys(
    state: &AppState,
    entries: &[Map<String, Value>],
    user_id_map: &HashMap<String, String>,
) -> Result<i64, BackupError> {
    let auth = state.auth.read().await.clone();
    let Some(auth) = auth else { return Ok(0) };
    let Some(db) = state.db().await else {
        return Ok(0);
    };
    let is_pg = db.is_pg();
    let mut applied = 0;
    for k in entries {
        let key_hash = k.get("key_hash").and_then(Value::as_str).unwrap_or("");
        if key_hash.is_empty() {
            continue;
        }
        let mut owner_id = k
            .get("owner_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let key_alias = k.get("key_alias").and_then(Value::as_str).unwrap_or("");
        if let Some(owner) = owner_id.clone() {
            if let Some(mapped) = user_id_map.get(&owner) {
                owner_id = Some(mapped.clone());
            } else if !user_exists(&db, &owner).await {
                tracing::warn!(
                    owner_id = %owner,
                    key_alias = key_alias,
                    "backup_vkey_owner_missing"
                );
                owner_id = None;
            }
        }
        let models_json = k
            .get("models")
            .cloned()
            .unwrap_or_else(|| json!([]))
            .to_string();
        let max_budget = k.get("max_budget").and_then(Value::as_f64);
        let spend = k
            .get("spend_to_date")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let reserved = k
            .get("budget_reserved")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let rpm = k.get("rpm").and_then(Value::as_i64);
        let tpm = k.get("tpm").and_then(Value::as_i64);
        let expires = k.get("expires_at").and_then(Value::as_f64);
        let disabled = k.get("disabled").and_then(Value::as_bool).unwrap_or(false);
        let priority = k.get("priority").and_then(Value::as_str);

        let existing = db
            .fetch_optional(
                "SELECT id FROM vkeys WHERE key_hash = :h",
                &[("h", SqlVal::text(key_hash))],
            )
            .await
            .map_err(db_error)?;
        if existing.is_some() {
            db.execute(
                "UPDATE vkeys SET key_alias = :a, models = :m, max_budget = :b, \
                 spend_to_date = :s, budget_reserved = :r, rpm = :rpm, tpm = :tpm, \
                 expires_at = :e, disabled = :d, owner_id = :o, priority = :p \
                 WHERE key_hash = :h",
                &[
                    ("h", SqlVal::text(key_hash)),
                    ("a", SqlVal::text(key_alias)),
                    ("m", SqlVal::text(models_json.as_str())),
                    ("b", SqlVal::Real(max_budget)),
                    ("s", SqlVal::real(spend)),
                    ("r", SqlVal::real(reserved)),
                    ("rpm", SqlVal::Int(rpm)),
                    ("tpm", SqlVal::Int(tpm)),
                    ("e", SqlVal::Real(expires)),
                    ("d", SqlVal::int(if disabled { 1 } else { 0 })),
                    ("o", SqlVal::Text(owner_id.clone())),
                    ("p", SqlVal::Text(priority.map(str::to_string))),
                ],
            )
            .await
            .map_err(db_error)?;
        } else {
            let source_id = k.get("id").and_then(Value::as_str).unwrap_or("");
            let short = &key_hash[..key_hash.len().min(16)];
            let mut uid = if source_id.is_empty() {
                format!("bk{short}")
            } else {
                source_id.to_string()
            };
            if vkey_id_exists(&db, &uid).await? {
                let base = format!("bk{short}");
                uid = base.clone();
                let mut n = 0;
                while vkey_id_exists(&db, &uid).await? {
                    n += 1;
                    uid = format!("{base}-{n}");
                }
                tracing::warn!(
                    source_id = %source_id,
                    new_id = %uid,
                    key_alias = %key_alias,
                    "backup_vkey_id_collision_rekeyed"
                );
            }
            let sql = if is_pg {
                "INSERT INTO vkeys (id, key_hash, key_alias, models, max_budget, \
                 spend_to_date, budget_reserved, rpm, tpm, expires_at, disabled, \
                 owner_id, priority, created_at, updated_at) VALUES \
                 (:i,:h,:a,:m,:b,:s,:r,:rpm,:tpm,:e,:d,:o,:p,:c,:t) \
                 ON CONFLICT (id) DO NOTHING"
            } else {
                "INSERT OR IGNORE INTO vkeys (id, key_hash, key_alias, models, \
                 max_budget, spend_to_date, budget_reserved, rpm, tpm, expires_at, \
                 disabled, owner_id, priority, created_at, updated_at) VALUES \
                 (:i,:h,:a,:m,:b,:s,:r,:rpm,:tpm,:e,:d,:o,:p,:c,:t)"
            };
            let now = wiwi_recovery::wall_clock();
            db.execute(
                sql,
                &[
                    ("i", SqlVal::text(uid.as_str())),
                    ("h", SqlVal::text(key_hash)),
                    ("a", SqlVal::text(key_alias)),
                    ("m", SqlVal::text(models_json.as_str())),
                    ("b", SqlVal::Real(max_budget)),
                    ("s", SqlVal::real(spend)),
                    ("r", SqlVal::real(reserved)),
                    ("rpm", SqlVal::Int(rpm)),
                    ("tpm", SqlVal::Int(tpm)),
                    ("e", SqlVal::Real(expires)),
                    ("d", SqlVal::int(if disabled { 1 } else { 0 })),
                    ("o", SqlVal::Text(owner_id.clone())),
                    ("p", SqlVal::Text(priority.map(str::to_string))),
                    ("c", SqlVal::real(now)),
                    ("t", SqlVal::real(now)),
                ],
            )
            .await
            .map_err(db_error)?;
        }
        applied += 1;
    }
    if applied > 0 {
        auth.invalidate_cache();
    }
    Ok(applied)
}
