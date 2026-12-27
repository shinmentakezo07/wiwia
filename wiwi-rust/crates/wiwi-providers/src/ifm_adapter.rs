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
#[derive(Debug)]
pub struct IFMAdapter {
    pub inner: OpenAIAdapter,
    /// Set by `encode_request` and read by `headers`.
    session_id: Option<String>,
}

impl Default for IFMAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl IFMAdapter {
    pub fn new() -> Self {
        // Python's `supports_top_k = True` class flag: inner.encode_request
        // consults the inner OpenAIAdapter's field, so it must be set there
        // too (not only on the trait method).
        let mut inner = OpenAIAdapter::new();
        inner.supports_top_k = true;
        Self {
            inner,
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

    fn realtime_url(&self, base_url: &str) -> Option<String> {
        // IFM exposes no Realtime-style WebSocket surface (ifm_adapter.py).
        let _ = base_url;
        None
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

    #[test]
    fn top_k_is_forwarded_without_warning() {
        for mut a in [IFMAdapter::new(), IFMAdapter::default()] {
            assert!(a.supports_top_k());
            let mut r = req();
            r.gen_params.top_k = Some(20);
            let body = encode(&mut a, &r);
            assert_eq!(body["top_k"], json!(20));
            assert!(!a.take_warnings().iter().any(|w| w.contains("top_k")));
            // Reset clears stream/warning state but must not drop top_k support.
            a.reset();
            let body = encode(&mut a, &r);
            assert_eq!(body["top_k"], json!(20));
        }
    }

    #[test]
    fn url_realtime_and_model_id_match_python() {
        let a = IFMAdapter::new();
        assert_eq!(
            a.build_url("https://api.ifm.ai/v1/", "IFM/K2-Horizon-375B-A23B", true),
            "https://api.ifm.ai/v1/chat/completions"
        );
        assert_eq!(a.realtime_url("https://api.ifm.ai/v1"), None);
        let h = a.headers(&ProviderKeyRef::new("main", "sk-ifm-test"));
        assert_eq!(
            h.get("Authorization").map(String::as_str),
            Some("Bearer sk-ifm-test")
        );
        assert!(!h.contains_key("X-Session-ID"));

        // Model id (including the `IFM/` prefix) is forwarded verbatim.
        let mut a = a;
        let body = a.encode_request(&req(), "IFM/K2-Horizon-375B-A23B", &Map::new());
        assert_eq!(body["model"], json!("IFM/K2-Horizon-375B-A23B"));
    }

    #[test]
    fn effort_aliases_budget_and_template_kwargs_match_python() {
        let mut a = IFMAdapter::new();
        for (raw, expected) in [
            ("low", "low"),
            ("minimal", "low"),
            ("medium", "medium"),
            ("high", "high"),
            ("xhigh", "high"),
            ("max", "high"),
            (" MAX ", "high"),
        ] {
            let mut r = req();
            r.gen_params.reasoning_effort = Some(raw.to_string());
            let body = encode(&mut a, &r);
            assert!(!body.contains_key("reasoning_effort"));
            assert_eq!(
                body["chat_template_kwargs"]["reasoning_effort"],
                json!(expected)
            );
        }

        // Anthropic thinking_budget -> medium -> IFM medium.
        let mut r = req();
        r.gen_params.thinking_budget = Some(8_000);
        let body = encode(&mut a, &r);
        assert_eq!(
            body["chat_template_kwargs"]["reasoning_effort"],
            json!("medium")
        );

        // Deployment template kwargs survive; caller's effort overrides the
        // deployment's default level.
        let mut params = Map::new();
        params.insert(
            "extra_body".to_string(),
            json!({"chat_template_kwargs": {"other_knob": 1, "reasoning_effort": "low"}}),
        );
        let mut r = req();
        r.gen_params.reasoning_effort = Some("high".into());
        let body = a.encode_request(&r, "k2", &params);
        assert_eq!(
            body["chat_template_kwargs"],
            json!({"other_knob": 1, "reasoning_effort": "high"})
        );

        // Unknown level is dropped with a specific warning and leaves any
        // deployment template kwargs alone.
        let mut r = req();
        r.gen_params.reasoning_effort = Some("turbo".into());
        a.take_warnings();
        let body = a.encode_request(&r, "k2", &Map::new());
        assert!(!body.contains_key("reasoning_effort"));
        assert!(body.get("chat_template_kwargs").is_none());
        assert!(a
            .take_warnings()
            .iter()
            .any(|w| w.contains("'turbo' is not an IFM level")));
    }

    #[test]
    fn tool_calls_images_and_unsupported_params_are_shaped() {
        let mut a = IFMAdapter::new();
        let mut r = ir::Request {
            model: "m".into(),
            messages: vec![
                ir::Message {
                    role: ir::Role::User,
                    parts: vec![
                        text_part("look it up "),
                        ir::Part::Image(ir::ImagePart {
                            url: Some("https://example.com/x.png".into()),
                            ..Default::default()
                        }),
                    ],
                },
                ir::Message {
                    role: ir::Role::Assistant,
                    parts: vec![ir::Part::ToolUse(ir::ToolUsePart {
                        id: "call_1".into(),
                        name: "lookup".into(),
                        args: [("id".to_string(), json!("A-1"))].into_iter().collect(),
                        ..Default::default()
                    })],
                },
                ir::Message {
                    role: ir::Role::Tool,
                    parts: vec![ir::Part::ToolResult(ir::ToolResultPart {
                        tool_use_id: "call_1".into(),
                        content: "shipped".into(),
                        ..Default::default()
                    })],
                },
            ],
            ..Default::default()
        };
        r.extras.insert("store".to_string(), json!(true));
        r.extras.insert("metadata".to_string(), json!({"k": "v"}));
        // logprobs is documented as accepted on IFM and must survive.
        r.extras.insert("logprobs".to_string(), json!(true));

        let body = encode(&mut a, &r);
        assert_eq!(body["messages"][0]["content"], json!("look it up "));
        let assistant = &body["messages"][1];
        assert_eq!(assistant["content"], json!(""));
        assert_eq!(assistant["reasoning_content"], json!(""));
        assert_eq!(
            assistant["tool_calls"][0]["function"]["arguments"],
            json!("{\"id\":\"A-1\"}")
        );
        assert_eq!(body["messages"][2]["role"], json!("tool"));
        assert_eq!(body["messages"][2]["content"], json!("shipped"));
        assert!(!body.contains_key("store"));
        assert!(!body.contains_key("metadata"));
        assert_eq!(body["logprobs"], json!(true));
        let warnings = a.take_warnings().join("\n");
        assert!(warnings.contains("text content only") && warnings.contains("image_url"));
        assert!(warnings.contains("'store' is not supported by IFM"));
        assert!(warnings.contains("'metadata' is not supported by IFM"));
    }

    #[test]
    fn session_id_prefix_stability_omission_truncation_and_reset() {
        let key = ProviderKeyRef::new("main", "tok");
        let mut a = IFMAdapter::new();
        assert!(!a.headers(&key).contains_key("X-Session-ID"));

        let mut base = req();
        base.messages = vec![
            ir::Message {
                role: ir::Role::System,
                parts: vec![text_part("be terse")],
            },
            ir::Message {
                role: ir::Role::User,
                parts: vec![text_part("first question")],
            },
            ir::Message {
                role: ir::Role::Assistant,
                parts: vec![text_part("first answer")],
            },
        ];
        let _ = encode(&mut a, &base);
        let h1 = a.headers(&key)["X-Session-ID"].clone();
        assert!(h1.starts_with("conv_"));
        assert_eq!(h1.len(), 5 + 24);
        assert!(!h1.contains("first question"));

        // Appending later turns does not change the shared prefix digest.
        let mut grown = base.clone();
        grown.messages.push(ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("second question")],
        });
        grown.messages.push(ir::Message {
            role: ir::Role::Assistant,
            parts: vec![text_part("second answer")],
        });
        let _ = encode(&mut a, &grown);
        assert_eq!(a.headers(&key)["X-Session-ID"], h1);

        // A different model or a different first user turn changes the digest.
        let _ = a.encode_request(&grown, "other-model", &Map::new());
        assert_ne!(a.headers(&key)["X-Session-ID"], h1);
        let mut other_prompt = grown.clone();
        other_prompt.messages[1].parts = vec![text_part("different")];
        let _ = encode(&mut a, &other_prompt);
        assert_ne!(a.headers(&key)["X-Session-ID"], h1);

        // Provided session is trimmed and capped at 128 chars; blank falls back.
        let mut params = Map::new();
        params.insert(
            "session_id".to_string(),
            json!(format!("  {}  ", "x".repeat(130))),
        );
        let _ = a.encode_request(&grown, "k2", &params);
        let sid = a.headers(&key)["X-Session-ID"].clone();
        assert_eq!(sid, "x".repeat(128));

        params.insert("session_id".to_string(), json!("   "));
        let _ = a.encode_request(&grown, "k2", &params);
        assert!(a.headers(&key)["X-Session-ID"].starts_with("conv_"));

        a.reset();
        assert!(!a.headers(&key).contains_key("X-Session-ID"));
    }

    #[test]
    fn decode_response_and_stream_capture_reasoning_and_usage() {
        let mut a = IFMAdapter::new();
        let body = br#"{
            "id": "chatcmpl-1",
            "choices": [{
                "message": {"role": "assistant", "content": "hello", "reasoning_content": "the user greeted me", "reasoning": "mirror"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 11, "completion_tokens": 214,
                "completion_tokens_details": {"reasoning_tokens": 184}
            }
        }"#;
        let turn = a.decode_response(200, body);
        assert_eq!(turn.text, "hello");
        assert_eq!(turn.thinking.len(), 1);
        assert_eq!(turn.thinking[0].text, "the user greeted me");
        assert_eq!(turn.usage.reasoning_tokens, 184);

        let events = a.decode_stream_event(
            "",
            r#"{"choices":[{"delta":{"reasoning_content":"think "}}]}"#,
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, dl::IRStreamDelta::ThinkingDelta(t) if t.text == "think ")));
        let events = a.decode_stream_event("", r#"{"choices":[{"delta":{"reasoning":"again"}}]}"#);
        assert!(events
            .iter()
            .any(|e| matches!(e, dl::IRStreamDelta::ThinkingDelta(t) if t.text == "again")));
    }
}
