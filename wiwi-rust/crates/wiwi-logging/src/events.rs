//! Port of `wiwi/logging_core/events.py` — LogEvent types for the three
//! streams (request / proxy / audit). Never mixed.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Python `time.time()` — float epoch seconds. The log schema stores `ts REAL`
/// (seconds), so the port keeps the float-epoch contract and derives it from
/// chrono's `Utc` clock.
pub fn now_epoch_s() -> f64 {
    chrono::Utc::now().timestamp_micros() as f64 / 1e6
}

/// Port of `LogStream` — the `Literal["request", "proxy", "audit"]`
/// vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogStream {
    Request,
    Proxy,
    Audit,
}

impl LogStream {
    pub fn as_str(&self) -> &'static str {
        match self {
            LogStream::Request => "request",
            LogStream::Proxy => "proxy",
            LogStream::Audit => "audit",
        }
    }

    /// Parse the wire spelling; `None` for anything else (the Python
    /// `Literal` type rejects non-members at decode time).
    pub fn parse(s: &str) -> Option<LogStream> {
        match s {
            "request" => Some(LogStream::Request),
            "proxy" => Some(LogStream::Proxy),
            "audit" => Some(LogStream::Audit),
            _ => None,
        }
    }
}

/// Port of `ProxyLevel` — the proxy stream's `Literal` vocabulary.
/// `Warn` maps to tracing's `warn!` (structlog's `warning`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyLevel {
    Debug,
    #[default]
    Info,
    Warn,
    Error,
}

impl ProxyLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProxyLevel::Debug => "debug",
            ProxyLevel::Info => "info",
            ProxyLevel::Warn => "warn",
            ProxyLevel::Error => "error",
        }
    }

    /// Port of `log_proxy`'s structlog level mapping
    /// (`level if level != "warn" else "warning"`).
    pub fn tracing_level(&self) -> tracing::Level {
        match self {
            ProxyLevel::Debug => tracing::Level::DEBUG,
            ProxyLevel::Info => tracing::Level::INFO,
            ProxyLevel::Warn => tracing::Level::WARN,
            ProxyLevel::Error => tracing::Level::ERROR,
        }
    }
}

fn default_status() -> i64 {
    200
}

/// Port of `LogEvent`. Field order matches the Python dataclass declaration
/// order, so the serialized form (the SSE `data:` payload via `public_dict`)
/// preserves the Python key order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEvent {
    pub stream: LogStream,
    pub ts: f64,
    #[serde(default)]
    pub request_id: String,
    #[serde(default)]
    pub surface: String,
    #[serde(default)]
    pub key_alias: String,
    #[serde(default)]
    pub key_id: String,
    #[serde(default)]
    pub model_group: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub provider_key_label: String,
    #[serde(default = "default_status")]
    pub status: i64,
    #[serde(default)]
    pub error_code: String,
    /// The exact upstream error message this gateway returned to the caller.
    /// `error_code` is only the coarse `etype` (rate_limit_error, api_error…);
    /// the message the caller actually saw was discarded, so the request log
    /// could never reproduce it (populated credential-scrubbed; "" on success).
    #[serde(default)]
    pub error_message: String,
    #[serde(default)]
    pub tok_in: i64,
    #[serde(default)]
    pub tok_cached: i64,
    #[serde(default)]
    pub tok_cache_creation: i64,
    #[serde(default)]
    pub tok_reasoning: i64,
    #[serde(default)]
    pub tok_out: i64,
    /// True when the token counts were estimated locally (upstream omitted
    /// usage) rather than reported by the provider. Without this the logs,
    /// stats, metrics and DB all present estimates as fact (AUDIT #131).
    #[serde(default)]
    pub usage_estimated: bool,
    #[serde(default)]
    pub tps: f64,
    #[serde(default)]
    pub ttft_ms: f64,
    #[serde(default)]
    pub latency_ms: f64,
    #[serde(default)]
    pub cost: f64,
    #[serde(default)]
    pub was_stream: bool,
    #[serde(default)]
    pub cache_hit: bool,
    #[serde(default)]
    pub cache_savings: f64,
    #[serde(default)]
    pub response_cache_hit: bool,
    /// Advisory request-translation warnings: constructs the caller asked for
    /// that this provider cannot honour (e.g. Gemini's missing
    /// disable_parallel_tool_use / strict). Logged so an operator — and, via
    /// the response path, the caller — can see a constraint was dropped rather
    /// than silently ignored.
    #[serde(default)]
    pub translation_warnings: Vec<String>,
    #[serde(default)]
    pub attempts: Vec<Map<String, Value>>,
    /// Prompt/response content (only when store_prompts_in_spend_logs is
    /// enabled). `dict | list | None` / `dict | list | str | None` →
    /// `Option<Value>`.
    #[serde(default)]
    pub request_body: Option<Value>,
    #[serde(default)]
    pub response_body: Option<Value>,
    /// Proxy-log fields.
    #[serde(default)]
    pub level: ProxyLevel,
    #[serde(default)]
    pub message: String,
    /// Audit fields.
    #[serde(default)]
    pub actor: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub diff: Map<String, Value>,
}

