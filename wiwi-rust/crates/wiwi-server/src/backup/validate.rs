//! Validation half of the backup subsystem: parse a backup document into a
//! [`Plan`] without writing anything.

use super::*;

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

/// Python's bulk validators use `doc.get(key) or {}`, so an empty array or
/// other falsy value is treated as an empty section rather than a type error.
fn loose_object_section(
    doc: &Map<String, Value>,
    key: &str,
) -> Result<Map<String, Value>, BackupError> {
    match doc.get(key) {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Array(a)) if a.is_empty() => Ok(Map::new()),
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
    integer(value, field, None, Some(MAX_INT64), true).map_err(BackupError::new)
}

fn as_float(value: &Value, field: &str) -> Result<f64, BackupError> {
    finite_float(value, field, None, false, true).map_err(BackupError::new)
}

fn opt_float(value: Option<&Value>, field: &str) -> Result<Option<f64>, BackupError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(as_float(v, field)?)),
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

    // Validate ONLY selected sections: an unselected section's invalid rows
    // must not reject a partial import, and unselected plan fields stay empty
    // so apply (and cross-references against imported providers) never touches
    // them — mirrors Python's `validate_backup` and AUDIT #510.
    let selected: HashSet<&str> = sections.iter().map(String::as_str).collect();
    let providers = if selected.contains("providers") {
        validate_providers(state, doc)?
    } else {
        Vec::new()
    };
    let keys = if selected.contains("keys") {
        validate_keys(state, doc, &providers)?
    } else {
        Vec::new()
    };
    let deployments = if selected.contains("deployments") {
        validate_deployments(state, doc, &providers)?
    } else {
        Vec::new()
    };
    let aliases = if selected.contains("aliases") {
        validate_aliases(state, doc)?
    } else {
        Map::new()
    };
    let settings = if selected.contains("settings") {
        validate_settings(doc)?
    } else {
        Map::new()
    };
    let prices = if selected.contains("prices") {
        validate_prices(state, doc, &providers)?
    } else {
        Vec::new()
    };
    let users = if selected.contains("users") {
        validate_users(doc)?
    } else {
        Vec::new()
    };
    let vkeys = if selected.contains("vkeys") {
        validate_vkeys(state, doc).await?
    } else {
        Vec::new()
    };
    let logs = if selected.contains("logs") {
        validate_logs(doc)?
    } else {
        Vec::new()
    };
    let rollups = if selected.contains("rollups") {
        validate_rollups(doc)?
    } else {
        Vec::new()
    };
    let audit = if selected.contains("audit") {
        validate_audit(doc)?
    } else {
        Vec::new()
    };
    let responses = if selected.contains("responses") {
        validate_responses(doc)?
    } else {
        Vec::new()
    };

    let all_counts: Vec<(&str, Value)> = vec![
        ("providers", json!(providers.len())),
        ("keys", json!(keys.len())),
        ("deployments", json!(deployments.len())),
        ("aliases", json!(aliases.len())),
        ("settings", json!(settings.len())),
        ("prices", json!(prices.len())),
        ("users", json!(users.len())),
        ("vkeys", json!(vkeys.len())),
        ("logs", json!({"request_logs": logs.len()})),
        ("rollups", json!({"request_rollups": rollups.len()})),
        ("audit", json!({"audit_logs": audit.len()})),
        ("responses", json!({"stored_responses": responses.len()})),
    ];
    let counts: Map<String, Value> = all_counts
        .into_iter()
        .filter(|(k, _)| selected.contains(k))
        .map(|(k, v)| (k.to_string(), v))
        .collect();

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
                if m.values().any(|v| !v.is_string()) {
                    return Err(BackupError::new(format!(
                        "providers[{i}].extra_headers must map strings to strings"
                    )));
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
        if let Some(alias) = &alias_id {
            if alias != &name && state.router.provider(alias).is_some() {
                return Err(BackupError::new(format!(
                    "alias_id {alias:?} is the name of an existing provider — pick a different alias"
                )));
            }
        }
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
    // Only accounts that actually set `alias_id` release their old claim.
    let released: HashSet<String> = out
        .iter()
        .filter(|p| {
            p.get("alias_id_set")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .filter_map(|p| p.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    let future: HashMap<String, String> = state
        .router
        .alias_map()
        .into_iter()
        .filter(|(_, provider)| !released.contains(provider))
        .collect();
    let mut claimed: HashMap<String, String> = HashMap::new();
    for p in &out {
        let p_name = p.get("name").and_then(Value::as_str).unwrap_or("");
        if let Some(alias) = p.get("alias_id").and_then(Value::as_str) {
            if alias != p_name && seen.contains(alias) {
                return Err(BackupError::new(format!(
                    "alias_id {alias:?} is the name of another provider in this backup — pick a different alias"
                )));
            }
        }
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
                let v = match obj.get(field) {
                    None | Some(Value::Null) => Value::Null,
                    Some(v) => json!(integer(
                        v,
                        &format!("deployments[{i}].{field}"),
                        Some(1),
                        Some(MAX_INT64),
                        true,
                    )
                    .map_err(BackupError::new)?),
                };
                parsed.insert(field.into(), v);
            }
        }
        if obj.contains_key("timeout") {
            let v = match obj.get("timeout") {
                None | Some(Value::Null) => Value::Null,
                Some(v) => json!(finite_float(
                    v,
                    &format!("deployments[{i}].timeout"),
                    Some(0.0),
                    true,
                    true,
                )
                .map_err(BackupError::new)?),
            };
            parsed.insert("timeout".into(), v);
        }
        if let Some(cache) = obj.get("prompt_cache").filter(|v| !v.is_null()) {
            let b = cache.as_bool().ok_or_else(|| {
                BackupError::new(format!("deployments[{i}].prompt_cache must be a boolean"))
            })?;
            parsed.insert("prompt_cache".into(), json!(b));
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

fn alias_target_of(v: &wiwi_config::models::AliasValue) -> Option<&str> {
    match v {
        wiwi_config::models::AliasValue::Str(s) => Some(s.as_str()),
        wiwi_config::models::AliasValue::Entry(e) => Some(e.target.as_str()),
    }
}

fn validate_aliases(
    state: &AppState,
    doc: &Map<String, Value>,
) -> Result<Map<String, Value>, BackupError> {
    let raw = object_section(doc, "aliases")?;
    let groups: HashSet<String> = state.router.group_names().into_iter().collect();
    let provider_aliases = state.router.alias_map();
    let mut out = Map::new();
    let mut merged = state.router.effective_aliases();
    for (name, value) in &raw {
        if name.trim().is_empty() {
            return Err(BackupError::new("alias names must be non-empty strings"));
        }
        if value.is_null() {
            out.insert(name.clone(), Value::Null);
            merged.shift_remove(name);
        }
    }
    for (name, value) in &raw {
        if value.is_null() {
            continue;
        }
        if groups.contains(name) {
            return Err(BackupError::new(format!(
                "alias '{name}' shadows model group '{name}' — pick a different alias name"
            )));
        }
        if let Some(owner) = provider_aliases.get(name) {
            return Err(BackupError::new(format!(
                "alias '{name}' collides with provider alias_id '{owner}' — provider aliases win in resolve_group, so this entry would be dead"
            )));
        }
        if let Some(obj) = value.as_object() {
            if !obj.contains_key("target") {
                return Err(BackupError::new(format!(
                    "alias '{name}' is missing required 'target'"
                )));
            }
            if let Some(fm) = obj.get("force_mapping") {
                if !fm.is_boolean() {
                    return Err(BackupError::new(format!(
                        "alias '{name}'.force_mapping must be a boolean"
                    )));
                }
            }
            if let Some(dn) = obj.get("display_name") {
                if !dn.is_null() && !dn.is_string() {
                    return Err(BackupError::new(format!(
                        "alias '{name}'.display_name must be a string or null"
                    )));
                }
            }
            if let Some(fork) = obj.get("fork") {
                if !fork.is_boolean() {
                    return Err(BackupError::new(format!(
                        "alias '{name}'.fork must be a boolean"
                    )));
                }
            }
        }
        let coerced = coerce_alias_value(value).ok_or_else(|| {
            BackupError::new(format!("aliases[{name:?}] is not a valid alias entry"))
        })?;
        let target = match &coerced {
            wiwi_config::models::AliasValue::Str(s) => s.as_str(),
            wiwi_config::models::AliasValue::Entry(e) => e.target.as_str(),
        };
        if target.trim().is_empty() {
            return Err(BackupError::new(format!(
                "alias '{name}' has an empty target"
            )));
        }
        if target == name.as_str() {
            return Err(BackupError::new(format!("alias '{name}' points to itself")));
        }
        if matches!(&coerced, wiwi_config::models::AliasValue::Entry(e) if e.fork) {
            return Err(BackupError::new(format!(
                "alias '{name}' uses fork=true, which is not implemented yet"
            )));
        }
        out.insert(name.clone(), alias_value_to_json(&coerced));
        merged.insert(name.clone(), coerced);
    }
    // Cycle check with no hop budget (AUDIT #304), walking the merged map.
    for (name, value) in &out {
        if value.is_null() {
            continue;
        }
        let mut seen: HashSet<String> = HashSet::new();
        let mut current = name.clone();
        loop {
            if !seen.insert(current.clone()) {
                return Err(BackupError::new(format!(
                    "alias cycle detected starting at '{name}'"
                )));
            }
            let Some(entry) = merged.get(&current) else {
                break;
            };
            let Some(nxt) = alias_target_of(entry) else {
                break;
            };
            if nxt == current {
                break;
            }
            current = nxt.to_string();
        }
    }
    Ok(out)
}

fn validate_settings(doc: &Map<String, Value>) -> Result<Map<String, Value>, BackupError> {
    let raw = object_section(doc, "settings")?;
    let strategies = ["simple-shuffle", "least-busy", "latency-based"];
    let mut out = Map::new();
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
            "alert_rules" if !value.is_array() => {
                return Err(BackupError::new("settings.alert_rules must be a list"));
            }
            _ => {}
        }
        out.insert(key, value);
    }
    Ok(out)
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
                let s = value.as_str().ok_or_else(|| {
                    BackupError::new(format!("prices[{i}].mode must be a string"))
                })?;
                parsed.insert((*field).to_string(), json!(s));
                continue;
            }
            if *field == "max_input_tokens" || *field == "max_output_tokens" {
                parsed.insert(
                    (*field).to_string(),
                    json!(integer(
                        value,
                        &format!("prices[{i}].{field}"),
                        Some(1),
                        Some(MAX_INT64),
                        true,
                    )
                    .map_err(BackupError::new)?),
                );
            } else {
                parsed.insert(
                    (*field).to_string(),
                    json!(finite_float(
                        value,
                        &format!("prices[{i}].{field}"),
                        Some(0.0),
                        false,
                        true,
                    )
                    .map_err(BackupError::new)?),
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
                            "prices[{i}]: unknown price scope '{scope}'"
                        )));
                    }
                    let rates_obj = rates.as_object().ok_or_else(|| {
                        BackupError::new(format!(
                            "prices[{i}].providers['{scope}'] must be an object"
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
                                json!(finite_float(
                                    v,
                                    &format!("prices[{i}].providers['{scope}'].{f}"),
                                    Some(0.0),
                                    false,
                                    true,
                                )
                                .map_err(BackupError::new)?),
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
        let role = match obj.get("role") {
            None => "user".to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => {
                return Err(BackupError::new(format!(
                    "users[{i}].role must be 'user' or 'admin'"
                )))
            }
        };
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
    let raw = loose_object_section(doc, "logs")?;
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
        // Never insert a source `id` — let the target assign a fresh one.
        entry.remove("id");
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
    let raw = loose_object_section(doc, "rollups")?;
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
    let raw = loose_object_section(doc, "audit")?;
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
    let raw = loose_object_section(doc, "responses")?;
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
