//! Server state: the port of `AppState` plus the admin persistence seams it
//! owns (`ConfigStore`, `ResponseStore`).
//!
//! Persistence is a condensed port of `wiwi/server/config_store.py`: the same
//! tables and the same "YAML first, DB rows layered over it" merge, with the
//! admin mutation surface the dashboard actually calls.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicI64};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Map, Value};
use sqlx::Row;
use tokio::sync::RwLock;

use wiwi_auth::{AuthService, UserService};
use wiwi_auth::{Db, SqlVal};
use wiwi_config::models::WiwiConfig;
use wiwi_core::gateway::{Gateway, HttpPoolLimits, SharedCostEngine};
use wiwi_logging::db_sink::{DBSink, LogDb};
use wiwi_logging::subsystem::LoggingSubsystem;
use wiwi_ratelimit::Limiter;
use wiwi_router::key::{ProviderAccount, ProviderKey};
use wiwi_router::Router;

/// Three-state limit update for deployment upserts, mirroring Python's
/// `_UNSET` sentinel vs an explicit `None` (`LimitPatch::Unset` keeps the
/// stored value, `LimitPatch::Clear` writes SQL NULL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitPatch<T> {
    Unset,
    Clear,
    Value(T),
}

impl<T> LimitPatch<T> {
    fn resolve(self, stored: Option<T>) -> Option<T> {
        match self {
            LimitPatch::Unset => stored,
            LimitPatch::Clear => None,
            LimitPatch::Value(v) => Some(v),
        }
    }
}

const UPSERT_DEPLOYMENT_SQL: &str =
    "INSERT INTO deployments (group_name, provider_name, model_id, weight, \
     rpm, tpm, timeout, max_tokens, prompt_cache, detached) VALUES \
     (:g, :p, :m, :w, :rpm, :tpm, :timeout, :max_tokens, :pc, 0) \
     ON CONFLICT (group_name, provider_name, model_id) DO UPDATE SET \
     weight = EXCLUDED.weight, rpm = EXCLUDED.rpm, tpm = EXCLUDED.tpm, \
     timeout = EXCLUDED.timeout, max_tokens = EXCLUDED.max_tokens, \
     prompt_cache = EXCLUDED.prompt_cache, detached = 0";

/// Port of `ConfigStore` — the admin-managed overlay on the YAML config.
pub struct ConfigStore {
    db: Db,
}

