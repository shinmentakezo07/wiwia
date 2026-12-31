//! Static provider catalog: the built-in provider types the admin UI can
//! select by name, and the base-URL lookup derived from that single source
//! of truth.
//!
//! Split out of `router.rs`: this is pure data (no picking/runtime logic) and
//! changes on a completely different cadence (new provider added) than the
//! routing algorithms that used to share the file.

use serde_json::{json, Value};

/// Built-in provider types that ship with wiwi and can be selected by name in
/// the admin UI. Mirrors `registry.get_adapter`'s recognized types.
pub fn builtin_provider_types() -> Vec<Value> {
    vec![
        json!({
            "provider_type": "openai",
            "label": "OpenAI",
            "default_base_url": "https://api.openai.com/v1",
            "description": "GPT-5.6 family models via the OpenAI Chat Completions and \
                            Responses APIs. Supports reasoning effort, tool use, \
                            structured outputs, and vision.",
            "latest_models": ["gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna"],
            "context_window": "1.05M tokens",
            "docs_url": "https://developers.openai.com/api/docs/models"
        }),
        json!({
            "provider_type": "anthropic",
            "label": "Anthropic",
            "default_base_url": "https://api.anthropic.com/v1",
            "description": "Claude models via the Anthropic Messages API. Features adaptive \
                            thinking, tool use, vision, and 1M-token context windows on \
                            Opus and Sonnet.",
            "latest_models": ["claude-fable-5", "claude-opus-5", "claude-sonnet-5",
                              "claude-haiku-4-5"],
            "context_window": "1M tokens",
            "docs_url": "https://platform.claude.com/docs/en/about-claude/models/overview"
        }),
        json!({
            "provider_type": "gemini",
            "label": "Google Gemini",
            "default_base_url": "https://generativelanguage.googleapis.com/v1beta",
            "description": "Gemini models via the Google Generative Language API. \
                            Multimodal input (text, images, video, audio), structured \
                            output, function calling, and the Interactions API.",
            "latest_models": ["gemini-3.1-pro-preview", "gemini-3.7-flash",
                              "gemini-3.5-flash-lite"],
            "context_window": "1M+ tokens",
            "docs_url": "https://ai.google.dev/gemini-api/docs"
        }),
        json!({
            "provider_type": "openrouter",
            "label": "OpenRouter",
            "default_base_url": "https://openrouter.ai/api/v1",
            "description": "Unified gateway to 400+ models from 60+ providers via a single \
                            OpenAI-compatible endpoint. Automatic fallbacks, reasoning \
                            parameter translation, and a latest-alias system.",
            "latest_models": ["~openai/gpt-latest", "~anthropic/claude-sonnet-latest",
                              "google/gemini-3.1-pro-preview", "minimax/minimax-m3"],
            "context_window": "varies per model",
            "docs_url": "https://openrouter.ai/docs/quickstart"
        }),
        json!({
            "provider_type": "openai-compatible",
            "label": "OpenAI-compatible",
            "default_base_url": "",
            "description": "Any endpoint that speaks the OpenAI Chat Completions wire \
                            format (e.g. vLLM, Ollama, Together, Groq, DeepSeek). \
                            Provide a custom base URL.",
            "latest_models": [],
            "context_window": "varies by endpoint",
            "docs_url": ""
        }),
        json!({
            "provider_type": "gmicloud",
            "label": "GMI Cloud",
            "default_base_url": "https://api.gmi-serving.com/v1",
            "description": "Serverless and dedicated GPU inference for 70+ open-source \
                            and frontier models (DeepSeek, GLM, Llama, Qwen, Claude, \
                            GPT, Gemini, Kimi) via an OpenAI-compatible Chat Completions \
                            API. Supports streaming, tool use, vision, and reasoning \
                            models with reasoning_content.",
            "latest_models": ["deepseek-ai/DeepSeek-V3.2", "zai-org/GLM-5-FP8",
                              "meta-llama/Llama-4-Maverick-17B-128E-Instruct-FP8",
                              "Qwen/Qwen3.6-Plus", "openai/gpt-5.5",
                              "google/gemini-3.1-pro-preview", "anthropic/claude-opus-4.7",
                              "moonshotai/Kimi-K2.6"],
            "context_window": "varies per model",
            "docs_url": "https://docs.gmicloud.ai/quickstart"
        }),
        json!({
            "provider_type": "bai",
            "label": "B.AI",
            "default_base_url": "https://api.b.ai/v1",
            "description": "B.AI's unified LLM service (api.b.ai): one API key across the \
                            OpenAI Chat Completions, OpenAI Responses, and Anthropic \
                            Messages protocols. wiwi speaks Chat Completions and re-encodes \
                            any inbound dialect. Hosts DeepSeek thinking-mode models — the \
                            adapter replays reasoning_content on tool-call turns so their \
                            documented 400 round-trip requirement never fires.",
            "latest_models": ["deepseek-v4-flash-vision-exp", "deepseek-v4-flash"],
            "context_window": "varies per model",
            "docs_url": "https://docs.b.ai/llmservice/api/"
        }),
        json!({
            "provider_type": "nvidia-nim",
            "label": "NVIDIA NIM",
            "default_base_url": "https://integrate.api.nvidia.com/v1",
            "description": "NVIDIA NIM hosts 50+ open and frontier models (Nemotron, \
                            DeepSeek, GLM, Llama, Qwen, Kimi, MiniMax, StepFun) on \
                            optimized GPU infrastructure via an OpenAI-compatible Chat \
                            Completions API. Supports streaming, tool use, reasoning \
                            via chat_template_kwargs, and reasoning_content.",
            "latest_models": ["nvidia/nemotron-3-super-120b-a12b",
                              "nvidia/nemotron-3.5-lightning-30b-a3b",
                              "deepseek-ai/deepseek-v4-pro", "zai-org/glm-5.2",
                              "moonshotai/kimi-k2.6", "minimaxai/minimax-m3",
                              "stepfun-ai/step-3.7-flash"],
            "context_window": "varies per model",
            "docs_url": "https://docs.nvidia.com/nim/large-language-models/latest/"
        }),
        json!({
            "provider_type": "opencode",
            "label": "OpenCode Zen",
            // Must track the adapter's canonical bases: the admin UI offers this
            // as the base a new deployment gets, so a stale value here would
            // create a provider on a root the adapter no longer publishes.
            "default_base_url": "https://opencode.ai/inference/openai/v1",
            "description": "OpenCode Zen gateway (opencode.ai/zen) — curated coding models \
                            over four upstream protocols routed per model: Responses API \
                            for GPT/Grok/Muse, Messages API for Claude/Qwen, Gemini \
                            generateContent for Gemini, Chat Completions for the rest. \
                            Authenticates with a Zen API key and sends a live \
                            User-Agent: opencode/<version> (refreshed every 5 min) so \
                            Cloudflare/version gates never restrict traffic.",
            "latest_models": ["gpt-5.5", "claude-sonnet-5", "gemini-3.1-pro",
                              "deepseek-v4-pro", "glm-5.2", "kimi-k2.6",
                              "moonshotai-kimi-k3.1-pro-trial"],
            "context_window": "varies per model",
            "docs_url": "https://opencode.ai/docs/zen"
        }),
        json!({
            "provider_type": "hermes",
            "label": "Hermes (Nous Portal)",
            "default_base_url": "https://inference-api.nousresearch.com/v1",
            "description": "Nous Portal inference API (OpenAI-compatible). Authenticate with \
                            a Nous API key or an OAuth token from Hermes Agent.",
            "latest_models": ["Hermes-4-405B", "Hermes-4-70B", "Hermes-4.3-36B"],
            "context_window": "varies per model",
            "docs_url": "https://hermes-agent.nousresearch.com/docs/"
        }),
        json!({
            "provider_type": "ifm",
            "label": "IFM (MBZUAI)",
            "default_base_url": "https://api.ifm.ai/v1",
            "description": "MBZUAI's Institute of Foundation Models hosted API: K2 Horizon \
                            and Jais 3 reasoning models (512K context) over an \
                            OpenAI-compatible Chat Completions endpoint. The adapter replays \
                            reasoning_content on every assistant turn (an empty trace \
                            included), sends reasoning_effort through chat_template_kwargs, \
                            and pins conversation affinity with X-Session-ID.",
            "latest_models": ["IFM/K2-Horizon-375B-A23B",
                              "IFM/Jais-3-MoVA-36B-A4B"],
            "context_window": "512K tokens",
            "docs_url": "https://docs.ifm.ai/"
        }),
    ]
}

/// Port of `_default_base_url` — derived from the catalog so there is a
/// single source of truth.
pub fn default_base_url(provider_type: &str) -> String {
    builtin_provider_types()
        .iter()
        .find(|p| p["provider_type"] == json!(provider_type))
        .and_then(|p| p["default_base_url"].as_str())
        .unwrap_or("")
        .to_string()
}
