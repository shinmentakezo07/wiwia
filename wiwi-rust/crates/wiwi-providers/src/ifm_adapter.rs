//! Port of `wiwi/providers/ifm_adapter.py` — IFM (api.ifm.ai), an OpenAI Chat
//! Completions endpoint whose chat templates demand a few request-shaping
//! rules (see [`crate::ifm`]).

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_streaming::deltas as dl;

use crate::base::{ProviderAdapter, ProviderKeyRef, WarningChannel};
use crate::ifm::{
    conversation_session_id, normalize_reasoning_effort, shape_messages,
    unsupported_platform_params, IFM_MAX_STOP,
};
use crate::openai_adapter::OpenAIAdapter;

/// Port of `IFMAdapter` (an `OpenAIAdapter` subclass in the Python).
#[derive(Debug, Default)]
pub struct IFMAdapter {
    pub inner: OpenAIAdapter,
    /// Set by `encode_request` and read by `headers`.
    session_id: Option<String>,
}

impl IFMAdapter {
    pub fn new() -> Self {
        Self {
            inner: OpenAIAdapter::new(),
            session_id: None,
        }
    }

    /// Port of `_apply_reasoning_effort` — move the resolved effort into
    /// `chat_template_kwargs`.
    fn apply_reasoning_effort(&mut self, req: &ir::Request, body: &mut Map<String, Value>) {
        body.remove("reasoning_effort");
        let raw = req.gen_params.effective_reasoning_effort();
        if let Some(effort) = normalize_reasoning_effort(raw.as_deref()) {
            if !body
                .get("chat_template_kwargs")
                .map(Value::is_object)
                .unwrap_or(false)
            {
                body.insert("chat_template_kwargs".to_string(), json!({}));
            }
            if let Some(chat) = body
                .get_mut("chat_template_kwargs")
                .and_then(Value::as_object_mut)
            {
                chat.insert("reasoning_effort".to_string(), json!(effort));
            }
            return;
        }
        match raw.as_deref() {
            Some("none") => self.inner.warn(
                "IFM always reasons and has no documented switch to disable \
                 thinking; the 'none' effort was dropped",
            ),
            Some(other) if !other.is_empty() => self.inner.warn(format!(
                "reasoning effort '{other}' is not an IFM level \
                 (low/medium/high) and was dropped"
            )),
            _ => {}
        }
    }
}

impl WarningChannel for IFMAdapter {
    fn translation_warnings(&mut self) -> &mut Vec<String> {
        &mut self.inner.warnings
    }
}