/// Turn `"weight = :w"` SET clauses into `"weight = EXCLUDED.weight"` for an
/// `ON CONFLICT ... DO UPDATE` arm (used by `ConfigStore::update_key`).
fn conflict_assignments(sets: &[String]) -> String {
    sets.iter()
        .map(|s| {
            let col = s.split_whitespace().next().unwrap_or("");
            format!("{col} = EXCLUDED.{col}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

impl ConfigStore {
    pub fn new(db: Db) -> Self {
        ConfigStore { db }
    }

    /// Port of `startup` — DDL for the five tables.
    pub async fn startup(&self) -> Result<(), sqlx::Error> {
        let ddl = [
            "CREATE TABLE IF NOT EXISTS providers (
                name TEXT PRIMARY KEY,
                provider_type TEXT NOT NULL,
                base_url TEXT NOT NULL DEFAULT '',
                timeout_s DOUBLE PRECISION NOT NULL DEFAULT 120.0,
                extra_headers TEXT NOT NULL DEFAULT '{}',
                round_robin INTEGER NOT NULL DEFAULT 1,
                enabled INTEGER NOT NULL DEFAULT 1,
                alias_id TEXT,
                detached INTEGER NOT NULL DEFAULT 0
            )",
            "CREATE TABLE IF NOT EXISTS provider_keys (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                provider_name TEXT NOT NULL,
                label TEXT NOT NULL,
                secret TEXT NOT NULL,
                weight INTEGER NOT NULL DEFAULT 1,
                enabled INTEGER NOT NULL DEFAULT 1,
                detached INTEGER NOT NULL DEFAULT 0,
                UNIQUE(provider_name, label)
            )",
            "CREATE TABLE IF NOT EXISTS deployments (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                group_name TEXT NOT NULL,
                provider_name TEXT NOT NULL,
                model_id TEXT NOT NULL,
                weight INTEGER NOT NULL DEFAULT 1,
                detached INTEGER NOT NULL DEFAULT 0,
                rpm INTEGER, tpm INTEGER, timeout REAL, max_tokens INTEGER,
                prompt_cache INTEGER,
                UNIQUE(group_name, provider_name, model_id)
            )",
            "CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS model_prices (
                model_id TEXT PRIMARY KEY,
                input_cost_per_token DOUBLE PRECISION NOT NULL DEFAULT 0,
                output_cost_per_token DOUBLE PRECISION NOT NULL DEFAULT 0,
                cache_read_input_cost_per_token DOUBLE PRECISION,
                cache_creation_input_cost_per_token DOUBLE PRECISION,
                max_input_tokens INTEGER,
                max_output_tokens INTEGER,
                mode TEXT
            )",
            "CREATE TABLE IF NOT EXISTS model_price_scopes (
                model_id TEXT NOT NULL,
                scope TEXT NOT NULL,
                input_cost_per_token DOUBLE PRECISION NOT NULL DEFAULT 0,
                output_cost_per_token DOUBLE PRECISION NOT NULL DEFAULT 0,
                cache_read_input_cost_per_token DOUBLE PRECISION,
                cache_creation_input_cost_per_token DOUBLE PRECISION,
                PRIMARY KEY (model_id, scope)
            )",
            "CREATE TABLE IF NOT EXISTS stored_responses (
                id TEXT PRIMARY KEY,
                created_at DOUBLE PRECISION NOT NULL,
                key_id TEXT NOT NULL,
                surface TEXT NOT NULL DEFAULT 'responses',
                model_group TEXT NOT NULL DEFAULT '',
                input_json TEXT NOT NULL DEFAULT '[]',
                output_json TEXT NOT NULL DEFAULT '{}'
            )",
            "CREATE INDEX IF NOT EXISTS idx_stored_responses_created ON stored_responses(created_at)",
        ];
        for stmt in ddl {
            // SQLite rejects the AUTOINCREMENT spelling only if a table
            // already exists with a different shape; CREATE IF NOT EXISTS
            // makes this idempotent. Postgres rejects AUTOINCREMENT, so the
            // primary key is rewritten for it.
            let stmt = if self.db.is_pg() {
                stmt.replace("INTEGER PRIMARY KEY AUTOINCREMENT", "SERIAL PRIMARY KEY")
            } else {
                stmt.to_string()
            };
            self.db.execute(&stmt, &[]).await?;
        }
        self.migrate_legacy_price_json_column().await?;
        self.migrate().await?;
        Ok(())
    }

    /// Column set of `table` per dialect (empty when it does not exist).
    async fn table_columns(
        &self,
        table: &str,
    ) -> Result<std::collections::HashSet<String>, sqlx::Error> {
        if self.db.is_pg() {
            let rows = self
                .db
                .fetch_all(
                    "SELECT column_name FROM information_schema.columns \
                     WHERE table_schema = current_schema() AND table_name = :t",
                    &[("t", SqlVal::text(table))],
                )
                .await?;
            Ok(rows
                .into_iter()
                .filter_map(|r| r.opt_text(0).ok().flatten())
                .collect())
        } else {
            let rows = self
                .db
                .fetch_all(&format!("PRAGMA table_info({table})"), &[])
                .await?;
            Ok(rows
                .into_iter()
                .filter_map(|r| r.opt_text(1).ok().flatten())
                .collect())
        }
    }

    /// Port of `widen_pg_floats` — widen Postgres `real` (float4) columns to
    /// `double precision`; no-op on SQLite or already-double columns.
    async fn widen_pg_floats(&self, table: &str, columns: &[&str]) -> Result<(), sqlx::Error> {
        if !self.db.is_pg() {
            return Ok(());
        }
        let rows = self
            .db
            .fetch_all(
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = :t \
                 AND data_type = 'real'",
                &[("t", SqlVal::text(table))],
            )
            .await?;
        for r in rows {
            if let Some(col) = r.opt_text(0).ok().flatten() {
                if columns.contains(&col.as_str()) {
                    self.db
                        .execute(
                            &format!(
                                "ALTER TABLE {table} ALTER COLUMN {col} TYPE double precision"
                            ),
                            &[],
                        )
                        .await?;
                }
            }
        }
        Ok(())
    }

    /// Port of `ConfigStore._migrate` — add columns and indexes introduced
    /// after the initial DDL so existing databases upgrade cleanly.
    async fn migrate(&self) -> Result<(), sqlx::Error> {
        let cols = self.table_columns("providers").await?;
        for (col, ddl) in [
            ("extra_headers", "extra_headers TEXT NOT NULL DEFAULT '{}'"),
            ("round_robin", "round_robin INTEGER NOT NULL DEFAULT 1"),
            ("enabled", "enabled INTEGER NOT NULL DEFAULT 1"),
            ("alias_id", "alias_id TEXT"),
            ("detached", "detached INTEGER NOT NULL DEFAULT 0"),
        ] {
            if !cols.contains(col) {
                self.db
                    .execute(&format!("ALTER TABLE providers ADD COLUMN {ddl}"), &[])
                    .await?;
            }
        }
        let key_cols = self.table_columns("provider_keys").await?;
        if !key_cols.is_empty() && !key_cols.contains("detached") {
            self.db
                .execute(
                    "ALTER TABLE provider_keys ADD COLUMN detached INTEGER NOT NULL DEFAULT 0",
                    &[],
                )
                .await?;
        }
        let dep_cols = self.table_columns("deployments").await?;
        if !dep_cols.is_empty() {
            for (col, sql_type) in [
                ("detached", "INTEGER NOT NULL DEFAULT 0"),
                ("rpm", "INTEGER"),
                ("tpm", "INTEGER"),
                (
                    "timeout",
                    if self.db.is_pg() {
                        "DOUBLE PRECISION"
                    } else {
                        "REAL"
                    },
                ),
                ("max_tokens", "INTEGER"),
                ("prompt_cache", "INTEGER"),
            ] {
                if !dep_cols.contains(col) {
                    self.db
                        .execute(
                            &format!("ALTER TABLE deployments ADD COLUMN {col} {sql_type}"),
                            &[],
                        )
                        .await?;
                }
            }
        }
        let price_cols = self.table_columns("model_prices").await?;
        if !price_cols.is_empty() && !price_cols.contains("cache_creation_input_cost_per_token") {
            self.db
                .execute(
                    "ALTER TABLE model_prices ADD COLUMN cache_creation_input_cost_per_token DOUBLE PRECISION",
                    &[],
                )
                .await?;
        }
        if self.db.is_pg() {
            self.widen_pg_floats("providers", &["timeout_s"]).await?;
            let price_float_cols = [
                "input_cost_per_token",
                "output_cost_per_token",
                "cache_read_input_cost_per_token",
                "cache_creation_input_cost_per_token",
            ];
            self.widen_pg_floats("model_prices", &price_float_cols)
                .await?;
            self.widen_pg_floats("model_price_scopes", &price_float_cols)
                .await?;
        }
        for idx in [
            "CREATE INDEX IF NOT EXISTS idx_provider_keys_provider ON provider_keys(provider_name)",
            "CREATE INDEX IF NOT EXISTS idx_deployments_provider ON deployments(provider_name)",
            "CREATE INDEX IF NOT EXISTS idx_deployments_group ON deployments(group_name)",
        ] {
            self.db.execute(idx, &[]).await?;
        }
        Ok(())
    }

    /// Older Rust builds created `model_prices` with a single JSON `entry`
    /// TEXT column instead of Python's 7 typed rate columns. Rebuild such a
    /// table in Python's shape so both backends can share the database.
    async fn migrate_legacy_price_json_column(&self) -> Result<(), sqlx::Error> {
        let cols: Vec<String> = if self.db.is_pg() {
            self.db
                .fetch_all(
                    "SELECT column_name FROM information_schema.columns \
                     WHERE table_name = 'model_prices'",
                    &[],
                )
                .await?
                .into_iter()
                .filter_map(|r| r.opt_text(0).ok().flatten())
                .collect()
        } else {
            self.db
                .fetch_all("PRAGMA table_info(model_prices)", &[])
                .await?
                .into_iter()
                .filter_map(|r| r.opt_text(1).ok().flatten())
                .collect()
        };
        if cols.is_empty() || cols.iter().any(|c| c == "input_cost_per_token") {
            return Ok(());
        }
        if !cols.iter().any(|c| c == "entry") {
            return Ok(());
        }
        let legacy: Vec<(String, Value)> = self
            .db
            .fetch_all("SELECT model_id, entry FROM model_prices", &[])
            .await?
            .into_iter()
            .filter_map(|r| {
                let id = r.opt_text(0).ok().flatten()?;
                let raw = r.opt_text(1).ok().flatten()?;
                let v: Value = serde_json::from_str(&raw).ok()?;
                Some((id, v))
            })
            .collect();
        self.db.execute("DROP TABLE model_prices", &[]).await?;
        self.db
            .execute(
                "CREATE TABLE model_prices (\
                    model_id TEXT PRIMARY KEY,\
                    input_cost_per_token DOUBLE PRECISION NOT NULL DEFAULT 0,\
                    output_cost_per_token DOUBLE PRECISION NOT NULL DEFAULT 0,\
                    cache_read_input_cost_per_token DOUBLE PRECISION,\
                    cache_creation_input_cost_per_token DOUBLE PRECISION,\
                    max_input_tokens INTEGER,\
                    max_output_tokens INTEGER,\
                    mode TEXT)",
                &[],
            )
            .await?;
        for (id, v) in legacy {
            let e = v.as_object().cloned().unwrap_or_default();
            self.upsert_price(&id, &Value::Object(e)).await?;
        }
        Ok(())
    }

    /// Port of `add_provider` (upsert with `detached=0`).
    #[allow(clippy::too_many_arguments)]
    pub async fn add_provider(
        &self,
        name: &str,
        provider_type: &str,
        base_url: &str,
        timeout_s: f64,
        extra_headers: &Map<String, Value>,
        round_robin: bool,
        enabled: bool,
        alias_id: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        self.upsert_provider_row(
            name,
            provider_type,
            base_url,
            timeout_s,
            extra_headers,
            round_robin,
            enabled,
            alias_id,
            false,
        )
        .await
    }

    /// Port of `add_provider` with explicit `detached` (tombstone rows pass
    /// `detached=true`).
    #[allow(clippy::too_many_arguments)]
    pub async fn upsert_provider_row(
        &self,
        name: &str,
        provider_type: &str,
        base_url: &str,
        timeout_s: f64,
        extra_headers: &Map<String, Value>,
        round_robin: bool,
        enabled: bool,
        alias_id: Option<&str>,
        detached: bool,
    ) -> Result<(), sqlx::Error> {
        self.db
            .execute(
                "INSERT INTO providers (name, provider_type, base_url, timeout_s, \
                 extra_headers, round_robin, enabled, alias_id, detached) VALUES \
                 (:n, :t, :b, :s, :h, :r, :e, :a, :d) \
                 ON CONFLICT (name) DO UPDATE SET \
                 provider_type = EXCLUDED.provider_type, \
                 base_url = EXCLUDED.base_url, \
                 timeout_s = EXCLUDED.timeout_s, \
                 extra_headers = EXCLUDED.extra_headers, \
                 round_robin = EXCLUDED.round_robin, \
                 enabled = EXCLUDED.enabled, \
                 alias_id = EXCLUDED.alias_id, \
                 detached = EXCLUDED.detached",
                &[
                    ("n", SqlVal::text(name)),
                    ("t", SqlVal::text(provider_type)),
                    ("b", SqlVal::text(base_url)),
                    ("s", SqlVal::real(timeout_s)),
                    (
                        "h",
                        SqlVal::text(Value::Object(extra_headers.clone()).to_string()),
                    ),
                    ("r", SqlVal::Int(Some(if round_robin { 1 } else { 0 }))),
                    ("e", SqlVal::Int(Some(if enabled { 1 } else { 0 }))),
                    ("a", SqlVal::Text(alias_id.map(str::to_string))),
                    ("d", SqlVal::Int(Some(if detached { 1 } else { 0 }))),
                ],
            )
            .await?;
        Ok(())
    }

    /// Port of `update_provider` (columns from `fields`; `"alias_id"` present
    /// in `fields` sets or clears `alias_id`). Returns `Ok(false)` when no DB
    /// row matched (the YAML-defined `ConfigStoreNotFound` case).
    pub async fn update_provider(
        &self,
        name: &str,
        fields: &Map<String, Value>,
    ) -> Result<bool, sqlx::Error> {
        self.update_provider_renamed(name, fields, None).await
    }

    /// Port of `update_provider` including `new_name` rename (rewrites child
    /// tables and `model_price_scopes` after removing colliding tombstones).
    pub async fn update_provider_renamed(
        &self,
        name: &str,
        fields: &Map<String, Value>,
        new_name: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        let mut sets: Vec<String> = Vec::new();
        let mut params: Vec<(&str, SqlVal)> = vec![("name", SqlVal::text(name))];
        if let Some(v) = fields.get("provider_type").and_then(Value::as_str) {
            sets.push("provider_type = :ptype".into());
            params.push(("ptype", SqlVal::text(v)));
        }
        if let Some(v) = fields.get("base_url").and_then(Value::as_str) {
            sets.push("base_url = :base".into());
            params.push(("base", SqlVal::text(v)));
        }
        if let Some(v) = fields.get("timeout_s").and_then(Value::as_f64) {
            sets.push("timeout_s = :timeout".into());
            params.push(("timeout", SqlVal::Real(Some(v))));
        }
        if let Some(v) = fields.get("extra_headers").and_then(Value::as_object) {
            sets.push("extra_headers = :headers".into());
            params.push((
                "headers",
                SqlVal::text(Value::Object(v.clone()).to_string()),
            ));
        }
        if let Some(v) = fields.get("round_robin").and_then(Value::as_bool) {
            sets.push("round_robin = :rr".into());
            params.push(("rr", SqlVal::Int(Some(if v { 1 } else { 0 }))));
        }
        if let Some(v) = fields.get("enabled").and_then(Value::as_bool) {
            sets.push("enabled = :enabled".into());
            params.push(("enabled", SqlVal::Int(Some(if v { 1 } else { 0 }))));
        }
        if fields.contains_key("alias_id") {
            sets.push("alias_id = :alias".into());
            params.push((
                "alias",
                SqlVal::Text(
                    fields
                        .get("alias_id")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                ),
            ));
        }
        let rename_to = new_name.filter(|nn| *nn != name);
        if let Some(nn) = rename_to {
            sets.push("name = :nn".into());
            params.push(("nn", SqlVal::text(nn)));
        }
        if sets.is_empty() {
            return Ok(true);
        }
        let mut tx = self.db.begin().await?;
        let res: Result<bool, sqlx::Error> = async {
            if let Some(nn) = rename_to {
                let tomb_owner = "provider_name IN (SELECT name FROM providers WHERE detached = 1)";
                for tbl in ["provider_keys", "deployments"] {
                    tx.execute(
                        &format!(
                            "DELETE FROM {tbl} WHERE provider_name = :nn \
                             AND (detached = 1 OR {tomb_owner})"
                        ),
                        &[("nn", SqlVal::text(nn))],
                    )
                    .await?;
                }
                tx.execute(
                    "DELETE FROM providers WHERE name = :nn AND detached = 1",
                    &[("nn", SqlVal::text(nn))],
                )
                .await?;
                tx.execute(
                    "UPDATE provider_keys SET provider_name = :nn WHERE provider_name = :name",
                    &[("nn", SqlVal::text(nn)), ("name", SqlVal::text(name))],
                )
                .await?;
                tx.execute(
                    "UPDATE deployments SET provider_name = :nn WHERE provider_name = :name",
                    &[("nn", SqlVal::text(nn)), ("name", SqlVal::text(name))],
                )
                .await?;
                tx.execute(
                    "DELETE FROM model_price_scopes WHERE scope = :nn AND model_id IN \
                     (SELECT model_id FROM model_price_scopes WHERE scope = :name)",
                    &[("nn", SqlVal::text(nn)), ("name", SqlVal::text(name))],
                )
                .await?;
                tx.execute(
                    "UPDATE model_price_scopes SET scope = :nn WHERE scope = :name",
                    &[("nn", SqlVal::text(nn)), ("name", SqlVal::text(name))],
                )
                .await?;
            }
            let sql = format!(
                "UPDATE providers SET {} WHERE name = :name",
                sets.join(", ")
            );
            let affected = tx.execute(&sql, &params).await?;
            Ok(affected == 1)
        }
        .await;
        match res {
            // Python raises ConfigStoreNotFound inside engine.begin() for affected != 1,
            // rolling back child-table changes and tombstone deletes before returning.
            Ok(true) => {
                tx.commit().await?;
                Ok(true)
            }
            Ok(false) => {
                let _ = tx.rollback().await;
                Ok(false)
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(e)
            }
        }
    }

    /// Port of `delete_provider` — removes provider row, its key and
    /// deployment rows, and `model_price_scopes` bound to this account name.
    pub async fn delete_provider(&self, name: &str) -> Result<bool, sqlx::Error> {
        let mut tx = self.db.begin().await?;
        let res: Result<u64, sqlx::Error> = async {
            tx.execute(
                "DELETE FROM deployments WHERE provider_name = :name",
                &[("name", SqlVal::text(name))],
            )
            .await?;
            tx.execute(
                "DELETE FROM provider_keys WHERE provider_name = :name",
                &[("name", SqlVal::text(name))],
            )
            .await?;
            tx.execute(
                "DELETE FROM model_price_scopes WHERE scope = :name",
                &[("name", SqlVal::text(name))],
            )
            .await?;
            tx.execute(
                "DELETE FROM providers WHERE name = :name",
                &[("name", SqlVal::text(name))],
            )
            .await
        }
        .await;
        match res {
            Ok(affected) => {
                tx.commit().await?;
                Ok(affected > 0)
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(e)
            }
        }
    }

    /// Port of `add_key` (upsert, clears `detached`).
    pub async fn add_key(
        &self,
        provider: &str,
        label: &str,
        secret: &str,
        weight: i64,
        enabled: bool,
    ) -> Result<(), sqlx::Error> {
        self.db
            .execute(
                "INSERT INTO provider_keys (provider_name, label, secret, weight, enabled, detached) \
                 VALUES (:p, :l, :s, :w, :e, 0) \
                 ON CONFLICT (provider_name, label) DO UPDATE SET \
                 secret = EXCLUDED.secret, weight = EXCLUDED.weight, \
                 enabled = EXCLUDED.enabled, detached = 0",
                &[
                    ("p", SqlVal::text(provider)),
                    ("l", SqlVal::text(label)),
                    ("s", SqlVal::text(secret)),
                    ("w", SqlVal::Int(Some(weight))),
                    ("e", SqlVal::Int(Some(if enabled { 1 } else { 0 }))),
                ],
            )
            .await?;
        Ok(())
    }

    /// Port of `get_key_secret`.
    pub async fn get_key_secret(
        &self,
        provider: &str,
        label: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let row = self
            .db
            .fetch_optional(
                "SELECT secret FROM provider_keys WHERE provider_name = :p AND label = :l",
                &[("p", SqlVal::text(provider)), ("l", SqlVal::text(label))],
            )
            .await?;
        Ok(row.map(|r| r.text(0).unwrap_or_default()))
    }

    /// Port of `update_key` (secret/weight/enabled). With `secret` supplied,
    /// inserts the row when absent; returns `Ok(false)` when no row exists and
    /// no secret was supplied (`ConfigStoreNotFound`).
    pub async fn update_key(
        &self,
        provider: &str,
        label: &str,
        secret: Option<&str>,
        weight: Option<i64>,
        enabled: Option<bool>,
    ) -> Result<bool, sqlx::Error> {
        let mut sets: Vec<String> = Vec::new();
        let mut params: Vec<(&str, SqlVal)> =
            vec![("p", SqlVal::text(provider)), ("l", SqlVal::text(label))];
        if let Some(w) = weight {
            sets.push("weight = :w".into());
            params.push(("w", SqlVal::Int(Some(w))));
        }
        if let Some(e) = enabled {
            sets.push("enabled = :e".into());
            params.push(("e", SqlVal::Int(Some(if e { 1 } else { 0 }))));
        }
        if let Some(s) = secret {
            sets.push("secret = :s".into());
            params.push(("s", SqlVal::text(s)));
        }
        if sets.is_empty() {
            return Ok(true);
        }
        let sql = format!(
            "UPDATE provider_keys SET {} WHERE provider_name = :p AND label = :l",
            sets.join(", ")
        );
        let mut tx = self.db.begin().await?;
        let res: Result<bool, sqlx::Error> = async {
            if tx.execute(&sql, &params).await? > 0 {
                return Ok(true);
            }
            if secret.is_none() {
                return Ok(false);
            }
            let conflict_set = conflict_assignments(&sets);
            let ins_sql = format!(
                "INSERT INTO provider_keys (provider_name, label, secret, weight, enabled, detached) \
                 VALUES (:p, :l, :s, :w_ins, :e_ins, 0) \
                 ON CONFLICT (provider_name, label) DO UPDATE SET {conflict_set}, detached = 0"
            );
            let mut ins_params = params;
            ins_params.push(("w_ins", SqlVal::Int(Some(weight.unwrap_or(1)))));
            ins_params.push(("e_ins", SqlVal::Int(Some(enabled.unwrap_or(true) as i64))));
            tx.execute(&ins_sql, &ins_params).await?;
            Ok(true)
        }
        .await;
        match res {
            Ok(wrote) => {
                tx.commit().await?;
                Ok(wrote)
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(e)
            }
        }
    }

    /// Port of `update_key_secret` — replace a stored key's secret (OAuth
    /// rotation); inserts the row with caller's routing fields when absent
    /// and clears `detached` (AUDIT #319).
    pub async fn update_key_secret(
        &self,
        provider: &str,
        label: &str,
        secret: &str,
        weight: i64,
        enabled: bool,
    ) -> Result<(), sqlx::Error> {
        self.db
            .execute(
                "INSERT INTO provider_keys (provider_name, label, secret, weight, enabled, detached) \
                 VALUES (:p, :l, :s, :w, :e, 0) \
                 ON CONFLICT (provider_name, label) DO UPDATE SET \
                 secret = EXCLUDED.secret, detached = 0",
                &[
                    ("p", SqlVal::text(provider)),
                    ("l", SqlVal::text(label)),
                    ("s", SqlVal::text(secret)),
                    ("w", SqlVal::Int(Some(weight))),
                    ("e", SqlVal::Int(Some(if enabled { 1 } else { 0 }))),
                ],
            )
            .await?;
        Ok(())
    }

    /// Port of `load_all` — all DB-stored providers/keys/deployments in the
    /// exact field names and types Python's `load_all` returns.
    pub async fn load_all(&self) -> Result<Value, sqlx::Error> {
        let prov_rows = self
            .db
            .fetch_all(
                "SELECT name, provider_type, base_url, timeout_s, extra_headers, \
                 round_robin, enabled, alias_id, detached FROM providers ORDER BY name",
                &[],
            )
            .await?;
        let providers: Vec<Value> = prov_rows
            .into_iter()
            .map(|r| {
                let eh_raw = r.opt_text(4).ok().flatten().unwrap_or_else(|| "{}".into());
                let eh: Value = serde_json::from_str(&eh_raw).unwrap_or_else(|_| json!({}));
                json!({
                    "name": r.text(0).unwrap_or_default(),
                    "provider_type": r.text(1).unwrap_or_default(),
                    "base_url": r.text(2).unwrap_or_default(),
                    "timeout_s": r.opt_real(3).ok().flatten(),
                    "extra_headers": eh,
                    "round_robin": r.opt_int(5).ok().flatten().unwrap_or(1) != 0,
                    "enabled": r.opt_int(6).ok().flatten().unwrap_or(1) != 0,
                    "alias_id": r.opt_text(7).ok().flatten(),
                    "detached": r.opt_int(8).ok().flatten().unwrap_or(0) != 0,
                })
            })
            .collect();
        let key_rows = self
            .db
            .fetch_all(
                "SELECT provider_name, label, secret, weight, enabled, detached \
                 FROM provider_keys ORDER BY id",
                &[],
            )
            .await?;
        let keys: Vec<Value> = key_rows
            .into_iter()
            .map(|r| {
                json!({
                    "provider_name": r.text(0).unwrap_or_default(),
                    "label": r.text(1).unwrap_or_default(),
                    "secret": r.text(2).unwrap_or_default(),
                    "weight": r.opt_int(3).ok().flatten().unwrap_or(1),
                    "enabled": r.opt_int(4).ok().flatten().unwrap_or(1) != 0,
                    "detached": r.opt_int(5).ok().flatten().unwrap_or(0) != 0,
                })
            })
            .collect();
        let dep_rows = self
            .db
            .fetch_all(
                "SELECT group_name, provider_name, model_id, weight, detached, \
                 rpm, tpm, timeout, max_tokens, prompt_cache \
                 FROM deployments ORDER BY id",
                &[],
            )
            .await?;
        let deployments: Vec<Value> = dep_rows
            .into_iter()
            .map(|r| {
                json!({
                    "group_name": r.text(0).unwrap_or_default(),
                    "provider_name": r.text(1).unwrap_or_default(),
                    "model_id": r.text(2).unwrap_or_default(),
                    "weight": r.opt_int(3).ok().flatten().unwrap_or(1),
                    "detached": r.opt_int(4).ok().flatten().unwrap_or(0) != 0,
                    "rpm": r.opt_int(5).ok().flatten(),
                    "tpm": r.opt_int(6).ok().flatten(),
                    "timeout": r.opt_real(7).ok().flatten(),
                    "max_tokens": r.opt_int(8).ok().flatten(),
                    "prompt_cache": r.opt_int(9).ok().flatten().map(|v| v != 0),
                })
            })
            .collect();
        Ok(json!({
            "providers": providers,
            "keys": keys,
            "deployments": deployments,
        }))
    }

    /// Port of `upsert_key_routing` — sets weight/enabled/detached while
    /// PRESERVING an existing row's secret (creates `secret=''` when absent).
    pub async fn upsert_key_routing(
        &self,
        provider: &str,
        label: &str,
        weight: i64,
        enabled: bool,
        detached: bool,
    ) -> Result<(), sqlx::Error> {
        self.db
            .execute(
                "INSERT INTO provider_keys (provider_name, label, secret, weight, enabled, detached) \
                 VALUES (:p, :l, '', :w, :e, :d) \
                 ON CONFLICT (provider_name, label) DO UPDATE SET \
                 weight = EXCLUDED.weight, enabled = EXCLUDED.enabled, detached = EXCLUDED.detached",
                &[
                    ("p", SqlVal::text(provider)),
                    ("l", SqlVal::text(label)),
                    ("w", SqlVal::Int(Some(weight))),
                    ("e", SqlVal::Int(Some(if enabled { 1 } else { 0 }))),
                    ("d", SqlVal::Int(Some(if detached { 1 } else { 0 }))),
                ],
            )
            .await?;
        Ok(())
    }

    /// Port of `delete_key(hard=False)` — writes a `detached=1` tombstone with
    /// cleared secret so neither a DB override nor YAML resurrects the key.
    pub async fn delete_key(&self, provider: &str, label: &str) -> Result<bool, sqlx::Error> {
        self.delete_key_with_hard(provider, label, false).await
    }

    /// Port of `delete_key(hard=...)`: `hard=True` physically deletes the row
    /// (Hermes OAuth pool cleanup); otherwise tombstones.
    pub async fn delete_key_with_hard(
        &self,
        provider: &str,
        label: &str,
        hard: bool,
    ) -> Result<bool, sqlx::Error> {
        if hard {
            return Ok(self
                .db
                .execute(
                    "DELETE FROM provider_keys WHERE provider_name = :p AND label = :l",
                    &[("p", SqlVal::text(provider)), ("l", SqlVal::text(label))],
                )
                .await?
                > 0);
        }
        self.db
            .execute(
                "INSERT INTO provider_keys (provider_name, label, secret, weight, enabled, detached) \
                 VALUES (:p, :l, '', 1, 0, 1) \
                 ON CONFLICT (provider_name, label) DO UPDATE SET \
                 detached = 1, enabled = 0, secret = ''",
                &[
                    ("p", SqlVal::text(provider)),
                    ("l", SqlVal::text(label)),
                ],
            )
            .await?;
        Ok(true)
    }

    /// Port of `add_deployment` — upsert with `detached=0` and `_UNSET` limit
    /// preservation: a `None` limit keeps the value already stored in the DB
    /// row so a plain weight edit cannot wipe persisted limits. Use
    /// [`Self::add_deployment_patch`] to explicitly clear a stored limit.
    #[allow(clippy::too_many_arguments)]
    pub async fn add_deployment(
        &self,
        group: &str,
        provider: &str,
        model_id: &str,
        weight: i64,
        rpm: Option<i64>,
        tpm: Option<i64>,
        timeout: Option<f64>,
        max_tokens: Option<i64>,
        prompt_cache: Option<bool>,
    ) -> Result<(), sqlx::Error> {
        fn patch<T>(v: Option<T>) -> LimitPatch<T> {
            v.map_or(LimitPatch::Unset, LimitPatch::Value)
        }
        self.add_deployment_patch(
            group,
            provider,
            model_id,
            weight,
            patch(rpm),
            patch(tpm),
            patch(timeout),
            patch(max_tokens),
            patch(prompt_cache),
        )
        .await
    }

    /// `add_deployment` distinguishing omitted limits (`LimitPatch::Unset`)
    /// from an explicit SQL NULL (`LimitPatch::Clear`), like Python's `_UNSET`.
    #[allow(clippy::too_many_arguments)]
    pub async fn add_deployment_patch(
        &self,
        group: &str,
        provider: &str,
        model_id: &str,
        weight: i64,
        rpm: LimitPatch<i64>,
        tpm: LimitPatch<i64>,
        timeout: LimitPatch<f64>,
        max_tokens: LimitPatch<i64>,
        prompt_cache: LimitPatch<bool>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.db.begin().await?;
        let res: Result<(), sqlx::Error> = async {
            let row = tx
                .fetch_optional(
                    "SELECT rpm, tpm, timeout, max_tokens, prompt_cache FROM deployments \
                     WHERE group_name = :g AND provider_name = :p AND model_id = :m",
                    &[
                        ("g", SqlVal::text(group)),
                        ("p", SqlVal::text(provider)),
                        ("m", SqlVal::text(model_id)),
                    ],
                )
                .await?;
            let stored_rpm = row.as_ref().and_then(|r| r.opt_int(0).ok().flatten());
            let stored_tpm = row.as_ref().and_then(|r| r.opt_int(1).ok().flatten());
            let stored_timeout = row.as_ref().and_then(|r| r.opt_real(2).ok().flatten());
            let stored_mt = row.as_ref().and_then(|r| r.opt_int(3).ok().flatten());
            let stored_pc = row
                .as_ref()
                .and_then(|r| r.opt_int(4).ok().flatten())
                .map(|v| v != 0);
            let rpm = rpm.resolve(stored_rpm);
            let tpm = tpm.resolve(stored_tpm);
            let timeout = timeout.resolve(stored_timeout);
            let max_tokens = max_tokens.resolve(stored_mt);
            let prompt_cache = prompt_cache.resolve(stored_pc);
            tx.execute(
                UPSERT_DEPLOYMENT_SQL,
                &[
                    ("g", SqlVal::text(group)),
                    ("p", SqlVal::text(provider)),
                    ("m", SqlVal::text(model_id)),
                    ("w", SqlVal::Int(Some(weight))),
                    ("rpm", SqlVal::Int(rpm)),
                    ("tpm", SqlVal::Int(tpm)),
                    ("timeout", SqlVal::Real(timeout)),
                    ("max_tokens", SqlVal::Int(max_tokens)),
                    (
                        "pc",
                        SqlVal::Int(prompt_cache.map(|b| if b { 1 } else { 0 })),
                    ),
                ],
            )
            .await?;
            Ok(())
        }
        .await;
        match res {
            Ok(()) => {
                tx.commit().await?;
                Ok(())
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(e)
            }
        }
    }

    /// Upsert a deployment row writing the supplied columns verbatim
    /// (`detached=0`).
    #[allow(clippy::too_many_arguments)]
    pub async fn upsert_deployment(
        &self,
        group: &str,
        provider: &str,
        model_id: &str,
        weight: i64,
        rpm: Option<i64>,
        tpm: Option<i64>,
        timeout: Option<f64>,
        max_tokens: Option<i64>,
        prompt_cache: Option<bool>,
    ) -> Result<(), sqlx::Error> {
        self.db
            .execute(
                UPSERT_DEPLOYMENT_SQL,
                &[
                    ("g", SqlVal::text(group)),
                    ("p", SqlVal::text(provider)),
                    ("m", SqlVal::text(model_id)),
                    ("w", SqlVal::Int(Some(weight))),
                    ("rpm", SqlVal::Int(rpm)),
                    ("tpm", SqlVal::Int(tpm)),
                    ("timeout", SqlVal::Real(timeout)),
                    ("max_tokens", SqlVal::Int(max_tokens)),
                    (
                        "pc",
                        SqlVal::Int(prompt_cache.map(|b| if b { 1 } else { 0 })),
                    ),
                ],
            )
            .await?;
        Ok(())
    }

    /// Port of `update_deployment_weight` — upserts via `add_deployment` so
    /// YAML deployments persist and stored limits are preserved.
    pub async fn update_deployment_weight(
        &self,
        group: &str,
        provider: &str,
        model_id: &str,
        weight: i64,
    ) -> Result<bool, sqlx::Error> {
        self.add_deployment(
            group, provider, model_id, weight, None, None, None, None, None,
        )
        .await?;
        Ok(true)
    }

    /// Port of `delete_deployment` — tombstones (`detached=1`) preserving any
    /// existing weight/limits; inserts a `weight=1` placeholder tombstone if
    /// no row exists yet.
    pub async fn delete_deployment(
        &self,
        group: &str,
        provider: &str,
        model_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let n = self
            .db
            .execute(
                "UPDATE deployments SET detached = 1 WHERE group_name = :g \
                 AND provider_name = :p AND model_id = :m",
                &[
                    ("g", SqlVal::text(group)),
                    ("p", SqlVal::text(provider)),
                    ("m", SqlVal::text(model_id)),
                ],
            )
            .await?;
        if n == 0 {
            self.db
                .execute(
                    "INSERT INTO deployments (group_name, provider_name, model_id, weight, detached) \
                     VALUES (:g, :p, :m, 1, 1) ON CONFLICT (group_name, provider_name, model_id) \
                     DO UPDATE SET detached = 1",
                    &[
                        ("g", SqlVal::text(group)),
                        ("p", SqlVal::text(provider)),
                        ("m", SqlVal::text(model_id)),
                    ],
                )
                .await?;
        }
        Ok(true)
    }

    /// Port of `upsert_price`.
    pub async fn upsert_price(&self, model_id: &str, entry: &Value) -> Result<(), sqlx::Error> {
        let obj = entry.as_object().cloned().unwrap_or_default();
        // NOT NULL base columns default to 0 when omitted, like Python.
        let ipt = obj
            .get("input_cost_per_token")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let opt = obj
            .get("output_cost_per_token")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let mi = obj.get("max_input_tokens").and_then(Value::as_i64);
        let mo = obj.get("max_output_tokens").and_then(Value::as_i64);
        let mode = obj.get("mode").and_then(Value::as_str).map(str::to_string);
        self.db
            .execute(
                "INSERT INTO model_prices (model_id, input_cost_per_token, output_cost_per_token, \
                 cache_read_input_cost_per_token, cache_creation_input_cost_per_token, \
                 max_input_tokens, max_output_tokens, mode) VALUES \
                 (:m, :ipt, :opt, :cr, :cc, :mi, :mo, :mode) \
                 ON CONFLICT (model_id) DO UPDATE SET \
                 input_cost_per_token = EXCLUDED.input_cost_per_token, \
                 output_cost_per_token = EXCLUDED.output_cost_per_token, \
                 cache_read_input_cost_per_token = EXCLUDED.cache_read_input_cost_per_token, \
                 cache_creation_input_cost_per_token = EXCLUDED.cache_creation_input_cost_per_token, \
                 max_input_tokens = EXCLUDED.max_input_tokens, \
                 max_output_tokens = EXCLUDED.max_output_tokens, \
                 mode = EXCLUDED.mode",
                &[
                    ("m", SqlVal::text(model_id)),
                    ("ipt", SqlVal::real(ipt)),
                    ("opt", SqlVal::real(opt)),
                    ("cr", SqlVal::Real(obj.get("cache_read_input_cost_per_token").and_then(Value::as_f64))),
                    ("cc", SqlVal::Real(obj.get("cache_creation_input_cost_per_token").and_then(Value::as_f64))),
                    ("mi", SqlVal::Int(mi)),
                    ("mo", SqlVal::Int(mo)),
                    ("mode", SqlVal::Text(mode)),
                ],
            )
            .await?;
        Ok(())
    }

    /// Port of `delete_price`: removes the base entry AND all provider scopes.
    pub async fn delete_price(&self, model_id: &str) -> Result<bool, sqlx::Error> {
        let mut tx = self.db.begin().await?;
        let res: Result<bool, sqlx::Error> = async {
            let removed = tx
                .execute(
                    "DELETE FROM model_prices WHERE model_id = :m",
                    &[("m", SqlVal::text(model_id))],
                )
                .await?
                > 0;
            tx.execute(
                "DELETE FROM model_price_scopes WHERE model_id = :m",
                &[("m", SqlVal::text(model_id))],
            )
            .await?;
            Ok(removed)
        }
        .await;
        match res {
            Ok(removed) => {
                tx.commit().await?;
                Ok(removed)
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(e)
            }
        }
    }

    /// Port of `delete_price_scope`: removes only one provider override.
    pub async fn delete_price_scope(&self, model_id: &str, scope: &str) -> Result<(), sqlx::Error> {
        self.db
            .execute(
                "DELETE FROM model_price_scopes WHERE model_id = :m AND scope = :s",
                &[("m", SqlVal::text(model_id)), ("s", SqlVal::text(scope))],
            )
            .await?;
        Ok(())
    }

    /// Port of `load_prices` — base rate rows as typed entry dicts.
    pub async fn load_prices(&self) -> Result<Vec<(String, Value)>, sqlx::Error> {
        let rows = self
            .db
            .fetch_all(
                "SELECT model_id, input_cost_per_token, output_cost_per_token, \
                 cache_read_input_cost_per_token, cache_creation_input_cost_per_token, \
                 max_input_tokens, max_output_tokens, mode FROM model_prices ORDER BY model_id",
                &[],
            )
            .await?;
        let mut out = Vec::new();
        for r in rows {
            let id = r.text(0)?;
            let mut e = Map::new();
            e.insert(
                "input_cost_per_token".into(),
                json!(r.opt_real(1)?.unwrap_or(0.0)),
            );
            e.insert(
                "output_cost_per_token".into(),
                json!(r.opt_real(2)?.unwrap_or(0.0)),
            );
            if let Some(v) = r.opt_real(3)? {
                e.insert("cache_read_input_cost_per_token".into(), json!(v));
            }
            if let Some(v) = r.opt_real(4)? {
                e.insert("cache_creation_input_cost_per_token".into(), json!(v));
            }
            if let Some(v) = r.opt_int(5)? {
                e.insert("max_input_tokens".into(), json!(v));
            }
            if let Some(v) = r.opt_int(6)? {
                e.insert("max_output_tokens".into(), json!(v));
            }
            if let Some(v) = r.opt_text(7)? {
                e.insert("mode".into(), json!(v));
            }
            out.push((id, Value::Object(e)));
        }
        Ok(out)
    }

    /// Port of `load_price_scopes` — per-scope overrides grouped by model.
    ///
    /// Returns `(model_id, scope, rates)` where *rates* carries the four cost
    /// columns the export emits. Port of the Python's per-scope rows so the
    /// `prices` backup section round-trips its `providers` map.
    pub async fn load_price_scopes(
        &self,
    ) -> Result<Vec<(String, String, Map<String, Value>)>, sqlx::Error> {
        let rows = self
            .db
            .fetch_all(
                "SELECT model_id, scope, input_cost_per_token, output_cost_per_token, \
                 cache_read_input_cost_per_token, cache_creation_input_cost_per_token \
                 FROM model_price_scopes",
                &[],
            )
            .await?;
        let mut out = Vec::new();
        for r in rows {
            let model_id = r.text(0).unwrap_or_default();
            let scope = r.text(1).unwrap_or_default();
            let mut rates = Map::new();
            rates.insert(
                "input_cost_per_token".into(),
                json!(r.opt_real(2).unwrap_or(None).unwrap_or(0.0)),
            );
            rates.insert(
                "output_cost_per_token".into(),
                json!(r.opt_real(3).unwrap_or(None).unwrap_or(0.0)),
            );
            if let Ok(Some(v)) = r.opt_real(4) {
                rates.insert("cache_read_input_cost_per_token".into(), json!(v));
            }
            if let Ok(Some(v)) = r.opt_real(5) {
                rates.insert("cache_creation_input_cost_per_token".into(), json!(v));
            }
            out.push((model_id, scope, rates));
        }
        Ok(out)
    }

    /// Port of `upsert_price_scope`.
    pub async fn upsert_price_scope(
        &self,
        model_id: &str,
        scope: &str,
        rates: &Map<String, Value>,
    ) -> Result<(), sqlx::Error> {
        let input = rates
            .get("input_cost_per_token")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let output = rates
            .get("output_cost_per_token")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let cache_read = rates
            .get("cache_read_input_cost_per_token")
            .and_then(Value::as_f64);
        let cache_create = rates
            .get("cache_creation_input_cost_per_token")
            .and_then(Value::as_f64);
        self.db
            .execute(
                "INSERT INTO model_price_scopes (model_id, scope, input_cost_per_token, \
                 output_cost_per_token, cache_read_input_cost_per_token, \
                 cache_creation_input_cost_per_token) VALUES \
                 (:m, :s, :i, :o, :cr, :cc) ON CONFLICT (model_id, scope) DO UPDATE SET \
                 input_cost_per_token = EXCLUDED.input_cost_per_token, \
                 output_cost_per_token = EXCLUDED.output_cost_per_token, \
                 cache_read_input_cost_per_token = EXCLUDED.cache_read_input_cost_per_token, \
                 cache_creation_input_cost_per_token = EXCLUDED.cache_creation_input_cost_per_token",
                &[
                    ("m", SqlVal::text(model_id)),
                    ("s", SqlVal::text(scope)),
                    ("i", SqlVal::Real(Some(input))),
                    ("o", SqlVal::Real(Some(output))),
                    ("cr", SqlVal::Real(cache_read)),
                    ("cc", SqlVal::Real(cache_create)),
                ],
            )
            .await?;
        Ok(())
    }

    /// Port of `set_setting`.
    pub async fn set_setting(&self, key: &str, value: &Value) -> Result<(), sqlx::Error> {
        self.db
            .execute(
                "INSERT INTO settings (key, value) VALUES (:k, :v) \
                 ON CONFLICT (key) DO UPDATE SET value = :v",
                &[
                    ("k", SqlVal::text(key)),
                    ("v", SqlVal::text(value.to_string())),
                ],
            )
            .await?;
        Ok(())
    }

    /// Port of `get_setting`.
    pub async fn get_setting(&self, key: &str) -> Result<Option<Value>, sqlx::Error> {
        let row = self
            .db
            .fetch_optional(
                "SELECT value FROM settings WHERE key = :k",
                &[("k", SqlVal::text(key))],
            )
            .await?;
        Ok(row.and_then(|r| serde_json::from_str(&r.text(0).unwrap_or_default()).ok()))
    }

    /// Port of `delete_setting`.
    pub async fn delete_setting(&self, key: &str) -> Result<(), sqlx::Error> {
        self.db
            .execute(
                "DELETE FROM settings WHERE key = :k",
                &[("k", SqlVal::text(key))],
            )
            .await?;
        Ok(())
    }

    // -- startup loading ---------------------------------------------------

    /// Provider rows, ordered so YAML entries keep their file position and the
    /// DB entries layer over them by name.
    pub async fn load_providers(&self) -> Result<Vec<Value>, sqlx::Error> {
        let rows = self
            .db
            .fetch_all(
                "SELECT name, provider_type, base_url, timeout_s, extra_headers, \
                 round_robin, enabled, alias_id, detached FROM providers ORDER BY name",
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                json!({
                    "name": r.text(0).unwrap_or_default(),
                    "provider_type": r.text(1).unwrap_or_default(),
                    "base_url": r.text(2).unwrap_or_default(),
                    "timeout_s": r.opt_real(3).unwrap_or(None),
                    "extra_headers": r.text(4).unwrap_or_else(|_| "{}".into()),
                    "round_robin": r.opt_int(5).unwrap_or(None).unwrap_or(1) != 0,
                    "enabled": r.opt_int(6).unwrap_or(None).unwrap_or(1) != 0,
                    "alias_id": r.opt_text(7).unwrap_or(None),
                    "detached": r.opt_int(8).unwrap_or(None).unwrap_or(0) != 0,
                })
            })
            .collect())
    }

    /// Key rows keyed by provider.
    pub async fn load_keys(&self) -> Result<Vec<Value>, sqlx::Error> {
        let rows = self
            .db
            .fetch_all(
                "SELECT provider_name, label, secret, weight, enabled, detached \
                 FROM provider_keys ORDER BY id",
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                json!({
                    "provider": r.text(0).unwrap_or_default(),
                    "label": r.text(1).unwrap_or_default(),
                    "secret": r.text(2).unwrap_or_default(),
                    "weight": r.opt_int(3).unwrap_or(None).unwrap_or(1),
                    "enabled": r.opt_int(4).unwrap_or(None).unwrap_or(1) != 0,
                    "detached": r.opt_int(5).unwrap_or(None).unwrap_or(0) != 0,
                })
            })
            .collect())
    }

    /// Deployment rows.
    pub async fn load_deployments(&self) -> Result<Vec<Value>, sqlx::Error> {
        let rows = self
            .db
            .fetch_all(
                "SELECT group_name, provider_name, model_id, weight, rpm, tpm, \
                 timeout, max_tokens, prompt_cache, detached FROM deployments ORDER BY id",
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                json!({
                    "group": r.text(0).unwrap_or_default(),
                    "provider": r.text(1).unwrap_or_default(),
                    "model": r.text(2).unwrap_or_default(),
                    "weight": r.opt_int(3).unwrap_or(None).unwrap_or(1),
                    "rpm": r.opt_int(4).unwrap_or(None),
                    "tpm": r.opt_int(5).unwrap_or(None),
                    "timeout": r.opt_real(6).unwrap_or(None),
                    "max_tokens": r.opt_int(7).unwrap_or(None),
                    "prompt_cache": r.opt_int(8).unwrap_or(None).map(|v| v != 0),
                    "detached": r.opt_int(9).unwrap_or(None).unwrap_or(0) != 0,
                })
            })
            .collect())
    }
}

