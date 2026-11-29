//! Port of `wiwi/providers/hermes_adapter.py` — Nous Portal (Hermes), an
//! OpenAI Chat Completions-compatible gateway.

use std::collections::HashMap;

use serde_json::Map;

use wiwi_ir as ir;
use wiwi_streaming::deltas as dl;

use crate::base::{ProviderAdapter, ProviderKeyRef, WarningChannel};
use crate::hermes_oauth;
use crate::openai_adapter::OpenAIAdapter;

/// Port of `HermesAdapter` (an `OpenAIAdapter` subclass in the Python).
#[derive(Debug, Default)]
pub struct HermesAdapter {
    pub inner: OpenAIAdapter,
}

impl HermesAdapter {
    pub fn new() -> Self {
        Self::default()
    }
}

impl WarningChannel for HermesAdapter {
    fn translation_warnings(&mut self) -> &mut Vec<String> {
        &mut self.inner.warnings
    }
}

impl ProviderAdapter for HermesAdapter {
    fn provider_type(&self) -> &'static str {
        "hermes"
    }

    fn headers(&self, key: &ProviderKeyRef) -> HashMap<String, String> {
        let mut h = self.inner.headers(key);
        // One pool key = one Nous account; the bearer is that account's
        // access token, whether the secret is a JSON blob or a bare token.
        h.insert(
            "Authorization".to_string(),
            format!("Bearer {}", hermes_oauth::credential_bearer(&key.secret)),
        );
        h
    }

    fn build_url(&self, base_url: &str, model_id: &str, stream: bool) -> String {
        self.inner.build_url(base_url, model_id, stream)
    }

    fn encode_request(
        &mut self,
        req: &ir::Request,
        model_id: &str,
        deployment_params: &Map<String, serde_json::Value>,
    ) -> Map<String, serde_json::Value> {
        self.inner.encode_request(req, model_id, deployment_params)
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

    #[test]
    fn bearer_is_the_account_access_token() {
        let a = HermesAdapter::new();
        let blob = hermes_oauth::encode_credential("at-1", Some("rt"), None, None);
        let h = a.headers(&ProviderKeyRef::new("k", &blob));
        assert_eq!(h["Authorization"], "Bearer at-1");
        let h = a.headers(&ProviderKeyRef::new("k", "hermes:bare"));
        assert_eq!(h["Authorization"], "Bearer bare");
    }

    #[test]
    fn no_realtime_surface() {
        assert!(HermesAdapter::new().realtime_url("https://x").is_none());
    }
}
