//! Port of `wiwi/ir/types.py` — canonical IR types.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Port of `Role`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

/// Port of `StopReason`. Anthropic's stop_reason vocabulary is wider than the
/// other dialects'; encoders for the narrower dialects map these onto their
/// own vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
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
    pub fn as_str(&self) -> &'static str {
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

/// Port of `CacheControl` — e.g. `{"type": "ephemeral"}` (Anthropic
/// passthrough, G8).
pub type CacheControl = Option<Map<String, Value>>;

/// Port of `ToolUseBlockType` — the exact spelling is a REPLAY requirement.
/// Anthropic rejects a history whose result block does not match the spelling
/// of the call it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ToolUseBlockType {
    #[serde(rename = "tool_use")]
    #[default]
    ToolUse,
    #[serde(rename = "server_tool_use")]
    ServerToolUse,
    #[serde(rename = "mcp_tool_use")]
    McpToolUse,
}

impl ToolUseBlockType {
    pub fn as_str(&self) -> &'static str {
        match self {
            ToolUseBlockType::ToolUse => "tool_use",
            ToolUseBlockType::ServerToolUse => "server_tool_use",
            ToolUseBlockType::McpToolUse => "mcp_tool_use",
        }
    }

    /// Port of the `__post_init__` degrade: an unknown block type has no legal
    /// wire spelling, so decoders call this with the raw upstream string and
    /// get the always-legal default for junk.
    pub fn parse_or_default(s: &str) -> ToolUseBlockType {
        match s {
            "server_tool_use" => ToolUseBlockType::ServerToolUse,
            "mcp_tool_use" => ToolUseBlockType::McpToolUse,
            _ => ToolUseBlockType::ToolUse,
        }
    }
}

/// Port of `ThinkingBlockType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ThinkingBlockType {
    #[serde(rename = "thinking")]
    #[default]
    Thinking,
    #[serde(rename = "redacted_thinking")]
    RedactedThinking,
}

impl ThinkingBlockType {
    pub fn as_str(&self) -> &'static str {
        match self {
            ThinkingBlockType::Thinking => "thinking",
            ThinkingBlockType::RedactedThinking => "redacted_thinking",
        }
    }

    /// Same degrade rule as `ToolUseBlockType::parse_or_default`.
    pub fn parse_or_default(s: &str) -> ThinkingBlockType {
        match s {
            "redacted_thinking" => ThinkingBlockType::RedactedThinking,
            _ => ThinkingBlockType::Thinking,
        }
    }
}

/// Port of `TextPart`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TextPart {
    pub text: String,
    pub cache_control: CacheControl,
}

/// Port of `ImagePart`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImagePart {
    pub url: Option<String>,
    pub b64: Option<String>,
    pub mime: String,
    /// Anthropic Files API reference (source.type=file).
    pub file_id: Option<String>,
    /// Prompt-cache breakpoint (see the Python docstring: without it a
    /// long-lived image prefix is re-billed at 1x every turn).
    pub cache_control: CacheControl,
}

impl ImagePart {
    pub fn new() -> Self {
        ImagePart {
            mime: "image/png".to_string(),
            ..Default::default()
        }
    }
}

impl Default for ImagePart {
    /// Python's dataclass default is `mime="image/png"`, not `""`. The derive
    /// cannot see that (it is a string literal, not `Default::default()`), so
    /// it is written by hand here — the same reason `ToolResultPart` and
    /// `GenParams` carry hand-written impls below.
    ///
    /// This matters because `ImagePart` is a `pub` struct: `..Default::default()`
    /// at a construction site that forgot `mime` used to produce an empty mime,
    /// which a wire encoder renders as `"mime": ""` and the upstream rejects.
    /// Every in-tree site sets `mime` explicitly today, so this changes no
    /// behaviour; it removes the landmine for the next caller.
    fn default() -> Self {
        ImagePart {
            url: None,
            b64: None,
            mime: "image/png".to_string(),
            file_id: None,
            cache_control: None,
        }
    }
}