/// Port of `StoredResponse`.
#[derive(Debug, Clone)]
pub struct StoredResponse {
    pub id: String,
    pub created_at: f64,
    pub key_id: String,
    pub model_group: String,
    pub input: Vec<Value>,
    pub output: Value,
}

/// Port of `ResponseStore` — key-scoped Responses-API state with TTL.
pub struct ResponseStore {
    db: Db,
    ttl_s: f64,
    /// Wall-clock write timestamps since the last sweep, oldest first.
    pending: parking_lot::Mutex<std::collections::VecDeque<f64>>,
    /// Earliest wall-clock time the next maintenance DELETE is due.
    next_maintenance: parking_lot::Mutex<f64>,
}

impl ResponseStore {
    pub fn new(db: Db, ttl_s: f64) -> Self {
        // Keep the configured TTL verbatim: non-positive disables expiry
        // (`response_state` and `sweep` both honour `ttl_s <= 0` -> never expire).
        ResponseStore {
            db,
            ttl_s,
            pending: parking_lot::Mutex::new(std::collections::VecDeque::new()),
            next_maintenance: parking_lot::Mutex::new(0.0),
        }
    }

    pub async fn startup(&self) -> Result<(), sqlx::Error> {
        // The table is created by ConfigStore::startup (same DDL list).
        Ok(())
    }

