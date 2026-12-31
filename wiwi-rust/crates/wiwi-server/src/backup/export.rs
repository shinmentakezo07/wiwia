//! Export half of the backup subsystem: assemble the backup document from live
//! router state and raw DB rows (one row of the module map in `mod.rs`).

use super::*;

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
            "providers" => export_providers(state, opts.include_secrets),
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

fn export_providers(state: &AppState, include_secrets: bool) -> Value {
    let mut accts = state.router.providers_snapshot();
    accts.sort_by(|a, b| a.name.cmp(&b.name));
    let out: Vec<Value> = accts
        .iter()
        .map(|acct| {
            let headers: Map<String, Value> = acct
                .extra_headers
                .iter()
                .filter(|(k, _)| {
                    include_secrets || !SECRET_HEADER_NAMES.contains(&k.to_lowercase().as_str())
                })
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
            // Emit `prompt_cache` only when true: False is the default, and
            // exporting it as an explicit False would turn off caching a
            // target gateway had explicitly enabled.
            if d.prompt_cache {
                entry.insert("prompt_cache".into(), json!(true));
            }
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

pub(super) fn alias_overlay(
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
        return Err(no_engine_err());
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
    let mut scopes_by_model: HashMap<String, Map<String, Value>> = HashMap::new();
    for (model_id, scope, rates) in store.load_price_scopes().await.map_err(db_error)? {
        scopes_by_model
            .entry(model_id)
            .or_default()
            .insert(scope, Value::Object(rates));
    }
    let mut base_by_model: HashMap<String, Map<String, Value>> = HashMap::new();
    for (model_id, entry) in store.load_prices().await.map_err(db_error)? {
        base_by_model.insert(model_id, entry.as_object().cloned().unwrap_or_default());
    }
    // Union of base-priced and scope-only models, sorted — a model priced only
    // per provider has no base row and must not lose its scoped rates.
    let all_ids: BTreeSet<&String> = base_by_model.keys().chain(scopes_by_model.keys()).collect();
    let mut out = Vec::new();
    for mid in all_ids {
        let mut obj = base_by_model.get(mid).cloned().unwrap_or_default();
        obj.insert("model_id".into(), json!(mid));
        if let Some(scoped) = scopes_by_model.get(mid).filter(|m| !m.is_empty()) {
            obj.insert("providers".into(), Value::Object(scoped.clone()));
        }
        if obj.len() > 1 {
            out.push(Value::Object(obj));
        }
    }
    Ok(Value::Array(out))
}

fn no_engine_err() -> BackupError {
    BackupError::status("no database engine is initialised", 503, "api_error")
}

async fn export_users(db: Option<&Db>) -> Result<Value, BackupError> {
    let Some(db) = db else {
        return Err(no_engine_err());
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
        return Err(no_engine_err());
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
        return Err(no_engine_err());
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
    let Some(db) = db else {
        return Err(no_engine_err());
    };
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
    let Some(db) = db else {
        return Err(no_engine_err());
    };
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
    let id_index = select.iter().position(|(n, _)| *n == "id");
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
        for r in &rows {
            let mut m = Map::new();
            for (i, (name, kind)) in usable.iter().enumerate() {
                m.insert(
                    (*name).to_string(),
                    row_to_json(r, i + offset_in_row, *kind),
                );
            }
            out.push(m);
        }
        offset += rows.len() as i64;
        if rows.len() < page as usize {
            return Ok((out, 0));
        }
        if has_id {
            match id_index.and_then(|ix| rows.last().and_then(|r| r.opt_int(ix).ok().flatten())) {
                Some(id) => cursor = Some(id),
                None => return Ok((out, 0)),
            }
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
