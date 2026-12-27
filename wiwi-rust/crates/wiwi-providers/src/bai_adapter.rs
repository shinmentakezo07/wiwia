//! Port of `wiwi/providers/bai_adapter.py` — B.AI (api.b.ai), an OpenAI Chat
//! Completions gateway with DeepSeek thinking-mode handling.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_streaming::deltas as dl;

use crate::base::{ProviderAdapter, ProviderKeyRef, WarningChannel};
use crate::deepseek::{
    apply_deepseek_reasoning_roundtrip, deepseek_roundtrip_required, is_deepseek_model,
};
use crate::openai_adapter::OpenAIAdapter;

/// Port of `BAIAdapter` (an `OpenAIAdapter` subclass in the Python).
#[derive(Debug, Default)]
pub struct BAIAdapter {
    pub inner: OpenAIAdapter,
}

impl BAIAdapter {
    pub fn new() -> Self {
        Self::default()
    }
}

impl WarningChannel for BAIAdapter {
    fn translation_warnings(&mut self) -> &mut Vec<String> {
        &mut self.inner.warnings
    }
}

impl ProviderAdapter for BAIAdapter {
    fn provider_type(&self) -> &'static str {
        "bai"
    }

    fn headers(&self, key: &ProviderKeyRef) -> HashMap<String, String> {
        self.inner.headers(key)
    }

    fn build_url(&self, base_url: &str, model_id: &str, stream: bool) -> String {
        self.inner.build_url(base_url, model_id, stream)
    }

    fn realtime_url(&self, base_url: &str) -> Option<String> {
        // bai_adapter.py does not override realtime_url: it inherits
        // OpenAIAdapter's derivation (docs/PROVIDERS.md § Realtime lists
        // `bai` among the four OpenAI-shaped providers with Realtime).
        self.inner.realtime_url(base_url)
    }

    fn encode_request(
        &mut self,
        req: &ir::Request,
        model_id: &str,
        deployment_params: &Map<String, Value>,
    ) -> Map<String, Value> {
        let deepseek = is_deepseek_model(model_id);
        let effort = req.gen_params.effective_reasoning_effort();
        // History reasoning is wanted exactly when DeepSeek's round-trip rule
        // requires it; everything else takes the strict compatible-gateway
        // path (history reasoning stripped).
        let deepseek_roundtrip = deepseek_roundtrip_required(req, model_id);
        let mut params = deployment_params.clone();
        params.insert(
            "provider_type".to_string(),
            json!(if deepseek_roundtrip {
                "openai"
            } else {
                "openai-compatible"
            }),
        );
        let mut body = self.inner.encode_request(req, model_id, &params);
        // "none" is not a valid reasoning_effort value on an
        // OpenAI-compatible surface: express it as B.AI's thinking toggle.
        if effort.as_deref() == Some("none") {
            body.remove("reasoning_effort");
            body.insert("thinking".to_string(), json!({"type": "disabled"}));
            return body;
        }
        if !deepseek {
            if let Some(effort) = effort.as_ref().filter(|e| !e.is_empty()) {
                body.insert("reasoning_effort".to_string(), json!(effort));
            }
            return body;
        }
        if let Some(effort) = effort.as_ref().filter(|e| !e.is_empty()) {
            body.insert("reasoning_effort".to_string(), json!(effort));
        }
        // The thinking-mode tool round-trip: every history assistant message
        // must carry reasoning_content once tools are present.
        apply_deepseek_reasoning_roundtrip(&mut body, req, model_id, !req.tools.is_empty());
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
    }

    fn take_warnings(&mut self) -> Vec<String> {
        self.inner.take_warnings()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> ir::Request {
        ir::Request {
            model: "m".into(),
            messages: vec![
                ir::Message {
                    role: ir::Role::User,
                    parts: vec![ir::Part::Text(ir::TextPart {
                        text: "hi".into(),
                        cache_control: None,
                    })],
                },
                ir::Message {
                    role: ir::Role::Assistant,
                    parts: vec![ir::Part::Text(ir::TextPart {
                        text: "yo".into(),
                        cache_control: None,
                    })],
                },
            ],
            ..Default::default()
        }
    }

    fn encode(a: &mut BAIAdapter, r: &ir::Request, model: &str) -> Map<String, Value> {
        a.encode_request(r, model, &Map::new())
    }

    #[test]
    fn none_effort_becomes_the_thinking_toggle() {
        let mut a = BAIAdapter::new();
        let mut r = req();
        r.gen_params.reasoning_effort = Some("none".into());
        let body = encode(&mut a, &r, "gpt-x");
        assert!(!body.contains_key("reasoning_effort"));
        assert_eq!(body["thinking"], json!({"type": "disabled"}));
    }

    #[test]
    fn plain_model_forwards_effort() {
        let mut a = BAIAdapter::new();
        let mut r = req();
        r.gen_params.reasoning_effort = Some("high".into());
        let body = encode(&mut a, &r, "gpt-x");
        assert_eq!(body["reasoning_effort"], json!("high"));
        // History reasoning is stripped for a plain model.
        assert!(body["messages"][1].get("reasoning_content").is_none());
    }

    #[test]
    fn deepseek_with_tools_replays_reasoning() {
        let mut a = BAIAdapter::new();
        let mut r = req();
        r.tools = vec![ir::Tool {
            name: "f".into(),
            ..Default::default()
        }];
        r.gen_params.reasoning_effort = Some("high".into());
        let body = encode(&mut a, &r, "deepseek-v4-pro");
        assert_eq!(body["reasoning_effort"], json!("high"));
        assert_eq!(body["messages"][1]["reasoning_content"], json!(""));
        // Without tools the strict path strips it.
        r.tools.clear();
        let body = encode(&mut a, &r, "deepseek-v4-pro");
        assert!(body["messages"][1].get("reasoning_content").is_none());
    }

    #[test]
    fn realtime_url_is_inherited_from_openai() {
        let a = BAIAdapter::new();
        assert_eq!(
            a.realtime_url("https://api.b.ai/v1"),
            Some("wss://api.b.ai/v1/realtime".to_string())
        );
        assert_eq!(
            a.realtime_url("https://api.b.ai/v1/"),
            Some("wss://api.b.ai/v1/realtime".to_string())
        );
        assert_eq!(
            a.realtime_url("http://localhost:8000/v1"),
            Some("ws://localhost:8000/v1/realtime".to_string())
        );
    }

    #[test]
    fn url_headers_and_model_id_follow_openai_wire() {
        let a = BAIAdapter::new();
        assert_eq!(
            a.build_url("https://api.b.ai/v1/", "vendor/model-x", true),
            "https://api.b.ai/v1/chat/completions"
        );
        assert_eq!(
            a.build_url("https://api.b.ai/v1", "vendor/model-x", false),
            "https://api.b.ai/v1/chat/completions"
        );
        let h = a.headers(&ProviderKeyRef::new("main", "sk-bai-test"));
        assert_eq!(
            h.get("Authorization").map(String::as_str),
            Some("Bearer sk-bai-test")
        );

        // model_id is passed through verbatim (no provider/ prefix stripping).
        let mut a = a;
        let body = encode(&mut a, &req(), "vendor/model-x");
        assert_eq!(body["model"], json!("vendor/model-x"));
        assert_eq!(body["stream"], json!(false));
    }

    #[test]
    fn effort_sources_and_plain_model_levels_match_python() {
        let mut a = BAIAdapter::new();
        // B.AI forwards the resolved effort verbatim on plain models.
        for level in ["low", "medium", "high", "xhigh", "max", "minimal"] {
            let mut r = req();
            r.gen_params.reasoning_effort = Some(level.to_string());
            let body = encode(&mut a, &r, "gpt-x");
            assert_eq!(body["reasoning_effort"], json!(level));
            assert!(body.get("thinking").is_none());
        }
        // thinking_budget reconciles through effective_reasoning_effort.
        let mut r = req();
        r.gen_params.thinking_budget = Some(32_000);
        let body = encode(&mut a, &r, "gpt-x");
        assert_eq!(body["reasoning_effort"], json!("high"));
        r.gen_params.thinking_budget = Some(8_000);
        let body = encode(&mut a, &r, "deepseek-v4-pro");
        assert_eq!(body["reasoning_effort"], json!("medium"));

        // No effort knob -> neither reasoning_effort nor thinking toggle.
        let body = encode(&mut a, &req(), "deepseek-v4-pro");
        assert!(!body.contains_key("reasoning_effort"));
        assert!(!body.contains_key("thinking"));

        // Anthropic thinking.type=disabled reconciles to "none" as well.
        let mut r = req();
        r.gen_params.thinking_type = Some("disabled".into());
        r.tools = vec![ir::Tool {
            name: "f".into(),
            ..Default::default()
        }];
        if let Some(m) = r.messages.get_mut(1) {
            m.parts.insert(
                0,
                ir::Part::Thinking(ir::ThinkingPart {
                    text: "old CoT".into(),
                    ..Default::default()
                }),
            );
        }
        let body = encode(&mut a, &r, "deepseek-v4-pro");
        assert_eq!(body["thinking"], json!({"type": "disabled"}));
        assert!(!body.contains_key("reasoning_effort"));
        assert!(body["messages"][1].get("reasoning_content").is_none());
    }

    #[test]
    fn deepseek_roundtrip_keeps_traces_and_stringifies_tool_args() {
        let mut a = BAIAdapter::new();
        let mut r = req();
        r.messages.push(ir::Message {
            role: ir::Role::Assistant,
            parts: vec![
                ir::Part::Thinking(ir::ThinkingPart {
                    text: "let me check".into(),
                    ..Default::default()
                }),
                ir::Part::ToolUse(ir::ToolUsePart {
                    id: "call_1".into(),
                    name: "weather".into(),
                    args: {
                        let mut m = Map::new();
                        m.insert("city".into(), json!("Sz"));
                        m
                    },
                    ..Default::default()
                }),
            ],
        });
        r.tools = vec![ir::Tool {
            name: "weather".into(),
            ..Default::default()
        }];
        // Case-insensitive, vendor-prefixed DeepSeek id still matches.
        let body = encode(&mut a, &r, "deepseek-ai/DeepSeek-V3.2");
        assert_eq!(body["messages"][1]["reasoning_content"], json!(""));
        assert_eq!(
            body["messages"][2]["reasoning_content"],
            json!("let me check")
        );
        assert_eq!(
            body["messages"][2]["tool_calls"][0]["function"]["arguments"],
            json!("{\"city\":\"Sz\"}")
        );
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn response_and_stream_decode_capture_reasoning_and_usage() {
        let mut a = BAIAdapter::new();
        let body = br#"{
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "reasoning_content": "thinking about it",
                    "tool_calls": [{
                        "id": "call_01", "type": "function",
                        "function": {"name": "get_weather", "arguments": "{\"city\":\"Shenzhen\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 10, "completion_tokens": 5,
                "completion_tokens_details": {"reasoning_tokens": 3}
            }
        }"#;
        let turn = a.decode_response(200, body);
        assert_eq!(turn.thinking.len(), 1);
        assert_eq!(turn.thinking[0].text, "thinking about it");
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].name, "get_weather");
        assert_eq!(
            turn.tool_calls[0].args.get("city").and_then(Value::as_str),
            Some("Shenzhen")
        );
        assert_eq!(turn.usage.reasoning_tokens, 3);
        assert_eq!(turn.usage.prompt_tokens, 10);

        let deltas = a.decode_stream_event(
            "",
            r#"{"choices":[{"delta":{"content":"Hi","reasoning_content":"hmm"}}]}"#,
        );
        assert!(deltas
            .iter()
            .any(|d| matches!(d, dl::IRStreamDelta::TextDelta(t) if t.text == "Hi")));
        assert!(deltas
            .iter()
            .any(|d| matches!(d, dl::IRStreamDelta::ThinkingDelta(t) if t.text == "hmm")));
        // The `reasoning` mirror field is decoded when reasoning_content is absent.
        let mirror = a.decode_stream_event("", r#"{"choices":[{"delta":{"reasoning":"again"}}]}"#);
        assert!(mirror
            .iter()
            .any(|d| matches!(d, dl::IRStreamDelta::ThinkingDelta(t) if t.text == "again")));
    }
}