    pub async fn put(
        &self,
        id: &str,
        key_id: &str,
        model_group: &str,
        input: &[Value],
        output: &Value,
    ) -> Result<(), sqlx::Error> {
        let ts = wiwi_recovery::wall_clock();
        self.db
            .execute(
                "INSERT INTO stored_responses (id, created_at, key_id, surface, \
                 model_group, input_json, output_json) VALUES \
                 (:id, :ts, :key, 'responses', :grp, :inp, :out) \
                 ON CONFLICT (id) DO UPDATE SET created_at = :ts, key_id = :key, \
                 model_group = :grp, input_json = :inp, output_json = :out",
                &[
                    ("id", SqlVal::text(id)),
                    ("ts", SqlVal::Real(Some(ts))),
                    ("key", SqlVal::text(key_id)),
                    ("grp", SqlVal::text(model_group)),
                    (
                        "inp",
                        SqlVal::text(Value::Array(input.to_vec()).to_string()),
                    ),
                    ("out", SqlVal::text(output.to_string())),
                ],
            )
            .await?;
        self.pending.lock().push_back(ts);
        wiwi_core::state_machines::RESPONSE.fire("put", id);
        Ok(())
    }

    pub async fn get(&self, id: &str, key_id: &str) -> Result<Option<StoredResponse>, sqlx::Error> {
        let row = self
            .db
            .fetch_optional(
                "SELECT id, created_at, key_id, model_group, input_json, output_json \
                 FROM stored_responses WHERE id = :id",
                &[("id", SqlVal::text(id))],
            )
            .await?;
        let Some(row) = row else { return Ok(None) };
        let created_at = row.opt_real(1).unwrap_or(None).unwrap_or(0.0);
        if wiwi_core::state_machines::response_state(
            created_at,
            self.ttl_s,
            wiwi_recovery::wall_clock(),
        ) == "expired"
        {
            // Expiry on read, not only in the sweeper: a row past its TTL must
            // never be served just because the sweeper has not run yet.
            wiwi_core::state_machines::RESPONSE.fire("expire", id);
            return Ok(None);
        }
        let row_key = row.text(2).unwrap_or_default();
        // Another key's transcript is indistinguishable from absent (the master
        // key may read any key's response, as in Python).
        if key_id != "master" && row_key != key_id {
            return Ok(None);
        }
        let input: Value =
            serde_json::from_str(&row.text(4).unwrap_or_default()).unwrap_or(Value::Null);
        let output: Value =
            serde_json::from_str(&row.text(5).unwrap_or_default()).unwrap_or(Value::Null);
        let Some(input_arr) = input.as_array() else {
            tracing::warn!(response_id = %id, "stored_response_corrupt");
            return Ok(None);
        };
        if !output.is_object() {
            tracing::warn!(response_id = %id, "stored_response_corrupt");
            return Ok(None);
        }
        Ok(Some(StoredResponse {
            id: row.text(0).unwrap_or_default(),
            created_at,
            key_id: row_key,
            model_group: row.text(3).unwrap_or_default(),
            input: input_arr.clone(),
            output,
        }))
    }

    pub async fn delete(&self, id: &str, key_id: &str) -> Result<bool, sqlx::Error> {
        let removed = if key_id == "master" {
            self.db
                .execute(
                    "DELETE FROM stored_responses WHERE id = :id",
                    &[("id", SqlVal::text(id))],
                )
                .await?
        } else {
            self.db
                .execute(
                    "DELETE FROM stored_responses WHERE id = :id AND key_id = :key",
                    &[("id", SqlVal::text(id)), ("key", SqlVal::text(key_id))],
                )
                .await?
        };
        if removed > 0 {
            wiwi_core::state_machines::RESPONSE.fire("delete", id);
        }
        Ok(removed > 0)
    }

    pub async fn sweep(&self) -> Result<u64, sqlx::Error> {
        if self.ttl_s <= 0.0 {
            return Ok(0);
        }
        let now = wiwi_recovery::wall_clock();
        let due = {
            let next = self.next_maintenance.lock();
            let pending = self.pending.lock();
            *next <= now || pending.front().is_some_and(|ts| now >= ts + self.ttl_s)
        };
        if !due {
            return Ok(0);
        }
        let cutoff = now - self.ttl_s;
        let removed = self
            .db
            .execute(
                "DELETE FROM stored_responses WHERE created_at < :cutoff",
                &[("cutoff", SqlVal::Real(Some(cutoff)))],
            )
            .await?;
        {
            let mut pending = self.pending.lock();
            while pending.front().is_some_and(|ts| *ts < cutoff) {
                pending.pop_front();
            }
        }
        *self.next_maintenance.lock() = now + self.ttl_s;
        Ok(removed)
    }
}

/// Port of `_AttemptThrottle` — failure-only throttle for login/signup.
pub struct AttemptThrottle {
    limit: i64,
    window_s: f64,
    max_keys: usize,
    origin: Instant,
    hits: parking_lot::Mutex<HashMap<String, Vec<f64>>>,
}

