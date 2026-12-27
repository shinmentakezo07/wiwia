//! Port of `wiwi/providers/cline_adapter.py` — Cline (api.cline.bot): OpenAI
//! Chat Completions + WorkOS OAuth auth, client fingerprint headers and a
//! streaming-only upstream.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_streaming::deltas as dl;

use crate::base::{ProviderAdapter, ProviderKeyRef, WarningChannel};
use crate::cline_version::{client_version, core_version};
use crate::openai_adapter::OpenAIAdapter;

pub const CLINE_BASE: &str = "https://api.cline.bot/api/v1";
const MAX_HEADER_LEN: usize = 256;

/// Sanitize a header value: strip, cap length, drop CR/LF/NUL. None when
/// nothing usable remains.
fn clean(value: Option<&Value>) -> Option<String> {
    let value = value?;
    let text: String = match value {
        Value::String(s) => s.clone(),
        Value::Null => return None,
        other => other.to_string(),
    };
    let filtered: String = text
        .chars()
        .filter(|c| *c != '\r' && *c != '\n' && *c != '\0')
        .collect();
    let trimmed = filtered.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(MAX_HEADER_LEN).collect())
}

fn clean_str(value: Option<&str>) -> Option<String> {
    clean(value.map(|s| Value::String(s.to_string())).as_ref())
}

/// WorkOS access tokens must be sent as `Bearer workos:<token>`.
fn ensure_workos_prefix(token: &str) -> String {
    let trimmed = token.trim();
    if trimmed.starts_with("workos:") {
        trimmed.to_string()
    } else {
        format!("workos:{trimmed}")
    }
}

/// Unwrap `{"success": ..., "data": <openai-payload>}` when present.
fn unwrap_envelope(data: Value) -> Value {
    if let Some(obj) = data.as_object() {
        if let Some(inner) = obj.get("data").and_then(Value::as_object) {
            if inner.get("choices").map(Value::is_array).unwrap_or(false) {
                return Value::Object(inner.clone());
            }
        }
    }
    data
}

/// True when the client explicitly set a thinking-related variable.
fn client_sent_thinking(req: &ir::Request) -> bool {
    let gp = &req.gen_params;
    gp.reasoning_effort.is_some() || gp.thinking_budget.is_some() || gp.thinking_type.is_some()
}

fn platform_name(os: &str) -> &str {
    match os {
        "macos" => "darwin",
        "windows" => "win32",
        "linux" => "linux",
        other => other,
    }
}

fn current_platform() -> String {
    platform_name(std::env::consts::OS).to_string()
}

/// Port of `ClineAdapter` (an `OpenAIAdapter` subclass in the Python).
#[derive(Debug, Default)]
pub struct ClineAdapter {
    pub inner: OpenAIAdapter,
    /// Per-request identity context (e.g. a client-sent task id).
    context: HashMap<String, String>,
}

impl ClineAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set per-request identity context. Values come from the inbound
    /// request, never fabricated here.
    pub fn set_header_context(&mut self, context: HashMap<String, String>) {
        self.context = context;
    }
}

impl WarningChannel for ClineAdapter {
    fn translation_warnings(&mut self) -> &mut Vec<String> {
        &mut self.inner.warnings
    }
}

