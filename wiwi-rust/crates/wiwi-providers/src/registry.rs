//! Port of `wiwi/providers/registry.py` — provider type → adapter instance.
//!
//! Adapters accumulate state while decoding a stream, so ownership matters:
//! [`fresh_adapter`] returns a private instance (the request hot path), while
//! [`get_adapter`] returns a shared singleton, reset before handing it out.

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

/// Port of `UNFRAMED_STREAM_PROVIDERS` — providers answering a streaming
/// request with one whole JSON object per line rather than framed SSE.
pub const UNFRAMED_STREAM_PROVIDERS: &[&str] = &["cline", "opencode"];

/// Port of `get_adapter` — an adapter for `provider_type`, reset before
/// handing out. Mirrors Python's `_SINGLETONS.get` before the
/// `_OPENAI_WIRE_TYPES` fallback (so `bai` resolves to `BAIAdapter`).
pub fn get_adapter(provider_type: &str) -> Option<Box<dyn ProviderAdapter>> {
    let mut adapter = fresh_adapter(provider_type)?;
    adapter.reset();
    Some(adapter)
}

/// Port of `fresh_adapter` — a private instance for the request hot path.
pub fn fresh_adapter(provider_type: &str) -> Option<Box<dyn ProviderAdapter>> {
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
        _ if OPENAI_WIRE_TYPES.contains(&provider_type) => Some(Box::new(OpenAIAdapter::new())),
        _ => None,
    }
}

/// True when the provider type resolves to an adapter. Mirrors the import-time
/// coverage assert (`PROVIDER_TYPES` in `config.py` is truth).
pub fn is_known(provider_type: &str) -> bool {
    fresh_adapter(provider_type).is_some()
}

/// Port of `registry.speaks_messages(provider_type, model_id)` — total
/// predicate for whether a provider type serving *model_id* natively speaks
/// the Anthropic Messages dialect. Unknown types answer `false`.
pub fn speaks_messages(provider_type: &str, model_id: &str) -> bool {
    fresh_adapter(provider_type)
        .map(|adapter| adapter.speaks_messages(model_id))
        .unwrap_or(false)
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
        // The OpenAI-wire group resolves to OpenAI except `bai`, which has
        // its own explicit branch in Python's `fresh_adapter` and `_SINGLETONS`.
        for ptype in OPENAI_WIRE_TYPES {
            let adapter = fresh_adapter(ptype).unwrap();
            if *ptype == "bai" {
                assert_eq!(adapter.provider_type(), "bai");
                assert_eq!(get_adapter("bai").unwrap().provider_type(), "bai");
            } else {
                assert_eq!(adapter.provider_type(), "openai");
                assert_eq!(get_adapter(ptype).unwrap().provider_type(), "openai");
            }
        }
    }

    #[test]
    fn speaks_messages_and_unknown_types() {
        assert!(speaks_messages("anthropic", "claude-3-5-sonnet"));
        assert!(fresh_adapter("anthropic")
            .unwrap()
            .speaks_messages("claude-3-5-sonnet"));
        assert!(fresh_adapter("opencode")
            .unwrap()
            .speaks_messages("claude-sonnet-4"));
        assert!(!fresh_adapter("opencode")
            .unwrap()
            .speaks_messages("qwen3.8-max"));
        assert!(!speaks_messages("opencode", "qwen3.8-max"));
        assert!(speaks_messages("opencode", "claude-sonnet-4"));
        assert!(!speaks_messages("openai", "gpt-4o"));
        assert!(!speaks_messages("unknown", "m"));
        assert!(get_adapter("unknown").is_none());
        assert_eq!(UNFRAMED_STREAM_PROVIDERS, &["cline", "opencode"]);
    }

    #[test]
    fn force_stream_is_declared_where_the_upstream_needs_it() {
        assert!(fresh_adapter("cline").unwrap().force_stream());
        assert!(fresh_adapter("opencode").unwrap().force_stream());
        assert!(!fresh_adapter("openai").unwrap().force_stream());
    }
}