/// Port of `ToolUsePart`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolUsePart {
    pub id: String,
    pub name: String,
    pub args: Map<String, Value>,
    /// Original JSON string if the provider gave one.
    pub raw_args: Option<String>,
    /// Canonical builtin name (builtin_tools) when the PROVIDER executed
    /// this call itself. Encoders must suppress these — the client never
    /// dispatched them and cannot return a result — keyed on this flag, not
    /// on the tool's *name*.
    pub builtin: Option<String>,
    /// Original Anthropic block type; replay must re-emit the same type or
    /// the paired result block is unpaired and the API rejects the history.
    pub block_type: ToolUseBlockType,
    /// Prompt-cache breakpoint on the CALL block.
    pub cache_control: CacheControl,
}

impl ToolUsePart {
    /// Port of `__post_init__`: coerce a non-string id (OpenAI-compatible
    /// gateways sometimes emit numeric ids) once at the IR boundary.
    pub fn new(id: impl Into<String>, name: impl Into<String>, args: Map<String, Value>) -> Self {
        ToolUsePart {
            id: id.into(),
            name: name.into(),
            args,
            block_type: ToolUseBlockType::ToolUse,
            ..Default::default()
        }
    }
}

/// Port of `ToolResultPart`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResultPart {
    pub tool_use_id: String,
    pub content: String,
    pub is_error: bool,
    pub cache_control: CacheControl,
    /// Original result-block type when the inbound dialect distinguishes them
    /// (Anthropic's server-tool family: web_search_tool_result, ...). The
    /// family is OPEN (any `*_tool_result`), so this stays a `String`.
    pub block_type: String,
    /// Multimodal tool results (e.g. screenshots from computer-use tools).
    pub images: Vec<ImagePart>,
    /// Non-text, non-image content blocks carried verbatim from the inbound
    /// dialect (e.g. Anthropic `tool_reference` blocks inside a tool_result).
    pub extra_blocks: Vec<Value>,
}

impl Default for ToolResultPart {
    /// Python's dataclass default is `block_type="tool_result"`, not "".
    fn default() -> Self {
        ToolResultPart {
            tool_use_id: String::new(),
            content: String::new(),
            is_error: false,
            cache_control: None,
            block_type: "tool_result".to_string(),
            images: Vec::new(),
            extra_blocks: Vec::new(),
        }
    }
}

impl ToolResultPart {
    pub fn new(tool_use_id: impl Into<String>, content: impl Into<String>) -> Self {
        ToolResultPart {
            tool_use_id: tool_use_id.into(),
            content: content.into(),
            block_type: "tool_result".to_string(),
            ..Default::default()
        }
    }

    /// Port of the `__post_init__` degrade: a `block_type` outside the open
    /// `*_tool_result` family has no legal wire spelling and would be
    /// replayed verbatim into a 400 (AUDIT #619).
    pub fn normalize_block_type(&mut self) {
        let ok = self.block_type == "tool_result" || self.block_type.ends_with("_tool_result");
        if !ok {
            self.block_type = "tool_result".to_string();
        }
    }
}

/// Port of `ThinkingPart`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ThinkingPart {
    pub text: String,
    pub signature: Option<String>,
    /// Anthropic redacted_thinking: opaque encrypted blob in `data`; replay
    /// must re-emit the same block type or Anthropic rejects the history.
    pub block_type: ThinkingBlockType,
    pub data: Option<String>,
    /// OpenAI Responses `reasoning.encrypted_content`: the opaque blob the
    /// Responses API hands back and demands back on the next turn (AUDIT #355).
    pub encrypted_content: Option<String>,
}

/// Port of `AudioPart` (reserved multimodal kind).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioPart {
    pub b64: Option<String>,
    pub mime: String,
}

impl AudioPart {
    pub fn new() -> Self {
        AudioPart {
            b64: None,
            mime: "audio/wav".to_string(),
        }
    }
}

impl Default for AudioPart {
    /// Python's dataclass default is `mime="audio/wav"`; see `ImagePart`'s
    /// hand-written impl for why the derive is not enough.
    fn default() -> Self {
        AudioPart {
            b64: None,
            mime: "audio/wav".to_string(),
        }
    }
}

