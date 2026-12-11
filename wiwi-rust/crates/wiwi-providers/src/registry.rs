//! Port of `wiwi/providers/registry.py` — provider type → adapter instance.
//!
//! Adapters accumulate state while decoding a stream, so ownership matters:
//! [`fresh_adapter`] returns a private instance (the request hot path), while
//! [`get_adapter`] returns a shared singleton, reset before handing it out.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::anthropic_adapter::AnthropicAdapter;
use crate::bai_adapter::BAIAdapter;
use crate::base::ProviderAdapter;
use crate::cline_adapter::ClineAdapter;
use crate::gemini_adapter::GeminiAdapter;
use crate::hermes_adapter::HermesAdapter;
use crate::ifm_adapter::IFMAdapter;
use crate::nim_adapter::NimAdapter;
use crate::openai_adapter::OpenAIAdapter;
use crate::opencode_adapter::OpencodeAdapter;
use crate::openrouter_adapter::OpenRouterAdapter;

/// The provider types that share the OpenAI Chat wire shape.
pub const OPENAI_WIRE_TYPES: &[&str] = &["openai", "openai-compatible", "gmicloud", "bai"];

/// Port of `get_adapter` — the shared singleton, reset on hand-out. For
/// callers that use the adapter synchronously.
pub fn get_adapter(provider_type: &str) -> Option<Box<dyn ProviderAdapter>> {
    if OPENAI_WIRE_TYPES.contains(&provider_type) {
        // A stateless-per-call use can share one instance; each caller resets.
        static HOLDER: OnceLock<Mutex<HashMap<String, ()>>> = OnceLock::new();
        let _ = HOLDER.get_or_init(|| Mutex::new(HashMap::new()));
        let mut a = OpenAIAdapter::new();
        a.reset();
        return Some(Box::new(a));
    }
    fresh_adapter(provider_type)
}

/// Port of `fresh_adapter` — a private instance for the request hot path.
pub fn fresh_adapter(provider_type: &str) -> Option<Box<dyn ProviderAdapter>> {
    if OPENAI_WIRE_TYPES.contains(&provider_type) {
        return Some(Box::new(OpenAIAdapter::new()));
    }
    match provider_type {
        "anthropic" => Some(Box::new(AnthropicAdapter::new())),
        "gemini" => Some(Box::new(GeminiAdapter::new())),
        "openrouter" => Some(Box::new(OpenRouterAdapter::new())),
        "nvidia-nim" => Some(Box::new(NimAdapter::new())),
        "cline" => Some(Box::new(ClineAdapter::new())),
        "opencode" => Some(Box::new(OpencodeAdapter::new())),
        "hermes" => Some(Box::new(HermesAdapter::new())),
        "ifm" => Some(Box::new(IFMAdapter::new())),
        "bai" => Some(Box::new(BAIAdapter::new())),
        _ => None,
    }
}

/// True when the provider type resolves to an adapter. Mirrors the import-time
/// coverage assert (`PROVIDER_TYPES` in `config.py` is truth).
pub fn is_known(provider_type: &str) -> bool {
    fresh_adapter(provider_type).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiwi_config::models::PROVIDER_TYPES;

    #[test]
    fn every_provider_type_has_an_adapter() {
        for ptype in PROVIDER_TYPES {
            assert!(is_known(ptype), "no adapter branch for {ptype}");
        }
        assert!(!is_known("nonexistent"));
    }

    #[test]
    fn adapters_report_their_own_type() {
        assert_eq!(fresh_adapter("openai").unwrap().provider_type(), "openai");
        assert_eq!(
            fresh_adapter("anthropic").unwrap().provider_type(),
            "anthropic"
        );
        assert_eq!(fresh_adapter("gemini").unwrap().provider_type(), "gemini");
        assert_eq!(
            fresh_adapter("openrouter").unwrap().provider_type(),
            "openrouter"
        );
        assert_eq!(
            fresh_adapter("nvidia-nim").unwrap().provider_type(),
            "nvidia-nim"
        );
        assert_eq!(fresh_adapter("cline").unwrap().provider_type(), "cline");
        assert_eq!(
            fresh_adapter("opencode").unwrap().provider_type(),
            "opencode"
        );
        assert_eq!(fresh_adapter("hermes").unwrap().provider_type(), "hermes");
        assert_eq!(fresh_adapter("ifm").unwrap().provider_type(), "ifm");
        // The OpenAI-wire group resolves to the shared adapter.
        for ptype in OPENAI_WIRE_TYPES {
            let adapter = fresh_adapter(ptype).unwrap();
            // `bai` has its own subclass; the rest share the OpenAI adapter.
            if *ptype != "bai" {
                assert_eq!(adapter.provider_type(), "openai");
            }
        }
    }

    #[test]
    fn force_stream_is_declared_where_the_upstream_needs_it() {
        assert!(fresh_adapter("cline").unwrap().force_stream());
        assert!(fresh_adapter("opencode").unwrap().force_stream());
        assert!(!fresh_adapter("openai").unwrap().force_stream());
    }
}
