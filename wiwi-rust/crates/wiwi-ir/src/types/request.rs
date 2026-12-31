//! Request, response outcome, and usage types.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::content::{Message, ThinkingPart, ToolUsePart};
use super::params::{GenParams, Tool, ToolChoice};

/// Port of `StopReason`. Anthropic's stop_reason vocabulary is wider than the
/// other dialects'; encoders for the narrower dialects map these onto their
/// own vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    #[default]
    Stop,
    Length,
    ToolCall,
    ContentFilter,
    PauseTurn,
    StopSequence,
    ContextWindowExceeded,
    Compaction,
}

impl StopReason {
    /// The IR string spelling (matches the Python `Literal` vocabulary).
    pub const fn as_str(self) -> &'static str {
        match self {
            StopReason::Stop => "stop",
            StopReason::Length => "length",
            StopReason::ToolCall => "tool_call",
            StopReason::ContentFilter => "content_filter",
            StopReason::PauseTurn => "pause_turn",
            StopReason::StopSequence => "stop_sequence",
            StopReason::ContextWindowExceeded => "context_window_exceeded",
            StopReason::Compaction => "compaction",
        }
    }

    /// Parse from the IR string spelling; unknown values degrade to `Stop`
    /// (the same totality rule `normalize_finish_reason` applies to upstream
    /// values, applied to IR-internal ones here).
    pub fn parse(s: &str) -> StopReason {
        match s {
            "length" => StopReason::Length,
            "tool_call" => StopReason::ToolCall,
            "content_filter" => StopReason::ContentFilter,
            "pause_turn" => StopReason::PauseTurn,
            "stop_sequence" => StopReason::StopSequence,
            "context_window_exceeded" => StopReason::ContextWindowExceeded,
            "compaction" => StopReason::Compaction,
            _ => StopReason::Stop,
        }
    }
}

/// Port of `Request` — the canonical request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Request {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    pub tool_choice: Option<ToolChoice>,
    pub gen_params: GenParams,
    pub stream: bool,
    /// G4: only when the client asks.
    pub stream_options_include_usage: bool,
    /// Raw dialect-specific extras that codecs chose not to map but must not
    /// lose.
    pub extras: Map<String, Value>,
}

impl Request {
    pub fn new(model: impl Into<String>) -> Self {
        Request {
            model: model.into(),
            ..Default::default()
        }
    }
}

/// Port of `Usage`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cached_tokens: i64,
    pub reasoning_tokens: i64,
    /// True when these counts did NOT come from the provider and were
    /// estimated locally (the streaming fallback when upstream omitted usage).
    pub estimated: bool,
    /// Anthropic cache bookkeeping (G8-adjacent accounting).
    pub cache_creation_tokens: i64,
    /// Whether `prompt_tokens` ALREADY CONTAINS `cached_tokens` — a property
    /// of the wire's usage object, not of the provider. None means "the
    /// decoder did not say" and the gateway falls back to
    /// `prompt_includes_cached(dep)`.
    pub cached_in_prompt: Option<bool>,
}

/// Port of `AssistantTurn` — the model's output as IR.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AssistantTurn {
    pub text: String,
    pub thinking: Vec<ThinkingPart>,
    pub tool_calls: Vec<ToolUsePart>,
    pub stop_reason: StopReason,
    /// Matched stop sequence (Anthropic surfaces it).
    pub stop_sequence: Option<String>,
    pub usage: Usage,
    /// Blocks a provider-executed tool produced, in emission order
    /// (`web_search_tool_result`, `tool_search_tool_result`, ...). The
    /// Anthropic encoder re-emits them after the calls they answer.
    pub server_blocks: Vec<Value>,
    /// Per-token log probabilities, in the OpenAI `choices[0].logprobs`
    /// shape, carried verbatim. None means "the upstream returned no
    /// logprobs" — the encoders emit the key only when this is not None.
    pub logprobs: Option<Map<String, Value>>,
    /// The upstream's refusal explanation (OpenAI `message.refusal`), kept
    /// apart from `text` so a Chat/Responses client can tell a refusal from
    /// an answer (AUDIT #618). Adapters still mirror it into `text` when the
    /// turn has no content.
    pub refusal: Option<String>,
}