/// Port of `DocumentPart`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentPart {
    pub b64: Option<String>,
    pub url: Option<String>,
    pub mime: String,
    /// Anthropic block-level "title".
    pub name: Option<String>,
    /// Anthropic block-level "context".
    pub context: Option<String>,
    /// Files-API reference (source.type=file).
    pub file_id: Option<String>,
    pub cache_control: CacheControl,
}

impl DocumentPart {
    pub fn new() -> Self {
        DocumentPart {
            mime: "application/pdf".to_string(),
            ..Default::default()
        }
    }
}

impl Default for DocumentPart {
    /// Python's dataclass default is `mime="application/pdf"`; see
    /// `ImagePart`'s hand-written impl for why the derive is not enough.
    fn default() -> Self {
        DocumentPart {
            b64: None,
            url: None,
            mime: "application/pdf".to_string(),
            name: None,
            context: None,
            file_id: None,
            cache_control: None,
        }
    }
}

/// Port of the `Part` union.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Part {
    Text(TextPart),
    Image(ImagePart),
    ToolUse(ToolUsePart),
    ToolResult(ToolResultPart),
    Thinking(ThinkingPart),
    Audio(AudioPart),
    Document(DocumentPart),
}

impl Part {
    /// The concatenation of all text in this part (the common "flatten to
    /// text" read used by text-only providers).
    pub fn text_of(&self) -> String {
        match self {
            Part::Text(t) => t.text.clone(),
            Part::ToolResult(t) => t.content.clone(),
            Part::Thinking(t) => t.text.clone(),
            _ => String::new(),
        }
    }
}

/// Port of `Message`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub parts: Vec<Part>,
}

impl Message {
    pub fn new(role: Role) -> Self {
        Message {
            role,
            parts: Vec::new(),
        }
    }
}

/// Port of `Tool`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub parameters_json_schema: Map<String, Value>,
    /// G3: OpenAI structured-output strictness / Anthropic strict tool use.
    pub strict: Option<bool>,
    /// Anthropic tool-use examples.
    pub input_examples: Option<Vec<Map<String, Value>>>,
    /// Anthropic prompt-cache breakpoint on tool def.
    pub cache_control: CacheControl,
    /// Provider-hosted builtin tool: canonical name from builtin_tools, not a
    /// function tool the model defines. For a builtin the registry does not
    /// know, this is the RAW wire type the inbound surface declared, and
    /// builtin_config records `_wire_type` + `_wire_surface`.
    pub builtin: Option<String>,
    pub builtin_config: Option<Map<String, Value>>,
    /// Anthropic tool search: definition sent on every request but held out
    /// of the model's context until a search discovers it.
    pub defer_loading: Option<bool>,
}

impl Tool {
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        let mut parameters_json_schema = Map::new();
        parameters_json_schema.insert("type".to_string(), Value::String("object".to_string()));
        Tool {
            name: name.into(),
            description: description.into(),
            parameters_json_schema,
            ..Default::default()
        }
    }
}

impl Default for Tool {
    /// Python's dataclass default is `{"type": "object"}`, not an empty map.
    /// The derive cannot express it, so it is written by hand — the same
    /// reason `Tool::new` seeds the map. `wire/openai_responses.rs:363`
    /// already documents this trap ("NOT `{}` — `Tool::default()`'s derive
    /// would give an empty map").
    fn default() -> Self {
        let mut parameters_json_schema = Map::new();
        parameters_json_schema.insert("type".to_string(), Value::String("object".to_string()));
        Tool {
            name: String::new(),
            description: String::new(),
            parameters_json_schema,
            strict: None,
            input_examples: None,
            cache_control: None,
            builtin: None,
            builtin_config: None,
            defer_loading: None,
        }
    }
}

/// Port of the `ToolChoice` union.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Named(String),
}

/// Port of `ResponseFormat`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub enum ResponseFormat {
    #[default]
    Text,
    JsonObject,
    JsonSchema {
        json_schema: Map<String, Value>,
        /// Schema name for OpenAI.
        name: Option<String>,
        strict: Option<bool>,
    },
}

