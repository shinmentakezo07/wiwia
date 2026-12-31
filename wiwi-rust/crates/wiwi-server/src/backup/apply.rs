//! Import half of the backup subsystem: merge a validated [`Plan`] into the
//! gateway (merge-only upserts, per-row outcome counts).

use super::export::alias_overlay;
use super::*;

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
            json!(apply_providers(state, &plan.providers).await?),
        );
    }
    if selected.contains("keys") {
        let (applied, without) = apply_keys(state, &plan.keys).await?;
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
            json!(apply_deployments(state, &plan.deployments).await?),
        );
    }
    if selected.contains("aliases") {
        result.insert(
            "aliases".into(),
            json!(apply_aliases(state, &plan.aliases).await?),
        );
    }
    if selected.contains("settings") {
        let (applied, skipped) = apply_settings(state, &plan.settings).await?;
        result.insert("settings".into(), json!(applied));
        result.insert("settings_skipped".into(), json!(skipped));
    }
    if selected.contains("prices") {
        result.insert(
            "prices".into(),
            json!(apply_prices(state, &plan.prices).await?),
        );
    }
    // Users are applied only when selected; a vkeys-only import resolves
    // `owner_id` against users already on this gateway via `_user_exists`.
    let user_id_map = if selected.contains("users") {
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
    Ok(result)
}

async fn apply_bulk(
    state: &AppState,
    plan: &Plan,
    selected: &HashSet<&str>,
) -> Result<Map<String, Value>, BackupError> {
    let mut out = Map::new();
    let Some(db) = state.db().await else {
        if selected.contains("logs") {
            out.insert("logs".into(), json!(0));
        }
        if selected.contains("rollups") || selected.contains("responses") {
            let zeros = json!({"written": 0, "failed": 0});
            if selected.contains("rollups") {
                out.insert("rollups".into(), zeros.clone());
            }
            if selected.contains("responses") {
                out.insert("responses".into(), zeros);
            }
        }
        return Ok(out);
    };
    let mut tx = db.begin().await.map_err(bulk_db_error)?;
    let applied: Result<Map<String, Value>, sqlx::Error> = async {
        let mut out = Map::new();
        if selected.contains("logs") {
            let written = apply_logs(&mut tx, &plan.logs).await?;
            out.insert("logs".into(), json!(written));
        }
        if selected.contains("rollups") {
            out.insert(
                "rollups".into(),
                Value::Object(apply_rollups(&mut tx, &plan.rollups).await?),
            );
        }
        if selected.contains("responses") {
            out.insert(
                "responses".into(),
                Value::Object(apply_responses(&mut tx, &plan.responses).await?),
            );
        }
        Ok(out)
    }
    .await;
    let out = match applied {
        Ok(out) => out,
        Err(e) => {
            let _ = tx.rollback().await;
            return Err(bulk_db_error(e));
        }
    };
    tx.commit().await.map_err(bulk_db_error)?;
    if let Some(sink) = state.logs.db_sink() {
        sink.invalidate_cache();
    }
    Ok(out)
}

fn bulk_db_error(e: sqlx::Error) -> BackupError {
    BackupError::status(
        format!(
            "import failed while writing the log/rollup/response sections and was rolled back in \
             full: {e}"
        ),
        500,
        "api_error",
    )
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

async fn tx_table_columns(
    tx: &mut DbTransaction,
    table: &str,
) -> Result<Vec<(String, ColKind)>, sqlx::Error> {
    if tx.is_pg() {
        let rows = tx
            .fetch_all(
                "SELECT column_name, data_type FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = :t",
                &[("t", SqlVal::text(table))],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                let name = r.text(0).unwrap_or_default();
                let decl = r.text(1).unwrap_or_default();
                (name, kind_from_decl(&decl))
            })
            .collect())
    } else {
        let rows = tx
            .fetch_all(&format!("PRAGMA table_info({table})"), &[])
            .await?;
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

// -- bulk section apply ------------------------------------------------------

async fn execute_tx_row(
    tx: &mut DbTransaction,
    sql: &str,
    row: &Map<String, Value>,
    cols: &[(String, ColKind)],
) -> Result<u64, sqlx::Error> {
    let params = bind_params(row, cols);
    let pref: Vec<(&str, SqlVal)> = params
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect();
    tx.execute(sql, &pref).await
}

async fn apply_logs(
    tx: &mut DbTransaction,
    rows: &[Map<String, Value>],
) -> Result<i64, sqlx::Error> {
    if rows.is_empty() {
        return Ok(0);
    }
    let present = tx_table_columns(tx, "request_logs").await?;
    let cols = columns_for(&union_columns(rows), &present);
    if !cols.iter().any(|(n, _)| n == "request_id") {
        return Ok(0);
    }
    let existing_rows = tx
        .fetch_all("SELECT request_id FROM request_logs", &[])
        .await?;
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
        execute_tx_row(tx, &sql, row, &cols).await?;
        existing.insert(rid.to_string());
        written += 1;
    }
    Ok(written)
}

