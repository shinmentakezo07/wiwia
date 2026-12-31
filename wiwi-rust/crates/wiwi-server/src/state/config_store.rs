//! Admin persistence seam: the port of `ConfigStore` (providers, keys,
//! deployments, aliases, settings) with the YAML-first, DB-over-it merge.

use super::*;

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
