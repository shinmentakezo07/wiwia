//! Server state: the port of `AppState` plus the admin persistence seams it
//! owns (`ConfigStore`, `ResponseStore`).
//!
//! Persistence is a condensed port of `wiwi/server/config_store.py`: the same
//! tables and the same "YAML first, DB rows layered over it" merge, with the
//! admin mutation surface the dashboard actually calls.

use std::collections::HashMap;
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
use wiwi_logging::db_sink::{LogDb, DBSink};
use wiwi_logging::subsystem::LoggingSubsystem;
use wiwi_ratelimit::Limiter;
use wiwi_router::key::{ProviderKey, ProviderAccount};
use wiwi_router::{Deployment, Router};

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
                    ("headers", SqlVal::text(Value::Object(extra_headers.clone()).to_string())),
                    ("rr", SqlVal::Int(Some(if round_robin { 1 } else { 0 }))),
                    ("enabled", SqlVal::Int(Some(if enabled { 1 } else { 0 }))),
                    (
                        "alias",
                        SqlVal::Text(alias_id.map(str::to_string)),
                    ),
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
            params.push(("headers", SqlVal::text(Value::Object(v.clone()).to_string())));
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
                SqlVal::Text(fields.get("alias_id").and_then(Value::as_str).map(str::to_string)),
            ));
        }
        if sets.is_empty() {
            return Ok(false);
        }
        let sql = format!("UPDATE providers SET {} WHERE name = :name", sets.join(", "));
        let affected = self.db.execute(&sql, &params).await?;
        Ok(affected > 0)
    }

    /// Port of `delete_provider`.
    pub async fn delete_provider(&self, name: &str) -> Result<bool, sqlx::Error> {
        let affected = self
            .db
            .execute("DELETE FROM providers WHERE name = :name", &[("name", SqlVal::text(name))])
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
        let mut params: Vec<(&str, SqlVal)> = vec![
            ("p", SqlVal::text(provider)),
            ("l", SqlVal::text(label)),
        ];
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
                self.update_key(provider, label, Some(secret), None, None).await?;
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
        let input = rates.get("input_cost_per_token").and_then(Value::as_f64).unwrap_or(0.0);
        let output = rates.get("output_cost_per_token").and_then(Value::as_f64).unwrap_or(0.0);
        let cache_read = rates.get("cache_read_input_cost_per_token").and_then(Value::as_f64);
        let cache_create =
            rates.get("cache_creation_input_cost_per_token").and_then(Value::as_f64);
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
                &[("k", SqlVal::text(key)), ("v", SqlVal::text(value.to_string()))],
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
        ResponseStore { db, ttl_s: ttl_s.max(1.0) }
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
                    ("inp", SqlVal::text(Value::Array(input.to_vec()).to_string())),
                    ("out", SqlVal::text(output.to_string())),
                ],
            )
            .await?;
        Ok(())
    }

    pub async fn get(&self, id: &str, key_id: &str) -> Result<Option<StoredResponse>, sqlx::Error> {
        let row = self
            .db
            .fetch_optional(
                "SELECT id, created_at, key_id, model_group, input_json, output_json \
                 FROM stored_responses WHERE id = :id AND key_id = :key",
                &[("id", SqlVal::text(id)), ("key", SqlVal::text(key_id))],
            )
            .await?;
        let Some(row) = row else { return Ok(None) };
        let created_at = row.opt_real(1).unwrap_or(None).unwrap_or(0.0);
        if wiwi_recovery::wall_clock() - created_at > self.ttl_s {
            // Expiry is enforced on read (the Python's contract).
            return Ok(None);
        }
        let input: Vec<Value> =
            serde_json::from_str(&row.text(4).unwrap_or_default()).unwrap_or_default();
        let output: Value =
            serde_json::from_str(&row.text(5).unwrap_or_default()).unwrap_or(Value::Null);
        Ok(Some(StoredResponse {
            id: row.text(0).unwrap_or_default(),
            created_at,
            key_id: row.text(2).unwrap_or_default(),
            model_group: row.text(3).unwrap_or_default(),
            input,
            output,
        }))
    }

    pub async fn delete(&self, id: &str, key_id: &str) -> Result<bool, sqlx::Error> {
        Ok(self
            .db
            .execute(
                "DELETE FROM stored_responses WHERE id = :id AND key_id = :key",
                &[("id", SqlVal::text(id)), ("key", SqlVal::text(key_id))],
            )
            .await?
            > 0)
    }

    pub async fn sweep(&self) -> Result<u64, sqlx::Error> {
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
    hits: std::sync::Mutex<HashMap<String, Vec<f64>>>,
}