/// Port of `GenParams`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenParams {
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub max_tokens: Option<i64>,
    pub stop: Vec<String>,
    pub seed: Option<i64>,
    /// G3: >1 rejected on backends without native support.
    pub n: i64,
    pub response_format: Option<ResponseFormat>,
    pub parallel_tool_calls: Option<bool>,
    /// Anthropic: disable_parallel_tool_use rides inside tool_choice, but the
    /// IR keeps it separate so either dialect can set it independently.
    pub disable_parallel_tool_use: Option<bool>,
    /// "none" | "minimal" | "low" … "max".
    pub reasoning_effort: Option<String>,
    pub thinking_budget: Option<i64>,
    /// Anthropic 2026 `output_config.effort` — distinct from
    /// reasoning_effort; see the Python docstring for the precedence rules.
    pub effort: Option<String>,
    /// "enabled" | "adaptive" | "disabled".
    pub thinking_type: Option<String>,
    /// Anthropic (and Gemini) sampling param; ignored by OpenAI.
    pub top_k: Option<i64>,
}

impl GenParams {
    /// Python's default (`n: int = 1`); the derive would give 0.
    #[cfg(test)]
    fn new() -> Self {
        GenParams::default()
    }

    /// Port of `effective_reasoning_effort`. Precedence, most-specific-first:
    /// explicit reasoning_effort; thinking_type "disabled" → "none";
    /// explicit effort; budget through the inverse ladder; thinking_type
    /// "enabled" → "medium"; "adaptive" stays absent (model-driven).
    pub fn effective_reasoning_effort(&self) -> Option<String> {
        if let Some(e) = self.reasoning_effort.as_ref() {
            if !e.is_empty() {
                return Some(e.clone());
            }
        }
        if self.thinking_type.as_deref() == Some("disabled") {
            return Some("none".to_string());
        }
        if let Some(e) = self.effort.as_ref() {
            if !e.is_empty() {
                return Some(e.clone());
            }
        }
        if let Some(b) = self.thinking_budget {
            return Some(thinking_budget_to_effort(b));
        }
        if self.thinking_type.as_deref() == Some("enabled") {
            return Some("medium".to_string());
        }
        None
    }

    /// Port of `effective_thinking_budget`. Returns None when thinking is
    /// explicitly OFF (reasoning_effort == "none" or thinking_type ==
    /// "disabled") and when neither field is set. The off-switches are
    /// checked BEFORE the direct budget.
    pub fn effective_thinking_budget(&self) -> Option<i64> {
        if self.thinking_type.as_deref() == Some("disabled")
            || self.reasoning_effort.as_deref() == Some("none")
        {
            return None;
        }
        if let Some(b) = self.thinking_budget {
            return Some(b);
        }
        if let Some(e) = self.reasoning_effort.as_ref() {
            if !e.is_empty() {
                return effort_to_thinking_budget(e);
            }
        }
        if let Some(e) = self.effort.as_ref() {
            if !e.is_empty() {
                return effort_to_thinking_budget(e);
            }
        }
        // "enabled" with no other knob: the caller asked for thinking but gave
        // no budget. The default level's budget, not None — None means "off".
        if self.thinking_type.as_deref() == Some("enabled") {
            return effort_to_thinking_budget("medium");
        }
        None
    }
}

impl Default for GenParams {
    /// Python's default has `n: int = 1`; the derive would give 0.
    fn default() -> Self {
        GenParams {
            temperature: None,
            top_p: None,
            max_tokens: None,
            stop: Vec::new(),
            seed: None,
            n: 1,
            response_format: None,
            parallel_tool_calls: None,
            disable_parallel_tool_use: None,
            reasoning_effort: None,
            thinking_budget: None,
            effort: None,
            thinking_type: None,
            top_k: None,
        }
    }
}

// The effort ↔ budget mapping. Conservative defaults; providers that support
// effort levels natively (OpenAI) use the string directly, providers that use
// token budgets (Anthropic) get the mapped value. "none" disables thinking.
// "minimal" (2026) shares the 1024 floor with "low"; "max" (2026) shares the
// 64000 cap with "xhigh".
fn effort_budget(effort: &str) -> Option<i64> {
    match effort {
        "none" => None, // thinking disabled
        "minimal" | "low" => Some(1024),
        "medium" => Some(8000),
        "high" => Some(32000),
        "xhigh" | "max" => Some(64000),
        _ => None, // unknown value: leave thinking OFF, never guess a budget
    }
}

