//! Conversation content blocks: roles, parts, and messages.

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
    pub const fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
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
    pub const fn as_str(self) -> &'static str {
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
    pub const fn as_str(self) -> &'static str {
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
        Self::default()
    }
}

impl Default for ImagePart {
    /// Python's dataclass default is `mime="image/png"`, not `""`. The derive
    /// cannot see that (it is a string literal, not `Default::default()`), so
    /// it is written by hand here — the same reason `ToolResultPart` and
    /// `GenParams` carry hand-written impls.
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
            self.block_type.clear();
            self.block_type.push_str("tool_result");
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
        Self::default()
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
        Self::default()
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
    /// The text view of this part (the common "flatten to text" read used by
    /// text-only providers). Borrows the part's text and returns `""` for
    /// non-text parts, so a flatten over a message never allocates per part.
    pub fn text_of(&self) -> &str {
        match self {
            Part::Text(t) => t.text.as_str(),
            Part::ToolResult(t) => t.content.as_str(),
            Part::Thinking(t) => t.text.as_str(),
            _ => "",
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
