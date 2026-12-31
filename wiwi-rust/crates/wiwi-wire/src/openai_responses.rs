//! Port of `wiwi/wire/openai_responses.py` — OpenAI Responses wire codec:
//! `/v1/responses` decode + stream events (`docs/CORE.md` §7.2 fsm_responses).
//!
//! State lives in the server's response store: the surface loads a stored
//! response's output items, hands them to [`decode_request`] as
//! `previous_output` (or to [`with_history`] to rewrite the body), and the
//! codec stays the pure translation layer.
//!
//! Porting notes:
//! * Python's `ctx: RequestContext` parameter on `encode_response` is unused
//!   by the codec and is dropped here (the wire crate does not depend on the
//!   context crate); everything else follows the Python signatures 1:1.
//! * Python's `dict[str, Any]` → `serde_json::Map<String, Value>`; bodies are
//!   built in the same key order the Python builds them (preserve_order).
//! * `ResponsesStreamEncoder::feed` returns `Vec<u8>` — an EMPTY vec is the
//!   Python `None` return. The terminal frame method is
//!   [`ResponsesStreamEncoder::completed`] (Python `_completed`); this surface
//!   has no `final_frame` — the caller emits `response.completed` via
//!   `completed()` after the delta loop.
//! * The streaming contract (binding): encoders never defend against illegal
//!   delta sequences; `UsageFinal` may repeat and may precede the last content
//!   delta — buffered last-write-wins, emitted once from the terminal frame.
//!
//! The codec is split across focused submodules; this module is the facade
//! that re-exports the public surface, so `wiwi_wire::openai_responses::*`
//! paths are unchanged.

mod decode;
mod encode;
mod error;
mod helpers;
mod stream;

#[cfg(test)]
mod tests;

/// Tracing target reported by this dialect's log events — the twin of the
/// Python module logger (`wiwi.wire.openai_responses`), kept stable now that
/// the code lives in submodules.
pub(crate) const TRACE_TARGET: &str = "wiwi_wire::openai_responses";

pub use decode::{decode_request, load_args, with_history, TYPED_PASSTHROUGH};
pub use encode::{
    builtin_call_item, builtin_is_tool_search, builtin_query, builtin_query_for, encode_response,
    function_call_item, incomplete_reason, message_item, message_item_id, query_from_args,
    reasoning_item, response_obj, usage_obj,
};
pub use error::error_body;
pub use stream::{DeferredEntry, ResponsesStreamEncoder, ToolCallState, MAX_DEFERRED_CHARS};
