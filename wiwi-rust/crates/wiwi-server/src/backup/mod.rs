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
//! Import atomicity matches Python: `logs`/`rollups`/`responses` run in one
//! `Db::begin()` transaction and each rollup/response row runs under its own
//! `SAVEPOINT` (`ROLLBACK TO` + `RELEASE` on failure), so per-row
//! `{written, failed}` isolation survives alongside whole-pass rollback. A
//! `logs` insert failure rolls back the entire bulk transaction and returns
//! 500 `api_error`; after a successful commit the log sink's query cache is
//! invalidated. `users` upserts likewise run in one transaction and roll back
//! in full on any DB error (500 `api_error`).
//!
//! ## Deliberate deviations from the Python
//!
//! * Bulk exports read the tables through direct SQL (`Db::fetch_all`) rather
//!   than the public `read_requests`/`read_audit` readers, which project away
//!   `id` and reshape rows to `public_dict`. Paging is keyset on `id` at 2000
//!   rows, matching `_read_all`.
pub mod apply;
mod export;
mod validate;

pub use apply::apply_backup;
pub use export::build_backup;
pub use validate::{validate_backup, Plan};

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use axum::response::IntoResponse;
use serde_json::{json, Map, Value};

use wiwi_auth::{coerce_limit, coerce_models, Db, DbRow, DbTransaction, SqlVal};
use wiwi_config::models::{
    alias_value_eq, alias_value_to_json, coerce_alias_value, StringMap, PROVIDER_TYPES,
};
use wiwi_router::{default_base_url, Deployment, ProviderAccount, ProviderKey};

use crate::state::AppState;
use crate::validation::{finite_float, integer, MAX_INT64};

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
const SECRET_SETTING_PREFIXES: &[&str] = &["hermes_oauth:"];

/// `extra_headers` header names (lower-cased) omitted when `include_secrets`
/// is false. Omitted, never placeholder-filled, so a merge never writes a
/// placeholder into live headers.
const SECRET_HEADER_NAMES: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "x-auth-token",
    "x-access-token",
    "private-token",
    "cookie",
    "set-cookie",
];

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
    let mut unknown: Vec<&str> = wanted
        .iter()
        .map(String::as_str)
        .filter(|s| !SECTIONS.contains(s))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(BackupError::new(format!(
            "unknown backup section(s): {}; valid sections are {}",
            unknown.join(", "),
            SECTIONS.join(", ")
        )));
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
    raw.map(|v| {
        matches!(
            v.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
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
