//! Port of `wiwi/core/` — the execution engine (`gateway`), shared error
//! recovery primitives (in the `wiwi-recovery` crate), and telemetry seams.

pub mod gateway;
pub mod state_machines;
pub mod telemetry;

pub use gateway::{
    accumulated_stream_usage, allow_unframed_for, build_log_event, estimate_request_tokens, flag,
    flatten_request_text, fmt_secs, media_tokens, merge_resume_context, prompt_includes_cached,
    pump_cancel_grace, speaks_messages, usage_fallback, Gateway, SharedCostEngine, StreamItem,
    StreamOutput,
};
