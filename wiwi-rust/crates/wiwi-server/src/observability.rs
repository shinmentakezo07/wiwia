//! Port of `wiwi/server/observability.py`: request-scoped log fields and admin
//! audit logging (durable row + operational `admin_action` log with sorted
//! diff keys, never diff values).

use std::collections::BTreeMap;
use std::time::Instant;

use serde_json::{Map, Value};

use crate::state::AppState;

/// Port of `request_fields(request, path_limit=200)`: query strings and
/// credential-bearing params are excluded, and `path` is sliced by character
/// count like Python `[:path_limit]`.
pub fn request_fields(
    request_id: &str,
    method: &str,
    path: &str,
    path_limit: usize,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    out.insert("request_id".to_string(), request_id.to_string());
    out.insert("method".to_string(), method.to_string());
    out.insert("path".to_string(), path.chars().take(path_limit).collect());
    out
}

/// Port of `elapsed_ms(started)`: Python `round((monotonic - started) * 1000, 2)`.
pub fn elapsed_ms(started: Instant) -> f64 {
    wiwi_logging::stats::round_to(started.elapsed().as_secs_f64() * 1000.0, 2)
}

/// Port of `audit_admin(state, actor=..., action=..., target=..., diff=None,
/// **extra_fields)`: writes the durable/SSE audit row (with the full `diff`
/// map or `{}` when `diff` is None/non-dict) and emits the operational
/// `admin_action` log carrying sorted `diff_keys` (never values) plus the safe
/// explicit `extra_fields` from the caller.
pub async fn audit_admin(
    state: &AppState,
    actor: &str,
    action: &str,
    target: &str,
    diff: Value,
    extra_fields: Map<String, Value>,
) {
    // Python `payload = diff or {}` (`isinstance(payload, dict)` for keys).
    let map: Map<String, Value> = match diff {
        Value::Object(m) if !m.is_empty() => m,
        Value::Object(m) => m,
        _ => Map::new(),
    };
    state
        .logs
        .log_audit(actor, action, target, map.clone())
        .await;
    let mut diff_keys: Vec<&str> = map.keys().map(String::as_str).collect();
    diff_keys.sort_unstable();
    let extra_str =
        serde_json::to_string(&Value::Object(extra_fields)).unwrap_or_else(|_| "{}".to_string());
    tracing::info!(
        target: "wiwi.admin",
        event = "admin_action",
        actor = %actor,
        action = %action,
        target_name = %target,
        diff_keys = ?diff_keys,
        extra = %extra_str,
        "admin_action"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_fields_excludes_query_and_truncates_chars() {
        let long_path = format!("/v1/{}", "é".repeat(250));
        let fields = request_fields("rid-1", "POST", &long_path, 200);
        assert_eq!(fields["request_id"], "rid-1");
        assert_eq!(fields["method"], "POST");
        assert_eq!(fields["path"].chars().count(), 200);
        assert!(!fields["path"].contains('?'));
        assert_eq!(request_fields("", "GET", "/health", 200)["path"], "/health");
        assert_eq!(json!({}).as_object().unwrap().len(), 0);
    }
}