impl AttemptThrottle {
    pub fn new(limit: i64, window_s: f64) -> Self {
        AttemptThrottle {
            limit,
            window_s,
            max_keys: 10_000,
            origin: Instant::now(),
            hits: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    fn now(&self) -> f64 {
        self.origin.elapsed().as_secs_f64()
    }

    fn drop_stale(&self, hits: &mut HashMap<String, Vec<f64>>, now: f64) {
        let cutoff = now - self.window_s;
        hits.retain(|_, v| !v.is_empty() && v[v.len() - 1] > cutoff);
        if hits.len() > self.max_keys {
            let mut entries: Vec<(String, f64)> = hits
                .iter()
                .map(|(k, v)| (k.clone(), v.last().copied().unwrap_or(0.0)))
                .collect();
            entries.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
            let n = (self.max_keys / 10).max(1);
            for (k, _) in entries.into_iter().take(n) {
                hits.remove(&k);
            }
        }
    }

    pub fn check(&self, scope: &str) -> (bool, i64) {
        let now = self.now();
        let cutoff = now - self.window_s;
        let mut hits = self.hits.lock();
        let evs: Vec<f64> = hits
            .get(scope)
            .map(|v| v.iter().copied().filter(|t| *t > cutoff).collect())
            .unwrap_or_default();
        if evs.len() as i64 >= self.limit {
            let retry = (self.window_s - (now - evs[0])).max(1.0) as i64 + 1;
            hits.insert(scope.to_string(), evs);
            return (false, retry);
        }
        if !evs.is_empty() {
            hits.insert(scope.to_string(), evs);
        }
        if hits.len() > self.max_keys {
            self.drop_stale(&mut hits, now);
        }
        (true, 0)
    }

    pub fn record_failure(&self, scope: &str) {
        let now = self.now();
        let cutoff = now - self.window_s;
        let mut hits = self.hits.lock();
        let mut evs: Vec<f64> = hits
            .get(scope)
            .map(|v| v.iter().copied().filter(|t| *t > cutoff).collect())
            .unwrap_or_default();
        evs.push(now);
        hits.insert(scope.to_string(), evs);
        if hits.len() > self.max_keys {
            self.drop_stale(&mut hits, now);
        }
    }

    /// Port of `try_consume` — reserve an attempt slot atomically (check and
    /// record under one lock), returning `(allowed, retry_after_seconds)`.
    pub fn try_consume(&self, scope: &str) -> (bool, i64) {
        let now = self.now();
        let cutoff = now - self.window_s;
        let mut hits = self.hits.lock();
        let mut evs: Vec<f64> = hits
            .get(scope)
            .map(|v| v.iter().copied().filter(|t| *t > cutoff).collect())
            .unwrap_or_default();
        if evs.len() as i64 >= self.limit {
            let retry = (self.window_s - (now - evs[0])).max(1.0) as i64 + 1;
            hits.insert(scope.to_string(), evs);
            return (false, retry);
        }
        evs.push(now);
        hits.insert(scope.to_string(), evs);
        if hits.len() > self.max_keys {
            self.drop_stale(&mut hits, now);
        }
        (true, 0)
    }

    pub fn reset(&self, scope: &str) {
        self.hits.lock().remove(scope);
    }

    pub fn len(&self) -> usize {
        self.hits.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Port of `_PgBearerCache` — 256-entry, use-ordered LRU of plaintext
/// playground keys.
pub struct PgBearerCache {
    max: usize,
    items: parking_lot::Mutex<indexmap::IndexMap<String, String>>,
}

impl Default for PgBearerCache {
    fn default() -> Self {
        Self::new(256)
    }
}

impl PgBearerCache {
    pub fn new(max: usize) -> Self {
        PgBearerCache {
            max,
            items: parking_lot::Mutex::new(indexmap::IndexMap::new()),
        }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        let mut items = self.items.lock();
        let val = items.shift_remove(key)?;
        let out = val.clone();
        items.insert(key.to_string(), val);
        Some(out)
    }

    pub fn set(&self, key: &str, plaintext: String) {
        let mut items = self.items.lock();
        items.shift_remove(key);
        items.insert(key.to_string(), plaintext);
        while items.len() > self.max {
            let oldest = items.keys().next().cloned();
            if let Some(k) = oldest {
                items.shift_remove(&k);
            } else {
                break;
            }
        }
    }

    pub fn remove(&self, key: &str) {
        self.items.lock().shift_remove(key);
    }

    pub fn drop_key(&self, key: &str) {
        self.remove(key);
    }

    pub fn len(&self) -> usize {
        self.items.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.lock().is_empty()
    }
}

/// Port of `AppState`.
pub struct AppState {
    pub config: RwLock<WiwiConfig>,
    pub router: Arc<Router>,
    pub cost: SharedCostEngine,
    pub gateway: RwLock<Arc<Gateway>>,
    pub logs: Arc<LoggingSubsystem>,
    pub db: RwLock<Option<Db>>,
    pub auth: RwLock<Option<Arc<AuthService>>>,
    pub users: RwLock<Option<Arc<UserService>>>,
    pub config_store: RwLock<Option<Arc<ConfigStore>>>,
    pub response_store: RwLock<Option<Arc<ResponseStore>>>,
    pub limiter: Limiter,
    pub journals: Arc<wiwi_streaming::tape_store::JournalStore>,
    /// Exact-match response cache (docs/CORE.md §6), built when
    /// `cache_settings.enabled`; backend is Redis when `redis_url` is set,
    /// memory otherwise. `None` = caching off.
    pub response_cache: Option<Arc<dyn wiwi_cache::CacheBackend>>,
    /// Concurrent identical-request dedupe (`wiwi_settings.singleflight_enabled`).
    /// Off by default: it changes billing (one charge for N served requests).
    pub singleflight: Option<Arc<wiwi_cache::SingleFlight<wiwi_providers::base::WiwiError>>>,
    /// Opt-in semantic cache (in-memory vector index over the exact-match
    /// backend); `None` unless enabled and fully configured.
    pub semantic_cache: Option<Arc<wiwi_cache::SemanticCache>>,
    pub semantic_embedder: Option<Arc<wiwi_cache::OpenAIEmbedder>>,
    /// Background TTL sweeper for stored responses (aborted in shutdown).
    pub response_sweep_task: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Periodic request-log/audit rollup+prune sweeper (started in `init_db`,
    /// stopped in `shutdown`, matching Python `state.log_retention`).
    pub log_retention: parking_lot::Mutex<Option<Arc<wiwi_logging::retention::LogRetention>>>,
    pub opencode_version_refresh:
        parking_lot::Mutex<Option<wiwi_providers::opencode_version::OpencodeVersionRefresh>>,
    pub cline_version_refresh:
        parking_lot::Mutex<Option<wiwi_providers::cline_version::ClineVersionRefresh>>,
    /// Opt-in `HealthHealer` background worker (`healer.enabled`, off by default).
    pub health_healer: parking_lot::Mutex<Option<Arc<crate::healer::HealthHealer>>>,
    /// Cache keys with a stale-while-revalidate refresh in flight, so a hot
    /// stale key schedules one background recompute, not one per request.
    pub cache_refreshing: parking_lot::Mutex<HashSet<String>>,
    pub alert_rules: RwLock<Vec<Value>>,
    /// Cached Cline model list (5-minute TTL, `GET /admin/cline/models`).
    pub cline_models_cache: RwLock<Option<crate::routers::admin::ClineModelsCache>>,
    pub oauth_pending: RwLock<HashMap<String, Value>>,
    pub pg_bearers: PgBearerCache,
    /// Per-actor weak mutex registry serializing cold-cache playground mints.
    pub pg_locks: parking_lot::Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    /// Serializes user patch last-admin guard with the write.
    pub user_mutation_lock: tokio::sync::Mutex<()>,
    /// Serializes provider create/rename (`provider_create_lock`).
    pub provider_create_lock: tokio::sync::Mutex<()>,
    /// YAML model_group_alias map captured before DB overlay.
    pub alias_yaml_base: RwLock<indexmap::IndexMap<String, wiwi_config::models::AliasValue>>,
    pub login_throttle: AttemptThrottle,
    pub signup_throttle: AttemptThrottle,
    pub spend_charge_failures: AtomicI64,
    /// Batched spend buffer (`wiwi_settings.spend_batching_enabled`).
    pub spend: RwLock<Option<Arc<wiwi_auth::SpendBuffer>>>,
    /// Configured Prometheus route path (`router_settings.prometheus_path`).
    pub metrics_path: String,
    pub shutdown: AtomicBool,
    pub started: Instant,
    /// Background Cline OAuth token auto-refresh. `None` until `start_oauth_refreshers`
    /// is called from startup (mirrors Python's `state.cline_refresh`).
    pub cline_refresh: RwLock<Option<Arc<wiwi_providers::cline_auto_refresh::ClineAutoRefresh>>>,
    /// Background Hermes (Nous Portal) OAuth token auto-refresh. `None` until
    /// `start_oauth_refreshers` is called from startup (mirrors Python's
    /// `state.hermes_refresh`).
    pub hermes_refresh: RwLock<Option<Arc<wiwi_providers::hermes_auto_refresh::HermesAutoRefresh>>>,
    /// Lazily-built workers for pre-lifespan callers (tests, minimal
    /// states) — Python's `_worker_for` fallback, cached on the state so
    /// it dies with it. Never started: only their lock/circuit/ownership
    /// logic is used, and a second sweeper would double-rotate
    /// single-use grants.
    cline_refresh_fallback:
        RwLock<Option<Arc<wiwi_providers::cline_auto_refresh::ClineAutoRefresh>>>,
    hermes_refresh_fallback:
        RwLock<Option<Arc<wiwi_providers::hermes_auto_refresh::HermesAutoRefresh>>>,
}

impl AppState {
    pub fn new(config: WiwiConfig) -> Result<Arc<AppState>, String> {
        // Python `create_app` (`app.py:1703`): fail closed on a config that would
        // allow forged admin sessions (checked here and in `init_db`).
        if config.general_settings.master_key.is_empty()
            && std::env::var("WIWI_SESSION_SECRET")
                .ok()
                .filter(|s| !s.is_empty())
                .is_none()
        {
            return Err(
                "no session secret configured: set WIWI_MASTER_KEY (or WIWI_SESSION_SECRET). Refusing to start with a default secret, which would allow forged admin sessions."
                    .to_string(),
            );
        }
        let router = Arc::new(Router::new(&config)?);
        // Python `CostEngine()` starts empty and loads only DB prices — seeding
        // fake $0 rows here both mispriced usage and listed phantom /admin/pricing rows.
        let cost = Arc::new(parking_lot::RwLock::new(wiwi_cost::CostEngine::new(None)));
        let ws_cfg = &config.wiwi_settings;
        let gateway = Gateway::with_http_limits(
            router.clone(),
            cost.clone(),
            ws_cfg.drop_params,
            HttpPoolLimits {
                max_connections: ws_cfg.http_max_connections.max(1) as usize,
                max_keepalive_connections: ws_cfg.http_max_keepalive_connections.max(0) as usize,
                keepalive_expiry_s: ws_cfg.http_keepalive_expiry_s.max(1.0),
            },
        );
        let logs = Arc::new(LoggingSubsystem::new());
        {
            let logs2 = logs.clone();
            router.set_log_proxy(Arc::new(move |level, message, request_id| {
                let lvl = match level {
                    "debug" => wiwi_logging::events::ProxyLevel::Debug,
                    "warn" => wiwi_logging::events::ProxyLevel::Warn,
                    "error" => wiwi_logging::events::ProxyLevel::Error,
                    _ => wiwi_logging::events::ProxyLevel::Info,
                };
                logs2.log_proxy(lvl, message.to_string(), request_id.to_string());
            }));
        }
        let rs = &config.router_settings;
        // Redis-backed limiting when a URL is configured (REDIS_URL env
        // overrides config, mirroring DATABASE_URL): the in-memory limiter
        // is per-process, so N workers multiply every rpm/tpm cap by N.
        // RedisRateLimiter falls back to memory on a connection failure, so
        // a configured-but-unavailable Redis degrades rather than refusing
        // traffic.
        let limiter_redis = std::env::var("REDIS_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let url = config.general_settings.redis_url.trim();
                if url.is_empty() {
                    None
                } else {
                    Some(url.to_string())
                }
            });
        let limiter = match limiter_redis.as_deref() {
            Some(url) => Limiter::Redis(Box::new(wiwi_ratelimit::RedisRateLimiter::new(
                url,
                rs.global_rpm,
                rs.global_tpm,
            ))),
            None => Limiter::Memory(wiwi_ratelimit::RateLimiter::new(
                rs.global_rpm,
                rs.global_tpm,
            )),
        };
        // Response cache (off by default). Redis backend when redis_url is
        // set (same env-overrides-config resolution as the limiter above);
        // memory otherwise. Opt-in semantic cache reuses its bodies.
        let cs = &config.cache_settings;
        let response_cache = if cs.enabled {
            Some(wiwi_cache::build_response_cache(
                cs,
                limiter_redis.as_deref().unwrap_or(""),
            ))
        } else {
            None
        };
        let ws = &config.wiwi_settings;
        let (semantic_cache, semantic_embedder) =
            match wiwi_cache::build_semantic_cache(cs, response_cache.clone()) {
                Some((sc, emb)) => (Some(sc), Some(emb)),
                None => (None, None),
            };
        let singleflight = if ws.singleflight_enabled {
            Some(Arc::new(wiwi_cache::SingleFlight::<
                wiwi_providers::base::WiwiError,
            >::new(
                ws.singleflight_max_flights.max(1) as usize,
                ws.singleflight_max_waiters.max(0) as usize,
            )))
        } else {
            None
        };
        let journal_dir = std::env::var("WIWI_STREAM_JOURNAL_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| rs.stream_journal_dir.clone());
        let journals = Arc::new(wiwi_streaming::tape_store::JournalStore::new(
            journal_dir,
            rs.stream_journal_ttl_s,
            rs.stream_journal_max_bytes,
        ));
        let metrics_path_init = config.router_settings.prometheus_path.clone();
        Ok(Arc::new(AppState {
            config: RwLock::new(config),
            router,
            cost,
            gateway: RwLock::new(gateway),
            logs,
            db: RwLock::new(None),
            auth: RwLock::new(None),
            users: RwLock::new(None),
            config_store: RwLock::new(None),
            response_store: RwLock::new(None),
            limiter,
            journals,
            response_cache,
            singleflight,
            semantic_cache,
            semantic_embedder,
            response_sweep_task: parking_lot::Mutex::new(None),
            log_retention: parking_lot::Mutex::new(None),
            opencode_version_refresh: parking_lot::Mutex::new(None),
            cline_version_refresh: parking_lot::Mutex::new(None),
            health_healer: parking_lot::Mutex::new(None),
            cache_refreshing: parking_lot::Mutex::new(HashSet::new()),
            alert_rules: RwLock::new(Vec::new()),
            cline_models_cache: RwLock::new(None),
            oauth_pending: RwLock::new(HashMap::new()),
            pg_bearers: PgBearerCache::default(),
            pg_locks: parking_lot::Mutex::new(HashMap::new()),
            user_mutation_lock: tokio::sync::Mutex::new(()),
            provider_create_lock: tokio::sync::Mutex::new(()),
            alias_yaml_base: RwLock::new(indexmap::IndexMap::new()),
            login_throttle: AttemptThrottle::new(10, 300.0),
            signup_throttle: AttemptThrottle::new(5, 3600.0),
            spend_charge_failures: AtomicI64::new(0),
            spend: RwLock::new(None),
            metrics_path: metrics_path_init,
            shutdown: AtomicBool::new(false),
            started: Instant::now(),
            cline_refresh: RwLock::new(None),
            hermes_refresh: RwLock::new(None),
            cline_refresh_fallback: RwLock::new(None),
            hermes_refresh_fallback: RwLock::new(None),
        }))
    }

    pub async fn db(&self) -> Option<Db> {
        self.db.read().await.clone()
    }

    pub async fn config_store(&self) -> Option<Arc<ConfigStore>> {
        self.config_store.read().await.clone()
    }

    /// Port of `evict_expired_pending` — drop every expired pending OAuth
    /// session, whatever flow owns it. The browser flows share
    /// `oauth_pending` but not a TTL, so the rule lives on the session
    /// (`ttl_s`, stamped at creation) rather than in the sweep (AUDIT #424).
    pub async fn evict_expired_pending(&self) {
        let now = wiwi_recovery::wall_clock();
        self.oauth_pending.write().await.retain(|_, sess| {
            let created_at = sess
                .get("created_at")
                .and_then(Value::as_f64)
                .unwrap_or(now);
            let ttl_s = sess.get("ttl_s").and_then(Value::as_f64).unwrap_or(600.0);
            now - created_at <= ttl_s
        });
    }

    pub async fn response_store(&self) -> Option<Arc<ResponseStore>> {
        self.response_store.read().await.clone()
    }

    /// Port of `_apply_cline_default_models` + lifespan reconciliation of the
    /// stored `cline_settings:default_models` setting at startup: one
    /// deployment per Cline account under `cline:<model_id>`, idempotent and
    /// persisted so restarts rebuild identical groups.
    pub async fn apply_stored_cline_defaults(&self) {
        let saved = match self.config_store().await {
            Some(store) => store
                .get_setting("cline_settings:default_models")
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let Some(Value::Array(list)) = saved else {
            return;
        };
        let ids: Vec<String> = list
            .into_iter()
            .map(|v| match v {
                Value::String(s) => s,
                other => other.to_string(),
            })
            .collect();
        if ids.is_empty() {
            return;
        }
        let store = self.config_store().await;
        let mut applied = 0usize;
        for mid in &ids {
            let gname = format!("cline:{mid}");
            for acct in self.router.providers_snapshot() {
                if acct.provider_type != "cline" {
                    continue;
                }
                if self
                    .router
                    .group(&gname)
                    .iter()
                    .any(|d| Arc::ptr_eq(&d.provider, &acct) && d.model_id == *mid)
                {
                    continue;
                }
                let dep = Arc::new(wiwi_router::Deployment::new(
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
                ));
                self.router.add_deployment(dep);
                if let Some(store) = &store {
                    if let Err(e) = store
                        .add_deployment(&gname, &acct.name, mid, 1, None, None, None, None, None)
                        .await
                    {
                        tracing::debug!(group = %gname, provider = %acct.name, error = %e, "cline_default_deployment_dup");
                    }
                }
                applied += 1;
            }
        }
        if applied > 0 {
            self.router.rebuild_cross_provider_pools();
        }
    }

    /// Port of `init_db` — open the pool and build the services.
    pub async fn init_db(self: &Arc<Self>) -> Result<(), String> {
        // Python `lifespan` (`app.py:1564`): `tracer.configure(state.config.telemetry)`.
        {
            let telemetry = self.config.read().await.telemetry.clone();
            wiwi_core::telemetry::Tracer::global().configure(&telemetry);
        }
        let gs = self.config.read().await.general_settings.clone();
        let url = std::env::var("DATABASE_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(gs.database_url.clone()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "sqlite:wiwi.db".to_string());
        let db = open_db_with_pool(
            &url,
            gs.db_pool_size,
            gs.db_max_overflow,
            gs.db_pool_recycle_s,
        )
        .await?;
        let auth = Arc::new(AuthService::new(
            db.clone(),
            &gs.master_key,
            gs.max_keys_per_user.max(0) as usize,
            gs.shared_database,
            gs.reservation_stale_s,
        ));
        auth.startup().await.map_err(|e| e.to_string())?;
        let session_secret = std::env::var("WIWI_SESSION_SECRET")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| gs.master_key.clone());
        if session_secret.is_empty() {
            return Err(
                "no session secret configured: set WIWI_MASTER_KEY (or WIWI_SESSION_SECRET). Refusing to start with a default secret, which would allow forged admin sessions."
                    .to_string(),
            );
        }
        let users = Arc::new(UserService::new(db.clone(), session_secret));
        users.startup().await.map_err(|e| e.to_string())?;
        let store = Arc::new(ConfigStore::new(db.clone()));
        store.startup().await.map_err(|e| e.to_string())?;
        let ws = self.config.read().await.wiwi_settings.clone();
        wiwi_providers::nim_tool_schema::configure_schema_cache(
            ws.tool_schema_cache_entries.max(0) as usize,
        );
        let response_store = if ws.store_responses {
            Some(Arc::new(ResponseStore::new(
                db.clone(),
                ws.response_store_ttl_s,
            )))
        } else {
            None
        };
        // Background TTL sweeper for stored responses (interval 0 disables it;
        // expiry stays enforced on read). Loop sleeps first, like Python's
        // sweep_forever, and never dies on a transient DB error.
        if ws.response_store_sweep_interval_s > 0.0 {
            if let Some(st) = response_store.as_ref() {
                let st = st.clone();
                let interval = ws.response_store_sweep_interval_s;
                let handle = tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs_f64(interval)).await;
                        match st.sweep().await {
                            Ok(removed) if removed > 0 => {
                                tracing::info!(removed, "stored_responses_swept");
                            }
                            Ok(_) => {}
                            Err(e) => {
                                tracing::warn!(error = %e, "stored_responses_sweep_failed");
                            }
                        }
                    }
                });
                *self.response_sweep_task.lock() = Some(handle);
            }
        }

        // The durable log sink shares the same pool.
        let log_db = match &db {
            Db::Sqlite(pool) => LogDb::sqlite(pool.clone()),
            Db::Postgres(pool) => LogDb::postgres(pool.clone()),
        };
        let sink = Arc::new(DBSink::new(log_db));
        if let Err(e) = sink.startup().await {
            tracing::warn!(error = %e, "log sink startup failed");
        }
        self.logs.set_db_sink(Some(sink));
        self.logs.start();
        // Periodic rollup+prune of `request_logs` / `audit_logs` (Python
        // `app.py` starts `LogRetention(self)` right after `set_db_sink`).
        {
            let weak = Arc::downgrade(self);
            let fallback = wiwi_logging::retention::RetentionSettings {
                log_retention_days: ws.log_retention_days,
                log_max_rows: ws.log_max_rows,
                log_prune_interval_s: ws.log_prune_interval_s,
            };
            let settings: wiwi_logging::retention::SettingsFn = Arc::new(move || {
                if let Some(st) = weak.upgrade() {
                    if let Ok(c) = st.config.try_read() {
                        return wiwi_logging::retention::RetentionSettings {
                            log_retention_days: c.wiwi_settings.log_retention_days,
                            log_max_rows: c.wiwi_settings.log_max_rows,
                            log_prune_interval_s: c.wiwi_settings.log_prune_interval_s,
                        };
                    }
                }
                fallback
            });
            let retention = Arc::new(wiwi_logging::retention::LogRetention::new(
                self.logs.clone(),
                settings,
            ));
            retention.start();
            *self.log_retention.lock() = Some(retention);
        }

        // Lay the DB-managed config over the YAML-built router.
        self.apply_stored_config(&store).await?;
        // Prices: DB entries extend the table, preserving all rate columns and
        // attaching provider-scoped overrides (`providers` sub-map) so scoped
        // prices survive a restart (Python config_store.load_prices + scopes).
        {
            let mut entries: std::collections::HashMap<String, Map<String, Value>> =
                std::collections::HashMap::new();
            if let Ok(prices) = store.load_prices().await {
                for (model, entry) in prices {
                    if let Some(obj) = entry.as_object() {
                        entries.insert(model, obj.clone());
                    }
                }
            }
            // Group scopes and attach to their model entries.
            if let Ok(scopes) = store.load_price_scopes().await {
                let mut grouped: std::collections::HashMap<String, Map<String, Value>> =
                    std::collections::HashMap::new();
                for (model, scope, rates) in scopes {
                    grouped
                        .entry(model)
                        .or_default()
                        .insert(scope, Value::Object(rates));
                }
                for (model, sc_map) in grouped {
                    entries
                        .entry(model.clone())
                        .or_default()
                        .insert("providers".into(), Value::Object(sc_map));
                }
            }
            let mut cost = self.cost.write();
            for (model, entry) in entries {
                cost.insert_entry(&model, entry);
            }
        }
        if let Ok(Some(rules)) = store.get_setting("alert_rules").await {
            if let Some(list) = rules.as_array() {
                *self.alert_rules.write().await = list.clone();
            }
        }
        let spend_buf = {
            let ws = self.config.read().await.wiwi_settings.clone();
            if ws.spend_batching_enabled {
                let buf = Arc::new(wiwi_auth::SpendBuffer::new(
                    auth.clone(),
                    (ws.spend_flush_interval_ms as f64 / 1000.0).max(0.01),
                    ws.spend_flush_max_pending,
                    ws.spend_flush_max_dollars_per_key,
                    true,
                ));
                auth.set_spend_buffer(Some(buf.clone()));
                buf.start();
                Some(buf)
            } else {
                None
            }
        };
        *self.spend.write().await = spend_buf;
        *self.auth.write().await = Some(auth);
        *self.users.write().await = Some(users);
        *self.config_store.write().await = Some(store);
        *self.response_store.write().await = response_store;
        *self.db.write().await = Some(db);
        Ok(())
    }

    async fn apply_stored_config(&self, store: &ConfigStore) -> Result<(), String> {
        // Port of `AppState._load_db_config`: layer DB rows over the YAML-built
        // router directly so tombstones remove YAML entries, existing
        // accounts' deployments see updated fields, and limits/weights apply.
        let rows = store
            .load_providers()
            .await
            .map_err(|e| format!("load providers: {e}"))?;
        let known_types: std::collections::HashSet<&str> = wiwi_config::models::PROVIDER_TYPES
            .iter()
            .copied()
            .collect();
        for p in &rows {
            let name = p["name"].as_str().unwrap_or("");
            if name.is_empty() {
                continue;
            }
            if p["detached"].as_bool().unwrap_or(false) {
                self.router.remove_provider(name);
                continue;
            }
            let ptype = p["provider_type"].as_str().unwrap_or("");
            if !known_types.contains(ptype) {
                tracing::warn!(
                    provider = name,
                    provider_type = ptype,
                    "db_provider_type_unknown"
                );
                continue;
            }
            let base_url = p["base_url"].as_str().unwrap_or("").to_string();
            let timeout_s = p["timeout_s"].as_f64().unwrap_or(120.0);
            let extra_headers: std::collections::HashMap<String, String> = p["extra_headers"]
                .as_str()
                .and_then(|s| serde_json::from_str(s).ok())
                .or_else(|| {
                    p["extra_headers"].as_object().map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                            .collect()
                    })
                })
                .unwrap_or_default();
            let round_robin = p["round_robin"].as_bool().unwrap_or(true);
            let enabled = p["enabled"].as_bool().unwrap_or(true);
            let alias_id = p["alias_id"].as_str().map(str::to_string);
            let keys = self
                .router
                .provider(name)
                .map(|a| a.keys())
                .unwrap_or_default();
            let acct = Arc::new(ProviderAccount::new(
                name,
                ptype,
                base_url,
                timeout_s,
                extra_headers,
                round_robin,
                enabled,
                keys,
                alias_id,
            ));
            self.router.upsert_provider(acct);
        }
        for p in &rows {
            let Some(alias) = p["alias_id"].as_str() else {
                continue;
            };
            let name = p["name"].as_str().unwrap_or("");
            if alias.is_empty() || p["detached"].as_bool().unwrap_or(false) {
                continue;
            }
            if self.router.provider(name).is_some() {
                if let Err(e) = self
                    .router
                    .set_provider_alias(name, Some(alias.to_string()))
                {
                    tracing::warn!(provider = name, error = %e, "alias_assign_skipped");
                }
            }
        }
        if let Ok(keys) = store.load_keys().await {
            for k in keys {
                let provider = k["provider"].as_str().unwrap_or("");
                let label = k["label"].as_str().unwrap_or("");
                if provider.is_empty() || label.is_empty() {
                    continue;
                }
                let Some(acct) = self.router.provider(provider) else {
                    continue;
                };
                let mut cur = acct.keys();
                if k["detached"].as_bool().unwrap_or(false) {
                    cur.retain(|x| x.label != label);
                    acct.set_keys(cur);
                    continue;
                }
                let secret = k["secret"].as_str().unwrap_or("");
                let weight = k["weight"].as_i64().unwrap_or(1);
                let enabled = k["enabled"].as_bool().unwrap_or(true);
                if let Some(existing) = cur.iter_mut().find(|x| x.label == label) {
                    if !secret.is_empty() {
                        existing.secret = secret.to_string();
                    }
                    existing.weight = weight;
                    existing.enabled = enabled;
                } else {
                    cur.push(ProviderKey::new(label, secret, weight, enabled));
                }
                acct.set_keys(cur);
            }
        }
        if let Ok(deps) = store.load_deployments().await {
            for d in deps {
                let group = d["group"].as_str().unwrap_or("").to_string();
                let provider = d["provider"].as_str().unwrap_or("").to_string();
                let model = d["model"].as_str().unwrap_or("").to_string();
                if group.is_empty() || provider.is_empty() || model.is_empty() {
                    continue;
                }
                if d["detached"].as_bool().unwrap_or(false) {
                    self.router.take_deployments_matching(&group, &|dep| {
                        dep.provider.name == provider && dep.model_id == model
                    });
                    continue;
                }
                let Some(acct) = self.router.provider(&provider) else {
                    continue;
                };
                let weight = d["weight"].as_i64().unwrap_or(1);
                let existing = self
                    .router
                    .group(&group)
                    .into_iter()
                    .find(|dep| dep.provider.name == provider && dep.model_id == model);
                if let Some(ex) = existing {
                    let rpm = d["rpm"].as_i64().or(ex.rpm);
                    let tpm = d["tpm"].as_i64().or(ex.tpm);
                    let timeout = d["timeout"].as_f64().or(ex.timeout);
                    let max_tokens = d["max_tokens"].as_i64().or(ex.max_tokens);
                    let prompt_cache = d["prompt_cache"].as_bool().unwrap_or(ex.prompt_cache);
                    self.router.update_deployment_limits(
                        &group,
                        &provider,
                        &model,
                        rpm,
                        tpm,
                        timeout,
                        max_tokens,
                        prompt_cache,
                    );
                    self.router
                        .update_deployment_weight(&group, &provider, &model, weight);
                } else {
                    let extra_headers: indexmap::IndexMap<String, String> = d["extra_headers"]
                        .as_object()
                        .map(|m| {
                            m.iter()
                                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                                .collect()
                        })
                        .unwrap_or_default();
                    let dep = wiwi_router::Deployment::new(
                        &group,
                        acct,
                        &model,
                        weight,
                        d["rpm"].as_i64(),
                        d["tpm"].as_i64(),
                        d["timeout"].as_f64(),
                        d["max_tokens"].as_i64(),
                        extra_headers,
                        Map::new(),
                        d["prompt_cache"].as_bool().unwrap_or(false),
                        None,
                        true,
                        None,
                    );
                    self.router.add_deployment(Arc::new(dep));
                }
            }
        }
        self.router.rebuild_cross_provider_pools();

        if let Ok(Some(v)) = store.get_setting("routing_strategy").await {
            if let Ok(strategy) = serde_json::from_value::<wiwi_config::models::RoutingStrategy>(v)
            {
                self.router.set_strategy(strategy);
            }
        }

        let yaml_base = self.router.settings.model_group_alias.clone();
        *self.alias_yaml_base.write().await = yaml_base.clone();
        if let Ok(Some(Value::Object(overlay))) = store.get_setting("model_group_alias").await {
            let mut merged = yaml_base;
            for (k, v) in overlay {
                if v.is_null() {
                    merged.shift_remove(&k);
                } else if let Some(coerced) = wiwi_config::models::coerce_alias_value(&v) {
                    merged.insert(k, coerced);
                } else {
                    tracing::warn!(key = %k, "alias_overlay_dropped");
                }
            }
            self.router.set_aliases(merged);
        }

        if let Ok(Some(rules)) = store.get_setting("alert_rules").await {
            if let Some(list) = rules.as_array() {
                *self.alert_rules.write().await = list.clone();
            }
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::Release);
        // Python `lifespan` teardown (`app.py:1625`): bounded `tracer.shutdown()`.
        wiwi_core::telemetry::Tracer::global().shutdown(5.0);
        if let Some(buf) = self.spend.write().await.take() {
            buf.stop().await;
        }
        if let Some(w) = self.hermes_refresh.write().await.take() {
            w.stop().await;
        }
        if let Some(w) = self.cline_refresh.write().await.take() {
            w.stop().await;
        }
        *self.hermes_refresh_fallback.write().await = None;
        *self.cline_refresh_fallback.write().await = None;
        if let Some(task) = self.response_sweep_task.lock().take() {
            task.abort();
        }
        let retention = self.log_retention.lock().take();
        if let Some(r) = retention {
            r.stop().await;
        }
        self.journals.stop().await;
        if let wiwi_ratelimit::Limiter::Redis(r) = &self.limiter {
            r.close().await;
        }
        let ov = self.opencode_version_refresh.lock().take();
        if let Some(mut ov) = ov {
            ov.stop().await;
        }
        let cv = self.cline_version_refresh.lock().take();
        if let Some(mut cv) = cv {
            cv.stop().await;
        }
        let healer = self.health_healer.lock().take();
        if let Some(h) = healer {
            h.stop().await;
        }
        if let Some(emb) = &self.semantic_embedder {
            emb.close().await;
        }
        if let Some(cache) = &self.response_cache {
            cache.aclose().await;
        }
        self.logs.stop().await;
    }