impl ProviderAdapter for ClineAdapter {
    fn provider_type(&self) -> &'static str {
        "cline"
    }

    fn force_stream(&self) -> bool {
        true
    }

    fn headers(&self, key: &ProviderKeyRef) -> HashMap<String, String> {
        let cli_version =
            clean_str(Some(&client_version())).unwrap_or_else(|| "unknown".to_string());
        let core = clean_str(Some(&core_version())).unwrap_or_else(|| "unknown".to_string());
        let platform =
            clean_str(Some(&current_platform())).unwrap_or_else(|| "unknown".to_string());
        let mut h = HashMap::new();
        h.insert("HTTP-Referer".to_string(), "https://cline.bot".to_string());
        h.insert("X-Title".to_string(), "Cline".to_string());
        h.insert("User-Agent".to_string(), format!("Cline/{cli_version}"));
        h.insert("X-CLIENT-TYPE".to_string(), "wiwi".to_string());
        h.insert("X-CLIENT-VERSION".to_string(), cli_version.clone());
        h.insert("X-CORE-VERSION".to_string(), core);
        h.insert("X-PLATFORM".to_string(), platform);
        // Cline's own client falls back to the CLI version for this field.
        h.insert("X-PLATFORM-VERSION".to_string(), cli_version);
        h.insert("X-IS-MULTIROOT".to_string(), "false".to_string());
        if let Some(task_id) = clean_str(self.context.get("task_id").map(String::as_str)) {
            h.insert("X-Task-ID".to_string(), task_id);
        }
        h.insert(
            "Authorization".to_string(),
            format!("Bearer {}", ensure_workos_prefix(&key.secret)),
        );
        h
    }

    fn build_url(&self, base_url: &str, _model_id: &str, _stream: bool) -> String {
        let base = if base_url.is_empty() {
            CLINE_BASE
        } else {
            base_url
        };
        format!("{}/chat/completions", base.trim_end_matches('/'))
    }

    fn encode_request(
        &mut self,
        req: &ir::Request,
        model_id: &str,
        deployment_params: &Map<String, Value>,
    ) -> Map<String, Value> {
        let mut body = self.inner.encode_request(req, model_id, deployment_params);
        // Streaming-only upstream: force SSE and never send stream_options.
        body.insert("stream".to_string(), json!(true));
        body.remove("stream_options");
        // Cline defaults to a low reasoning budget; force xhigh unless the
        // client set a thinking variable itself.
        if !client_sent_thinking(req) {
            body.entry("reasoning_effort".to_string())
                .or_insert_with(|| json!("xhigh"));
        }
        body
    }

    fn decode_response(&mut self, status: u16, body: &[u8]) -> ir::AssistantTurn {
        let unwrapped = match serde_json::from_slice::<Value>(body) {
            Ok(data) => {
                let original = data.clone();
                let unwrapped = unwrap_envelope(data);
                if unwrapped == original {
                    body.to_vec()
                } else {
                    serde_json::to_vec(&unwrapped).unwrap_or_else(|_| body.to_vec())
                }
            }
            Err(_) => body.to_vec(),
        };
        self.inner.decode_response(status, &unwrapped)
    }

    fn decode_stream_event(&mut self, event: &str, data: &str) -> Vec<dl::IRStreamDelta> {
        if data != "[DONE]" {
            if let Ok(chunk) = serde_json::from_str::<Value>(data) {
                if let Some(err) = chunk.get("error").and_then(Value::as_object) {
                    let message = err
                        .get("message")
                        .filter(|v| !is_falsy(v))
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .unwrap_or_else(|| "Cline stream error".to_string());
                    return vec![dl::IRStreamDelta::StreamError(dl::StreamError {
                        message,
                        kind: "status".to_string(),
                        status: None,
                        etype: None,
                    })];
                }
            }
        }
        // Rewrite an enveloped payload; an unenveloped one goes through as-is.
        if let Ok(chunk) = serde_json::from_str::<Value>(data) {
            let original = chunk.clone();
            let unwrapped = unwrap_envelope(chunk);
            if unwrapped != original {
                let payload =
                    serde_json::to_string(&unwrapped).unwrap_or_else(|_| data.to_string());
                return self.inner.decode_stream_event(event, &payload);
            }
        }
        self.inner.decode_stream_event(event, data)
    }

    fn reset(&mut self) {
        self.inner.reset();
        self.context.clear();
    }

    fn take_warnings(&mut self) -> Vec<String> {
        self.inner.take_warnings()
    }
}

