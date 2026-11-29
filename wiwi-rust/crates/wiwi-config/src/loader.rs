//! Port of the config loading pipeline from `wiwi/config.py`:
//! `load_config`, `load_config_from_string`, `_key_env_vars` and `_validate`
//! (interpolate → filter empty-key providers → deserialize → validate).

use std::collections::HashMap;
use std::path::Path;

use serde_yaml::Value;

use crate::error::ConfigError;
use crate::interpolate::interpolate;
use crate::models::WiwiConfig;

/// Port of `load_config` — read `wiwi.yaml` from disk into a typed config.
///
/// The read sits INSIDE the error folding on purpose: pointing `--config`
/// at a directory used to surface `IsADirectoryError` and a root-owned
/// wiwi.yaml read by the non-root container user `PermissionError`, both
/// escaping as a raw error because the CLI catches only `ConfigError` and
/// turns that into a clean `wiwi: config error: …` line (AUDIT #392). Every
/// I/O failure folds into the same error type the caller already knows how
/// to report; the missing-file case stays separate so its message keeps
/// naming the more likely cause first.
pub fn load_config(path: impl AsRef<Path>) -> Result<WiwiConfig, ConfigError> {
    let p = path.as_ref();
    if !p.exists() {
        return Err(ConfigError::new(format!(
            "config file not found: {}",
            p.display()
        )));
    }
    let raw = std::fs::read_to_string(p).map_err(|e| {
        ConfigError::new(format!("cannot read config file {}: {}", p.display(), e))
    })?;
    let doc = parse_top_level(
        &raw,
        &format!("invalid YAML in {}", p.display()),
        &format!("{} must contain a YAML mapping at top level", p.display()),
    )?;
    validate_raw(doc)
}

/// Port of `load_config_from_string` — load config from inline YAML (for
/// the `WIWI_CONFIG` env var in containers).
pub fn load_config_from_string(raw_yaml: &str) -> Result<WiwiConfig, ConfigError> {
    let doc = parse_top_level(
        raw_yaml,
        "invalid YAML in WIWI_CONFIG",
        "WIWI_CONFIG must contain a YAML mapping at top level",
    )?;
    validate_raw(doc)
}

/// Parse a YAML document and enforce the top-level-mapping rule. Falsy
/// documents (empty file, `null`, `0`, `false`, `""`, `[]`, `{}`) load as an
/// empty mapping, mirroring Python's `yaml.safe_load(...) or {}`.
fn parse_top_level(
    raw: &str,
    yaml_error_prefix: &str,
    mapping_error: &str,
) -> Result<Value, ConfigError> {
    let parsed: Value = serde_yaml::from_str(raw).map_err(|e| {
        let line = e.location().map(|loc| loc.line());
        let mut err = ConfigError::new(format!("{yaml_error_prefix}: {e}"));
        if let Some(line) = line {
            err = ConfigError::with_line(err.message().to_string(), line);
        }
        err
    })?;
    if is_falsy(&parsed) {
        return Ok(Value::Mapping(serde_yaml::Mapping::new()));
    }
    match parsed {
        Value::Mapping(m) => Ok(Value::Mapping(m)),
        _ => Err(ConfigError::new(mapping_error)),
    }
}

/// Python truthiness for a parsed YAML document (drives `or {}`).
fn is_falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !*b,
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => i == 0,
            (None, Some(u), _) => u == 0,
            (None, None, Some(f)) => f == 0.0,
            _ => false,
        },
        Value::String(s) => s.is_empty(),
        Value::Sequence(s) => s.is_empty(),
        Value::Mapping(m) => m.is_empty(),
        _ => false,
    }
}

/// `str()` of a YAML scalar, for name-shaped lookups in the raw tree.
///
/// Divergences from Python's `str()` (deliberate, both pathological): a
/// null key value reads as "" (Python's `str(None)` is `"None"`, which
/// made `key: null` a *real* key that then failed Pydantic's str check;
/// here it feeds the empty-key filter and its AUDIT #182 warning instead),
/// and bools render as `true`/`false` rather than `True`/`False`. A
/// non-scalar (list/dict) reads as "" — config schemas say `str`.
fn yaml_scalar_to_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => (if *b { "true" } else { "false" }).to_string(),
        _ => String::new(),
    }
}

