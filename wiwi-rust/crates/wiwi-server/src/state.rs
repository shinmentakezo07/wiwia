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
use wiwi_core::gateway::{Gateway, SharedCostEngine};
use wiwi_logging::db_sink::{DBSink, LogDb};
use wiwi_logging::subsystem::LoggingSubsystem;
use wiwi_ratelimit::Limiter;
use wiwi_router::key::{ProviderAccount, ProviderKey};
use wiwi_router::Router;

/// Port of `ConfigStore` — the admin-managed overlay on the YAML config.
pub struct ConfigStore {
    db: Db,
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
                entry TEXT NOT NULL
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
                surface TEXT NOT NULL,
                model_group TEXT NOT NULL DEFAULT '',
                input_json TEXT NOT NULL DEFAULT '[]',
                output_json TEXT NOT NULL DEFAULT '{}'
            )",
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
        Ok(())
    }

    /// Port of `add_provider`.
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
        self.db
            .execute(
                "INSERT INTO providers (name, provider_type, base_url, timeout_s, \
                 extra_headers, round_robin, enabled, alias_id) VALUES \
                 (:name, :ptype, :base, :timeout, :headers, :rr, :enabled, :alias)",
                &[
                    ("name", SqlVal::text(name)),
                    ("ptype", SqlVal::text(provider_type)),
                    ("base", SqlVal::text(base_url)),
                    ("timeout", SqlVal::Real(Some(timeout_s))),
                    (
                        "headers",
                        SqlVal::text(Value::Object(extra_headers.clone()).to_string()),
                    ),
                    ("rr", SqlVal::Int(Some(if round_robin { 1 } else { 0 }))),
                    ("enabled", SqlVal::Int(Some(if enabled { 1 } else { 0 }))),
                    ("alias", SqlVal::Text(alias_id.map(str::to_string))),
                ],
            )
            .await?;
        Ok(())
    }

    /// Port of `update_provider` (the columns the admin PATCH writes).
    pub async fn update_provider(
        &self,
        name: &str,
        fields: &Map<String, Value>,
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
        if sets.is_empty() {
            return Ok(false);
        }
        let sql = format!(
            "UPDATE providers SET {} WHERE name = :name",
            sets.join(", ")
        );
        let affected = self.db.execute(&sql, &params).await?;
        Ok(affected > 0)
    }

    /// Port of `delete_provider`.
    pub async fn delete_provider(&self, name: &str) -> Result<bool, sqlx::Error> {
        let affected = self
            .db
            .execute(
                "DELETE FROM providers WHERE name = :name",
                &[("name", SqlVal::text(name))],
            )
            .await?;
        self.db
            .execute(
                "DELETE FROM provider_keys WHERE provider_name = :name",
                &[("name", SqlVal::text(name))],
            )
            .await?;
        self.db
            .execute(
                "DELETE FROM deployments WHERE provider_name = :name",
                &[("name", SqlVal::text(name))],
            )
            .await?;
        Ok(affected > 0)
    }

    /// Port of `add_key`.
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
                "INSERT INTO provider_keys (provider_name, label, secret, weight, enabled) \
                 VALUES (:p, :l, :s, :w, :e)",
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

    /// Port of `update_key` (secret/weight/enabled).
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
        if let Some(s) = secret {
            sets.push("secret = :s".into());
            params.push(("s", SqlVal::text(s)));
        }
        if let Some(w) = weight {
            sets.push("weight = :w".into());
            params.push(("w", SqlVal::Int(Some(w))));
        }
        if let Some(e) = enabled {
            sets.push("enabled = :e".into());
            params.push(("e", SqlVal::Int(Some(if e { 1 } else { 0 }))));
        }
        if sets.is_empty() {
            return Ok(false);
        }
        let sql = format!(
            "UPDATE provider_keys SET {} WHERE provider_name = :p AND label = :l",
            sets.join(", ")
        );
        Ok(self.db.execute(&sql, &params).await? > 0)
    }

    /// Port of `upsert_key_routing` — insert-or-update the routing columns.
    pub async fn upsert_key_routing(
        &self,
        provider: &str,
        label: &str,
        secret: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        let existing = self.get_key_secret(provider, label).await?;
        if existing.is_some() {
            if let Some(secret) = secret {
                self.update_key(provider, label, Some(secret), None, None)
                    .await?;
            }
            return Ok(());
        }
        if let Some(secret) = secret {
            self.add_key(provider, label, secret, 1, true).await?;
        }
        Ok(())
    }

    /// Port of `delete_key`.
    pub async fn delete_key(&self, provider: &str, label: &str) -> Result<bool, sqlx::Error> {
        Ok(self
            .db
            .execute(
                "DELETE FROM provider_keys WHERE provider_name = :p AND label = :l",
                &[("p", SqlVal::text(provider)), ("l", SqlVal::text(label))],
            )
            .await?
            > 0)
    }

    /// Port of `add_deployment`.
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
        self.db
            .execute(
                "INSERT INTO deployments (group_name, provider_name, model_id, weight, \
                 rpm, tpm, timeout, max_tokens, prompt_cache) VALUES \
                 (:g, :p, :m, :w, :rpm, :tpm, :timeout, :max_tokens, :pc)",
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

    /// Upsert a deployment row with every column a restore can carry.
    ///
    /// Port of the `add_deployment` upsert the Python backup restore relies on
    /// (an omitted limit is written as NULL only because the caller supplies
    /// the target's existing value; see `backup::_apply_deployments`).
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
                "INSERT INTO deployments (group_name, provider_name, model_id, weight, \
                 rpm, tpm, timeout, max_tokens, prompt_cache, detached) VALUES \
                 (:g, :p, :m, :w, :rpm, :tpm, :timeout, :max_tokens, :pc, 0) \
                 ON CONFLICT (group_name, provider_name, model_id) DO UPDATE SET \
                 weight = EXCLUDED.weight, rpm = EXCLUDED.rpm, tpm = EXCLUDED.tpm, \
                 timeout = EXCLUDED.timeout, max_tokens = EXCLUDED.max_tokens, \
                 prompt_cache = EXCLUDED.prompt_cache, detached = 0",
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

    /// Port of `update_deployment_weight`.
    pub async fn update_deployment_weight(
        &self,
        group: &str,
        provider: &str,
        model_id: &str,
        weight: i64,
    ) -> Result<bool, sqlx::Error> {
        Ok(self
            .db
            .execute(
                "UPDATE deployments SET weight = :w WHERE group_name = :g \
                 AND provider_name = :p AND model_id = :m",
                &[
                    ("w", SqlVal::Int(Some(weight))),
                    ("g", SqlVal::text(group)),
                    ("p", SqlVal::text(provider)),
                    ("m", SqlVal::text(model_id)),
                ],
            )
            .await?
            > 0)
    }

    /// Port of `delete_deployment`.
    pub async fn delete_deployment(
        &self,
        group: &str,
        provider: &str,
        model_id: &str,
    ) -> Result<bool, sqlx::Error> {
        Ok(self
            .db
            .execute(
                "DELETE FROM deployments WHERE group_name = :g \
                 AND provider_name = :p AND model_id = :m",
                &[
                    ("g", SqlVal::text(group)),
                    ("p", SqlVal::text(provider)),
                    ("m", SqlVal::text(model_id)),
                ],
            )
            .await?
            > 0)
    }

    /// Port of `upsert_price`.
    pub async fn upsert_price(&self, model_id: &str, entry: &Value) -> Result<(), sqlx::Error> {
        // SQLite and Postgres share the ON CONFLICT spelling.
        self.db
            .execute(
                "INSERT INTO model_prices (model_id, entry) VALUES (:m, :e) \
                 ON CONFLICT (model_id) DO UPDATE SET entry = :e",
                &[
                    ("m", SqlVal::text(model_id)),
                    ("e", SqlVal::text(entry.to_string())),
                ],
            )
            .await?;
        Ok(())
    }

    /// Port of `delete_price`.
    pub async fn delete_price(&self, model_id: &str) -> Result<bool, sqlx::Error> {
        Ok(self
            .db
            .execute(
                "DELETE FROM model_prices WHERE model_id = :m",
                &[("m", SqlVal::text(model_id))],
            )
            .await?
            > 0)
    }

    /// Port of `load_prices`.
    pub async fn load_prices(&self) -> Result<Vec<(String, Value)>, sqlx::Error> {
        let rows = self
            .db
            .fetch_all("SELECT model_id, entry FROM model_prices", &[])
            .await?;
        let mut out = Vec::new();
        for r in rows {
            let id = r.text(0)?;
            let entry: Value = serde_json::from_str(&r.text(1)?).unwrap_or(Value::Null);
            out.push((id, entry));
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
}

impl ResponseStore {
    pub fn new(db: Db, ttl_s: f64) -> Self {
        // Keep the configured TTL verbatim: non-positive disables expiry
        // (`response_state` and `sweep` both honour `ttl_s <= 0` -> never expire).
        ResponseStore { db, ttl_s }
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
        let cutoff = wiwi_recovery::wall_clock() - self.ttl_s;
        self.db
            .execute(
                "DELETE FROM stored_responses WHERE created_at < :cutoff",
                &[("cutoff", SqlVal::Real(Some(cutoff)))],
            )
            .await
    }
}

/// Port of `_AttemptThrottle` — failure-only throttle for login/signup.
pub struct AttemptThrottle {
    limit: i64,
    window_s: f64,
    hits: parking_lot::Mutex<HashMap<String, Vec<f64>>>,
}

impl AttemptThrottle {
    pub fn new(limit: i64, window_s: f64) -> Self {
        AttemptThrottle {
            limit,
            window_s,
            hits: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, scope: &str) -> (bool, i64) {
        let now = wiwi_recovery::wall_clock();
        let mut hits = self.hits.lock();
        let entry = hits.entry(scope.to_string()).or_default();
        entry.retain(|t| now - t < self.window_s);
        if entry.len() as i64 >= self.limit {
            let retry = (entry[0] + self.window_s - now).max(1.0) as i64;
            return (false, retry);
        }
        (true, 0)
    }

    pub fn record_failure(&self, scope: &str) {
        let now = wiwi_recovery::wall_clock();
        self.hits
            .lock()
            .entry(scope.to_string())
            .or_default()
            .push(now);
    }

    /// Port of `try_consume` — reserve an attempt slot atomically (check and
    /// record under one lock), returning `(allowed, retry_after_seconds)`.
    pub fn try_consume(&self, scope: &str) -> (bool, i64) {
        let now = wiwi_recovery::wall_clock();
        let mut hits = self.hits.lock();
        let entry = hits.entry(scope.to_string()).or_default();
        entry.retain(|t| now - t < self.window_s);
        if entry.len() as i64 >= self.limit {
            let retry = (entry[0] + self.window_s - now).max(1.0) as i64;
            return (false, retry);
        }
        entry.push(now);
        (true, 0)
    }

    pub fn reset(&self, scope: &str) {
        self.hits.lock().remove(scope);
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
    /// Cache keys with a stale-while-revalidate refresh in flight, so a hot
    /// stale key schedules one background recompute, not one per request.
    pub cache_refreshing: parking_lot::Mutex<HashSet<String>>,
    pub alert_rules: RwLock<Vec<Value>>,
    /// Cached Cline model list (5-minute TTL, `GET /admin/cline/models`).
    pub cline_models_cache: RwLock<Option<crate::routers::admin::ClineModelsCache>>,
    pub oauth_pending: RwLock<HashMap<String, Value>>,
    pub pg_bearers: RwLock<HashMap<String, String>>,
    pub login_throttle: AttemptThrottle,
    pub signup_throttle: AttemptThrottle,
    pub spend_charge_failures: AtomicI64,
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
        let router = Arc::new(Router::new(&config)?);
        let mut cost = wiwi_cost::CostEngine::new(None);
        for entry in &config.model_list {
            cost.register(
                &format!("{}/{}", entry.wiwi_params.provider, entry.wiwi_params.model),
                0.0,
                0.0,
            );
        }
        let cost = Arc::new(parking_lot::RwLock::new(cost));
        let gateway = Gateway::new(router.clone(), cost.clone(), true);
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
        // memory otherwise. The semantic cache is not ported — say so once
        // at startup rather than accepting the config and silently ignoring it.
        let cs = &config.cache_settings;
        if cs.semantic_enabled {
            tracing::warn!(
                note = "cache_settings.semantic_enabled is not implemented in the Rust backend; \
                        only the exact-match response cache serves",
                "semantic_cache_unsupported"
            );
        }
        let response_cache = if cs.enabled {
            Some(wiwi_cache::build_response_cache(
                cs,
                limiter_redis.as_deref().unwrap_or(""),
            ))
        } else {
            None
        };
        let ws = &config.wiwi_settings;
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
            cache_refreshing: parking_lot::Mutex::new(HashSet::new()),
            alert_rules: RwLock::new(Vec::new()),
            cline_models_cache: RwLock::new(None),
            oauth_pending: RwLock::new(HashMap::new()),
            pg_bearers: RwLock::new(HashMap::new()),
            login_throttle: AttemptThrottle::new(10, 300.0),
            signup_throttle: AttemptThrottle::new(5, 3600.0),
            spend_charge_failures: AtomicI64::new(0),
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

    /// Port of `init_db` — open the pool and build the services.
    pub async fn init_db(self: &Arc<Self>) -> Result<(), String> {
        let gs = self.config.read().await.general_settings.clone();
        let url = std::env::var("DATABASE_URL")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(gs.database_url.clone()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "sqlite:wiwi.db".to_string());
        let db = open_db(&url).await?;
        let auth = Arc::new(AuthService::with_defaults(db.clone(), &gs.master_key));
        auth.startup().await.map_err(|e| e.to_string())?;
        let session_secret = std::env::var("WIWI_SESSION_SECRET")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| gs.master_key.clone());
        let users = Arc::new(UserService::new(db.clone(), session_secret));
        users.startup().await.map_err(|e| e.to_string())?;
        let store = Arc::new(ConfigStore::new(db.clone()));
        store.startup().await.map_err(|e| e.to_string())?;
        let ws = self.config.read().await.wiwi_settings.clone();
        let response_store = if ws.store_responses {
            Some(Arc::new(ResponseStore::new(
                db.clone(),
                ws.response_store_ttl_s,
            )))
        } else {
            None
        };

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

        // Lay the DB-managed config over the YAML-built router.
        self.apply_stored_config(&store).await?;
        // Prices: DB entries extend the built-in table.
        if let Ok(prices) = store.load_prices().await {
            let mut cost = self.cost.write();
            for (model, entry) in prices {
                if let Some(obj) = entry.as_object() {
                    cost.register(
                        &model,
                        obj.get("input_cost_per_token")
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0),
                        obj.get("output_cost_per_token")
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0),
                    );
                }
            }
        }
        if let Ok(Some(rules)) = store.get_setting("alert_rules").await {
            if let Some(list) = rules.as_array() {
                *self.alert_rules.write().await = list.clone();
            }
        }
        *self.auth.write().await = Some(auth);
        *self.users.write().await = Some(users);
        *self.config_store.write().await = Some(store);
        *self.response_store.write().await = response_store;
        *self.db.write().await = Some(db);
        Ok(())
    }

    async fn apply_stored_config(&self, store: &ConfigStore) -> Result<(), String> {
        // Providers: overlay DB rows by name (YAML entries stay when no row).
        if let Ok(rows) = store.load_providers().await {
            for row in rows {
                let name = row["name"].as_str().unwrap_or("").to_string();
                if name.is_empty() {
                    continue;
                }
                let mut config = self.config.write().await;
                let def = config.providers.iter_mut().find(|p| p.name == name);
                let ptype = match wiwi_config::models::ProviderType::parse(
                    row["provider_type"].as_str().unwrap_or("openai"),
                ) {
                    Some(p) => p,
                    None => continue,
                };
                match def {
                    Some(p) => {
                        p.provider = ptype;
                        p.base_url = row["base_url"].as_str().map(str::to_string);
                        p.timeout_s = row["timeout_s"].as_f64();
                        p.round_robin = row["round_robin"].as_bool().unwrap_or(true);
                        p.enabled = row["enabled"].as_bool().unwrap_or(true);
                        p.alias_id = row["alias_id"].as_str().map(str::to_string);
                    }
                    None => {
                        config.providers.push(wiwi_config::models::ProviderDef {
                            name: name.clone(),
                            provider: ptype,
                            base_url: row["base_url"].as_str().map(str::to_string),
                            timeout_s: row["timeout_s"].as_f64(),
                            extra_headers: Default::default(),
                            round_robin: row["round_robin"].as_bool().unwrap_or(true),
                            enabled: row["enabled"].as_bool().unwrap_or(true),
                            keys: Vec::new(),
                            alias_id: row["alias_id"].as_str().map(str::to_string),
                        });
                    }
                }
            }
        }
        // Keys: append/override per (provider, label).
        if let Ok(rows) = store.load_keys().await {
            for row in rows {
                let provider = row["provider"].as_str().unwrap_or("");
                let label = row["label"].as_str().unwrap_or("");
                if provider.is_empty() || label.is_empty() {
                    continue;
                }
                let mut config = self.config.write().await;
                let Some(def) = config.providers.iter_mut().find(|p| p.name == provider) else {
                    continue;
                };
                let key = wiwi_config::models::KeyDef {
                    label: label.to_string(),
                    key: row["secret"].as_str().unwrap_or("").to_string(),
                    weight: row["weight"].as_i64().unwrap_or(1),
                    enabled: row["enabled"].as_bool().unwrap_or(true),
                };
                match def.keys.iter_mut().find(|k| k.label == label) {
                    Some(existing) => *existing = key,
                    None => def.keys.push(key),
                }
            }
        }
        // Persisted providers/deployments are rebuilt into the router.
        let config = self.config.read().await.clone();
        let mut router_deployments: Vec<(String, String, String, i64)> = Vec::new();
        if let Ok(rows) = store.load_deployments().await {
            for row in rows {
                let group = row["group"].as_str().unwrap_or("").to_string();
                let provider = row["provider"].as_str().unwrap_or("").to_string();
                let model = row["model"].as_str().unwrap_or("").to_string();
                if group.is_empty() || provider.is_empty() || model.is_empty() {
                    continue;
                }
                router_deployments.push((
                    group,
                    provider,
                    model,
                    row["weight"].as_i64().unwrap_or(1),
                ));
            }
        }
        // Rebuild each live account from the merged provider definition so
        // DB-managed keys/base URLs/base timeouts reach the router.
        for def in &config.providers {
            let rebuilt = Arc::new(wiwi_router::provider_account_from_def(
                def,
                self.router.settings.timeout,
            ));
            self.router.upsert_provider(rebuilt);
        }
        for (group, provider, model, weight) in router_deployments {
            let Some(acct) = self.router.provider(&provider) else {
                continue;
            };
            let dep = wiwi_router::Deployment::new(
                group,
                acct,
                model,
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
            let group_name = dep.group.clone();
            // Skip an exact duplicate (provider, model) already registered.
            let exists = self
                .router
                .group(&group_name)
                .iter()
                .any(|d| d.provider.name == provider && d.model_id == dep.model_id);
            if !exists {
                self.router.add_deployment(Arc::new(dep));
            }
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(w) = self.hermes_refresh.write().await.take() {
            w.stop().await;
        }
        if let Some(w) = self.cline_refresh.write().await.take() {
            w.stop().await;
        }
        *self.hermes_refresh_fallback.write().await = None;
        *self.cline_refresh_fallback.write().await = None;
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
                        return;
                    };
                    if let Some(store) = this.config_store().await {
                        let _ = store.set_setting(&key, &value).await;
                    }
                }) as std::pin::Pin<Box<dyn Future<Output = ()> + Send>>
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
                        // health resets (mirrors k.recover(force=True)).
                        if let Some(acct) = this.router.provider(&provider) {
                            acct.update_key(&label, |k| {
                                k.secret = access_token_value.clone();
                                k.enabled = true;
                                k.recover(true);
                            });
                        }
                        if let Some(store) = this.config_store().await {
                            let _ = store
                                .update_key(
                                    &provider,
                                    &label,
                                    Some(&access_token_value),
                                    None,
                                    Some(true),
                                )
                                .await;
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
    let normalized = normalize_db_url(url);
    if normalized.starts_with("postgres") {
        let opts = pg_options(&normalized)?;
        let host = opts.get_host().to_string();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(10)
            // A serverless Postgres (Neon's default is scale-to-zero) drops
            // every connection while suspended and takes a moment to wake on
            // the first one, so a handshake can outlast a tight acquire
            // budget. 60s is still far below any request timeout.
            .acquire_timeout(std::time::Duration::from_secs(60))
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
