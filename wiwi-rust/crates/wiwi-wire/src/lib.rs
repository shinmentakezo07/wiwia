//! Port of `wiwi/wire/` — inbound codecs + encoders per dialect.
//!
//! Each dialect module exposes:
//! * `decode_request(body) -> ir::Request` — parse the caller's dialect
//! * `StreamEncoder` — re-encode `IRStreamDelta`s back into the caller's
//!   SSE dialect
//! * `encode_response` — re-encode a complete `AssistantTurn`
//! * `error_body(status, etype, message)` — render a `WiwiError` in the
//!   dialect's shape

pub mod anthropic_messages;
pub mod common;
pub mod openai_chat;
pub mod openai_completions;
pub mod openai_responses;

#[cfg(test)]
pub mod test_capture;

pub use common::*;
