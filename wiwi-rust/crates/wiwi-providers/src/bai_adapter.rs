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
        // The OpenAI wire shape is shared, but B.AI serves Chat Completions
        // only; a realtime URL would be a wrong capability claim.
        let _ = base_url;
        None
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
}
