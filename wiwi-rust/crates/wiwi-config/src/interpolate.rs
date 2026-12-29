//! Port of the `os.environ/NAME` interpolation pass and `.env` loading:
//! `load_env`, `_split_env_list`, `_interpolate` from `wiwi/config.py`.
//!
//! Interpolation walks the whole YAML tree *before* deserialization, so
//! missing env vars can resolve to empty strings and the empty-key provider
//! filter (loader) can act on the resolved values.

use std::path::Path;

use serde_yaml::Value;

/// The `os.environ/` sigil every interpolable reference starts with.
const ENV_PREFIX: &str = "os.environ/";

/// Load `.env` file into the process environment if it exists.
///
/// Called early so that `DATABASE_URL`, `WIWI_MASTER_KEY`, provider keys, and
/// `WIWI_CONFIG` are available before config parsing. Existing environment
/// variables are never overwritten — `.env` only fills gaps.
///
/// Porting note: python-dotenv's `override=False` keeps whatever is already
/// in `os.environ`; dotenvy's `from_path` has exactly those semantics (its
/// loader only `set_var`s keys for which `env::var` errors). Parse failures
/// are swallowed, matching `load_dotenv`'s never-raise contract on the
/// startup path.
pub fn load_env(path: impl AsRef<Path>) {
    let p = path.as_ref();
    if p.is_file() {
        let _ = dotenvy::from_path(p);
    }
}

/// Port of `_split_env_list` — split a list-valued env var on commas and/or
/// whitespace.
///
/// Python replaces each separator with `\x00` then splits and drops empties;
/// this is the same split-on-a-set, drop-empties behavior.
pub fn split_env_list(value: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for c in value.chars() {
        if matches!(c, ',' | ' ' | '\t' | '\n') {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Read an env var with the Python `os.getenv(name, "")` default: missing (or
/// non-UTF-8, which `std::env::var` refuses to hand back) resolves to "".
fn env_lookup(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

/// Port of `_interpolate` — recursively resolve `os.environ/NAME` strings.
///
/// Missing env vars resolve to an empty string rather than crashing, so the
/// example config (which references many optional provider keys) can load in
/// a fresh container. Providers with empty keys are filtered out by the
/// loader's empty-key pass (see `loader::validate_raw`).
///
/// A *list-typed* target reads `NAME` as a comma- or whitespace-separated
/// list (see [`split_env_list`]), so the one list in the config that a
/// container must set for itself — `general_settings.trusted_proxies`, which
/// turns on the TLS-proxy handling behind a load balancer/ingress/CDN — is
/// settable from the environment instead of only from the YAML file.
pub fn interpolate(value: Value) -> Value {
    match value {
        Value::String(s) if s.starts_with(ENV_PREFIX) => {
            Value::String(env_lookup(&s[ENV_PREFIX.len()..]))
        }
        // A list whose first element is a single `os.environ/NAME` string is
        // the list-valued form: `trusted_proxies: [os.environ/WIWI_TRUSTED_PROXIES]`.
        Value::Sequence(seq) if seq.len() == 1 => match seq.into_iter().next().expect("len()==1") {
            Value::String(s) if s.starts_with(ENV_PREFIX) => {
                let name = &s[ENV_PREFIX.len()..];
                let items: Vec<Value> = split_env_list(&env_lookup(name))
                    .into_iter()
                    .map(Value::String)
                    .collect();
                Value::Sequence(items)
            }
            other => Value::Sequence(vec![interpolate(other)]),
        },
        Value::Sequence(seq) => Value::Sequence(seq.into_iter().map(interpolate).collect()),
        Value::Mapping(map) => {
            Value::Mapping(map.into_iter().map(|(k, v)| (k, interpolate(v))).collect())
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_env_list_on_commas_and_whitespace() {
        assert_eq!(split_env_list("a,b c\td\ne"), vec!["a", "b", "c", "d", "e"]);
        assert_eq!(split_env_list("  ,,,"), Vec::<String>::new());
        assert_eq!(split_env_list("single"), vec!["single"]);
    }

    #[test]
    fn interpolate_resolves_strings() {
        std::env::set_var("WIWI_CFG_INTERP_KEY", "sk-123");
        let v = interpolate(Value::String("os.environ/WIWI_CFG_INTERP_KEY".into()));
        assert_eq!(v, Value::String("sk-123".into()));
        std::env::remove_var("WIWI_CFG_INTERP_KEY");
    }

    #[test]
    fn interpolate_missing_resolves_empty() {
        let v = interpolate(Value::String(
            "os.environ/WIWI_CFG_DEFINITELY_NOT_SET".into(),
        ));
        assert_eq!(v, Value::String("".into()));
    }

    #[test]
    fn interpolate_walks_maps_and_lists() {
        std::env::set_var("WIWI_CFG_INTERP_LIST", "a,b c");
        let yaml = "a: os.environ/WIWI_CFG_INTERP_LIST\nb:\n  - os.environ/WIWI_CFG_INTERP_LIST\n  - keep\n";
        let doc: Value = serde_yaml::from_str(yaml).unwrap();
        let out = interpolate(doc);
        assert_eq!(
            out.get("a").and_then(|v| v.as_str()),
            Some("a,b c"),
            "plain strings resolve to the raw value; the LIST form is what splits"
        );
        let b = out.get("b").unwrap().as_sequence().unwrap();
        assert_eq!(b[0], Value::String("a,b c".into()));
        assert_eq!(b[1], Value::String("keep".into()));
        std::env::remove_var("WIWI_CFG_INTERP_LIST");
    }

    #[test]
    fn interpolate_single_item_list_form_splits() {
        std::env::set_var("WIWI_CFG_INTERP_PROXIES", "127.0.0.1/32, 10.0.0.0/8");
        let yaml = "trusted_proxies:\n  - os.environ/WIWI_CFG_INTERP_PROXIES\n";
        let doc: Value = serde_yaml::from_str(yaml).unwrap();
        let out = interpolate(doc);
        let seq = out.get("trusted_proxies").unwrap().as_sequence().unwrap();
        assert_eq!(seq.len(), 2);
        assert_eq!(seq[0], Value::String("127.0.0.1/32".into()));
        assert_eq!(seq[1], Value::String("10.0.0.0/8".into()));
        std::env::remove_var("WIWI_CFG_INTERP_PROXIES");
    }

    #[test]
    fn load_env_fills_gaps_without_overriding() {
        let dir = std::env::temp_dir();
        let path = dir.join("wiwi-config-load-env-test.env");
        std::fs::write(
            &path,
            "WIWI_CFG_DOTENV_A=from_file\nWIWI_CFG_DOTENV_B=from_file\n",
        )
        .unwrap();
        std::env::set_var("WIWI_CFG_DOTENV_A", "from_env");
        std::env::remove_var("WIWI_CFG_DOTENV_B");

        load_env(&path);

        // Existing env wins (override=False); the gap is filled.
        assert_eq!(std::env::var("WIWI_CFG_DOTENV_A").unwrap(), "from_env");
        assert_eq!(std::env::var("WIWI_CFG_DOTENV_B").unwrap(), "from_file");
        std::env::remove_var("WIWI_CFG_DOTENV_A");
        std::env::remove_var("WIWI_CFG_DOTENV_B");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_env_missing_file_is_a_noop() {
        // The Python original only loads when the path is a file.
        load_env("/nonexistent/wiwi-config-test/.env");
    }
}
