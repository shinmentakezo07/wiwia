//! Port of `wiwi/core/gateway.py` — the execution engine: one IR request
//! through router → adapter → HTTP, pumping IR deltas to the caller's wire
//! encoder. Surface-agnostic.
//!
//! Streaming shape: Python's `Gateway.stream` is an async generator that runs
//! the retry driver in one task while consuming a queue in another, both
//! sharing one `RequestContext`. Rust cannot hand a `&mut` to two tasks, so
//! each attempt runs on a forked context and the consumer folds those
//! contexts back at the end — the same fold the Python already performs for
//! mid-stream resume attempts (`merge_resume_context`, AUDIT #106).
//!
//! The engine is split across focused submodules in the gateway/ directory
//! (mirroring the sections of the Python file); this module is the facade
//! that re-exports the public surface, so wiwi_core::gateway::* paths are
//! unchanged.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use parking_lot::{Mutex as StdMutex, RwLock};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use wiwi_context::{RequestContext, Surface};
use wiwi_cost::{estimate_media_tokens, estimate_tokens_async, CostEngine};
use wiwi_ir as ir;
use wiwi_logging::events::LogEvent;
use wiwi_providers::base::{
    build_request_url, error_from_provider_status, scrub_credentials, status_for_key_pool,
    ProviderAdapter, ProviderKeyRef, WiwiError,
};
use wiwi_providers::registry::fresh_adapter;
use wiwi_recovery::parse_retry_after;
use wiwi_router::deployment::Deployment;
use wiwi_router::key::{FailoverMode, ProviderKey};
use wiwi_router::retries::{deployment_scoped_failure, execute_with_retries, BoxCallFut, CallOne};
use wiwi_router::router::Router;
use wiwi_streaming::coalesce::DeltaCoalescer;
use wiwi_streaming::deltas as dl;
use wiwi_streaming::loopdetect::LoopDetector;
use wiwi_streaming::resume::{build_continuation_messages, fold_thinking_parts, StreamTape};
use wiwi_streaming::sse::LineSSEParser;
use wiwi_streaming::validation::validate_tool_args;

use crate::telemetry::{context_of, span_to_any, Span, Tracer};

mod callone;
mod complete;
mod helpers;
mod pricing;
mod pump;
mod spans;
mod stream;
mod transport;
mod types;
mod usage;
mod via_stream;

#[cfg(test)]
mod gateway_gap_tests;
#[cfg(test)]
mod tests;

pub use helpers::{
    allow_unframed_for, error_message_for_log, flag, fmt_secs, prompt_includes_cached,
    pump_cancel_grace, py_round, speaks_messages, transport_message, UNFRAMED_STREAM_PROVIDERS,
};
pub use types::{Gateway, HttpPoolLimits, RefreshHook, SharedCostEngine, StreamItem, StreamOutput};
pub use usage::{
    accumulated_stream_usage, build_log_event, estimate_request_tokens, flatten_request_text,
    media_tokens, merge_resume_context, usage_fallback,
};

// Internal seams shared between the submodules and the in-crate tests.
pub(crate) use callone::{
    mirror_advisory_metadata, prior_attempt_count, snapshot_ctx, CompleteCallOne, StreamCallOne,
};
pub(crate) use helpers::{merge_advisory_arrays, record_translation_warnings, truthy};
pub(crate) use spans::{attempt_span, AttemptSpanGuard, PumpSpan, ReadyGuard};
pub(crate) use transport::*;
pub(crate) use types::PumpHandle;
pub(crate) use usage::delta_has_content;
pub(crate) use via_stream::*;