/// Port of `effort_to_thinking_budget` — map a reasoning_effort level to a
/// thinking token budget. Unknown values return None: a typo or a future
/// level must leave thinking OFF, never silently enable it.
pub fn effort_to_thinking_budget(effort: &str) -> Option<i64> {
    effort_budget(effort)
}

/// Port of `coerce_int` — coerce a JSON numeric to `int`, or None when it is
/// not one. Wire decoders must not forward a malformed `max_tokens` upstream
/// verbatim (AUDIT #83). A genuine bool is rejected.
pub fn coerce_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(_) => None,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.is_finite() {
                    Some(f as i64)
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Port of `thinking_budget_to_effort` — map a thinking token budget to the
/// nearest reasoning_effort level. 0 means disabled → "none". "minimal" and
/// "max" are intentionally NOT reachable here; they alias low/xhigh in the
/// forward map, so the inverse keeps its original boundaries.
pub fn thinking_budget_to_effort(budget: i64) -> String {
    let budget = budget as f64;
    if !budget.is_finite() || budget <= 0.0 {
        return "none".to_string();
    }
    if budget <= 2048.0 {
        return "low".to_string();
    }
    if budget <= 16000.0 {
        return "medium".to_string();
    }
    if budget <= 48000.0 {
        return "high".to_string();
    }
    "xhigh".to_string()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_reason_roundtrip() {
        for s in [
            "stop",
            "length",
            "tool_call",
            "content_filter",
            "pause_turn",
            "stop_sequence",
            "context_window_exceeded",
            "compaction",
        ] {
            assert_eq!(StopReason::parse(s).as_str(), s);
        }
        assert_eq!(StopReason::parse("junk"), StopReason::Stop);
    }

    #[test]
    fn effort_budget_ladder() {
        assert_eq!(effort_to_thinking_budget("none"), None);
        assert_eq!(effort_to_thinking_budget("minimal"), Some(1024));
        assert_eq!(effort_to_thinking_budget("low"), Some(1024));
        assert_eq!(effort_to_thinking_budget("medium"), Some(8000));
        assert_eq!(effort_to_thinking_budget("high"), Some(32000));
        assert_eq!(effort_to_thinking_budget("xhigh"), Some(64000));
        assert_eq!(effort_to_thinking_budget("max"), Some(64000));
        assert_eq!(effort_to_thinking_budget("hight"), None);
    }

    #[test]
    fn budget_to_effort_ladder() {
        assert_eq!(thinking_budget_to_effort(0), "none");
        assert_eq!(thinking_budget_to_effort(-5), "none");
        assert_eq!(thinking_budget_to_effort(2048), "low");
        assert_eq!(thinking_budget_to_effort(8000), "medium");
        assert_eq!(thinking_budget_to_effort(32000), "high");
        assert_eq!(thinking_budget_to_effort(64000), "xhigh");
    }

    #[test]
    fn effective_effort_precedence() {
        let mut p = GenParams::new();
        assert_eq!(p.effective_reasoning_effort(), None);
        p.thinking_type = Some("disabled".to_string());
        assert_eq!(p.effective_reasoning_effort().as_deref(), Some("none"));
        p.reasoning_effort = Some("high".to_string());
        assert_eq!(p.effective_reasoning_effort().as_deref(), Some("high"));
        p.reasoning_effort = None;
        // "disabled" outranks effort — reset it before testing the effort rung.
        p.thinking_type = None;
        p.effort = Some("low".to_string());
        assert_eq!(p.effective_reasoning_effort().as_deref(), Some("low"));
        p.effort = None;
        p.thinking_budget = Some(32000);
        assert_eq!(p.effective_reasoning_effort().as_deref(), Some("high"));
        p.thinking_budget = None;
        p.thinking_type = Some("enabled".to_string());
        assert_eq!(p.effective_reasoning_effort().as_deref(), Some("medium"));
        p.thinking_type = Some("adaptive".to_string());
        assert_eq!(p.effective_reasoning_effort(), None);
    }

    #[test]
    fn effective_budget_off_switches_outrank() {
        let mut p = GenParams::new();
        p.thinking_budget = Some(32000);
        p.thinking_type = Some("disabled".to_string());
        assert_eq!(p.effective_thinking_budget(), None);
        p.thinking_type = None;
        p.reasoning_effort = Some("none".to_string());
        assert_eq!(p.effective_thinking_budget(), None);
        p.reasoning_effort = None;
        assert_eq!(p.effective_thinking_budget(), Some(32000));
        p.thinking_budget = None;
        p.thinking_type = Some("enabled".to_string());
        assert_eq!(p.effective_thinking_budget(), Some(8000));
    }

    #[test]
    fn tool_result_block_type_normalizes() {
        let mut tr = ToolResultPart::new("t1", "ok");
        tr.block_type = "web_search_tool_result".to_string();
        tr.normalize_block_type();
        assert_eq!(tr.block_type, "web_search_tool_result");
        tr.block_type = "junk".to_string();
        tr.normalize_block_type();
        assert_eq!(tr.block_type, "tool_result");
    }

    #[test]
    fn coerce_int_rejects_malformed() {
        assert_eq!(coerce_int(&serde_json::json!(true)), None);
        assert_eq!(coerce_int(&serde_json::json!("5")), None);
        assert_eq!(coerce_int(&serde_json::json!({"a": 1})), None);
        assert_eq!(coerce_int(&serde_json::json!(5)), Some(5));
        assert_eq!(coerce_int(&serde_json::json!(8000.0)), Some(8000));
        assert_eq!(coerce_int(&serde_json::json!(7.5)), None);
    }

    /// The four hand-written `Default` impls must match Python's dataclass
    /// defaults. The derive would give `""` for each mime and `{}` for the
    /// tool schema, which a wire encoder renders verbatim into an upstream
    /// body the provider rejects. Python's values, for reference:
    /// `ImagePart.mime="image/png"`, `AudioPart.mime="audio/wav"`,
    /// `DocumentPart.mime="application/pdf"`, `Tool.parameters_json_schema=
    /// {"type": "object"}`.
    #[test]
    fn defaults_match_python_dataclass_defaults() {
        let image = ImagePart::default();
        assert_eq!(image.mime, "image/png");
        assert_eq!(image.url, None);
        assert_eq!(image.b64, None);
        assert_eq!(image.file_id, None);
        assert!(image.cache_control.is_none());

        let audio = AudioPart::default();
        assert_eq!(audio.mime, "audio/wav");
        assert_eq!(audio.b64, None);

        let document = DocumentPart::default();
        assert_eq!(document.mime, "application/pdf");
        assert_eq!(document.name, None);
        assert_eq!(document.context, None);

        let tool = Tool::default();
        assert_eq!(
            tool.parameters_json_schema.get("type"),
            Some(&Value::String("object".to_string())),
            "Python defaults the schema to {{\"type\": \"object\"}}, not an empty map"
        );
        assert_eq!(tool.parameters_json_schema.len(), 1);
        assert_eq!(tool.name, "");
        assert_eq!(tool.description, "");
        assert!(tool.strict.is_none());
        assert!(tool.builtin.is_none());
    }

    /// `::new()` and `::default()` must not diverge — `new()` forwards to
    /// `Default::default()` through struct update syntax, so a future edit to
    /// one alone would silently split the two.
    #[test]
    fn constructors_agree_with_default() {
        assert_eq!(ImagePart::new().mime, ImagePart::default().mime);
        assert_eq!(AudioPart::new().mime, AudioPart::default().mime);
        assert_eq!(DocumentPart::new().mime, DocumentPart::default().mime);
        let via_new = Tool::new("t", "d");
        let via_default = Tool {
            name: "t".to_string(),
            description: "d".to_string(),
            ..Tool::default()
        };
        assert_eq!(
            via_new.parameters_json_schema,
            via_default.parameters_json_schema
        );
    }
}
