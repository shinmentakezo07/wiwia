//! Stored Responses-API state: the port of `ResponseStore` / `StoredResponse`.

use super::*;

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