impl AttemptThrottle {
    pub fn new(limit: i64, window_s: f64) -> Self {
        AttemptThrottle { limit, window_s, hits: std::sync::Mutex::new(HashMap::new()) }
    }

    pub fn check(&self, scope: &str) -> (bool, i64) {
        let now = wiwi_recovery::wall_clock();
        let mut hits = self.hits.lock().unwrap();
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
            .unwrap()
            .entry(scope.to_string())
            .or_default()
            .push(now);
    }

    /// Port of `try_consume` — reserve an attempt slot atomically (check and
    /// record under one lock), returning `(allowed, retry_after_seconds)`.
    pub fn try_consume(&self, scope: &str) -> (bool, i64) {
        let now = wiwi_recovery::wall_clock();
        let mut hits = self.hits.lock().unwrap();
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
        self.hits.lock().unwrap().remove(scope);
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
        let limiter = Limiter::Memory(wiwi_ratelimit::RateLimiter::new(rs.global_rpm, rs.global_tpm));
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
            alert_rules: RwLock::new(Vec::new()),
            cline_models_cache: RwLock::new(None),
            oauth_pending: RwLock::new(HashMap::new()),
            pg_bearers: RwLock::new(HashMap::new()),
            login_throttle: AttemptThrottle::new(10, 300.0),
            signup_throttle: AttemptThrottle::new(5, 3600.0),
            spend_charge_failures: AtomicI64::new(0),
            shutdown: AtomicBool::new(false),
            started: Instant::now(),
        }))
    }

    pub async fn db(&self) -> Option<Db> {
        self.db.read().await.clone()
    }

    pub async fn config_store(&self) -> Option<Arc<ConfigStore>> {
        self.config_store.read().await.clone()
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
        let auth = Arc::new(AuthService::with_defaults(
            db.clone(),
            &gs.master_key,
        ));
        auth.startup().await.map_err(|e| e.to_string())?;
        let session_secret = std::env::var("WIWI_SESSION_SECRET")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| gs.master_key.clone());
        let users = Arc::new(UserService::new(db.clone(), session_secret));
        users.startup().await.map_err(|e| e.to_string())?;
        let store = Arc::new(ConfigStore::new(db.clone()));
        store.startup().await.map_err(|e| e.to_string())?;
        let response_store = Arc::new(ResponseStore::new(db.clone(), 3600.0));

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
                        obj.get("input_cost_per_token").and_then(Value::as_f64).unwrap_or(0.0),
                        obj.get("output_cost_per_token").and_then(Value::as_f64).unwrap_or(0.0),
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
        *self.response_store.write().await = Some(response_store);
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
                let def = config
                    .providers
                    .iter_mut()
                    .find(|p| p.name == name);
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
        self.shutdown.store(true, std::sync::atomic::Ordering::Release);
        self.logs.stop().await;
    }
}

/// Open the configured database (`sqlite:...` or `postgres://...`).
pub async fn open_db(url: &str) -> Result<Db, String> {
    let normalized = url
        .replace("sqlite+aiosqlite:///", "sqlite:")
        .replace("sqlite:///", "sqlite:")
        .replace("postgresql+asyncpg://", "postgres://");
    if normalized.starts_with("postgres") {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(10)
            .connect(&normalized)
            .await
            .map_err(|e| e.to_string())?;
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
