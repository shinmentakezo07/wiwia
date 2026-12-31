//! Port of `wiwi/wire/openai_chat.py` — the Chat Completions wire codec:
//! `/v1/chat/completions` decode + SSE encode (fsm_chat).
//!
//! Three public surfaces, mirroring the Python module:
//! * [`decode_request`] — Chat body → IR [`wiwi_ir::Request`]
//! * [`ChatStreamEncoder`] — IR deltas → `chat.completion.chunk` SSE frames
//! * [`encode_response`] / [`error_body`] — a complete turn / an error, in
//!   the Chat dialect shape
//!
//! Porting notes (see the sibling `anthropic_messages` module): bodies are
//! built in the Python's key order, `Any` → [`serde_json::Value`], and the
//! Python's `_defer`/`_flush_deferred` buffering is ported verbatim because
//! it is a wire-order guarantee (prose must not land between two parallel
//! `tool_calls` fragments).
//!
//! The codec is split across focused submodules; this module is the facade
//! that re-exports the public surface, so `wiwi_wire::openai_chat::*` paths
//! are unchanged.

mod decode;
mod encode;
mod error;
mod helpers;
mod stream;

#[cfg(test)]
mod tests;

/// Tracing target reported by this dialect's log events — the twin of the
/// Python module logger (`wiwi.wire.openai_chat`), kept stable now that the
/// code lives in submodules.
pub(crate) const TRACE_TARGET: &str = "wiwi_wire::openai_chat";

pub use decode::{decode_request, KNOWN_KEYS, TYPED_PASSTHROUGH};
pub use encode::encode_response;
pub use error::error_body;
pub use stream::{ChatStreamEncoder, MAX_DEFERRED_CHARS};