    /// Start the Cline and Hermes OAuth background auto-refreshers and wire
    /// their on-demand 401 hooks onto the gateway. Port of the lifespan
    /// sequence in wiwi/server/app.py. Call once, after init_db has attached
    /// a config store.
    pub async fn start_oauth_refreshers(self: &Arc<Self>) {
        self.start_cline_refresher().await;
        self.start_hermes_refresher().await;
    }

    /// Port of `_worker_for` (Cline) -- the live refresher when startup has
    /// run, else a lazily-built fallback cached on the state. Its deps hold
    /// only a `Weak` reference to the state, so the cache cannot keep the
    /// state alive (Python caches the fallback on `id(state)`). The fallback is never
    /// started: only its lock/circuit/ownership logic is used, and a second
    /// sweeper would double-rotate single-use grants.
    pub async fn cline_worker(
        self: &Arc<Self>,
    ) -> Arc<wiwi_providers::cline_auto_refresh::ClineAutoRefresh> {
        if let Some(w) = self.cline_refresh.read().await.clone() {
            return w;
        }
        let mut slot = self.cline_refresh_fallback.write().await;
        if let Some(w) = slot.clone() {
            return w;
        }
        let worker =
            wiwi_providers::cline_auto_refresh::ClineAutoRefresh::new(self.cline_refresh_deps());
        *slot = Some(worker.clone());
        worker
    }

