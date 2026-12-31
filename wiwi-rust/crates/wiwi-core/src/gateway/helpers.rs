//! Standalone helpers ported from the top of the Python gateway module.

use super::*;

/// Port of `_flag` — record an advisory tool-args violation on the context.
pub fn flag(ctx: &mut RequestContext, msg: impl Into<String>) {
    let bucket = ctx
        .metadata
        .entry("tool_args_violations".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(list) = bucket.as_array_mut() {
        list.push(Value::String(msg.into()));
    }
}

/// Port of `_record_translation_warnings`.
pub(crate) fn record_translation_warnings(
    ctx: &mut RequestContext,
    adapter: &mut dyn ProviderAdapter,
) {
    for msg in adapter.take_warnings() {
        let bucket = ctx
            .metadata
            .entry("translation_warnings".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(list) = bucket.as_array_mut() {
            list.push(Value::String(msg));
        }
    }
}

/// Merge the per-request advisory string arrays, deduped.
pub(crate) fn merge_advisory_arrays(dst: &mut Map<String, Value>, src: &Map<String, Value>) {
    for key in ["translation_warnings", "tool_args_violations"] {
        let Some(Value::Array(extra)) = src.get(key) else {
            continue;
        };
        if extra.is_empty() {
            continue;
        }
        let bucket = dst
            .entry(key.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(list) = bucket.as_array_mut() {
            for msg in extra {
                if !list.contains(msg) {
                    list.push(msg.clone());
                }
            }
        }
    }
}

/// Port of `_error_message_for_log`.
pub fn error_message_for_log(err: Option<&WiwiError>) -> String {
    match err {
        Some(e) if !e.message.is_empty() => {
            scrub_credentials(&e.message).chars().take(2000).collect()
        }
        _ => String::new(),
    }
}

/// Providers whose upstream answers a "streaming" request with one whole JSON
/// object per line rather than framed SSE (`data:` / `event:` framing).
pub const UNFRAMED_STREAM_PROVIDERS: &[&str] = &["opencode"];

/// Port of `_allow_unframed_for`.
pub fn allow_unframed_for(provider_type: &str) -> bool {
    UNFRAMED_STREAM_PROVIDERS.contains(&provider_type)
}

/// Port of `_speaks_messages`.
pub fn speaks_messages(dep: &Deployment) -> bool {
    match dep.provider.provider_type.as_str() {
        "anthropic" => true,
        "opencode" => {
            wiwi_providers::opencode_adapter::route_for_model(&dep.model_id)
                == wiwi_providers::opencode_adapter::Route::Messages
        }
        _ => false,
    }
}

/// Port of `prompt_includes_cached`.
pub fn prompt_includes_cached(dep: &Deployment) -> bool {
    !speaks_messages(dep)
}

/// Port of `_fmt_secs`.
pub fn fmt_secs(seconds: f64) -> String {
    if seconds >= 10.0 {
        format!("{seconds:.0}")
    } else {
        format!("{seconds:.1}")
    }
}

/// Port of `_transport_message`.
pub fn transport_message(e: &reqwest::Error) -> String {
    let detail = e.to_string();
    let detail = detail.trim();
    let kind = if e.is_timeout() {
        "TimeoutError"
    } else if e.is_connect() {
        "ConnectError"
    } else if e.is_body() {
        "ReadError"
    } else {
        "TransportError"
    };
    if detail.is_empty() {
        format!("upstream {kind}")
    } else {
        format!("upstream {kind}: {detail}")
    }
}

/// Port of `pump_cancel_grace`.
pub fn pump_cancel_grace(grace_drain_s: f64) -> f64 {
    grace_drain_s.max(1.0)
}

/// Python's `round(value, places)` (ties to even, exact string rounding).
pub fn py_round(value: f64, places: usize) -> f64 {
    format!("{value:.places$}").parse::<f64>().unwrap_or(value)
}

pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}