/// Port of `_key_env_vars` — env var names referenced by each provider's
/// `keys[].key`, by provider.
///
/// Captured *before* interpolation: `interpolate` replaces
/// `os.environ/NAME` with the resolved value, so the name is gone by the
/// time the empty-key filter runs. This is what lets the filter name the
/// variable an operator mistyped (AUDIT #182).
fn key_env_vars(raw: &Value) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    let Some(Value::Sequence(providers)) = raw.get("providers") else {
        return out;
    };
    for p in providers {
        let Value::Mapping(_) = p else { continue };
        let Some(Value::Sequence(keys)) = p.get("keys") else { continue };
        let mut names: Vec<String> = Vec::new();
        for k in keys {
            let Value::Mapping(m) = k else { continue };
            let Some(Value::String(key)) = m.get("key") else { continue };
            if let Some(name) = key.strip_prefix("os.environ/") {
                names.push(name.to_string());
            }
        }
        if !names.is_empty() {
            out.insert(yaml_scalar_to_string(p.get("name")), names);
        }
    }
    out
}

/// One key entry is "real" when its resolved `key` string is non-blank
/// (Python: `str(k.get("key", "")).strip()`).
fn is_real_key(k: &Value) -> bool {
    let Value::Mapping(m) = k else { return false };
    !yaml_scalar_to_string(m.get("key")).trim().is_empty()
}

/// The empty-key filter from `_validate`: drop providers whose keys all
/// resolved to empty strings (env vars not set) and the model entries that
/// reference those removed providers. This lets the example config load in
/// a fresh container where most provider API keys are absent — only
/// providers with real keys activate. Providers explicitly declared with
/// `keys: []` still fail validation — only keys that were present but
/// resolved to "" are filtered.
///
/// The filter stays lenient (the shipped wiwi.yaml.example declares eleven
/// optional providers), but it is no longer SILENT: a dropped provider —
/// and the env var each of its keys resolved from — is logged, because a
/// one-character typo in an `os.environ/NAME` reference otherwise deletes
/// the provider and every model it served, and the resulting `404 model
/// not found` reads as a routing problem rather than a config one
/// (AUDIT #182).
fn filter_empty_key_providers(data: &mut Value, key_envs: &HashMap<String, Vec<String>>) {
    let Value::Mapping(root) = data else { return };
    if !matches!(root.get("providers"), Some(Value::Sequence(_))) {
        // Not a list: leave untouched, deserialization raises.
        return;
    }
    let Some(Value::Sequence(items)) = root.remove("providers") else {
        unreachable!("checked above");
    };
    let mut survivors: Vec<Value> = Vec::new();
    let mut removed_names: Vec<String> = Vec::new();
    for p in items {
        let Value::Mapping(mut m) = p else {
            // Python skips non-dict entries outright (they never reach the
            // survivor list).
            continue;
        };
        let pname = yaml_scalar_to_string(m.get("name"));
        let keys_is_nonempty_list =
            matches!(m.get("keys"), Some(Value::Sequence(s)) if !s.is_empty());
        if !keys_is_nonempty_list {
            // keys missing / not a list / [] — let validation raise.
            survivors.push(Value::Mapping(m));
            continue;
        }
        let Some(Value::Sequence(keys)) = m.get("keys") else {
            unreachable!("checked above");
        };
        let real: Vec<Value> = keys.iter().filter(|k| is_real_key(k)).cloned().collect();
        if !real.is_empty() {
            m.insert(
                Value::String("keys".to_string()),
                Value::Sequence(real),
            );
            survivors.push(Value::Mapping(m));
        } else {
            removed_names.push(pname.clone());
            tracing::warn!(
                provider = %pname,
                env_vars = ?key_envs.get(&pname).cloned().unwrap_or_default(),
                reason = "every key resolved to an empty value",
                "provider_dropped_no_key"
            );
        }
    }
    root.insert(
        Value::String("providers".to_string()),
        Value::Sequence(survivors),
    );

    if matches!(root.get("model_list"), Some(Value::Sequence(_))) {
        let Some(Value::Sequence(items)) = root.remove("model_list") else {
            unreachable!("checked above");
        };
        let kept: Vec<Value> = items
            .into_iter()
            .filter(|m| {
                let Value::Mapping(_) = m else { return false };
                let Some(Value::Mapping(params)) = m.get("wiwi_params") else {
                    return false;
                };
                let provider = yaml_scalar_to_string(params.get("provider"));
                !removed_names.contains(&provider)
            })
            .collect();
        root.insert(
            Value::String("model_list".to_string()),
            Value::Sequence(kept),
        );
    }
}