    /// The closure wiring shared by the startup refresher and the lazily
    /// built fallback above: settings records via the config store, pool
    /// snapshots via the live router, credential writes in-memory first.
    fn cline_refresh_deps(
        self: &Arc<Self>,
    ) -> wiwi_providers::cline_auto_refresh::ClineRefreshDeps {
        let weak1 = Arc::downgrade(self);
        let weak2 = Arc::downgrade(self);
        let weak3 = Arc::downgrade(self);
        wiwi_providers::cline_auto_refresh::ClineRefreshDeps {
            get_setting: std::sync::Arc::new(move |key: String| {
                let this = weak1.clone();
                Box::pin(async move {
                    let this = this.upgrade()?;
                    match this.config_store().await {
                        Some(store) => store.get_setting(&key).await.ok().flatten(),
                        None => None,
                    }
                })
                    as std::pin::Pin<Box<dyn Future<Output = Option<serde_json::Value>> + Send>>
            }),
            set_setting: std::sync::Arc::new(move |key: String, value: serde_json::Value| {
                let this = weak2.clone();
                Box::pin(async move {
                    let Some(this) = this.upgrade() else {
                        return Ok(());
                    };
                    let Some(store) = this.config_store().await else {
                        return Err("config store unavailable".to_string());
                    };
                    store
                        .set_setting(&key, &value)
                        .await
                        .map_err(|e| e.to_string())
                })
                    as std::pin::Pin<Box<dyn Future<Output = Result<(), String>> + Send>>
            }),
            provider_types: {
                let this = Arc::downgrade(self);
                std::sync::Arc::new(move || {
                    let Some(this) = this.upgrade() else {
                        return Vec::new();
                    };
                    futures::executor::block_on(this.provider_types_snapshot())
                })
            },
            provider_keys: {
                let this = Arc::downgrade(self);
                std::sync::Arc::new(move |provider: String| {
                    this.upgrade()
                        .map(|this| this.provider_keys_snapshot(&provider))
                        .unwrap_or_default()
                })
            },
            store_key_credential: std::sync::Arc::new(
                move |provider: String, label: String, access_token_value: String| {
                    let this = weak3.clone();
                    Box::pin(async move {
                        let Some(this) = this.upgrade() else {
                            return;
                        };
                        // In-memory pool first: a rotated single-use token must land
                        // on the live key before the DB write below, and the key's
                        // health resets (mirrors k.recover(force=True)). Disabled
                        // state and weight are preserved (`store_access_token`).
                        let mut shape = None;
                        if let Some(acct) = this.router.provider(&provider) {
                            acct.update_key(&label, |k| {
                                k.secret = access_token_value.clone();
                                k.recover(true);
                                shape = Some((k.weight, k.enabled));
                            });
                        }
                        if let Some(store) = this.config_store().await {
                            if let Some((weight, enabled)) = shape {
                                let _ = store
                                    .update_key_secret(
                                        &provider,
                                        &label,
                                        &access_token_value,
                                        weight,
                                        enabled,
                                    )
                                    .await;
                            } else {
                                let _ = store
                                    .update_key(
                                        &provider,
                                        &label,
                                        Some(&access_token_value),
                                        None,
                                        None,
                                    )
                                    .await;
                            }
                        }
                    }) as std::pin::Pin<Box<dyn Future<Output = ()> + Send>>
                },
            ),
        }
    }

    async fn start_cline_refresher(self: &Arc<Self>) {
        let worker =
            wiwi_providers::cline_auto_refresh::ClineAutoRefresh::new(self.cline_refresh_deps());
        worker.start();
        let gw = self.gateway.read().await.clone();
        gw.set_cline_refresh(wiwi_providers::cline_auto_refresh::refresh_for_provider(
            worker.clone(),
        ));
        *self.cline_refresh.write().await = Some(worker);
    }
    /// Port of `_worker_for` (Hermes) -- the live refresher when startup
    /// has run, else a lazily-built fallback cached on the state. Like the
    /// Cline fallback it is never started: only its lock/circuit logic is
    /// used, and a second sweeper would double-rotate single-use grants.
    pub async fn hermes_worker(
        self: &Arc<Self>,
    ) -> Arc<wiwi_providers::hermes_auto_refresh::HermesAutoRefresh> {
        if let Some(w) = self.hermes_refresh.read().await.clone() {
            return w;
        }
        let mut slot = self.hermes_refresh_fallback.write().await;
        if let Some(w) = slot.clone() {
            return w;
        }
        let worker =
            wiwi_providers::hermes_auto_refresh::HermesAutoRefresh::new(self.hermes_refresh_deps());
        *slot = Some(worker.clone());
        worker
    }

    /// Hermes mirrors the Cline deps wiring above, with one delta: there is
    /// no settings record (each account lives on its pool key as a
    /// `hermes:<json>` credential blob, so the refresh result is written
    /// back to that key).
    fn hermes_refresh_deps(
        self: &Arc<Self>,
    ) -> wiwi_providers::hermes_auto_refresh::HermesRefreshDeps {
        let weak1 = Arc::downgrade(self);
        wiwi_providers::hermes_auto_refresh::HermesRefreshDeps {
            provider_types: {
                let this = Arc::downgrade(self);
                std::sync::Arc::new(move || {
                    let Some(this) = this.upgrade() else {
                        return Vec::new();
                    };
                    futures::executor::block_on(this.provider_types_snapshot())
                })
            },
            provider_keys: {
                let this = Arc::downgrade(self);
                std::sync::Arc::new(move |provider: String| {
                    this.upgrade()
                        .map(|this| this.provider_keys_snapshot(&provider))
                        .unwrap_or_default()
                })
            },
            update_key_credential: std::sync::Arc::new(
                move |provider: String, label: String, credential_value: String| {
                    let this = weak1.clone();
                    Box::pin(async move {
                        let Some(this) = this.upgrade() else {
                            return;
                        };
                        // Only the named account's key is touched — a rotation must
                        // never clobber a sibling account's credential (AUDIT
                        // #427). In-memory pool first; the DB write is the durable
                        // copy. `enabled` is deliberately not forced: a token
                        // rotation is not an operator enable/disable action.
                        if let Some(acct) = this.router.provider(&provider) {
                            acct.update_key(&label, |k| {
                                k.secret = credential_value.clone();
                                k.recover(true);
                            });
                        }
                        if let Some(store) = this.config_store().await {
                            let _ = store
                                .update_key(&provider, &label, Some(&credential_value), None, None)
                                .await;
                        }
                    }) as std::pin::Pin<Box<dyn Future<Output = ()> + Send>>
                },
            ),
        }
    }

    async fn start_hermes_refresher(self: &Arc<Self>) {
        let worker =
            wiwi_providers::hermes_auto_refresh::HermesAutoRefresh::new(self.hermes_refresh_deps());
        worker.start();
        let gw = self.gateway.read().await.clone();
        gw.set_refresh_hook(
            "hermes",
            wiwi_providers::hermes_auto_refresh::refresh_for_provider(worker.clone()),
        );
        *self.hermes_refresh.write().await = Some(worker);
    }
    async fn provider_types_snapshot(&self) -> Vec<(String, String)> {
        self.router
            .provider_names()
            .into_iter()
            .filter_map(|name| {
                self.router
                    .provider(&name)
                    .map(|acct| (name, acct.provider_type.clone()))
            })
            .collect()
    }

    fn provider_keys_snapshot(&self, provider: &str) -> Vec<(String, String)> {
        match self.router.provider(provider) {
            Some(acct) => acct
                .keys()
                .into_iter()
                .map(|k| (k.label, k.secret))
                .collect(),
            None => Vec::new(),
        }
    }
}

/// Open the configured database (`sqlite:...` or `postgres://...`).
pub async fn open_db(url: &str) -> Result<Db, String> {
    open_db_with_pool(url, 10, 0, 0.0).await
}

/// Open the database with explicit Postgres pool sizing/recycle settings
/// (Python `pool_size=max(1, ...)`, `max_overflow=max(0, ...)`,
/// `pool_recycle=db_pool_recycle_s`). SQLite pool behavior is unchanged.
pub async fn open_db_with_pool(
    url: &str,
    pool_size: i64,
    max_overflow: i64,
    pool_recycle_s: f64,
) -> Result<Db, String> {
    let normalized = normalize_db_url(url);
    if normalized.starts_with("postgres") {
        let opts = pg_options(&normalized)?;
        let host = opts.get_host().to_string();
        let mut builder = sqlx::postgres::PgPoolOptions::new()
            .max_connections((pool_size.max(1) + max_overflow.max(0)) as u32)
            // A serverless Postgres (Neon's default is scale-to-zero) drops
            // every connection while suspended and takes a moment to wake on
            // the first one, so a handshake can outlast a tight acquire
            // budget. 60s is still far below any request timeout.
            .acquire_timeout(std::time::Duration::from_secs(60));
        if pool_recycle_s.is_finite() && pool_recycle_s > 0.0 {
            builder =
                builder.max_lifetime(Some(std::time::Duration::from_secs_f64(pool_recycle_s)));
        }
        let pool = builder
            .connect_with(opts)
            .await
            .map_err(|e| format!("cannot connect to PostgreSQL at {host}: {e}"))?;
        Ok(Db::postgres(pool))
    } else {
        let path = normalized.strip_prefix("sqlite:").unwrap_or(&normalized);
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(opts)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Db::sqlite(pool))
    }
}