impl ProviderAdapter for IFMAdapter {
    fn provider_type(&self) -> &'static str {
        "ifm"
    }

    fn supports_top_k(&self) -> bool {
        true
    }

    fn headers(&self, key: &ProviderKeyRef) -> HashMap<String, String> {
        let mut h = self.inner.headers(key);
        if let Some(session) = self.session_id.as_ref().filter(|s| !s.is_empty()) {
            // Session affinity: same value -> same worker -> the prefix's KV
            // cache is reused. A latency optimisation only.
            h.insert("X-Session-ID".to_string(), session.clone());
        }
        h
    }

    fn build_url(&self, base_url: &str, model_id: &str, stream: bool) -> String {
        self.inner.build_url(base_url, model_id, stream)
    }

    fn encode_request(
        &mut self,
        req: &ir::Request,
        model_id: &str,
        deployment_params: &Map<String, Value>,
    ) -> Map<String, Value> {
        // Force the "native OpenAI-shaped" encoding path so per-message
        // reasoning_content is emitted.
        let mut params = deployment_params.clone();
        params.insert("provider_type".to_string(), json!("ifm"));
        let mut body = self.inner.encode_request(req, model_id, &params);
        self.apply_reasoning_effort(req, &mut body);
        for key in unsupported_platform_params() {
            if body.contains_key(*key) {
                self.inner
                    .warn(format!("'{key}' is not supported by IFM and was dropped"));
                body.remove(*key);
            }
        }
        if let Some(Value::Array(stop)) = body.get("stop").cloned() {
            if stop.len() > IFM_MAX_STOP {
                let dropped = stop.len() - IFM_MAX_STOP;
                body.insert(
                    "stop".to_string(),
                    Value::Array(stop[..IFM_MAX_STOP].to_vec()),
                );
                self.inner.warn(format!(
                    "IFM accepts at most {IFM_MAX_STOP} stop sequences; \
                     {dropped} were dropped"
                ));
            }
        }
        if let Some(Value::Array(messages)) = body.get_mut("messages") {
            let mut messages = std::mem::take(messages);
            shape_messages(&mut messages, &mut self.inner.warnings);
            self.session_id = Some(conversation_session_id(
                &messages,
                model_id,
                deployment_params.get("session_id").and_then(Value::as_str),
            ));
            body.insert("messages".to_string(), Value::Array(messages));
        }
        body
    }

    fn decode_response(&mut self, status: u16, body: &[u8]) -> ir::AssistantTurn {
        self.inner.decode_response(status, body)
    }

    fn decode_stream_event(&mut self, event: &str, data: &str) -> Vec<dl::IRStreamDelta> {
        self.inner.decode_stream_event(event, data)
    }

    fn reset(&mut self) {
        self.inner.reset();
        self.session_id = None;
    }

    fn take_warnings(&mut self) -> Vec<String> {
        self.inner.take_warnings()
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
            messages: vec![
                ir::Message {
                    role: ir::Role::System,
                    parts: vec![text_part("sys")],
                },
                ir::Message {
                    role: ir::Role::User,
                    parts: vec![text_part("hi")],
                },
                ir::Message {
                    role: ir::Role::Assistant,
                    parts: vec![
                        ir::Part::Thinking(ir::ThinkingPart {
                            text: "why".into(),
                            ..Default::default()
                        }),
                        text_part("yo"),
                    ],
                },
            ],
            ..Default::default()
        }
    }

    fn encode(a: &mut IFMAdapter, r: &ir::Request) -> Map<String, Value> {
        a.encode_request(r, "k2", &Map::new())
    }

    #[test]
    fn assistant_history_replays_reasoning_content() {
        let mut a = IFMAdapter::new();
        let body = encode(&mut a, &req());
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[2]["reasoning_content"], json!("why"));
        // A trace-less assistant turn is padded with "".
        let mut r = req();
        if let Some(m) = r.messages.get_mut(2) {
            m.parts.retain(|p| !matches!(p, ir::Part::Thinking(_)));
        }
        let body = encode(&mut a, &r);
        assert_eq!(body["messages"][2]["reasoning_content"], json!(""));
    }

    #[test]
    fn effort_moves_into_chat_template_kwargs() {
        let mut a = IFMAdapter::new();
        let mut r = req();
        r.gen_params.reasoning_effort = Some("xhigh".into());
        let body = encode(&mut a, &r);
        assert!(!body.contains_key("reasoning_effort"));
        assert_eq!(
            body["chat_template_kwargs"]["reasoning_effort"],
            json!("high")
        );
        // "none" is reported, not invented as a template key.
        r.gen_params.reasoning_effort = Some("none".into());
        let body = encode(&mut a, &r);
        assert!(!body.contains_key("chat_template_kwargs"));
        assert!(a.inner.warnings.iter().any(|w| w.contains("'none'")));
    }

    #[test]
    fn stop_is_capped_and_platform_params_dropped() {
        let mut a = IFMAdapter::new();
        let mut r = req();
        r.gen_params.stop = vec!["a".into(), "b".into(), "c".into(), "d".into(), "e".into()];
        r.extras.insert("logit_bias".to_string(), json!({}));
        let body = encode(&mut a, &r);
        assert_eq!(body["stop"], json!(["a", "b", "c", "d"]));
        assert!(!body.contains_key("logit_bias"));
    }

    #[test]
    fn session_id_reaches_the_headers() {
        let mut a = IFMAdapter::new();
        let body = encode(&mut a, &req());
        assert!(!body.contains_key("session_id"));
        let h = a.headers(&ProviderKeyRef::new("k", "tok"));
        assert!(h["X-Session-ID"].starts_with("conv_"));
        // A client-supplied session wins.
        let mut params = Map::new();
        params.insert("session_id".to_string(), json!("client-x"));
        let _ = a.encode_request(&req(), "k2", &params);
        assert_eq!(
            a.headers(&ProviderKeyRef::new("k", "tok"))["X-Session-ID"],
            "client-x"
        );
    }
}
