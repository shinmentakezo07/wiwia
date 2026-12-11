//! Port of wiwi/providers/ — outbound adapters.

pub mod anthropic_adapter;
pub mod bai_adapter;
pub mod base;
pub mod cline_adapter;
pub mod cline_auto_refresh;
pub mod cline_oauth;
pub mod cline_version;
pub mod deepseek;
pub mod gemini_adapter;
pub mod hermes_adapter;
pub mod hermes_auto_refresh;
pub mod hermes_oauth;
pub mod ifm;
pub mod ifm_adapter;
pub mod nim_adapter;
pub mod nim_native_tools;
pub mod nim_tool_schema;
pub mod openai_adapter;
pub mod opencode_adapter;
pub mod opencode_version;
pub mod openrouter_adapter;
pub mod registry;
pub mod token_expiry;

pub use anthropic_adapter::AnthropicAdapter;
pub use bai_adapter::BAIAdapter;
pub use base::*;
pub use cline_adapter::ClineAdapter;
pub use gemini_adapter::GeminiAdapter;
pub use hermes_adapter::HermesAdapter;
pub use ifm_adapter::IFMAdapter;
pub use nim_adapter::NimAdapter;
pub use openai_adapter::{OpenAIAdapter, OPENAI_WIRE_TYPES};
pub use opencode_adapter::OpencodeAdapter;
pub use openrouter_adapter::OpenRouterAdapter;
pub use registry::{fresh_adapter, get_adapter};