impl Default for LogEvent {
    /// Python's dataclass defaults (`status=200`, `level="info"`); the derive
    /// would give 0 / Debug.
    fn default() -> Self {
        LogEvent {
            stream: LogStream::Request,
            ts: 0.0,
            status: 200,
            level: ProxyLevel::Info,
            request_id: String::new(),
            surface: String::new(),
            key_alias: String::new(),
            key_id: String::new(),
            model_group: String::new(),
            provider: String::new(),
            provider_key_label: String::new(),
            error_code: String::new(),
            error_message: String::new(),
            tok_in: 0,
            tok_cached: 0,
            tok_cache_creation: 0,
            tok_reasoning: 0,
            tok_out: 0,
            usage_estimated: false,
            tps: 0.0,
            ttft_ms: 0.0,
            latency_ms: 0.0,
            cost: 0.0,
            was_stream: false,
            cache_hit: false,
            cache_savings: 0.0,
            response_cache_hit: false,
            translation_warnings: Vec::new(),
            attempts: Vec::new(),
            request_body: None,
            response_body: None,
            message: String::new(),
            actor: String::new(),
            action: String::new(),
            target: String::new(),
            diff: Map::new(),
        }
    }
}

impl LogEvent {
    /// Python's only required fields (`stream`, `ts`); every other field at
    /// its dataclass default.
    pub fn new(stream: LogStream, ts: f64) -> Self {
        LogEvent {
            stream,
            ts,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_dataclass() {
        let e = LogEvent::new(LogStream::Proxy, 123.5);
        assert_eq!(e.stream, LogStream::Proxy);
        assert_eq!(e.ts, 123.5);
        assert_eq!(e.status, 200);
        assert_eq!(e.level, ProxyLevel::Info);
        assert_eq!(e.error_code, "");
        assert!(e.attempts.is_empty());
        assert!(e.request_body.is_none());
        assert!(e.diff.is_empty());
    }

    #[test]
    fn serialization_shape_matches_asdict() {
        // public_dict / the SSE data payload serialize every field in
        // declaration order; the Python stream name is the lowercase literal.
        let mut e = LogEvent::new(LogStream::Request, 1.0);
        e.request_id = "r1".into();
        e.diff.insert("k".into(), serde_json::json!(1));
        let v = serde_json::to_value(&e).unwrap();
        let m = v.as_object().unwrap();
        // Declaration order: stream, ts, request_id, ... — spot-check the
        // first three and the total field count (the Python dataclass has 36).
        let keys: Vec<&String> = m.keys().collect();
        assert_eq!(keys[0], "stream");
        assert_eq!(keys[1], "ts");
        assert_eq!(keys[2], "request_id");
        assert_eq!(keys.last().unwrap().as_str(), "diff");
        assert_eq!(keys.len(), 36);
        assert_eq!(m["stream"], "request");
        assert_eq!(m["status"], 200);
        assert_eq!(m["level"], "info");
    }

    #[test]
    fn deserializes_partial_json_with_defaults() {
        let e: LogEvent =
            serde_json::from_str(r#"{"stream": "audit", "ts": 9.5, "actor": "a"}"#).unwrap();
        assert_eq!(e.stream, LogStream::Audit);
        assert_eq!(e.actor, "a");
        assert_eq!(e.status, 200); // dataclass default survives a missing key
        assert_eq!(e.level, ProxyLevel::Info);
    }

    #[test]
    fn stream_level_roundtrip() {
        for s in ["request", "proxy", "audit"] {
            assert_eq!(LogStream::parse(s).unwrap().as_str(), s);
        }
        assert!(LogStream::parse("junk").is_none());
        for l in ["debug", "info", "warn", "error"] {
            let v: ProxyLevel = serde_json::from_value(serde_json::json!(l)).unwrap();
            assert_eq!(v.as_str(), l);
        }
    }
}
