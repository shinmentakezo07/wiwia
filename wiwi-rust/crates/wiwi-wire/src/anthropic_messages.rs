//! Port of `wiwi/wire/anthropic_messages.py` — the Anthropic Messages wire
//! codec: `/v1/messages` decode + SSE encode (fsm_anthropic).
//!
//! Three public surfaces, mirroring the Python module:
//! * [`decode_request`] — Messages body → IR [`wiwi_ir::Request`]
//! * [`AnthropicStreamEncoder`] — IR deltas → Anthropic SSE events
//! * [`encode_response`] / [`error_body`] — a complete turn / an error, in
//!   the Messages dialect shape
//!
//! Porting notes:
//! * Python `dict[str, Any]` → `serde_json::Map<String, Value>`; `Any` →
//!   `serde_json::Value`. Bodies are built in the Python's key order
//!   (serde_json `preserve_order` is on), so frames are byte-compatible with
//!   the Python's `orjson` output (compact JSON).
//! * Python's `structlog` → `tracing`. Python's truthiness (`bool(x)`,
//!   `x or {}`) is a wire semantic and is ported as `py_truthy`.
//! * The Python `_text_delta`/`_think_delta`/… per-delta dict skeletons are a
//!   CPython allocation trick (reuse one dict, mutate two keys); in Rust each
//!   frame is built fresh and serialized once, which is already allocation
//!   -minimal for serde_json, so the skeleton fields are not ported.
//!
//! The codec is split across focused submodules; this module is the facade
//! that re-exports the public surface, so `wiwi_wire::anthropic_messages::*`
//! paths are unchanged.

mod decode;
mod encode;
mod error;
mod helpers;
mod stream;

#[cfg(test)]
mod tests;

/// Tracing target reported by this dialect's log events — the twin of the
/// Python module logger (`wiwi.wire.anthropic_messages`), kept stable now
/// that the code lives in submodules.
pub(crate) const TRACE_TARGET: &str = "wiwi_wire::anthropic_messages";

pub use decode::{decode_request, PASSTHROUGH_KEYS, READ_KEYS, TYPED_PASSTHROUGH};
pub use encode::{encode_response, stop_reason_out};
pub use error::{error_body, stream_error_type};
pub use stream::{AnthropicStreamEncoder, MAX_DEFERRED_CHARS};