fn is_falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !*b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_part(s: &str) -> ir::Part {
        ir::Part::Text(ir::TextPart {
            text: s.to_string(),
            cache_control: None,
        })
    }

    fn req() -> ir::Request {
        ir::Request {
            model: "m".into(),
            messages: vec![ir::Message {
                role: ir::Role::User,
                parts: vec![text_part("hi")],
            }],
            ..Default::default()
        }
    }

    #[test]
    fn workos_prefix_is_forced_once() {
        assert_eq!(ensure_workos_prefix("abc"), "workos:abc");
        assert_eq!(ensure_workos_prefix(" workos:abc "), "workos:abc");
    }

    #[test]
    fn headers_carry_the_fingerprint_and_task_id() {
        let mut a = ClineAdapter::new();
        a.set_header_context(
            [("task_id".to_string(), "task-9".to_string())]
                .into_iter()
                .collect(),
        );
        let h = a.headers(&ProviderKeyRef::new("k", "tok"));
        assert_eq!(h["Authorization"], "Bearer workos:tok");
        assert_eq!(h["X-Task-ID"], "task-9");
        assert_eq!(h["X-Title"], "Cline");
        assert!(!h["X-CLIENT-VERSION"].is_empty());
    }

    #[test]
    fn header_values_drop_control_characters() {
        assert_eq!(clean_str(Some("a\r\nb")).as_deref(), Some("ab"));
        assert_eq!(clean_str(Some("   ")), None);
        assert_eq!(clean_str(None), None);
    }

    #[test]
    fn build_url_falls_back_to_the_cline_base() {
        let a = ClineAdapter::new();
        assert_eq!(
            a.build_url("", "m", true),
            format!("{CLINE_BASE}/chat/completions")
        );
        assert_eq!(
            a.build_url("https://x/v1/", "m", false),
            "https://x/v1/chat/completions"
        );
    }

    #[test]
    fn encode_forces_stream_and_xhigh() {
        let mut a = ClineAdapter::new();
        let r = req();
        let body = a.encode_request(&r, "m", &Map::new());
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["reasoning_effort"], json!("xhigh"));
        assert!(!body.contains_key("stream_options"));
        // An explicit thinking knob leaves Cline's default alone: the base
        // adapter's own mapping for the budget is what rides the wire.
        let mut r2 = req();
        r2.gen_params.thinking_budget = Some(2048);
        let body = a.encode_request(&r2, "m", &Map::new());
        assert_ne!(
            body.get("reasoning_effort"),
            Some(&json!("xhigh")),
            "{body:?}"
        );
    }

    #[test]
    fn enveloped_bodies_are_unwrapped() {
        let mut a = ClineAdapter::new();
        let body = br#"{"success":true,"data":{"choices":[{"message":{"content":"ok"},
            "finish_reason":"stop"}]}}"#;
        let turn = a.decode_response(200, body);
        assert_eq!(turn.text, "ok");
    }

    #[test]
    fn enveloped_stream_chunks_are_unwrapped() {
        let mut a = ClineAdapter::new();
        let out = a.decode_stream_event(
            "",
            r#"{"success":true,"data":{"choices":[{"delta":{"content":"hi"}}]}}"#,
        );
        assert!(matches!(&out[0], dl::IRStreamDelta::TextDelta(t) if t.text == "hi"));
    }

    #[test]
    fn x_platform_uses_node_sys_platform_names() {
        assert_eq!(platform_name("macos"), "darwin");
        assert_eq!(platform_name("windows"), "win32");
        assert_eq!(platform_name("linux"), "linux");
        assert_eq!(platform_name("freebsd"), "freebsd");
    }

    #[test]
    fn mid_stream_error_is_terminal() {
        let mut a = ClineAdapter::new();
        let out = a.decode_stream_event("", r#"{"error":{"message":"boom"}}"#);
        assert!(matches!(&out[0], dl::IRStreamDelta::StreamError(e) if e.message == "boom"));
    }
}