async fn apply_rollups(
    tx: &mut DbTransaction,
    rows: &[Map<String, Value>],
) -> Result<Map<String, Value>, sqlx::Error> {
    let mut out = Map::new();
    if rows.is_empty() {
        out.insert("written".into(), json!(0));
        out.insert("failed".into(), json!(0));
        return Ok(out);
    }
    let is_pg = tx.is_pg();
    let present = tx_table_columns(tx, "request_rollups").await?;
    let cols = columns_for(&union_columns(rows), &present);
    if !ROLLUP_KEY
        .iter()
        .all(|k| cols.iter().any(|(n, _)| n.as_str() == *k))
    {
        out.insert("written".into(), json!(0));
        out.insert("failed".into(), json!(rows.len()));
        return Ok(out);
    }
    let sql = if is_pg {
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
    for (idx, row) in rows.iter().enumerate() {
        // SAVEPOINT before each row: on Postgres a failed statement aborts the
        // whole transaction until ROLLBACK TO SAVEPOINT. Only savepoint/rollback
        // failures themselves escape and roll back the whole bulk pass.
        let sp = format!("wiwi_row_{idx}");
        tx.execute(&format!("SAVEPOINT {sp}"), &[]).await?;
        match execute_tx_row(tx, &sql, row, &cols).await {
            Ok(n) => {
                tx.execute(&format!("RELEASE SAVEPOINT {sp}"), &[]).await?;
                if n > 0 {
                    written += 1;
                } else {
                    failed += 1;
                    tracing::warn!("backup_rollup_row_ignored");
                }
            }
            Err(e) => {
                tx.execute(&format!("ROLLBACK TO SAVEPOINT {sp}"), &[])
                    .await?;
                tx.execute(&format!("RELEASE SAVEPOINT {sp}"), &[]).await?;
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
    tx: &mut DbTransaction,
    rows: &[Map<String, Value>],
) -> Result<Map<String, Value>, sqlx::Error> {
    let mut out = Map::new();
    if rows.is_empty() {
        out.insert("written".into(), json!(0));
        out.insert("failed".into(), json!(0));
        return Ok(out);
    }
    let is_pg = tx.is_pg();
    let present = tx_table_columns(tx, "stored_responses").await?;
    let cols = columns_for(&union_columns(rows), &present);
    if !cols.iter().any(|(n, _)| n == "id") {
        out.insert("written".into(), json!(0));
        out.insert("failed".into(), json!(rows.len()));
        return Ok(out);
    }
    let sql = if is_pg {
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
    for (idx, row) in rows.iter().enumerate() {
        let sp = format!("wiwi_row_{idx}");
        tx.execute(&format!("SAVEPOINT {sp}"), &[]).await?;
        match execute_tx_row(tx, &sql, row, &cols).await {
            Ok(n) => {
                tx.execute(&format!("RELEASE SAVEPOINT {sp}"), &[]).await?;
                if n > 0 {
                    written += 1;
                } else {
                    failed += 1;
                    let rid = row.get("id").and_then(Value::as_str).unwrap_or("");
                    tracing::warn!(response_id = rid, "backup_response_row_ignored");
                }
            }
            Err(e) => {
                tx.execute(&format!("ROLLBACK TO SAVEPOINT {sp}"), &[])
                    .await?;
                tx.execute(&format!("RELEASE SAVEPOINT {sp}"), &[]).await?;
                failed += 1;
                tracing::warn!(error = %e, "backup_response_row_failed");
            }
        }
    }
    if failed > 0 {
        tracing::warn!(failed, written, "backup_response_rows_failed");
    }
    out.insert("written".into(), json!(written));
    out.insert("failed".into(), json!(failed));
    Ok(out)
}

// -- configuration section apply --------------------------------------------

async fn apply_providers(
    state: &AppState,
    entries: &[Map<String, Value>],
) -> Result<i64, BackupError> {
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
        // Merge extra_headers over the target's existing headers: a
        // secret-less export omits credential headers, and importing it must
        // not wipe the secret headers this gateway already holds.
        let mut headers: HashMap<String, String> = existing
            .as_ref()
            .map(|a| a.extra_headers.clone())
            .unwrap_or_default();
        if let Some(Value::Object(m)) = p.get("extra_headers") {
            for (k, v) in m {
                if let Some(s) = v.as_str() {
                    headers.insert(k.clone(), s.to_string());
                }
            }
        }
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
        // Build without alias_id first; claims are released and re-applied in
        // two passes below so an alias can move between accounts regardless
        // of document order.
        let acct = Arc::new(ProviderAccount::new(
            name,
            ptype,
            &base_url,
            timeout,
            headers.clone(),
            round_robin,
            enabled,
            keys,
            None,
        ));
        state.router.upsert_provider(acct);
        applied += 1;
    }

    // Release old claims before applying new ones so an alias can move from
    // one imported provider to another regardless of document order.
    for p in entries {
        if p.get("alias_id_set")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            if let Some(name) = p.get("name").and_then(Value::as_str) {
                let _ = state.router.set_provider_alias(name, None);
            }
        }
    }
    for p in entries {
        if !p
            .get("alias_id_set")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(name) = p.get("name").and_then(Value::as_str) else {
            continue;
        };
        if let Some(alias) = p.get("alias_id").and_then(Value::as_str) {
            state
                .router
                .set_provider_alias(name, Some(alias.to_string()))
                .map_err(|e| BackupError::status(e, 409, "invalid_request_error"))?;
        }
    }

    let store = state.config_store().await;
    for p in entries {
        let name = p.get("name").and_then(Value::as_str).unwrap_or("");
        let ptype = p.get("provider_type").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() || ptype.is_empty() {
            continue;
        }
        let Some(acct) = state.router.provider(name) else {
            continue;
        };
        if let Some(store) = &store {
            // `add_provider` is a full upsert and cannot raise NotFound on a
            // YAML-defined account. Persist the resulting merged headers and
            // resulting `acct.alias_id`.
            let final_alias = acct.alias_id.lock().clone();
            let header_map: Map<String, Value> = acct
                .extra_headers
                .iter()
                .map(|(k, v)| (k.clone(), json!(v)))
                .collect();
            store
                .add_provider(
                    name,
                    ptype,
                    &acct.base_url,
                    acct.timeout_s,
                    &header_map,
                    acct.round_robin,
                    acct.enabled,
                    final_alias.as_deref(),
                )
                .await
                .map_err(db_error)?;
        }
    }
    Ok(applied)
}

async fn apply_keys(
    state: &AppState,
    entries: &[Map<String, Value>],
) -> Result<(i64, Vec<String>), BackupError> {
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
                if let Some(secret) = &doc_secret {
                    store
                        .add_key(provider, label, secret, weight, enabled)
                        .await
                        .map_err(db_error)?;
                } else {
                    // Secret-less document, existing key: update routing fields
                    // only so the stored credential is preserved (and a
                    // tombstone for this key is cleared so it survives restart).
                    store
                        .upsert_key_routing(provider, label, weight, enabled, false)
                        .await
                        .map_err(db_error)?;
                }
            }
        } else {
            let mut secret = doc_secret.clone().unwrap_or_default().trim().to_string();
            if secret.is_empty() {
                if let Some(store) = &store {
                    secret = store
                        .get_key_secret(provider, label)
                        .await
                        .map_err(db_error)?
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                }
            }
            let placeholder = secret.is_empty();
            let enabled = enabled && !placeholder;
            if let Some(store) = &store {
                if secret.is_empty() {
                    store
                        .upsert_key_routing(provider, label, weight, enabled, false)
                        .await
                        .map_err(db_error)?;
                } else {
                    store
                        .add_key(provider, label, &secret, weight, enabled)
                        .await
                        .map_err(db_error)?;
                }
            }
            let mut keys = acct.keys();
            keys.push(ProviderKey::new(label, secret, weight, enabled));
            acct.set_keys(keys);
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
    Ok((applied, without))
}

async fn apply_deployments(
    state: &AppState,
    entries: &[Map<String, Value>],
) -> Result<i64, BackupError> {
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
            if let Some(store) = &store {
                store
                    .delete_deployment(group, provider, model)
                    .await
                    .map_err(db_error)?;
            }
            state.router.remove_deployments(group, |x| {
                x.provider.name == provider && x.model_id == model
            });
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
        let prompt_cache = match d.get("prompt_cache").and_then(Value::as_bool) {
            Some(b) => b,
            None => existing.as_ref().map(|e| e.prompt_cache).unwrap_or(false),
        };
        if let Some(store) = &store {
            // Python's `add_deployment` keeps the STORED DB value for an omitted
            // limit (`_UNSET`) and writes NULL for an explicit `null`. Fetch the
            // stored row and pass stored values for omitted keys to
            // `upsert_deployment` (which writes columns verbatim).
            let stored_row = match state.db().await {
                Some(db) => db
                    .fetch_optional(
                        "SELECT rpm, tpm, timeout, max_tokens, prompt_cache FROM deployments \
                         WHERE group_name = :g AND provider_name = :p AND model_id = :m",
                        &[
                            ("g", SqlVal::text(group)),
                            ("p", SqlVal::text(provider)),
                            ("m", SqlVal::text(model)),
                        ],
                    )
                    .await
                    .map_err(db_error)?,
                None => None,
            };
            let stored_rpm = stored_row
                .as_ref()
                .and_then(|r| r.opt_int(0).ok().flatten());
            let stored_tpm = stored_row
                .as_ref()
                .and_then(|r| r.opt_int(1).ok().flatten());
            let stored_timeout = stored_row
                .as_ref()
                .and_then(|r| r.opt_real(2).ok().flatten());
            let stored_mt = stored_row
                .as_ref()
                .and_then(|r| r.opt_int(3).ok().flatten());
            let stored_pc = stored_row
                .as_ref()
                .and_then(|r| r.opt_int(4).ok().flatten())
                .map(|v| v != 0);
            let db_rpm = if d.contains_key("rpm") {
                rpm
            } else {
                stored_rpm
            };
            let db_tpm = if d.contains_key("tpm") {
                tpm
            } else {
                stored_tpm
            };
            let db_timeout = if d.contains_key("timeout") {
                timeout
            } else {
                stored_timeout
            };
            let db_mt = if d.contains_key("max_tokens") {
                max_tokens
            } else {
                stored_mt
            };
            let db_pc = if d.get("prompt_cache").and_then(Value::as_bool).is_some() {
                Some(prompt_cache)
            } else {
                stored_pc
            };
            store
                .upsert_deployment(
                    group, provider, model, weight, db_rpm, db_tpm, db_timeout, db_mt, db_pc,
                )
                .await
                .map_err(db_error)?;
        }
        if existing.is_some() {
            // Update in place: preserves id, list position and DepState (health,
            // inflight, cooldowns) exactly as Python's field mutation does.
            state
                .router
                .update_deployment_weight(group, provider, model, weight);
            state.router.update_deployment_limits(
                group,
                provider,
                model,
                rpm,
                tpm,
                timeout,
                max_tokens,
                prompt_cache,
            );
        } else {
            let dep = Deployment::new(
                group,
                acct,
                model,
                weight,
                rpm,
                tpm,
                timeout,
                max_tokens,
                StringMap::new(),
                Map::new(),
                prompt_cache,
                None,
                true,
                None,
            );
            state.router.add_deployment(Arc::new(dep));
        }
        applied += 1;
    }
    state.router.rebuild_cross_provider_pools();
    Ok(applied)
}

async fn apply_aliases(state: &AppState, entries: &Map<String, Value>) -> Result<i64, BackupError> {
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
    if let Some(store) = state.config_store().await {
        let overlay = alias_overlay(&base, &live);
        store
            .set_setting("model_group_alias", &Value::Object(overlay))
            .await
            .map_err(db_error)?;
    }
    state.router.set_aliases(live);
    Ok(entries.len() as i64)
}

async fn apply_settings(
    state: &AppState,
    entries: &Map<String, Value>,
) -> Result<(i64, i64), BackupError> {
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
            store.set_setting(key, value).await.map_err(db_error)?;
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
    Ok((applied, skipped))
}

async fn apply_prices(
    state: &AppState,
    entries: &[Map<String, Value>],
) -> Result<i64, BackupError> {
    let store = state.config_store().await;
    let existing_db: HashSet<String> = match &store {
        Some(s) => s
            .load_prices()
            .await
            .map_err(db_error)?
            .into_iter()
            .map(|(m, _)| m)
            .collect(),
        None => HashSet::new(),
    };
    let mut applied = 0;
    for p in entries {
        let mid = p.get("model_id").and_then(Value::as_str).unwrap_or("");
        if mid.is_empty() {
            continue;
        }
        let mut base = p.clone();
        base.remove("model_id");
        base.remove("providers");
        // Merge over the live base entry rather than handing `upsert_price` a
        // partial dict (which 0-defaults omitted base rates and wipes columns).
        let mut merged = {
            let cost = state.cost.read();
            cost.prices().get(mid).cloned().unwrap_or_default()
        };
        for (k, v) in &base {
            merged.insert(k.clone(), v.clone());
        }
        let mut write_base = merged.clone();
        write_base.remove("providers");
        let has_base = write_base.contains_key("input_cost_per_token")
            || write_base.contains_key("output_cost_per_token");
        // A pure scoped entry with no base rates and no existing base row must
        // not invent a 0-rate base row.
        if let Some(store) = &store {
            if existing_db.contains(mid) || has_base {
                store
                    .upsert_price(mid, &Value::Object(write_base))
                    .await
                    .map_err(db_error)?;
            }
        }
        if let Some(Value::Object(scopes)) = p.get("providers") {
            for (scope, rates) in scopes {
                let Some(rates_map) = rates.as_object() else {
                    continue;
                };
                if let Some(store) = &store {
                    store
                        .upsert_price_scope(mid, scope, rates_map)
                        .await
                        .map_err(db_error)?;
                }
                let mut scope_entry = merged
                    .get("providers")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get(scope))
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for (rk, rv) in rates_map {
                    scope_entry.insert(rk.clone(), rv.clone());
                }
                let mut scopes_m = merged
                    .get("providers")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                scopes_m.insert(scope.clone(), Value::Object(scope_entry));
                merged.insert("providers".into(), Value::Object(scopes_m));
            }
        }
        state.cost.write().insert_entry(mid, merged);
        applied += 1;
    }
    Ok(applied)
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
    let mut tx = db.begin().await.map_err(users_db_error)?;
    let result: Result<(), sqlx::Error> = async {
        for u in entries {
            let username = u.get("username").and_then(Value::as_str).unwrap_or("");
            if username.is_empty() {
                continue;
            }
            let role = u.get("role").and_then(Value::as_str).unwrap_or("user");
            let disabled = u.get("disabled").and_then(Value::as_bool).unwrap_or(false);
            let password = u.get("password_hash").and_then(Value::as_str);
            let source_id = u.get("id").and_then(Value::as_str).unwrap_or("");
            let existing = tx
                .fetch_optional(
                    "SELECT id FROM users WHERE username = :u",
                    &[("u", SqlVal::text(username))],
                )
                .await?;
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
                tx.execute(&sql, &params).await?;
                id_map.insert(source_id.to_string(), existing_id);
            } else {
                let mut uid = if source_id.is_empty() {
                    format!("bk{username}")
                } else {
                    source_id.to_string()
                };
                // A source `id` already taken by a DIFFERENT username on this
                // gateway is re-keyed rather than raising a PK IntegrityError or
                // clobbering the existing user (mirrors `_apply_users`).
                let id_taken = tx
                    .fetch_optional(
                        "SELECT id FROM users WHERE id = :i",
                        &[("i", SqlVal::text(uid.as_str()))],
                    )
                    .await?
                    .is_some();
                if id_taken {
                    let base = format!("bk{username}");
                    uid = base.clone();
                    let mut n = 0;
                    loop {
                        let taken = tx
                            .fetch_optional(
                                "SELECT id FROM users WHERE id = :i",
                                &[("i", SqlVal::text(uid.as_str()))],
                            )
                            .await?
                            .is_some();
                        if !taken {
                            break;
                        }
                        n += 1;
                        uid = format!("{base}-{n}");
                    }
                }
                tx.execute(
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
                .await?;
                id_map.insert(source_id.to_string(), uid);
            }
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        let _ = tx.rollback().await;
        return Err(users_db_error(e));
    }
    tx.commit().await.map_err(users_db_error)?;
    Ok(id_map)
}

fn users_db_error(e: sqlx::Error) -> BackupError {
    BackupError::status(
        format!("import failed while writing the users section: {e}"),
        500,
        "api_error",
    )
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

#[cfg(test)]
mod parity_unit_tests {
    use super::{bulk_db_error, users_db_error};

    #[test]
    fn bulk_and_users_db_errors_use_python_500_api_error_envelope() {
        let e = bulk_db_error(sqlx::Error::RowNotFound);
        assert_eq!(e.status, 500);
        assert_eq!(e.etype, "api_error");
        assert!(
            e.message.starts_with(
                "import failed while writing the log/rollup/response sections and was rolled back in full: "
            ),
            "{}",
            e.message
        );

        let u = users_db_error(sqlx::Error::RowNotFound);
        assert_eq!(u.status, 500);
        assert_eq!(u.etype, "api_error");
        assert!(
            u.message
                .starts_with("import failed while writing the users section: "),
            "{}",
            u.message
        );
    }
}