/// Port of `_validate` — interpolate, filter, deserialize, validate.
fn validate_raw(raw: Value) -> Result<WiwiConfig, ConfigError> {
    let key_envs = key_env_vars(&raw);
    let mut data = interpolate(raw);
    filter_empty_key_providers(&mut data, &key_envs);
    // Pydantic's ValidationError was rewrapped with the failure's loc; serde
    // errors carry no path, so the raw serde message surfaces as-is.
    let mut cfg: WiwiConfig = serde_yaml::from_value(data)
        .map_err(|e| ConfigError::new(format!("invalid config: {e}")))?;
    cfg.validate()?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    //! Ports of `tests/test_config.py` (config loader tests): interpolation,
    //! the missing-env-var provider filter, unknown provider references,
    //! `load_config_from_string`, and the AUDIT #392 read-error folding.
    //!
    //! Env-var tests use unique variable names (cargo runs tests in
    //! parallel on shared process env) and temp files under
    //! `std::env::temp_dir()`.

    use super::*;

    fn write_temp(name: &str, contents: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "wiwi-config-test-{}-{name}",
            std::process::id()
        ));
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn err_of(res: Result<WiwiConfig, ConfigError>) -> String {
        res.err().expect("expected a config error").message().to_string()
    }

    // -- test_load_and_interpolate ----------------------------------------------

    #[test]
    fn test_load_and_interpolate() {
        std::env::set_var("WIWI_CFG_LOADER_TEST_KEY", "sk-123");
        let p = write_temp(
            "interp.yaml",
            "providers:\n  - name: openai-main\n    provider: openai\n    keys: [{label: main, key: os.environ/WIWI_CFG_LOADER_TEST_KEY}]\nmodel_list:\n  - model_name: gpt-4o\n    wiwi_params: {provider: openai-main, model: gpt-4o}\ngeneral_settings:\n  master_key: os.environ/WIWI_CFG_LOADER_TEST_KEY\n",
        );
        let cfg = load_config(&p).unwrap();
        assert_eq!(cfg.providers[0].keys[0].key, "sk-123");
        assert_eq!(cfg.general_settings.master_key, "sk-123");
        let _ = std::fs::remove_file(&p);
        std::env::remove_var("WIWI_CFG_LOADER_TEST_KEY");
    }

    // -- test_missing_env_var_filters_provider ------------------------------------

    #[test]
    fn test_missing_env_var_filters_provider() {
        // Missing env vars resolve to empty keys; providers with no real
        // keys are filtered out so the example config loads in a fresh
        // container.
        std::env::remove_var("WIWI_CFG_LOADER_DEFINITELY_NOT_SET");
        let p = write_temp(
            "filter.yaml",
            "providers:\n  - name: x\n    provider: openai\n    keys: [{key: os.environ/WIWI_CFG_LOADER_DEFINITELY_NOT_SET}]\nmodel_list:\n  - model_name: gpt-4o\n    wiwi_params: {provider: x, model: gpt-4o}\n",
        );
        let cfg = load_config(&p).unwrap();
        assert!(cfg.providers.is_empty());
        assert!(cfg.model_list.is_empty());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn test_missing_env_var_partial() {
        // When only some keys are missing, the provider survives with the
        // remaining real keys.
        std::env::remove_var("WIWI_CFG_LOADER_MISSING_KEY");
        std::env::set_var("WIWI_CFG_LOADER_REAL_KEY", "sk-123");
        let p = write_temp(
            "partial.yaml",
            "providers:\n  - name: x\n    provider: openai\n    keys:\n      - {label: a, key: os.environ/WIWI_CFG_LOADER_MISSING_KEY}\n      - {label: b, key: os.environ/WIWI_CFG_LOADER_REAL_KEY}\nmodel_list:\n  - model_name: gpt-4o\n    wiwi_params: {provider: x, model: gpt-4o}\n",
        );
        let cfg = load_config(&p).unwrap();
        assert_eq!(cfg.providers.len(), 1);
        assert_eq!(cfg.providers[0].keys.len(), 1);
        assert_eq!(cfg.providers[0].keys[0].key, "sk-123");
        let _ = std::fs::remove_file(&p);
        std::env::remove_var("WIWI_CFG_LOADER_REAL_KEY");
    }

    // -- test_unknown_provider_reference ------------------------------------------

    #[test]
    fn test_unknown_provider_reference() {
        let p = write_temp(
            "unknown.yaml",
            "model_list:\n  - model_name: gpt-4o\n    wiwi_params: {provider: nope, model: gpt-4o}\n",
        );
        // fail fast at load with a clean CLI error (no panic from router
        // build)
        let msg = err_of(load_config(&p));
        assert!(msg.contains("unknown provider"), "{msg}");
        let _ = std::fs::remove_file(&p);
    }

    // -- test_provider_requires_keys -----------------------------------------------

    #[test]
    fn test_provider_requires_keys() {
        let p = write_temp(
            "nokeys.yaml",
            "providers:\n  - name: x\n    provider: openai\n    keys: []\n",
        );
        assert!(load_config(&p).is_err());
        let _ = std::fs::remove_file(&p);
    }

    // -- test_load_config_from_string -----------------------------------------------

    #[test]
    fn test_load_config_from_string() {
        // Its OWN variable: tests run in parallel, and sharing the name with
        // `test_load_and_interpolate` let one test's `remove_var` blank the
        // other's key mid-load.
        std::env::set_var("WIWI_CFG_LOADER_FROM_STRING_KEY", "sk-123");
        let raw = "providers:\n  - name: openai-main\n    provider: openai\n    keys: [{label: main, key: os.environ/WIWI_CFG_LOADER_FROM_STRING_KEY}]\nmodel_list:\n  - model_name: gpt-4o\n    wiwi_params: {provider: openai-main, model: gpt-4o}\ngeneral_settings:\n  master_key: os.environ/WIWI_CFG_LOADER_FROM_STRING_KEY\n";
        let cfg = load_config_from_string(raw).unwrap();
        assert_eq!(cfg.providers[0].keys[0].key, "sk-123");
        assert_eq!(cfg.general_settings.master_key, "sk-123");
        std::env::remove_var("WIWI_CFG_LOADER_FROM_STRING_KEY");
    }

    #[test]
    fn test_load_config_from_string_invalid() {
        let msg = err_of(load_config_from_string("{not: valid: yaml"));
        assert!(msg.contains("invalid YAML"), "{msg}");
        let msg = err_of(load_config_from_string("- just\n- a\n- list"));
        assert!(msg.contains("YAML mapping"), "{msg}");
    }

    #[test]
    fn test_load_config_from_string_unknown_provider() {
        let raw = "model_list:\n  - model_name: gpt-4o\n    wiwi_params: {provider: nope, model: gpt-4o}\n";
        let msg = err_of(load_config_from_string(raw));
        assert!(msg.contains("unknown provider"), "{msg}");
    }

    // -- file-level errors (AUDIT #392) ----------------------------------------------

    #[test]
    fn missing_file_names_the_path() {
        let msg = err_of(load_config("/nonexistent/wiwi-config-test/wiwi.yaml"));
        assert!(msg.contains("config file not found"), "{msg}");
    }

    #[test]
    fn unreadable_file_folds_into_config_error() {
        // Pointing --config at a directory used to escape as a raw
        // IsADirectoryError; every I/O failure must fold into ConfigError
        // (AUDIT #392) so the CLI prints one clean line.
        let dir = std::env::temp_dir().join(format!(
            "wiwi-config-test-dir-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let msg = err_of(load_config(&dir));
        assert!(msg.contains("cannot read config file"), "{msg}");
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn empty_file_loads_as_empty_config() {
        // `yaml.safe_load("") or {}` — a falsy document is an empty config.
        let p = write_temp("empty.yaml", "");
        let cfg = load_config(&p).unwrap();
        assert!(cfg.providers.is_empty());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn provider_type_typo_is_a_config_error() {
        // Literal[PROVIDER_TYPES] rejects an unknown provider type at load.
        let msg = err_of(load_config_from_string(
            "providers:\n  - {name: x, provider: not-a-type, keys: [{key: k}]}\n",
        ));
        assert!(msg.contains("invalid config"), "{msg}");
        assert!(msg.contains("unknown variant"), "{msg}");
    }
}