/// Normalize a `DATABASE_URL` into the spelling sqlx parses.
///
/// Every driver this project has used hands out its own prefix: SQLAlchemy's
/// `sqlite+aiosqlite:///` and `postgresql+asyncpg://`, plain `postgres://` or
/// `postgresql://`, and the `+psycopg` variants. Surrounding whitespace is
/// dropped first — a connection string pasted out of a dashboard very often
/// carries a trailing newline, and sqlx reports that as a malformed URL, which
/// reads like a credentials problem.
pub fn normalize_db_url(url: &str) -> String {
    let mut out = url
        .trim()
        .replace("sqlite+aiosqlite:///", "sqlite:")
        .replace("sqlite:///", "sqlite:");
    for scheme in [
        "postgresql+asyncpg://",
        "postgresql+psycopg2://",
        "postgresql+psycopg://",
    ] {
        if let Some(rest) = out.strip_prefix(scheme) {
            out = format!("postgres://{rest}");
        }
    }
    out
}

/// Postgres connect options tuned for the managed providers people point this
/// gateway at (Neon, Supabase, Railway, Fly).
///
/// * PgBouncer in transaction mode — every `*-pooler` host Neon publishes, and
///   any URL carrying `pgbouncer=true` — cannot carry server-side prepared
///   statements across transactions. sqlx keeps a per-connection statement
///   cache by default, so the second query on a pooled connection fails with
///   `prepared statement "sqlx_s_1" does not exist`. Turning that cache off is
///   the supported fix: queries become unnamed/extended-protocol one-shots.
/// * `sslmode=require` (what Neon prints) is honoured as-is: sqlx's `Require`
///   means "TLS, no certificate verification", which is exactly the contract
///   libpq's `require` has. With no `sslmode` the default is `prefer`, which
///   still negotiates TLS first, so a managed Postgres works either way and a
///   plain local/containerised one falls back to plaintext.
/// * Unrecognized parameters (`channel_binding=require`, `pgbouncer=true`) are
///   ignored by sqlx's URL parser with a warning, so a copy-pasted string is
///   usable verbatim.
pub fn pg_options(url: &str) -> Result<sqlx::postgres::PgConnectOptions, String> {
    let opts: sqlx::postgres::PgConnectOptions = url
        .parse()
        .map_err(|e| format!("invalid Postgres DATABASE_URL: {e}"))?;
    let pooled = pooled_endpoint(url, opts.get_host());
    // `application_name` shows up in pg_stat_activity, which is how an operator
    // on a shared/managed cluster tells this gateway's connections apart.
    let opts = opts.application_name("wiwi");
    Ok(if pooled {
        opts.statement_cache_capacity(0)
    } else {
        opts
    })
}

/// Is this a PgBouncer (transaction-pooled) endpoint?
///
/// Neon publishes one endpoint per project with a `-pooler` hostname;
/// Supabase's pooler host instead carries a `.pooler.` segment (e.g.
/// `aws-0-eu-central-1.pooler.supabase.com`); Railway appends
/// `?pgbouncer=true` to the direct host. Kept separate from [`pg_options`]
/// because it is the one part of the decision a test can observe — sqlx 0.8
/// exposes no getter for the statement cache.
fn pooled_endpoint(url: &str, host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host.contains("-pooler") || host.contains(".pooler.") || url.contains("pgbouncer=true")
}

/// Map a stored key row's JSON into the live pool's `ProviderKey`.
pub fn provider_key_from_row(row: &Value) -> Option<ProviderKey> {
    let label = row["label"].as_str()?.to_string();
    let secret = row["secret"].as_str()?.to_string();
    Some(ProviderKey::new(
        label,
        secret,
        row["weight"].as_i64().unwrap_or(1),
        row["enabled"].as_bool().unwrap_or(true),
    ))
}

/// Build a JSON provider card for `/admin/providers`.
pub fn provider_view(acct: &ProviderAccount) -> Value {
    acct.to_json()
}

/// SQLite/PG-agnostic "does this row exist" helper used by admin mutations.
pub async fn row_exists(db: &Db, table: &str, key_col: &str, key: &str) -> bool {
    let sql = format!("SELECT 1 FROM {table} WHERE {key_col} = :k");
    matches!(
        db.fetch_optional(&sql, &[("k", SqlVal::text(key))]).await,
        Ok(Some(_))
    )
}

/// Unused-import guard for `Row` (the trait must stay in scope for the
/// dynamic readers above).
#[allow(dead_code)]
fn _row_trait_in_scope(rows: &[sqlx::sqlite::SqliteRow]) -> Option<i64> {
    rows.first().and_then(|r| r.try_get::<i64, _>(0).ok())
}

#[cfg(test)]
mod tests {
    use super::{normalize_db_url, pg_options, pooled_endpoint};

    /// The endpoint classification, asserted directly — sqlx 0.8 has no getter
    /// for the statement-cache capacity, so this is the observable half and the
    /// wiring below is checked through `Debug` as a last resort.
    #[test]
    fn pooler_endpoints_are_recognized_by_host_or_flag() {
        for (host, url, pooled) in [
            (
                "ep-x-pooler.us-east-2.aws.neon.tech",
                "postgres://h/db",
                true,
            ),
            ("ep-x.us-east-2.aws.neon.tech", "postgres://h/db", false),
            (
                "aws-0-eu-central-1.pooler.supabase.com",
                "postgres://h/db",
                true,
            ),
            ("db.example.com", "postgres://h/db?pgbouncer=true", true),
            ("db.example.com", "postgres://h/db?sslmode=require", false),
            ("127.0.0.1", "postgres://h/db", false),
        ] {
            assert_eq!(pooled_endpoint(url, host), pooled, "host={host} url={url}");
        }
    }

    /// The exact shape Neon hands out: TLS required, channel binding required,
    /// and (on the pooled endpoint) a `-pooler` host. sqlx understands
    /// `sslmode`, ignores `channel_binding` with a warning, and would otherwise
    /// cache prepared statements that PgBouncer cannot honour.
    #[test]
    fn neon_url_parses_and_disables_statement_cache_on_pooler() {
        let direct = "postgresql://wiwi:pw@ep-cool-name-123456.us-east-2.aws.neon.tech/neondb?sslmode=require&channel_binding=require";
        let opts = pg_options(&normalize_db_url(direct)).expect("neon url parses");
        assert_eq!(
            opts.get_host(),
            "ep-cool-name-123456.us-east-2.aws.neon.tech"
        );
        // `PgSslMode` has no `PartialEq` in sqlx 0.8, so match on it.
        assert!(matches!(
            opts.get_ssl_mode(),
            sqlx::postgres::PgSslMode::Require
        ));
        assert_eq!(opts.get_application_name(), Some("wiwi"));
        // The direct endpoint keeps the cache; only PgBouncer needs it off.
        assert!(
            !format!("{opts:?}").contains("statement_cache_capacity: 0"),
            "a direct endpoint must keep sqlx's statement cache"
        );

        let pooled = "postgresql://wiwi:pw@ep-cool-name-123456-pooler.us-east-2.aws.neon.tech/neondb?sslmode=require";
        let opts = pg_options(&normalize_db_url(pooled)).expect("pooled neon url parses");
        assert!(opts.get_host().ends_with("-pooler.us-east-2.aws.neon.tech"));
        assert!(
            format!("{opts:?}").contains("statement_cache_capacity: 0"),
            "a PgBouncer endpoint must disable the statement cache"
        );
    }

    /// `pgbouncer=true` is the same signal as a `-pooler` host (Supabase and
    /// Railway print it), and the scheme spellings SQLAlchemy hands out must
    /// all reach sqlx as `postgres://`.
    #[test]
    fn pooler_flag_and_scheme_aliases() {
        let with_flag =
            "postgres://u:p@db.example.com:6543/postgres?pgbouncer=true&sslmode=require";
        let opts = pg_options(&normalize_db_url(with_flag)).expect("pgbouncer flag parses");
        assert!(
            format!("{opts:?}").contains("statement_cache_capacity: 0"),
            "pgbouncer=true must disable the statement cache"
        );

        for scheme in [
            "postgresql+asyncpg://u:p@h:5432/db",
            "postgresql+psycopg://u:p@h:5432/db",
            "postgresql+psycopg2://u:p@h:5432/db",
            "postgresql://u:p@h:5432/db",
            "postgres://u:p@h:5432/db",
        ] {
            let normalized = normalize_db_url(scheme);
            // `open_db` branches on the `postgres` prefix, which all of these
            // satisfy; the SQLAlchemy spellings additionally lose their driver
            // suffix so sqlx parses them.
            assert!(
                normalized.starts_with("postgres"),
                "{scheme} -> {normalized}"
            );
            assert_eq!(pg_options(&normalized).unwrap().get_host(), "h");
        }
        for scheme in [
            "postgresql+asyncpg://u:p@h:5432/db",
            "postgresql+psycopg://u:p@h:5432/db",
            "postgresql+psycopg2://u:p@h:5432/db",
        ] {
            assert!(
                normalize_db_url(scheme).starts_with("postgres://"),
                "{scheme} keeps its driver suffix"
            );
        }
    }

    /// A pasted connection string usually carries the dashboard's newline.
    #[test]
    fn surrounding_whitespace_is_dropped() {
        assert_eq!(
            normalize_db_url("  postgresql+asyncpg://u:p@h:5432/db\n"),
            "postgres://u:p@h:5432/db"
        );
        // SQLite spellings survive untouched, including the 4-slash absolute
        // path the shipped Docker image uses.
        assert_eq!(
            normalize_db_url("sqlite+aiosqlite:////app/data/wiwi.db"),
            "sqlite:/app/data/wiwi.db"
        );
        assert_eq!(
            normalize_db_url("sqlite+aiosqlite:///wiwi.db"),
            "sqlite:wiwi.db"
        );
    }
}

#[cfg(test)]
mod session_secret_guard_tests {
    use super::AppState;

    #[test]
    fn refuses_empty_master_key_without_session_secret() {
        let no_env = std::env::var("WIWI_SESSION_SECRET").map_or(true, |s| s.is_empty());
        if no_env {
            let cfg = wiwi_config::WiwiConfig::default();
            assert!(cfg.general_settings.master_key.is_empty());
            let err = AppState::new(cfg)
                .err()
                .expect("empty master_key must fail closed");
            assert!(err.contains("no session secret configured"), "{err}");
        }
    }

    #[test]
    fn master_key_present_builds_state() {
        let mut cfg = wiwi_config::WiwiConfig::default();
        cfg.general_settings.master_key = "sk-test-session-guard".to_string();
        assert!(AppState::new(cfg).is_ok());
    }
}

#[cfg(test)]
mod parity_fix_tests {
    use super::*;
    use wiwi_config::load_config_from_string;

    #[test]
    fn yaml_models_are_not_seeded_with_fake_zero_prices() {
        // Account name equals the model id (`wiwi_params.provider` == model).
        let yaml = "providers:\n  - name: bare-model\n    provider: openai\n    keys: [{label: k, key: sk-test}]\n\
                    model_list:\n  - model_name: bare-model\n    wiwi_params: {provider: bare-model, model: bare-model}\n";
        let mut cfg = load_config_from_string(yaml).unwrap();
        cfg.general_settings.master_key = "sk-master-test".to_string();
        let state = AppState::new(cfg).unwrap();
        assert!(state.cost.read().prices().is_empty());

        // Loading a DB price on the bare model id supplies the real rate.
        let mut entry = Map::new();
        entry.insert("input_cost_per_token".into(), json!(0.000002));
        entry.insert("output_cost_per_token".into(), json!(0.000006));
        state.cost.write().insert_entry("bare-model", entry);
        let cost = state.cost.read();
        assert_eq!(cost.prices().len(), 1);
        let st = cost.cost_with_status("bare-model", 100, 50, 0, 0, true, None, None);
        assert!(!st.unpriced);
        assert!((st.cost - (100.0 * 0.000002 + 50.0 * 0.000006)).abs() < 1e-12);
        let missing = cost.cost_with_status(
            "unpriced-yaml-model",
            100,
            50,
            0,
            0,
            true,
            Some("bare-model"),
            Some("bare-model"),
        );
        assert!(missing.unpriced);
    }

    async fn temp_store() -> (ConfigStore, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "wiwi-state-tx-{}-{}.db",
            std::process::id(),
            wiwi_recovery::wall_clock().to_bits()
        ));
        let db = open_db(&format!("sqlite:{}", path.display()))
            .await
            .unwrap();
        let store = ConfigStore::new(db);
        store.startup().await.unwrap();
        (store, path)
    }

    fn cleanup_db(store: ConfigStore, path: &std::path::Path) {
        drop(store);
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[tokio::test]
    async fn failed_rename_rolls_back_tombstone_cleanup_and_limit_clear() {
        let (store, path) = temp_store().await;
        store
            .add_provider(
                "target",
                "openai",
                "https://t",
                10.0,
                &Map::new(),
                true,
                true,
                None,
            )
            .await
            .unwrap();
        // Tombstone on target name gets deleted during a rename onto "target".
        store
            .db
            .execute(
                "UPDATE providers SET detached = 1 WHERE name = 'target'",
                &[],
            )
            .await
            .unwrap();
        // Renaming non-existent source fails `affected != 1`; tombstone delete must roll back.
        let renamed = store
            .update_provider_renamed("ghost", &Map::new(), Some("target"))
            .await;
        // `sets` is non-empty due to name change.
        assert!(!renamed.unwrap());
        let row = store
            .db
            .fetch_optional("SELECT detached FROM providers WHERE name = 'target'", &[])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.int(0).unwrap(), 1, "tombstone deletion must roll back");

        // LimitPatch::Clear writes NULL whereas Unset keeps stored value.
        store
            .add_deployment("g", "target", "m", 1, Some(50), None, None, None, None)
            .await
            .unwrap();
        store
            .add_deployment("g", "target", "m", 2, None, None, None, None, None)
            .await
            .unwrap();
        let r = store
            .db
            .fetch_optional("SELECT rpm FROM deployments WHERE group_name='g'", &[])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.opt_int(0).unwrap(), Some(50));
        store
            .add_deployment_patch(
                "g",
                "target",
                "m",
                2,
                LimitPatch::Clear,
                LimitPatch::Unset,
                LimitPatch::Unset,
                LimitPatch::Unset,
                LimitPatch::Unset,
            )
            .await
            .unwrap();
        let r = store
            .db
            .fetch_optional("SELECT rpm FROM deployments WHERE group_name='g'", &[])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.opt_int(0).unwrap(), None);

        cleanup_db(store, &path);
    }
}
