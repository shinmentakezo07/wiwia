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

/// Shared, admin-mutable price table.
pub type SharedCostEngine = Arc<RwLock<CostEngine>>;

/// Port of `_flag` — record an advisory tool-args violation on the context.
pub fn flag(ctx: &mut RequestContext, msg: impl Into<String>) {
    let bucket = ctx
        .metadata
        .entry("tool_args_violations".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(list) = bucket.as_array_mut() {
        list.push(Value::String(msg.into()));
    }
}

/// Port of `_record_translation_warnings`.
fn record_translation_warnings(ctx: &mut RequestContext, adapter: &mut dyn ProviderAdapter) {
    for msg in adapter.take_warnings() {
        let bucket = ctx
            .metadata
            .entry("translation_warnings".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(list) = bucket.as_array_mut() {
            list.push(Value::String(msg));
        }
    }
}

/// Port of `_error_message_for_log`.
pub fn error_message_for_log(err: Option<&WiwiError>) -> String {
    match err {
        Some(e) if !e.message.is_empty() => {
            scrub_credentials(&e.message).chars().take(2000).collect()
        }
        _ => String::new(),
    }
}

/// Providers whose upstream answers a "streaming" request with one whole JSON
/// object per line rather than framed SSE (`data:` / `event:` framing).
pub const UNFRAMED_STREAM_PROVIDERS: &[&str] = &["opencode"];

/// Port of `_allow_unframed_for`.
pub fn allow_unframed_for(provider_type: &str) -> bool {
    UNFRAMED_STREAM_PROVIDERS.contains(&provider_type)
}

/// Port of `_speaks_messages`.
pub fn speaks_messages(dep: &Deployment) -> bool {
    match dep.provider.provider_type.as_str() {
        "anthropic" => true,
        "opencode" => {
            wiwi_providers::opencode_adapter::route_for_model(&dep.model_id)
                == wiwi_providers::opencode_adapter::Route::Messages
        }
        _ => false,
    }
}

/// Port of `prompt_includes_cached`.
pub fn prompt_includes_cached(dep: &Deployment) -> bool {
    !speaks_messages(dep)
}

/// Port of `_fmt_secs`.
pub fn fmt_secs(seconds: f64) -> String {
    if seconds >= 10.0 {
        format!("{seconds:.0}")
    } else {
        format!("{seconds:.1}")
    }
}

/// Port of `_transport_message`.
pub fn transport_message(e: &reqwest::Error) -> String {
    let detail = e.to_string();
    let detail = detail.trim();
    let kind = if e.is_timeout() {
        "TimeoutError"
    } else if e.is_connect() {
        "ConnectError"
    } else if e.is_body() {
        "ReadError"
    } else {
        "TransportError"
    };
    if detail.is_empty() {
        format!("upstream {kind}")
    } else {
        format!("upstream {kind}: {detail}")
    }
}

/// The failure a pump records before it returns: (message, kind, status,
/// etype, note, price).
type PumpFailure = (String, String, Option<i64>, Option<String>, bool, bool);

/// Port of `pump_cancel_grace`.
pub fn pump_cancel_grace(grace_drain_s: f64) -> f64 {
    grace_drain_s.max(1.0)
}

/// Port of `_attempt_span`: open the client span for one upstream attempt,
/// publish it on `ctx.attempt_span` so `_headers` can propagate its
/// `traceparent`, and return the `Span` handle for closing.
/// `attempt_offset` accounts for prior attempts recorded outside `ctx.attempts`
/// (pump tasks run on forked contexts whose local `attempts` vec starts empty).
fn attempt_span(dep: &Deployment, ctx: &mut RequestContext, attempt_offset: usize) -> Span {
    let tracer = Tracer::global();
    let span = tracer.open(
        "wiwi.upstream",
        Some("client"),
        context_of(&ctx.span).as_ref(),
        &[
            (
                "wiwi.deployment",
                json!(format!("{}/{}", dep.group, dep.model_id)),
            ),
            ("wiwi.provider", json!(dep.provider.provider_type)),
            (
                "wiwi.attempt",
                json!(ctx.attempts.len() + attempt_offset + 1),
            ),
        ],
    );
    ctx.attempt_span = if tracer.is_active() {
        Some(span_to_any(&span))
    } else {
        None
    };
    span
}

/// Port of `_end_attempt_span`: clear `ctx.attempt_span` and close the span
/// with the LAST attempt record appended since `before` (a 401-refresh retry
/// appends two records; the second is the attempt's final outcome).
fn end_attempt_span(span: Option<Span>, ctx: &mut RequestContext, before: usize) {
    ctx.attempt_span = None;
    let Some(span) = span else { return };
    let record = ctx.attempts.get(before..).and_then(<[_]>::last);
    let ok = record
        .map(|r| r.status == "ok" || r.status == "ok_after_refresh")
        .unwrap_or(true);
    Tracer::global().close(
        &span,
        if ok { None } else { Some(500) },
        &[
            (
                "wiwi.attempt_status",
                record.map(|r| json!(r.status)).unwrap_or(Value::Null),
            ),
            (
                "wiwi.latency_ms",
                record.map(|r| json!(r.latency_ms)).unwrap_or(Value::Null),
            ),
        ],
    );
}

/// Owns the per-attempt `inflight` slot, attempt span, and (for pumps) the
/// admission slot release so normal, error, and cancelled/abort exits all
/// run the Python `finally` bookkeeping synchronously.
struct AttemptSpanGuard {
    dep: Arc<Deployment>,
    request_id: Option<String>,
    span: Option<Span>,
    active: bool,
}

impl AttemptSpanGuard {
    fn finish(mut self, ctx: &mut RequestContext, before: usize) {
        self.active = false;
        self.dep.decrement_inflight();
        if self.span.is_some() {
            end_attempt_span(self.span.take(), ctx, before);
        }
        if let Some(rid) = self.request_id.as_deref() {
            self.dep.release_slot(rid);
        }
    }
}

impl Drop for AttemptSpanGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.dep.decrement_inflight();
        if let Some(span) = self.span.take() {
            // Unwind/cancellation fallback without access to `ctx.attempts`:
            // close without outcome attributes (record-less close).
            Tracer::global().close(&span, None, &[]);
        }
        if let Some(rid) = self.request_id.as_deref() {
            self.dep.release_slot(rid);
        }
    }
}

/// Guarantees the pump's `ready` one-shot always receives a value, even on an
/// early return or panic that missed an explicit notification (Python
/// `_pump_once`'s `finally` ready safety net).
struct ReadyGuard(Option<oneshot::Sender<Option<WiwiError>>>);

impl ReadyGuard {
    fn send(&mut self, err: Option<WiwiError>) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(err);
        }
    }
}

impl Drop for ReadyGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(Some(WiwiError::retryable(
                502,
                "api_connection_error",
                "upstream produced no output",
            )));
        }
    }
}

/// How a pump task relates to the `wiwi.upstream` attempt span: stream pumps
/// open and close their own span (`Own`); a force-stream reassembly pump runs
/// INSIDE the outer `_call` attempt and inherits its span (`Inherit`).
#[derive(Clone, Copy)]
enum PumpSpan {
    Own {
        attempt_offset: usize,
    },
    #[cfg(test)]
    Inherit,
}

/// Connection-pool limits mirroring Python's `httpx.Limits` configuration.
///
/// `reqwest` exposes no total `max_connections` cap; `max_connections` is kept
/// for parity with Python's `HttpPoolLimits` and `max_keepalive_connections`
/// caps idle keep-alive sockets per host via `pool_max_idle_per_host`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HttpPoolLimits {
    pub max_connections: usize,
    pub max_keepalive_connections: usize,
    pub keepalive_expiry_s: f64,
}

impl Default for HttpPoolLimits {
    fn default() -> Self {
        Self {
            max_connections: 200,
            max_keepalive_connections: 40,
            keepalive_expiry_s: 30.0,
        }
    }
}

/// Merge a (pump / resumed) context back into the originating request.
/// Port of `merge_resume_context`.
pub fn merge_resume_context(origin: &mut RequestContext, resumed: Option<&RequestContext>) {
    let Some(resumed) = resumed else { return };
    origin.attempts.extend(resumed.attempts.iter().cloned());
    if let Some(ru) = resumed.usage.as_ref() {
        match origin.usage.as_mut() {
            None => origin.usage = Some(ru.clone()),
            Some(ou) => {
                ou.prompt_tokens += ru.prompt_tokens;
                ou.completion_tokens += ru.completion_tokens;
                ou.cached_tokens += ru.cached_tokens;
                ou.reasoning_tokens += ru.reasoning_tokens;
                ou.cache_creation_tokens += ru.cache_creation_tokens;
                // A merged total that includes ANY estimated tokens is itself
                // an estimate (AUDIT #131).
                ou.estimated = ou.estimated || ru.estimated;
            }
        }
    }
    origin.cost += resumed.cost;
    origin.cache_hit = origin.cache_hit || resumed.cache_hit;
    if let Some(su) = resumed.stream_usage.as_ref() {
        origin.stream_usage = Some(match origin.stream_usage.take() {
            None => su.clone(),
            Some(ou_su) => dl::UsageFinal {
                prompt: ou_su.prompt + su.prompt,
                cached: ou_su.cached + su.cached,
                reasoning: ou_su.reasoning + su.reasoning,
                output: ou_su.output + su.output,
                cache_creation: ou_su.cache_creation + su.cache_creation,
                estimated: ou_su.estimated || su.estimated,
                cost: ou_su.cost + su.cost,
                cached_in_prompt: ou_su.cached_in_prompt.or(su.cached_in_prompt),
            },
        });
    }
    // Advisory channels are per-REQUEST, not per-attempt; deduped because both
    // attempts usually translate the same request (AUDIT #535).
    for key in ["translation_warnings", "tool_args_violations"] {
        let Some(Value::Array(extra)) = resumed.metadata.get(key) else {
            continue;
        };
        if extra.is_empty() {
            continue;
        }
        let bucket = origin
            .metadata
            .entry(key.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(list) = bucket.as_array_mut() {
            for msg in extra {
                if !list.contains(msg) {
                    list.push(msg.clone());
                }
            }
        }
    }
    // Dollars saved by prompt caching are a per-attempt figure; the log reports
    // one total, so they add (AUDIT #536).
    if let Some(savings) = resumed
        .metadata
        .get("cache_savings")
        .and_then(Value::as_f64)
        .filter(|s| *s != 0.0)
    {
        let prior = origin
            .metadata
            .get("cache_savings")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        origin
            .metadata
            .insert("cache_savings".to_string(), json!(prior + savings));
    }
    // Keep the originating log's provider/key attribution.
    if origin.deployment.is_none() {
        origin.deployment = resumed.deployment.clone();
    }
    if origin.provider_key.is_none() {
        origin.provider_key = resumed.provider_key.clone();
    }
    if origin.stream_start_usage.is_none() {
        origin.stream_start_usage = resumed.stream_start_usage.clone();
    }
}

/// Port of `accumulated_stream_usage` — the usage block the client should be
/// sent for *ctx*, resumed attempts included.
pub fn accumulated_stream_usage(
    ctx: &RequestContext,
    pending: &[RequestContext],
) -> Option<dl::UsageFinal> {
    let mut total: Option<dl::UsageFinal> = None;
    for source in std::iter::once(ctx).chain(pending.iter()) {
        let Some(u) = source.usage.as_ref() else {
            continue;
        };
        total = Some(match total {
            None => dl::UsageFinal {
                prompt: u.prompt_tokens,
                cached: u.cached_tokens,
                reasoning: u.reasoning_tokens,
                output: u.completion_tokens,
                cache_creation: u.cache_creation_tokens,
                estimated: u.estimated,
                cost: source.cost,
                cached_in_prompt: u.cached_in_prompt,
            },
            Some(t) => dl::UsageFinal {
                prompt: t.prompt + u.prompt_tokens,
                cached: t.cached + u.cached_tokens,
                reasoning: t.reasoning + u.reasoning_tokens,
                output: t.output + u.completion_tokens,
                cache_creation: t.cache_creation + u.cache_creation_tokens,
                estimated: t.estimated || u.estimated,
                cost: t.cost + source.cost,
                cached_in_prompt: t.cached_in_prompt.or(u.cached_in_prompt),
            },
        });
    }
    total
}

/// Port of `flatten_request_text`.
pub fn flatten_request_text(ctx: &RequestContext) -> String {
    fn non_empty(s: &Option<String>) -> Option<String> {
        s.as_deref().filter(|v| !v.is_empty()).map(str::to_string)
    }
    let mut out: Vec<String> = Vec::new();
    for m in &ctx.ir_req.messages {
        for p in &m.parts {
            match p {
                ir::Part::Text(t) => out.push(t.text.clone()),
                ir::Part::ToolResult(r) => {
                    out.push(r.content.clone());
                    for img in &r.images {
                        out.push(
                            non_empty(&img.url)
                                .or_else(|| non_empty(&img.file_id))
                                .unwrap_or_default(),
                        );
                    }
                }
                ir::Part::Thinking(t) => out.push(t.text.clone()),
                ir::Part::ToolUse(t) => {
                    out.push(t.name.clone());
                    out.push(
                        non_empty(&t.raw_args)
                            .unwrap_or_else(|| Value::Object(t.args.clone()).to_string()),
                    );
                }
                ir::Part::Image(img) => out.push(
                    non_empty(&img.url)
                        .or_else(|| non_empty(&img.file_id))
                        .unwrap_or_default(),
                ),
                ir::Part::Document(d) => {
                    out.push(
                        non_empty(&d.url)
                            .or_else(|| non_empty(&d.name))
                            .unwrap_or_default(),
                    );
                    out.push(d.context.clone().unwrap_or_default());
                }
                ir::Part::Audio(_) => {}
            }
        }
    }
    for t in &ctx.ir_req.tools {
        out.push(t.name.clone());
        out.push(t.description.clone());
        if !t.parameters_json_schema.is_empty() {
            out.push(Value::Object(t.parameters_json_schema.clone()).to_string());
        }
    }
    out.join(" ")
}

/// Port of `media_tokens`.
pub fn media_tokens(ctx: &RequestContext) -> i64 {
    let mut total = 0;
    for m in &ctx.ir_req.messages {
        for p in &m.parts {
            match p {
                ir::Part::Image(img) => {
                    if let Some(b64) = img.b64.as_ref().filter(|b| !b.is_empty()) {
                        total += estimate_media_tokens(b64.len() as i64, &img.mime);
                    }
                }
                ir::Part::Document(d) => {
                    if let Some(b64) = d.b64.as_ref().filter(|b| !b.is_empty()) {
                        total += estimate_media_tokens(b64.len() as i64, &d.mime);
                    }
                }
                ir::Part::ToolResult(r) => {
                    for img in &r.images {
                        if let Some(b64) = img.b64.as_ref().filter(|b| !b.is_empty()) {
                            total += estimate_media_tokens(b64.len() as i64, &img.mime);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    total
}

/// Port of `estimate_request_tokens`.
pub async fn estimate_request_tokens(ctx: &RequestContext, model: Option<&str>) -> i64 {
    let text = flatten_request_text(ctx);
    estimate_tokens_async(text, model.map(str::to_string)).await + media_tokens(ctx)
}

/// Port of `usage_fallback`.
pub async fn usage_fallback(
    ctx: &RequestContext,
    dep: &Deployment,
    real: &dl::UsageFinal,
    text_len: usize,
) -> dl::UsageFinal {
    let reported = ctx
        .stream_start_usage
        .as_ref()
        .filter(|r| r.prompt > 0)
        .cloned();
    let est_prompt = match &reported {
        None => estimate_request_tokens(ctx, Some(&dep.model_id)).await,
        Some(_) => 0,
    };
    dl::UsageFinal {
        prompt: reported.as_ref().map(|r| r.prompt).unwrap_or(est_prompt),
        cached: if real.cached != 0 {
            real.cached
        } else {
            reported.as_ref().map(|r| r.cached).unwrap_or(0)
        },
        reasoning: real.reasoning,
        output: if real.output != 0 {
            real.output
        } else {
            (text_len as i64 / 4).max(1)
        },
        cache_creation: if real.cache_creation != 0 {
            real.cache_creation
        } else {
            reported.as_ref().map(|r| r.cache_creation).unwrap_or(0)
        },
        estimated: true,
        cost: 0.0,
        cached_in_prompt: real.cached_in_prompt,
    }
}

/// True when *d* carries actual model output, not just a control frame.
///
/// Empty content deltas are emitted by some providers (Anthropic
/// `signature_delta` → `ThinkingDelta("")`, Gemini empty text parts). They
/// must not stamp the first/last-token timers: TTFT would be recorded before
/// the model produced a token, and an empty tail frame would widen the
/// generation window used for TPS.
fn delta_has_content(d: &dl::IRStreamDelta) -> bool {
    match d {
        dl::IRStreamDelta::TextDelta(t) => !t.text.is_empty(),
        dl::IRStreamDelta::ThinkingDelta(t) => {
            !t.text.is_empty()
                || t.data.as_deref().is_some_and(|s| !s.is_empty())
                || t.encrypted_content
                    .as_deref()
                    .is_some_and(|s| !s.is_empty())
        }
        dl::IRStreamDelta::ToolCallOpen(_) => true,
        _ => false,
    }
}

/// Port of `build_log_event`.
pub fn build_log_event(ctx: &RequestContext) -> LogEvent {
    let latency_ms = ctx.started.elapsed().as_secs_f64() * 1000.0;
    let ttft = ctx
        .first_token_at
        .map(|t| (t.duration_since(ctx.started)).as_secs_f64() * 1000.0)
        .unwrap_or(0.0);
    let stream_secs = match (ctx.first_token_at, ctx.last_token_at) {
        (Some(f), Some(l)) if l > f => l.duration_since(f).as_secs_f64(),
        _ => 0.0,
    };
    let u = ctx.usage.as_ref();
    let mut tps = 0.0;
    if let Some(u) = u {
        if u.completion_tokens > 0 && stream_secs > 0.05 {
            tps = u.completion_tokens as f64 / stream_secs;
        }
    }
    let (key_alias, key_id) = match ctx
        .auth
        .as_ref()
        .and_then(|a| a.downcast_ref::<wiwi_auth::AuthInfo>())
    {
        Some(auth) => (auth.alias.clone(), auth.key_id.clone()),
        None => (String::new(), String::new()),
    };
    let deployment = wiwi_context::downcast::<Deployment>(&ctx.deployment);
    // `_call_once` stores the picked pool member as its key reference (the
    // Python keeps the `ProviderKey` object); read the label off whichever
    // shape the call site put there.
    let provider_key =
        wiwi_context::downcast::<wiwi_providers::base::ProviderKeyRef>(&ctx.provider_key)
            .map(|k| k.label.clone())
            .or_else(|| {
                wiwi_context::downcast::<ProviderKey>(&ctx.provider_key).map(|k| k.label.clone())
            });
    let error = wiwi_context::downcast::<WiwiError>(&ctx.error);
    let attempts: Vec<Map<String, Value>> = ctx
        .attempts
        .iter()
        .map(|a| {
            let mut m = Map::new();
            m.insert("deployment".into(), json!(a.deployment));
            m.insert("provider".into(), json!(a.provider));
            m.insert("key".into(), json!(a.provider_key_label));
            m.insert("status".into(), json!(a.status));
            m.insert("latency_ms".into(), json!(a.latency_ms));
            m.insert("model_id".into(), json!(a.model_id));
            m
        })
        .collect();
    LogEvent {
        ts: wiwi_recovery::wall_clock(),
        request_id: ctx.request_id.clone(),
        surface: ctx.surface.as_str().to_string(),
        key_alias,
        key_id,
        model_group: ctx.group.clone().unwrap_or_default(),
        provider: deployment
            .as_ref()
            .map(|d| d.provider.name.clone())
            .unwrap_or_default(),
        provider_key_label: provider_key.unwrap_or_default(),
        status: ctx.status as i64,
        error_code: error.as_ref().map(|e| e.etype.clone()).unwrap_or_default(),
        error_message: error_message_for_log(error.as_deref()),
        tok_in: u.map(|u| u.prompt_tokens).unwrap_or(0),
        tok_cached: u.map(|u| u.cached_tokens).unwrap_or(0),
        tok_cache_creation: u.map(|u| u.cache_creation_tokens).unwrap_or(0),
        tok_reasoning: u.map(|u| u.reasoning_tokens).unwrap_or(0),
        tok_out: u.map(|u| u.completion_tokens).unwrap_or(0),
        usage_estimated: u.map(|u| u.estimated).unwrap_or(false),
        tps: py_round(tps, 2),
        ttft_ms: py_round(ttft, 1),
        latency_ms: py_round(latency_ms, 1),
        cost: ctx.cost,
        was_stream: ctx.ir_req.stream,
        cache_hit: ctx.cache_hit,
        cache_savings: ctx
            .metadata
            .get("cache_savings")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        response_cache_hit: ctx
            .metadata
            .get("response_cache_hit")
            .map(truthy)
            .unwrap_or(false),
        translation_warnings: ctx
            .metadata
            .get("translation_warnings")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        attempts,
        request_body: ctx.metadata.get("request_body").cloned(),
        response_body: ctx.metadata.get("response_body").cloned(),
        ..Default::default()
    }
}

/// Python's `round(value, places)` (ties to even, exact string rounding).
pub fn py_round(value: f64, places: usize) -> f64 {
    format!("{value:.places$}").parse::<f64>().unwrap_or(value)
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// A streaming item: a decoded IR delta, or a pre-encoded frame (SSE
/// keep-alive `ping`).
#[derive(Debug, Clone)]
pub enum StreamItem {
    Delta(dl::IRStreamDelta),
    Frame(Vec<u8>),
}

/// The consumer side of [`Gateway::stream`].
pub struct StreamOutput {
    pub rx: mpsc::Receiver<StreamItem>,
    /// Joins to the finished context (usage, cost, attempts, metadata).
    pub handle: JoinHandle<RequestContext>,
    /// Advisory metadata written by the pump before its first body line, so
    /// callers building SSE response headers see translation warnings without
    /// waiting for the whole pump to finish (`StreamOutput` runs on forked
    /// contexts whose metadata merges at stream end).
    pub live_metadata: Arc<StdMutex<Map<String, Value>>>,
}

/// On-demand 401 token refresh hook: `(provider, key label) -> rotated?`.
pub type RefreshHook =
    Arc<dyn Fn(String, String) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

/// A running stream pump (resolves to the pump's final context).
struct PumpHandle {
    task: JoinHandle<RequestContext>,
}

/// Port of `Gateway`.
pub struct Gateway {
    pub router: Arc<Router>,
    pub cost: SharedCostEngine,
    pub drop_params: bool,
    client: reqwest::Client,
    refresh_hooks: StdMutex<HashMap<String, RefreshHook>>,
}

impl Gateway {
    pub fn new(router: Arc<Router>, cost: SharedCostEngine, drop_params: bool) -> Arc<Gateway> {
        Self::with_http_limits(router, cost, drop_params, HttpPoolLimits::default())
    }

    pub fn with_http_limits(
        router: Arc<Router>,
        cost: SharedCostEngine,
        drop_params: bool,
        limits: HttpPoolLimits,
    ) -> Arc<Gateway> {
        let expiry = limits.keepalive_expiry_s.max(1.0);
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(limits.max_keepalive_connections)
            .pool_idle_timeout(Duration::from_secs_f64(expiry))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Arc::new(Gateway {
            router,
            cost,
            drop_params,
            client,
            refresh_hooks: StdMutex::new(HashMap::new()),
        })
    }

    /// Install a provider-type-keyed on-demand refresh hook (e.g. "hermes").
    pub fn set_refresh_hook(&self, provider_type: &str, hook: RefreshHook) {
        self.refresh_hooks
            .lock()
            .insert(provider_type.to_string(), hook);
    }

    fn resolve_refresh_hook(&self, dep: &Deployment) -> Option<RefreshHook> {
        self.refresh_hooks
            .lock()
            .get(&dep.provider.provider_type)
            .cloned()
    }

    fn deployment_params(&self, dep: &Deployment, ctx: &RequestContext) -> Map<String, Value> {
        let mut params = Map::new();
        params.insert("max_tokens".to_string(), json!(dep.max_tokens));
        params.insert(
            "extra_body".to_string(),
            Value::Object(dep.extra_body.clone()),
        );
        params.insert("drop_params".to_string(), json!(self.drop_params));
        params.insert("prompt_cache".to_string(), json!(dep.prompt_cache));
        params.insert(
            "prompt_cache_min_tokens".to_string(),
            json!(dep.prompt_cache_min_tokens),
        );
        params.insert(
            "opencode_free_tier_cloak".to_string(),
            json!(dep.opencode_free_tier_cloak),
        );
        params.insert(
            "provider_type".to_string(),
            json!(dep.provider.provider_type),
        );
        params.insert("session_id".to_string(), json!(ctx.session_id));
        params
    }

    /// Port of `Gateway._headers`.
    fn headers(
        &self,
        adapter: &dyn ProviderAdapter,
        key: &ProviderKeyRef,
        dep: &Deployment,
        ctx: Option<&RequestContext>,
    ) -> HashMap<String, String> {
        let mut headers = adapter.headers(key);
        headers.extend(dep.provider.extra_headers.clone());
        headers.extend(dep.extra_headers.clone());
        if let Some(ctx) = ctx {
            if !ctx.forward_headers.is_empty() && speaks_messages(dep) {
                headers.extend(ctx.forward_headers.clone());
            }
            // W3C propagation last (including the 401-refresh header rebuild).
            for (k, v) in Tracer::global().propagation_headers(&ctx.attempt_span) {
                headers.insert(k, v);
            }
        }
        headers
    }

    fn note_attempt(
        ctx: &mut RequestContext,
        dep: &Deployment,
        key: &ProviderKeyRef,
        status: &str,
        latency_ms: i64,
    ) {
        ctx.note_attempt(
            format!("{}/{}", dep.group, dep.model_id),
            dep.provider.name.clone(),
            key.label.clone(),
            status,
            latency_ms,
            "",
            dep.model_id.clone(),
        );
    }

    /// Port of `_log_attempt`.
    fn log_attempt(
        &self,
        ctx: &RequestContext,
        dep: &Deployment,
        key: &ProviderKeyRef,
        status: &str,
        latency_ms: i64,
    ) {
        self.router.log_proxy_event(
            "info",
            &format!(
                "{} on {}/{} [{}/{}] in {}ms",
                if status == "ok" { "ok" } else { status },
                dep.group,
                dep.model_id,
                dep.provider.name,
                key.label,
                latency_ms
            ),
            &ctx.request_id,
        );
    }

    /// Port of `_log_upstream_refusal`.
    fn log_upstream_refusal(err: &WiwiError, dep: &Deployment) {
        tracing::debug!(
            provider = %dep.provider.name,
            model = %dep.model_id,
            status = err.status,
            wiwi_etype = %err.etype,
            upstream_type = err.upstream_type.as_deref().unwrap_or("-"),
            retryable = err.retryable,
            "upstream_refused"
        );
    }

    /// Port of `Gateway.complete`.
    pub async fn complete(
        self: &Arc<Self>,
        ctx: &mut RequestContext,
    ) -> Result<ir::AssistantTurn, WiwiError> {
        execute_with_retries(&self.router, ctx, &CompleteCallOne { gw: self.clone() }).await
    }

    /// Port of `Gateway._call`.
    async fn call(
        self: &Arc<Self>,
        dep: Arc<Deployment>,
        key: ProviderKeyRef,
        ctx: &mut RequestContext,
    ) -> Result<ir::AssistantTurn, WiwiError> {
        // Inflight covers the full upstream round-trip here; for streams the
        // pump owns it until the last delta.
        dep.increment_inflight();
        let before = ctx.attempts.len();
        let span = attempt_span(&dep, ctx, 0);
        let guard = AttemptSpanGuard {
            dep: dep.clone(),
            request_id: None,
            span: Some(span),
            active: true,
        };
        let result = self.call_once(dep.clone(), key, ctx).await;
        guard.finish(ctx, before);
        result
    }

    /// Port of `Gateway._call_once`.
    async fn call_once(
        self: &Arc<Self>,
        dep: Arc<Deployment>,
        key: ProviderKeyRef,
        ctx: &mut RequestContext,
    ) -> Result<ir::AssistantTurn, WiwiError> {
        // Private adapter: adapters stash per-request decode state that is read
        // back after the request await.
        let mut adapter = fresh_adapter(&dep.provider.provider_type).ok_or_else(|| {
            WiwiError::new(
                400,
                "invalid_request_error",
                format!(
                    "no adapter for provider type '{}'",
                    dep.provider.provider_type
                ),
            )
        })?;
        // Streaming-only upstream: pump SSE inline and reassemble an
        // AssistantTurn for the non-streaming caller.
        if adapter.force_stream() {
            return self
                .complete_via_stream(dep, key, ctx, adapter.as_mut())
                .await;
        }
        ctx.deployment = Some(dep.clone());
        ctx.provider_key = Some(Arc::new(key.clone()));
        let params = self.deployment_params(&dep, ctx);
        let url = build_request_url(
            adapter.as_ref(),
            &dep.provider.base_url,
            &dep.model_id,
            &dep.provider.provider_type,
            false,
            &key,
        );
        let body = adapter.encode_request(&ctx.ir_req, &dep.model_id, &params);
        adapter.set_tool_context(&body);
        record_translation_warnings(ctx, adapter.as_mut());
        let headers = self.headers(adapter.as_ref(), &key, &dep, Some(ctx));
        let timeout = dep.timeout.unwrap_or(dep.provider.timeout_s).max(0.001);
        let t0 = std::time::Instant::now();
        let resp = match self
            .client
            .post(&url)
            .headers(to_header_map(&headers))
            .json(&Value::Object(body.clone()))
            .timeout(Duration::from_secs_f64(timeout))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let latency = t0.elapsed().as_millis() as i64;
                let name = transport_exc_name(&e, false);
                Self::note_attempt(ctx, &dep, &key, name, latency);
                self.log_attempt(ctx, &dep, &key, name, latency);
                return Err(transport_error(&e));
            }
        };
        let status = resp.status().as_u16();
        if status != 200 {
            let header_retry_after = resp_retry_after(&resp);
            // httpx's `client.post` reads the full body inside its transport
            // `try`; a body read failure is a TransportError, not `http_<status>`
            // with an empty body.
            let body_text = match resp.text().await {
                Ok(t) => t,
                Err(e) => {
                    let latency = t0.elapsed().as_millis() as i64;
                    let name = transport_exc_name(&e, true);
                    Self::note_attempt(ctx, &dep, &key, name, latency);
                    self.log_attempt(ctx, &dep, &key, name, latency);
                    return Err(transport_error(&e));
                }
            };
            let latency = t0.elapsed().as_millis() as i64;
            Self::note_attempt(ctx, &dep, &key, &format!("http_{status}"), latency);
            self.log_attempt(ctx, &dep, &key, &format!("http_{status}"), latency);
            let mut err = error_from_provider_status(status, &body_text, &dep.provider.name);
            Self::log_upstream_refusal(&err, &dep);
            // On-demand token refresh: a 401 from an OAuth-backed provider
            // usually means the access token was rotated upstream.
            if let Some(hook) = self.resolve_refresh_hook(&dep) {
                if status == 401 && hook(dep.provider.name.clone(), key.label.clone()).await {
                    let live = dep.provider.get_key(&key.label);
                    let retry_key = live
                        .as_ref()
                        .map(|k| ProviderKeyRef::new(key.label.clone(), k.secret.clone()))
                        .unwrap_or_else(|| key.clone());
                    let retry_headers = self.headers(adapter.as_ref(), &retry_key, &dep, Some(ctx));
                    // Reuse the original encoded `body` (and outer `t0`) as
                    // Python does; only headers carry the rotated token.
                    match self
                        .client
                        .post(&url)
                        .headers(to_header_map(&retry_headers))
                        .json(&Value::Object(body))
                        .timeout(Duration::from_secs_f64(timeout))
                        .send()
                        .await
                    {
                        Ok(retry) => {
                            let retry_status = retry.status().as_u16();
                            if retry_status == 200 {
                                let retry_body = match retry.bytes().await {
                                    Ok(b) => b,
                                    Err(e) => {
                                        let retry_latency = t0.elapsed().as_millis() as i64;
                                        let name = transport_exc_name(&e, true);
                                        Self::note_attempt(ctx, &dep, &key, name, retry_latency);
                                        self.log_attempt(ctx, &dep, &key, name, retry_latency);
                                        return Err(WiwiError::retryable(
                                            502,
                                            "api_connection_error",
                                            transport_message(&e),
                                        ));
                                    }
                                };
                                let retry_latency = t0.elapsed().as_millis() as i64;
                                return self.decode_attempt(
                                    adapter.as_mut(),
                                    &dep,
                                    &key,
                                    ctx,
                                    retry_status,
                                    &retry_body,
                                    retry_latency,
                                    "ok_after_refresh",
                                );
                            }
                            let retry_retry_after = resp_retry_after(&retry);
                            let body_text = match retry.text().await {
                                Ok(t) => t,
                                Err(e) => {
                                    let retry_latency = t0.elapsed().as_millis() as i64;
                                    let name = transport_exc_name(&e, true);
                                    Self::note_attempt(ctx, &dep, &key, name, retry_latency);
                                    self.log_attempt(ctx, &dep, &key, name, retry_latency);
                                    return Err(WiwiError::retryable(
                                        502,
                                        "api_connection_error",
                                        transport_message(&e),
                                    ));
                                }
                            };
                            let retry_latency = t0.elapsed().as_millis() as i64;
                            Self::note_attempt(
                                ctx,
                                &dep,
                                &key,
                                &format!("http_{retry_status}"),
                                retry_latency,
                            );
                            self.log_attempt(
                                ctx,
                                &dep,
                                &key,
                                &format!("http_{retry_status}"),
                                retry_latency,
                            );
                            let mut err = error_from_provider_status(
                                retry_status,
                                &body_text,
                                &dep.provider.name,
                            );
                            Self::log_upstream_refusal(&err, &dep);
                            if retry_retry_after.is_some() {
                                err.retry_after = retry_retry_after;
                            }
                            return Err(err);
                        }
                        Err(e) => {
                            let retry_latency = t0.elapsed().as_millis() as i64;
                            let name = transport_exc_name(&e, false);
                            Self::note_attempt(ctx, &dep, &key, name, retry_latency);
                            self.log_attempt(ctx, &dep, &key, name, retry_latency);
                            // Python wraps refresh-retry transport failures in
                            // a fixed retryable 502 api_connection_error.
                            return Err(WiwiError::retryable(
                                502,
                                "api_connection_error",
                                transport_message(&e),
                            ));
                        }
                    }
                }
            }
            if header_retry_after.is_some() {
                err.retry_after = header_retry_after;
            }
            return Err(err);
        }
        let body = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                let latency = t0.elapsed().as_millis() as i64;
                let name = transport_exc_name(&e, true);
                Self::note_attempt(ctx, &dep, &key, name, latency);
                self.log_attempt(ctx, &dep, &key, name, latency);
                return Err(transport_error(&e));
            }
        };
        let latency = t0.elapsed().as_millis() as i64;
        self.decode_attempt(
            adapter.as_mut(),
            &dep,
            &key,
            ctx,
            status,
            &body,
            latency,
            "ok",
        )
    }

    /// Port of `Gateway._decode_attempt`. Decode BEFORE recording a success
    /// outcome: an undecodable 200 records `decode_error` (no latency append,
    /// no pricing) and returns the retryable 502 error.
    #[allow(clippy::too_many_arguments)]
    fn decode_attempt(
        &self,
        adapter: &mut dyn ProviderAdapter,
        dep: &Deployment,
        key: &ProviderKeyRef,
        ctx: &mut RequestContext,
        status: u16,
        body: &[u8],
        latency_ms: i64,
        success_status: &str,
    ) -> Result<ir::AssistantTurn, WiwiError> {
        match decode_guarded(adapter, status, body, &dep.provider.name) {
            Ok(turn) => {
                Self::note_attempt(ctx, dep, key, success_status, latency_ms);
                self.log_attempt(ctx, dep, key, success_status, latency_ms);
                dep.record_latency(latency_ms as f64);
                self.price(ctx, dep, &turn.usage);
                Ok(turn)
            }
            Err(err) => {
                Self::note_attempt(ctx, dep, key, "decode_error", latency_ms);
                self.log_attempt(ctx, dep, key, "decode_error", latency_ms);
                Err(err)
            }
        }
    }

    /// Port of `Gateway._complete_via_stream` (`gateway.py:843-1308`).
    ///
    /// Runs INLINE on the caller's `ctx` inside `_call`'s attempt span: never
    /// spawns the live-stream pump, never credits/cools keys or records
    /// deployment successes/failures itself (those belong once to
    /// `execute_with_retries`), and prices partial delivery into `ctx` before
    /// surfacing a mid-stream error.
    async fn complete_via_stream(
        &self,
        dep: Arc<Deployment>,
        key: ProviderKeyRef,
        ctx: &mut RequestContext,
        adapter: &mut dyn ProviderAdapter,
    ) -> Result<ir::AssistantTurn, WiwiError> {
        ctx.deployment = Some(dep.clone());
        ctx.provider_key = Some(Arc::new(key.clone()));
        let params = self.deployment_params(&dep, ctx);
        let url = build_request_url(
            adapter,
            &dep.provider.base_url,
            &dep.model_id,
            &dep.provider.provider_type,
            true,
            &key,
        );
        let body = adapter.encode_request(&ctx.ir_req, &dep.model_id, &params);
        adapter.set_tool_context(&body);
        record_translation_warnings(ctx, adapter);
        let headers = self.headers(adapter, &key, &dep, Some(ctx));
        let idle_s = self.router.settings.stream_idle_timeout_s;
        let t0 = std::time::Instant::now();
        let mut success_status = "ok";

        let mut resp = match self
            .client
            .post(&url)
            .headers(to_header_map(&headers))
            .json(&Value::Object(body.clone()))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let latency = t0.elapsed().as_millis() as i64;
                let name = transport_exc_name(&e, false);
                Self::note_attempt(ctx, &dep, &key, name, latency);
                self.log_attempt(ctx, &dep, &key, name, latency);
                return Err(via_stream_connect_transport_error(&e));
            }
        };
        if resp.status().as_u16() != 200 {
            let status = resp.status().as_u16();
            let header_ra = resp_retry_after(&resp);
            let raw = match resp.bytes().await {
                Ok(b) => String::from_utf8_lossy(&b).into_owned(),
                Err(e) => {
                    let latency = t0.elapsed().as_millis() as i64;
                    let name = transport_exc_name(&e, true);
                    Self::note_attempt(ctx, &dep, &key, name, latency);
                    self.log_attempt(ctx, &dep, &key, name, latency);
                    return Err(WiwiError::retryable(
                        502,
                        "api_connection_error",
                        format!("upstream {name}"),
                    ));
                }
            };
            let latency = t0.elapsed().as_millis() as i64;
            Self::note_attempt(ctx, &dep, &key, &format!("http_{status}"), latency);
            self.log_attempt(ctx, &dep, &key, &format!("http_{status}"), latency);
            let mut err = error_from_provider_status(status, &raw, &dep.provider.name);
            Self::log_upstream_refusal(&err, &dep);
            if header_ra.is_some() {
                err.retry_after = header_ra;
            }
            if status == 401 {
                if let Some(hook) = self.resolve_refresh_hook(&dep) {
                    if hook(dep.provider.name.clone(), key.label.clone()).await {
                        let live = dep.provider.get_key(&key.label);
                        let retry_key = live
                            .as_ref()
                            .map(|k| ProviderKeyRef::new(key.label.clone(), k.secret.clone()))
                            .unwrap_or_else(|| key.clone());
                        let retry_headers = self.headers(adapter, &retry_key, &dep, Some(ctx));
                        let retry_resp = self
                            .client
                            .post(&url)
                            .headers(to_header_map(&retry_headers))
                            .json(&Value::Object(body.clone()))
                            .send()
                            .await;
                        match retry_resp {
                            Ok(r) => {
                                if r.status().as_u16() == 200 {
                                    resp = r;
                                    success_status = "ok_after_refresh";
                                } else {
                                    let r_status = r.status().as_u16();
                                    let r_ra = resp_retry_after(&r);
                                    match r.bytes().await {
                                        Ok(rb) => {
                                            let r_raw = String::from_utf8_lossy(&rb).into_owned();
                                            let r_lat = t0.elapsed().as_millis() as i64;
                                            Self::note_attempt(
                                                ctx,
                                                &dep,
                                                &key,
                                                &format!("http_{r_status}"),
                                                r_lat,
                                            );
                                            self.log_attempt(
                                                ctx,
                                                &dep,
                                                &key,
                                                &format!("http_{r_status}"),
                                                r_lat,
                                            );
                                            return Err(retry_failure_error(
                                                r_status, &r_raw, r_ra, &dep,
                                            ));
                                        }
                                        Err(e) => {
                                            let r_lat = t0.elapsed().as_millis() as i64;
                                            let name = transport_exc_name(&e, true);
                                            Self::note_attempt(ctx, &dep, &key, name, r_lat);
                                            self.log_attempt(ctx, &dep, &key, name, r_lat);
                                            return Err(transport_error(&e));
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                let r_lat = t0.elapsed().as_millis() as i64;
                                let name = transport_exc_name(&e, false);
                                Self::note_attempt(ctx, &dep, &key, name, r_lat);
                                self.log_attempt(ctx, &dep, &key, name, r_lat);
                                return Err(WiwiError::retryable(
                                    502,
                                    "api_connection_error",
                                    transport_message(&e),
                                ));
                            }
                        }
                    } else {
                        return Err(err);
                    }
                } else {
                    return Err(err);
                }
            } else {
                return Err(err);
            }
        }

        let tool_schemas = tool_schemas(ctx);
        let loop_limit = if self.router.settings.stream_loop_detection {
            self.router.settings.stream_loop_limit
        } else {
            0
        };
        let mut loop_detector = LoopDetector::new(loop_limit);
        let mut parser = LineSSEParser::new(allow_unframed_for(&dep.provider.provider_type));
        let mut acc = ViaStreamTurnBuilder::default();
        let mut via_stream_saw_content = false;
        let mut lines = Box::pin(wiwi_streaming::sse::iter_sse_lines(resp.bytes_stream()));

        // Python's `_bill_partial`: price whatever was consumed so far into
        // `ctx` before returning a failure.
        macro_rules! bill_partial {
            () => {{
                let base = usage_final_of(&acc.usage);
                let text_len: usize = acc.text_parts.iter().map(|s| s.chars().count()).sum();
                let u = usage_fallback(ctx, &dep, &base, text_len).await;
                self.price_stream(ctx, &dep, &u);
            }};
        }

        let read_result: Result<(), WiwiError> = async {
            loop {
                let mut budget = if !via_stream_saw_content {
                    self.router.settings.stream_first_chunk_timeout_s
                } else {
                    idle_s
                };
                if budget <= 0.0 {
                    budget = idle_s;
                }
                let next =
                    tokio::time::timeout(Duration::from_secs_f64(budget.max(0.001)), lines.next())
                        .await;
                let line = match next {
                    Err(_) => {
                        let message = if !via_stream_saw_content {
                            format!("upstream produced no output within {}s", fmt_secs(budget))
                        } else {
                            format!("upstream idle >{}s between chunks", fmt_secs(budget))
                        };
                        return Err(WiwiError::retryable(504, "timeout", message));
                    }
                    Ok(None) => break,
                    Ok(Some(Err(e))) => {
                        let latency = t0.elapsed().as_millis() as i64;
                        let name = transport_exc_name(&e, true);
                        Self::note_attempt(ctx, &dep, &key, name, latency);
                        self.log_attempt(ctx, &dep, &key, name, latency);
                        return Err(WiwiError::retryable(
                            if e.is_timeout() { 504 } else { 502 },
                            if e.is_timeout() {
                                "timeout"
                            } else {
                                "api_connection_error"
                            },
                            transport_message(&e),
                        ));
                    }
                    Ok(Some(Ok(l))) => l,
                };
                if let Some(evt) = parser.feed_line(&line) {
                    apply_via_stream_event(
                        self,
                        adapter,
                        ctx,
                        &tool_schemas,
                        &mut acc,
                        &mut loop_detector,
                        loop_limit,
                        &evt.event,
                        &evt.data,
                        &mut via_stream_saw_content,
                    )?;
                }
            }
            if let Some(evt) = parser.flush() {
                apply_via_stream_event(
                    self,
                    adapter,
                    ctx,
                    &tool_schemas,
                    &mut acc,
                    &mut loop_detector,
                    loop_limit,
                    &evt.event,
                    &evt.data,
                    &mut via_stream_saw_content,
                )?;
            }
            acc.flush_open_calls(self, ctx, &tool_schemas);
            Ok(())
        }
        .await;
        drop(lines);

        if let Err(err) = read_result {
            bill_partial!();
            return Err(err);
        }
        if !acc.saw_terminal {
            bill_partial!();
            return Err(WiwiError::retryable(
                502,
                "api_connection_error",
                "upstream stream ended without completion",
            ));
        }
        let latency = t0.elapsed().as_millis() as i64;
        Self::note_attempt(ctx, &dep, &key, success_status, latency);
        self.log_attempt(ctx, &dep, &key, success_status, latency);
        dep.record_latency(latency as f64);
        let mut turn = acc.into_turn();
        if turn.usage.prompt_tokens == 0 {
            let text_chars = turn.text.chars().count();
            let u = usage_fallback(ctx, &dep, &usage_final_of(&turn.usage), text_chars).await;
            turn.usage = ir::Usage {
                prompt_tokens: u.prompt,
                completion_tokens: u.output,
                cached_tokens: u.cached,
                reasoning_tokens: u.reasoning,
                cache_creation_tokens: u.cache_creation,
                estimated: u.estimated,
                cached_in_prompt: u.cached_in_prompt,
            };
        }
        self.price(ctx, &dep, &turn.usage);
        Ok(turn)
    }

    /// Port of `Gateway.stream`: returns the consumer channel plus a task that
    /// finishes with the updated context.
    pub fn stream(self: &Arc<Self>, ctx: RequestContext) -> StreamOutput {
        let (tx, rx) = mpsc::channel::<StreamItem>(64);
        let live_metadata = Arc::new(StdMutex::new(Map::new()));
        let live_for_task = live_metadata.clone();
        let gateway = self.clone();
        let handle = tokio::spawn(async move {
            let mut ctx = ctx;
            gateway.drive_stream(&mut ctx, tx, live_for_task).await;
            ctx
        });
        StreamOutput {
            rx,
            handle,
            live_metadata,
        }
    }

    /// Port of the body of `Gateway.stream` — the retry driver runs in its own
    /// task (on a fork), this loop is the consumer.
    async fn drive_stream(
        self: Arc<Self>,
        ctx: &mut RequestContext,
        out: mpsc::Sender<StreamItem>,
        live_metadata: Arc<StdMutex<Map<String, Value>>>,
    ) {
        let (q_tx, mut q_rx) = mpsc::channel::<dl::IRStreamDelta>(4096);
        let pending: Arc<StdMutex<Vec<RequestContext>>> = Arc::new(StdMutex::new(Vec::new()));
        let mut tape = StreamTape::default();
        let resume_mode = self.router.settings.stream_resume;
        let mut max_resumes = self.router.settings.stream_resume_max_retries;
        let mut coalescer = if self.router.settings.stream_coalesce {
            Some(DeltaCoalescer::new(
                self.router.settings.stream_coalesce_max_bytes.max(1) as usize,
                self.router.settings.stream_coalesce_max_ms,
                100,
            ))
        } else {
            None
        };
        let ping_s = self.router.settings.stream_ping_interval_s;
        // The gateway is dialect-agnostic; only the Anthropic wire defines a
        // named `ping` event. The other three surfaces get the SSE-comment
        // form the replay tail already sends in the same idle window, so an
        // idle connection is kept alive there too (round 242).
        let ping_frame: Option<Vec<u8>> = if ping_s > 0.0 {
            Some(if ctx.surface == Surface::Messages {
                b"event: ping\ndata: {\"type\": \"ping\"}\n\n".to_vec()
            } else {
                b": keep-alive\n\n".to_vec()
            })
        } else {
            None
        };

        let mut retry_ctx = ctx.fork();
        // Streaming: hold back the key credit until the pump reports a clean
        // completion (AUDIT #6).
        retry_ctx.defer_key_credit = true;
        let gw = self.clone();
        let q_for_retry = q_tx.clone();
        let pending_for_retry = pending.clone();
        let live_metadata_for_retry = live_metadata.clone();
        let mut retry_task: JoinHandle<Result<PumpHandle, WiwiError>> = tokio::spawn(async move {
            let router = gw.router.clone();
            let call_one = StreamCallOne {
                gw,
                q: q_for_retry,
                pending: pending_for_retry,
                live_metadata: live_metadata_for_retry,
            };
            execute_with_retries(&router, &mut retry_ctx, &call_one).await
        });

        let mut retry_done = false;
        let mut pump: Option<PumpHandle> = None;
        let mut started = false;
        let mut first = true;
        let mut content_flowed = false;

        loop {
            let wait_s = self.wait_timeout(ping_frame.as_ref(), ping_s, coalescer.as_ref());
            enum Ev {
                Retry(Result<Result<PumpHandle, WiwiError>, tokio::task::JoinError>),
                Frame(Option<dl::IRStreamDelta>),
                Tick,
            }
            let ev = tokio::select! {
                res = &mut retry_task, if !retry_done => Ev::Retry(res),
                v = q_rx.recv() => Ev::Frame(v),
                _ = sleep_opt(wait_s) => Ev::Tick,
            };
            let d = match ev {
                Ev::Retry(res) => {
                    retry_done = true;
                    match res {
                        Ok(Ok(h)) => {
                            pump = Some(h);
                            continue;
                        }
                        Ok(Err(e)) => {
                            // Python `Gateway.stream` raises `WiwiError` out of
                            // `anext(stream)` for pre-connect failure (it is
                            // never a stream item). Carry it out-of-band on
                            // `ctx.error`/`ctx.status` with `retry_after` intact
                            // so the caller renders a JSON error, not SSE.
                            ctx.status = e.status;
                            ctx.error = Some(Arc::new(e));
                            break;
                        }
                        Err(join_err) => {
                            let err = WiwiError::new(
                                500,
                                "api_error",
                                format!("stream driver failed: {join_err}"),
                            );
                            ctx.status = err.status;
                            ctx.error = Some(Arc::new(err));
                            break;
                        }
                    }
                }
                Ev::Tick => {
                    // A quiet upstream: release deadline-expired text, else
                    // keep the client's connection alive (neither is content).
                    if let Some(c) = coalescer.as_mut() {
                        for pending_delta in c.flush_due(None) {
                            if out.send(StreamItem::Delta(pending_delta)).await.is_err() {
                                break;
                            }
                        }
                    }
                    if let Some(frame) = ping_frame.as_ref() {
                        if out.send(StreamItem::Frame(frame.clone())).await.is_err() {
                            break;
                        }
                    }
                    continue;
                }
                Ev::Frame(None) => {
                    if !retry_done {
                        // All senders dropped: the driver has finished. Await it
                        // so its own terminal/error is handled above.
                        let res = (&mut retry_task).await;
                        retry_done = true;
                        match res {
                            Ok(Ok(h)) => {
                                pump = Some(h);
                                continue;
                            }
                            Ok(Err(e)) => {
                                ctx.status = e.status;
                                ctx.error = Some(Arc::new(e));
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    break;
                }
                Ev::Frame(Some(d)) => d,
            };

            if let dl::IRStreamDelta::StreamStart(s) = &d {
                if !started {
                    let start = dl::StreamStart {
                        model: ctx.ir_req.model.clone(),
                        group: ctx.group.clone().unwrap_or_default(),
                        prompt: s.prompt,
                        cached: s.cached,
                        cache_creation: s.cache_creation,
                    };
                    if out
                        .send(StreamItem::Delta(dl::IRStreamDelta::StreamStart(start)))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    started = true;
                }
                // A resumed attempt's StreamStart is not re-emitted (AUDIT #159).
                continue;
            }
            if !started {
                let start = dl::StreamStart {
                    model: ctx.ir_req.model.clone(),
                    group: ctx.group.clone().unwrap_or_default(),
                    ..Default::default()
                };
                if out
                    .send(StreamItem::Delta(dl::IRStreamDelta::StreamStart(start)))
                    .await
                    .is_err()
                {
                    break;
                }
                started = true;
            }
            let has_content = delta_has_content(&d);
            if first && has_content {
                ctx.first_token_at = Some(std::time::Instant::now());
                first = false;
            }
            match &d {
                dl::IRStreamDelta::TextDelta(_) | dl::IRStreamDelta::ThinkingDelta(_) => {
                    if has_content {
                        ctx.last_token_at = Some(std::time::Instant::now());
                        content_flowed = true;
                    }
                }
                dl::IRStreamDelta::ToolCallOpen(_) => {
                    content_flowed = true;
                    ctx.last_token_at = Some(std::time::Instant::now());
                }
                dl::IRStreamDelta::ToolCallArgsDelta(a) if !a.args_fragment.is_empty() => {
                    ctx.last_token_at = Some(std::time::Instant::now());
                }
                _ => {}
            }
            if resume_mode != wiwi_config::models::StreamResume::Off {
                tape.append(d.clone());
            }
            // Mid-stream failover.
            if matches!(d, dl::IRStreamDelta::StreamError(_))
                && resume_mode != wiwi_config::models::StreamResume::Off
                && (content_flowed || resume_mode == wiwi_config::models::StreamResume::Enabled)
                && max_resumes > 0
            {
                if let Some(failed) = pump.take() {
                    let mut ft = failed.task;
                    if tokio::time::timeout(Duration::from_secs_f64(1.0), &mut ft)
                        .await
                        .is_err()
                    {
                        ft.abort();
                        let _ = ft.await;
                    }
                }
                if let Some(new_pump) = self
                    .attempt_resume(ctx, &tape, q_tx.clone(), pending.clone())
                    .await
                {
                    pump = Some(new_pump);
                    max_resumes -= 1;
                    continue;
                }
            }
            // A mid-stream failover means this UsageFinal covers one attempt:
            // tell the client the running total instead (AUDIT_REPORT M5).
            let d = if matches!(d, dl::IRStreamDelta::UsageFinal(_)) {
                let snapshot: Vec<RequestContext> =
                    pending.lock().iter().map(snapshot_ctx).collect();
                if snapshot.is_empty() {
                    d
                } else {
                    match accumulated_stream_usage(ctx, &snapshot) {
                        Some(u) => dl::IRStreamDelta::UsageFinal(u),
                        None => d,
                    }
                }
            } else {
                d
            };
            let terminal = matches!(
                d,
                dl::IRStreamDelta::StreamEnd | dl::IRStreamDelta::StreamError(_)
            );
            if let Some(c) = coalescer.as_mut() {
                if matches!(d, dl::IRStreamDelta::TextDelta(_)) {
                    for pd in c.flush_due(None) {
                        if out.send(StreamItem::Delta(pd)).await.is_err() {
                            break;
                        }
                    }
                }
                let depth = q_rx.len();
                for cd in c.feed(d, depth) {
                    if out.send(StreamItem::Delta(cd)).await.is_err() {
                        break;
                    }
                }
            } else if out.send(StreamItem::Delta(d)).await.is_err() {
                break;
            }
            if terminal {
                break;
            }
        }
        if let Some(c) = coalescer.as_mut() {
            for cd in c.drain() {
                let _ = out.send(StreamItem::Delta(cd)).await;
            }
        }

        // Signal the pump that the consumer is gone, then give it a bounded
        // chance to run its own teardown before cancelling outright.
        ctx.cancel();
        if let Some(mut p) = pump {
            let grace = Duration::from_secs_f64(pump_cancel_grace(
                self.router.settings.stream_grace_drain_s,
            ));
            if tokio::time::timeout(grace, &mut p.task).await.is_err() {
                p.task.abort();
                let _ = p.task.await;
            }
        }
        if !retry_done {
            // The consumer stopped early (client gone, or a terminal frame):
            // cancel the driver so it cannot outlive this request.
            retry_task.abort();
            let _ = retry_task.await;
        }
        // Fold every attempt context into this request so spend/logging sees
        // the resumed tokens too (AUDIT #106).
        let attempts: Vec<RequestContext> = std::mem::take(&mut *pending.lock());
        for actx in &attempts {
            merge_resume_context(ctx, Some(actx));
        }
    }

    fn wait_timeout(
        &self,
        ping_frame: Option<&Vec<u8>>,
        ping_s: f64,
        coalescer: Option<&DeltaCoalescer>,
    ) -> Option<f64> {
        let mut deadlines: Vec<f64> = Vec::new();
        if ping_frame.is_some() {
            deadlines.push(ping_s);
        }
        if let Some(c) = coalescer {
            let max_ms = self.router.settings.stream_coalesce_max_ms;
            if max_ms > 0.0 {
                let held = c.buffered_s();
                if held > 0.0 {
                    deadlines.push((max_ms / 1000.0 - held).max(1e-3));
                }
            }
        }
        deadlines.into_iter().reduce(f64::min)
    }

    /// Spawn one pump and wait for its "ready" signal. `Ok` means the upstream
    /// began responding; `Err` is a pre-connect failure the retry loop owns.
    #[allow(clippy::too_many_arguments)]
    async fn spawn_pump(
        self: Arc<Self>,
        dep: Arc<Deployment>,
        key: ProviderKeyRef,
        ctx: RequestContext,
        q: mpsc::Sender<dl::IRStreamDelta>,
        pending: Arc<StdMutex<Vec<RequestContext>>>,
        span_mode: PumpSpan,
        live_metadata: Option<Arc<StdMutex<Map<String, Value>>>>,
    ) -> Result<PumpHandle, WiwiError> {
        let (ready_tx, ready_rx) = oneshot::channel::<Option<WiwiError>>();
        let gateway = self.clone();
        let pump_pending = pending.clone();
        let task = tokio::spawn(async move {
            gateway
                .pump(
                    dep,
                    key,
                    ctx,
                    q,
                    ready_tx,
                    pump_pending,
                    span_mode,
                    live_metadata,
                )
                .await
        });
        match ready_rx.await {
            Ok(Some(err)) => {
                // Pre-ready failure: fold the pump's recorded attempts into a
                // zero-usage snapshot so the originating context's
                // `attempts[]` (and attempt numbering) sees failed pre-connect
                // attempts too, just like Python's shared `ctx.attempts`.
                if let Ok(pump_ctx) = task.await {
                    if !pump_ctx.attempts.is_empty() || !pump_ctx.metadata.is_empty() {
                        pending.lock().push(snapshot_ctx(&pump_ctx));
                    }
                }
                Err(err)
            }
            Ok(None) => Ok(PumpHandle { task }),
            Err(_) => Err(WiwiError::retryable(
                502,
                "api_connection_error",
                "upstream produced no output",
            )),
        }
    }

    /// The deployments a mid-stream resume may use, in order: the fallback
    /// groups first, then the siblings in this group (excluding the
    /// deployment that just failed).
    ///
    /// A resume is a change of credential. A deployment that holds no key
    /// that is still clean for this stream is not a candidate: not the one
    /// that just dropped, and not one an earlier resume failed on either.
    /// `dep.available` used to say that by accident — the drop cooled the
    /// key. A fault on the pool's only live key no longer does (AUDIT #627),
    /// so a same-group fallback ("the same model on another account") put the
    /// dropped deployment first and the resume went straight back to it.
    /// Where a sibling key is live the deployment is still a candidate — on
    /// that key, never the one that dropped.
    fn resume_candidates(&self, ctx: &RequestContext) -> Vec<Arc<Deployment>> {
        let group = ctx
            .group
            .clone()
            .filter(|g| !g.is_empty())
            .unwrap_or_else(|| ctx.ir_req.model.clone());
        let (_, deps) = self.router.resolve_group(&group);
        let mut candidates: Vec<Arc<Deployment>> = Vec::new();
        for fb in self.router.fallback_targets(&group, "fallbacks") {
            let (_, fb_deps) = self.router.resolve_group(&fb);
            candidates.extend(fb_deps);
        }
        let failed_dep = wiwi_context::downcast::<Deployment>(&ctx.deployment);
        for d in &deps {
            match &failed_dep {
                Some(f) if f.id == d.id => {}
                _ => candidates.push(d.clone()),
            }
        }
        candidates
            .into_iter()
            .filter(|dep| {
                if !dep.available() {
                    return false;
                }
                let tried = ctx.stream_failed_labels_for(&dep.provider.name);
                if !dep
                    .provider
                    .keys()
                    .iter()
                    .any(|k| k.available() && !tried.contains(&k.label))
                {
                    return false;
                }
                // Respect the per-deployment rpm/tpm cap on resume too
                // (AUDIT #101).
                !dep.rate_limited(None, ctx.est_tokens)
            })
            .collect()
    }

    /// Port of `_attempt_resume`.
    ///
    /// Appends the partial assistant output as a continuation message and
    /// starts a new pump on a fallback deployment. Returns the new pump on
    /// success; the caller must replace its pump reference with it.
    async fn attempt_resume(
        self: &Arc<Self>,
        ctx: &RequestContext,
        tape: &StreamTape,
        q: mpsc::Sender<dl::IRStreamDelta>,
        pending: Arc<StdMutex<Vec<RequestContext>>>,
    ) -> Option<PumpHandle> {
        // A tape whose head was evicted would replay a silently partial prefix
        // (AUDIT #68): refuse the resume.
        if tape.head_evicted(0) {
            return None;
        }
        let text = tape.replay_text();
        if text.is_empty()
            && self.router.settings.stream_resume == wiwi_config::models::StreamResume::ContentOnly
        {
            return None;
        }
        let cont_msgs = build_continuation_messages(tape, &ctx.ir_req.messages);
        let resume_req = ir::Request {
            model: ctx.ir_req.model.clone(),
            messages: cont_msgs,
            tools: ctx.ir_req.tools.clone(),
            tool_choice: ctx.ir_req.tool_choice.clone(),
            gen_params: ctx.ir_req.gen_params.clone(),
            stream: true,
            stream_options_include_usage: ctx.ir_req.stream_options_include_usage,
            extras: ctx.ir_req.extras.clone(),
        };
        // One stream, one record of its failed credentials: every resume
        // shares the originating context's set, and a pre-connect failure or
        // a dropped stream has already recorded the credential it used
        // (AUDIT #627).
        let failed = ctx.stream_failed_keys.clone();
        for dep in self.resume_candidates(ctx) {
            let tried = ctx.stream_failed_labels_for(&dep.provider.name);
            let (key, _) = dep.provider.pick_key(&tried, self.router.probation_weight);
            let Some(key) = key else { continue };
            // A fresh context: the client's forwardable headers and session
            // ride along so beta-gated body fields keep their authorizing
            // header and affinity is preserved (AUDIT #158).
            let mut resume_ctx = RequestContext::new(ctx.surface, resume_req.clone());
            resume_ctx.auth = ctx.auth.clone();
            resume_ctx.group = ctx.group.clone();
            resume_ctx.forward_headers = ctx.forward_headers.clone();
            resume_ctx.span = ctx.span.clone();
            resume_ctx.session_id = ctx.session_id.clone();
            resume_ctx.est_tokens = ctx.est_tokens;
            resume_ctx.set_cancel_handle(ctx.cancel_handle());
            // One stream, one record of its failed credentials.
            resume_ctx.stream_failed_keys = failed.clone();
            // Reserve under the *resume* context's id: the pump prices into
            // `resume_ctx`, so its `settle_tokens` matches this reservation.
            dep.reserve_slot(&resume_ctx.request_id, ctx.est_tokens);
            // Fresh `resume_ctx` has 0 local attempts: offset by the full
            // prior attempt count so `wiwi.attempt` continues numbering.
            let attempt_offset = prior_attempt_count(ctx, &pending);
            let ready_result = Arc::clone(self)
                .spawn_pump(
                    dep.clone(),
                    ProviderKeyRef::new(key.label.clone(), key.secret.clone()),
                    resume_ctx,
                    q.clone(),
                    pending.clone(),
                    PumpSpan::Own { attempt_offset },
                    None,
                )
                .await;
            match ready_result {
                Ok(handle) => return Some(handle),
                Err(err) => {
                    // spawn_pump already pushed this failed attempt's snapshot
                    // into `pending`, which drive_stream merges into ctx.
                    // Feed the key pool and deployment cooldown so a provider
                    // that keeps failing on resume cools off. Record the
                    // credential first: a later resume of this stream must not
                    // return to it either (AUDIT #627).
                    ctx.record_stream_failure(&dep.provider.name, &key.label);
                    let status = status_for_key_pool(&err);
                    dep.provider.on_result_locked(
                        Some(&key.label),
                        status,
                        err.retry_after,
                        failover_mode_of(&self.router),
                        self.router.settings.key_max_consecutive_fails,
                    );
                    if deployment_scoped_failure(status, err.retry_after) {
                        dep.record_fail(
                            self.router.settings.allowed_fails,
                            self.router.settings.cooldown_time,
                        );
                    }
                }
            }
        }
        None
    }

    // -- the pump ------------------------------------------------------------

    /// Port of `_pump`.
    #[allow(clippy::too_many_arguments)]
    async fn pump(
        self: Arc<Self>,
        dep: Arc<Deployment>,
        key: ProviderKeyRef,
        mut ctx: RequestContext,
        q: mpsc::Sender<dl::IRStreamDelta>,
        ready: oneshot::Sender<Option<WiwiError>>,
        pending: Arc<StdMutex<Vec<RequestContext>>>,
        span_mode: PumpSpan,
        live_metadata: Option<Arc<StdMutex<Map<String, Value>>>>,
    ) -> RequestContext {
        dep.increment_inflight();
        let before = ctx.attempts.len();
        let span = match span_mode {
            PumpSpan::Own { attempt_offset } => Some(attempt_span(&dep, &mut ctx, attempt_offset)),
            #[cfg(test)]
            PumpSpan::Inherit => None,
        };
        let guard = AttemptSpanGuard {
            dep: dep.clone(),
            request_id: Some(ctx.request_id.clone()),
            span,
            active: true,
        };
        self.pump_once(
            dep.clone(),
            key,
            &mut ctx,
            &q,
            ready,
            &pending,
            live_metadata.as_ref(),
        )
        .await;
        if let Some(live) = &live_metadata {
            mirror_advisory_metadata(live, &ctx);
        }
        guard.finish(&mut ctx, before);
        ctx
    }

    /// Port of `_pump_once`.
    #[allow(clippy::too_many_arguments)]
    async fn pump_once(
        &self,
        dep: Arc<Deployment>,
        key: ProviderKeyRef,
        ctx: &mut RequestContext,
        q: &mpsc::Sender<dl::IRStreamDelta>,
        ready: oneshot::Sender<Option<WiwiError>>,
        pending: &StdMutex<Vec<RequestContext>>,
        live_metadata: Option<&Arc<StdMutex<Map<String, Value>>>>,
    ) {
        let mut ready = ReadyGuard(Some(ready));

        let mut adapter = match fresh_adapter(&dep.provider.provider_type) {
            Some(a) => a,
            None => {
                ready.send(Some(WiwiError::new(
                    400,
                    "invalid_request_error",
                    format!(
                        "no adapter for provider type '{}'",
                        dep.provider.provider_type
                    ),
                )));
                return;
            }
        };
        ctx.deployment = Some(dep.clone());
        ctx.provider_key = Some(Arc::new(key.clone()));
        let params = self.deployment_params(&dep, ctx);
        let url = build_request_url(
            adapter.as_ref(),
            &dep.provider.base_url,
            &dep.model_id,
            &dep.provider.provider_type,
            true,
            &key,
        );
        let body = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            adapter.encode_request(&ctx.ir_req, &dep.model_id, &params)
        })) {
            Ok(b) => b,
            Err(_) => {
                Self::note_attempt(ctx, &dep, &key, "encode_error", 0);
                self.log_attempt(ctx, &dep, &key, "encode_error", 0);
                ready.send(Some(WiwiError::new(
                    400,
                    "invalid_request_error",
                    "failed to encode request",
                )));
                return;
            }
        };
        adapter.set_tool_context(&body);
        record_translation_warnings(ctx, adapter.as_mut());
        if let Some(live) = live_metadata {
            mirror_advisory_metadata(live, ctx);
        }
        let headers = self.headers(adapter.as_ref(), &key, &dep, Some(ctx));
        let t0 = std::time::Instant::now();
        let mut success_status = "ok";
        let mut resp = match self
            .client
            .post(&url)
            .headers(to_header_map(&headers))
            .json(&Value::Object(body.clone()))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let latency = t0.elapsed().as_millis() as i64;
                let name = transport_exc_name(&e, false);
                Self::note_attempt(ctx, &dep, &key, name, latency);
                self.log_attempt(ctx, &dep, &key, name, latency);
                ready.send(Some(transport_error(&e)));
                return;
            }
        };
        if resp.status().as_u16() != 200 {
            let status = resp.status().as_u16();
            let header_retry_after = resp_retry_after(&resp);
            let raw = match resp.text().await {
                Ok(t) => t,
                Err(e) => {
                    let latency = t0.elapsed().as_millis() as i64;
                    let name = format!("error:{}", transport_exc_name(&e, true));
                    Self::note_attempt(ctx, &dep, &key, &name, latency);
                    self.log_attempt(ctx, &dep, &key, &name, latency);
                    ready.send(Some(transport_error(&e)));
                    return;
                }
            };
            let mut err = error_from_provider_status(status, &raw, &dep.provider.name);
            Self::log_upstream_refusal(&err, &dep);
            if header_retry_after.is_some() {
                err.retry_after = header_retry_after;
            }
            let initial_latency = t0.elapsed().as_millis() as i64;
            Self::note_attempt(ctx, &dep, &key, &format!("http_{status}"), initial_latency);
            self.log_attempt(ctx, &dep, &key, &format!("http_{status}"), initial_latency);

            // On-demand token refresh (AUDIT #91): `_pump_once` refreshes once
            // on 401 and re-issues the connect with rebuilt headers.
            let mut retry_ok: Option<reqwest::Response> = None;
            if status == 401 {
                if let Some(hook) = self.resolve_refresh_hook(&dep) {
                    if hook(dep.provider.name.clone(), key.label.clone()).await {
                        let live = dep.provider.get_key(&key.label);
                        let retry_key = live
                            .as_ref()
                            .map(|k| ProviderKeyRef::new(key.label.clone(), k.secret.clone()))
                            .unwrap_or_else(|| key.clone());
                        let retry_headers =
                            self.headers(adapter.as_ref(), &retry_key, &dep, Some(ctx));
                        match self
                            .client
                            .post(&url)
                            .headers(to_header_map(&retry_headers))
                            .json(&Value::Object(body))
                            .send()
                            .await
                        {
                            Ok(retry) => {
                                if retry.status().as_u16() == 200 {
                                    retry_ok = Some(retry);
                                    success_status = "ok_after_refresh";
                                } else {
                                    let r_status = retry.status().as_u16();
                                    let r_ra = resp_retry_after(&retry);
                                    let r_raw = match retry.text().await {
                                        Ok(t) => t,
                                        Err(e) => {
                                            let latency = t0.elapsed().as_millis() as i64;
                                            let name =
                                                format!("error:{}", transport_exc_name(&e, true));
                                            Self::note_attempt(ctx, &dep, &key, &name, latency);
                                            self.log_attempt(ctx, &dep, &key, &name, latency);
                                            ready.send(Some(transport_error(&e)));
                                            return;
                                        }
                                    };
                                    let r_latency = t0.elapsed().as_millis() as i64;
                                    Self::note_attempt(
                                        ctx,
                                        &dep,
                                        &key,
                                        &format!("http_{r_status}"),
                                        r_latency,
                                    );
                                    self.log_attempt(
                                        ctx,
                                        &dep,
                                        &key,
                                        &format!("http_{r_status}"),
                                        r_latency,
                                    );
                                    err = error_from_provider_status(
                                        r_status,
                                        &r_raw,
                                        &dep.provider.name,
                                    );
                                    Self::log_upstream_refusal(&err, &dep);
                                    if r_ra.is_some() {
                                        err.retry_after = r_ra;
                                    }
                                }
                            }
                            Err(e) => {
                                let retry_latency = t0.elapsed().as_millis() as i64;
                                let name = transport_exc_name(&e, false);
                                Self::note_attempt(ctx, &dep, &key, name, retry_latency);
                                self.log_attempt(ctx, &dep, &key, name, retry_latency);
                                ready.send(Some(WiwiError::retryable(
                                    502,
                                    "api_connection_error",
                                    transport_message(&e),
                                )));
                                return;
                            }
                        }
                    }
                }
            }
            let Some(retry_resp) = retry_ok else {
                ready.send(Some(err));
                return;
            };
            resp = retry_resp;
        }

        let mut usage_final: Option<dl::UsageFinal> = None;
        let mut finish: Option<dl::Finish> = None;
        let mut text_len: usize = 0;
        let mut started = false;
        let mut saw_content = false;
        let mut saw_terminal = false;
        let mut pushed = false;
        let tool_schemas = tool_schemas(ctx);
        let mut open_tools: HashMap<i64, String> = HashMap::new();
        let mut arg_bufs: HashMap<i64, Vec<String>> = HashMap::new();

        let idle_s = self.router.settings.stream_idle_timeout_s;
        let mut first_chunk_s = self.router.settings.stream_first_chunk_timeout_s;
        if first_chunk_s <= 0.0 {
            first_chunk_s = idle_s;
        }
        let grace_drain_s = self.router.settings.stream_grace_drain_s;
        let mut client_gone = false;
        let mut grace_deadline: Option<std::time::Instant> = None;
        let loop_limit = if self.router.settings.stream_loop_detection {
            self.router.settings.stream_loop_limit
        } else {
            0
        };
        let mut parser = LineSSEParser::new(allow_unframed_for(&dep.provider.provider_type));
        let mut loop_detector = LoopDetector::new(loop_limit);
        let mut lines = Box::pin(wiwi_streaming::sse::iter_sse_lines(resp.bytes_stream()));

        // Drive the frame loop. A single loop with explicit failure handling,
        // mirroring `_pump_once`.
        let mut failure: Option<PumpFailure> = None;
        loop {
            let budget = if saw_content { idle_s } else { first_chunk_s };
            let next =
                tokio::time::timeout(Duration::from_secs_f64(budget.max(0.001)), lines.next())
                    .await;
            let line = match next {
                Err(_) => {
                    if !started {
                        let err = WiwiError::retryable(
                            504,
                            "timeout",
                            format!("upstream produced no output within {}s", fmt_secs(budget)),
                        );
                        Self::note_attempt(
                            ctx,
                            &dep,
                            &key,
                            "idle_timeout",
                            t0.elapsed().as_millis() as i64,
                        );
                        self.log_attempt(
                            ctx,
                            &dep,
                            &key,
                            "idle_timeout",
                            t0.elapsed().as_millis() as i64,
                        );
                        ready.send(Some(err));
                        return;
                    }
                    let message = if !saw_content {
                        format!("upstream produced no output within {}s", fmt_secs(budget))
                    } else {
                        format!("upstream idle >{}s between chunks", fmt_secs(budget))
                    };
                    failure = Some((message, "timeout".to_string(), None, None, true, true));
                    break;
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => {
                    if !started {
                        let latency = t0.elapsed().as_millis() as i64;
                        let name = format!("error:{}", transport_exc_name(&e, true));
                        Self::note_attempt(ctx, &dep, &key, &name, latency);
                        self.log_attempt(ctx, &dep, &key, &name, latency);
                        ready.send(Some(transport_error(&e)));
                        return;
                    }
                    failure = Some((
                        transport_message(&e),
                        if e.is_timeout() {
                            "timeout".to_string()
                        } else {
                            "connection".to_string()
                        },
                        None,
                        None,
                        true,
                        true,
                    ));
                    break;
                }
                Ok(Some(Ok(line))) => line,
            };
            if !started {
                // First body line: the upstream is alive and responding. Only
                // now is the attempt committed (AUDIT #356).
                started = true;
                ready.send(None);
            }
            if ctx.is_cancelled() {
                if !client_gone {
                    client_gone = true;
                    if grace_drain_s > 0.0 {
                        // Keep parsing/draining this and subsequent lines for
                        // billing accuracy, but skip queueing (Python).
                        grace_deadline = Some(
                            std::time::Instant::now() + Duration::from_secs_f64(grace_drain_s),
                        );
                    } else {
                        let _ = q
                            .send(dl::IRStreamDelta::StreamError(dl::StreamError {
                                message: "client disconnected".to_string(),
                                kind: "cancelled".to_string(),
                                ..Default::default()
                            }))
                            .await;
                        break;
                    }
                } else if grace_deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                    break;
                }
            }
            let Some(evt) = parser.feed_line(&line) else {
                continue;
            };
            let deltas = adapter.decode_stream_event(&evt.event, &evt.data);
            failure = self
                .apply_pump_deltas(
                    deltas,
                    ctx,
                    q,
                    client_gone,
                    &mut text_len,
                    &mut usage_final,
                    &mut finish,
                    &mut saw_terminal,
                    &mut saw_content,
                    &mut loop_detector,
                    loop_limit,
                    &tool_schemas,
                    &mut open_tools,
                    &mut arg_bufs,
                )
                .await;
            if failure.is_some() {
                break;
            }
        }

        if let Some((message, kind, status, etype, note, price)) = failure.take() {
            self.emit_pump_failure(
                &dep,
                &key,
                ctx,
                q,
                pending,
                &mut pushed,
                &usage_final,
                text_len,
                (message, kind, status, etype, note, price),
            )
            .await;
            return;
        }

        // Flush a frame buffered without a trailing blank line (DeepSeek/B.A.I
        // close with "data: [DONE]\n"). Routed through the exact same
        // per-delta logic as the main loop (`_apply_delta` in Python).
        if let Some(evt) = parser.flush() {
            let deltas = adapter.decode_stream_event(&evt.event, &evt.data);
            failure = self
                .apply_pump_deltas(
                    deltas,
                    ctx,
                    q,
                    client_gone,
                    &mut text_len,
                    &mut usage_final,
                    &mut finish,
                    &mut saw_terminal,
                    &mut saw_content,
                    &mut loop_detector,
                    loop_limit,
                    &tool_schemas,
                    &mut open_tools,
                    &mut arg_bufs,
                )
                .await;
            if let Some(f) = failure.take() {
                self.emit_pump_failure(
                    &dep,
                    &key,
                    ctx,
                    q,
                    pending,
                    &mut pushed,
                    &usage_final,
                    text_len,
                    f,
                )
                .await;
                return;
            }
        }
        self.validate_leftover_tool_args(ctx, &tool_schemas, &mut open_tools, &mut arg_bufs);

        if !started {
            // A 200 whose body carried nothing at all: this belongs to the
            // retry loop, not the queue (AUDIT #356).
            let latency = t0.elapsed().as_millis() as i64;
            Self::note_attempt(ctx, &dep, &key, "no_output", latency);
            self.log_attempt(ctx, &dep, &key, "no_output", latency);
            ready.send(Some(WiwiError::retryable(
                502,
                "api_connection_error",
                "upstream closed before sending any output",
            )));
            return;
        }

        // upstream closed cleanly
        if !client_gone {
            let latency = t0.elapsed().as_millis() as i64;
            Self::note_attempt(ctx, &dep, &key, success_status, latency);
            self.log_attempt(ctx, &dep, &key, success_status, latency);
            dep.record_latency(latency as f64);
        }
        let real_usage = usage_final.clone().unwrap_or_default();
        let est_usage = if real_usage.prompt == 0 {
            usage_fallback(ctx, &dep, &real_usage, text_len).await
        } else {
            real_usage
        };
        self.price_stream(ctx, &dep, &est_usage);
        self.push_pending(ctx, pending, &mut pushed);
        if !client_gone {
            // Decide truncation BEFORE the usage frame goes out.
            if finish.is_none() && !saw_terminal {
                // Python `_fail_stream(..., "connection", price=False)` with
                // `note=True`: partial delivery was already priced above.
                self.note_stream_failure(&dep, Some(&key), ctx, None, None);
                let _ = q
                    .send(dl::IRStreamDelta::StreamError(dl::StreamError {
                        message: "upstream stream ended without completion".to_string(),
                        kind: "connection".to_string(),
                        ..Default::default()
                    }))
                    .await;
                return;
            }
            let _ = q.send(dl::IRStreamDelta::UsageFinal(est_usage)).await;
            let finish = finish.unwrap_or(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: None,
            });
            let _ = q.send(dl::IRStreamDelta::Finish(finish)).await;
            let _ = q.send(dl::IRStreamDelta::StreamEnd).await;
            // AUDIT #6: credit the key only now that the stream completed.
            dep.provider.on_result_locked(
                Some(&key.label),
                Some(200),
                None,
                failover_mode_of(&self.router),
                self.router.settings.key_max_consecutive_fails,
            );
            // AUDIT #79: graduate a healer-restored deployment here, since the
            // retry loop skips that write for streams.
            if dep.probation() {
                dep.set_probation(false);
            }
            dep.record_success();
        }
    }

    /// Port of `_pump_once._apply_delta` — shared by the line loop and
    /// `parser.flush()` so a buffered tail frame gets identical text length,
    /// loop detection, tool tracking, StreamStart forwarding, and failure
    /// handling.
    #[allow(clippy::too_many_arguments)]
    async fn apply_pump_deltas(
        &self,
        deltas: Vec<dl::IRStreamDelta>,
        ctx: &mut RequestContext,
        q: &mpsc::Sender<dl::IRStreamDelta>,
        client_gone: bool,
        text_len: &mut usize,
        usage_final: &mut Option<dl::UsageFinal>,
        finish: &mut Option<dl::Finish>,
        saw_terminal: &mut bool,
        saw_content: &mut bool,
        loop_detector: &mut LoopDetector,
        loop_limit: i64,
        tool_schemas: &HashMap<String, Map<String, Value>>,
        open_tools: &mut HashMap<i64, String>,
        arg_bufs: &mut HashMap<i64, Vec<String>>,
    ) -> Option<PumpFailure> {
        for d in deltas {
            match d {
                dl::IRStreamDelta::StreamStart(s) => {
                    ctx.stream_start_usage = Some(usage_final_from_start(&s));
                    if !client_gone {
                        put_content_frame(q, dl::IRStreamDelta::StreamStart(s)).await;
                    }
                }
                dl::IRStreamDelta::UsageFinal(u) => *usage_final = Some(u),
                dl::IRStreamDelta::Finish(f) => *finish = Some(f),
                dl::IRStreamDelta::StreamEnd => {
                    *saw_terminal = true;
                }
                dl::IRStreamDelta::StreamError(e) => {
                    // Python `_fail_stream` defaults `note=True`.
                    return Some((e.message, e.kind, e.status, e.etype, true, true));
                }
                other => {
                    let content = delta_has_content(&other);
                    match &other {
                        dl::IRStreamDelta::TextDelta(t) => {
                            *text_len += t.text.chars().count();
                            if loop_detector.feed(&t.text) {
                                return Some((
                                    format!("model loop detected ({loop_limit} repeating chunks)"),
                                    "unknown".to_string(),
                                    None,
                                    None,
                                    false,
                                    true,
                                ));
                            }
                        }
                        dl::IRStreamDelta::ThinkingDelta(t) => {
                            if loop_detector.feed(&t.text) {
                                return Some((
                                    format!("model loop detected ({loop_limit} repeating chunks)"),
                                    "unknown".to_string(),
                                    None,
                                    None,
                                    false,
                                    true,
                                ));
                            }
                        }
                        dl::IRStreamDelta::ToolCallOpen(o) => {
                            open_tools.insert(o.index, o.name.clone());
                            arg_bufs.insert(o.index, Vec::new());
                        }
                        dl::IRStreamDelta::ToolCallArgsDelta(a) => {
                            if let Some(buf) = arg_bufs.get_mut(&a.index) {
                                buf.push(a.args_fragment.clone());
                            }
                        }
                        dl::IRStreamDelta::ToolCallClose(c) => {
                            self.validate_closed_tool_args(
                                ctx,
                                tool_schemas,
                                open_tools,
                                arg_bufs,
                                c.index,
                            );
                        }
                        _ => {}
                    }
                    if !client_gone {
                        put_content_frame(q, other).await;
                    }
                    if content {
                        *saw_content = true;
                    }
                }
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    async fn emit_pump_failure(
        &self,
        dep: &Deployment,
        key: &ProviderKeyRef,
        ctx: &mut RequestContext,
        q: &mpsc::Sender<dl::IRStreamDelta>,
        pending: &StdMutex<Vec<RequestContext>>,
        pushed: &mut bool,
        usage_final: &Option<dl::UsageFinal>,
        text_len: usize,
        failure: PumpFailure,
    ) {
        let (message, kind, status, etype, note, price) = failure;
        if note {
            self.note_stream_failure(dep, Some(key), ctx, status, etype.as_deref());
        }
        if price {
            let base = usage_final.clone().unwrap_or_default();
            let u = if base.prompt == 0 {
                usage_fallback(ctx, dep, &base, text_len).await
            } else {
                base
            };
            self.price_stream(ctx, dep, &u);
        }
        let _ = q
            .send(dl::IRStreamDelta::StreamError(dl::StreamError {
                message,
                kind,
                status,
                etype,
            }))
            .await;
        self.push_pending(ctx, pending, pushed);
    }

    fn push_pending(
        &self,
        ctx: &RequestContext,
        pending: &StdMutex<Vec<RequestContext>>,
        pushed: &mut bool,
    ) {
        if *pushed || ctx.usage.is_none() {
            return;
        }
        pending.lock().push(snapshot_ctx(ctx));
        *pushed = true;
    }

    /// Port of `_note_stream_failure`.
    fn note_stream_failure(
        &self,
        dep: &Deployment,
        real_key: Option<&ProviderKeyRef>,
        ctx: &mut RequestContext,
        status: Option<i64>,
        etype: Option<&str>,
    ) {
        // First, before anything that can raise: the resume path reads this
        // to keep the dropped credential out of its next pick (AUDIT #627).
        if let Some(key) = real_key {
            ctx.record_stream_failure(&dep.provider.name, &key.label);
        }
        let health_status: u16 = match status {
            Some(s) if (400..=599).contains(&s) => s as u16,
            _ => match etype.unwrap_or("") {
                "invalid_request_error"
                | "context_window_exceeded"
                | "content_policy_violation" => 400,
                "authentication_error" => 401,
                "permission_error" => 403,
                "not_found_error" => 404,
                "timeout" => 504,
                "rate_limit_error" => 429,
                "service_unavailable" => 503,
                "overloaded_error" => 529,
                _ => 502,
            },
        };
        let probe = WiwiError::new(
            health_status,
            etype.unwrap_or("api_error"),
            "stream failure",
        );
        let pool_status = status_for_key_pool(&probe);
        if deployment_scoped_failure(Some(health_status), None) {
            dep.record_fail(
                self.router.settings.allowed_fails,
                self.router.settings.cooldown_time,
            );
        }
        self.router.log_proxy_event(
            "warn",
            &format!(
                "stream to {}/{} [{}/{}] failed mid-stream",
                dep.group,
                dep.model_id,
                dep.provider.name,
                real_key.map(|k| k.label.as_str()).unwrap_or("?"),
            ),
            &ctx.request_id,
        );
        let Some(key) = real_key else { return };
        // In `standard` mode `on_result` discards a 5xx, so count it here — but
        // only there, or any_error mode double-counts.
        if self.router.settings.failover_mode == wiwi_config::models::FailoverMode::Standard
            && pool_status.is_some()
            && !matches!(pool_status, Some(401) | Some(403) | Some(429))
        {
            dep.provider.update_key(&key.label, |k| k.err_count += 1);
        }
        if let Some(pool_status) = pool_status {
            dep.provider.on_result_locked(
                Some(&key.label),
                Some(pool_status),
                None,
                failover_mode_of(&self.router),
                self.router.settings.key_max_consecutive_fails,
            );
        }
    }

    fn validate_closed_tool_args(
        &self,
        ctx: &mut RequestContext,
        tool_schemas: &HashMap<String, Map<String, Value>>,
        open_tools: &mut HashMap<i64, String>,
        arg_bufs: &mut HashMap<i64, Vec<String>>,
        index: i64,
    ) {
        let name = open_tools.remove(&index);
        let raw = arg_bufs
            .remove(&index)
            .map(|b| b.concat())
            .unwrap_or_default();
        let Some(name) = name else { return };
        self.check_tool_args(ctx, &name, &raw, tool_schemas.get(&name));
    }

    fn check_tool_args(
        &self,
        ctx: &mut RequestContext,
        name: &str,
        raw: &str,
        schema: Option<&Map<String, Value>>,
    ) {
        if schema.is_none_or(|s| s.is_empty()) {
            return;
        }
        let (valid, msg) = validate_tool_args(name, raw, schema);
        if !valid {
            flag(ctx, msg);
        }
    }

    fn validate_leftover_tool_args(
        &self,
        ctx: &mut RequestContext,
        tool_schemas: &HashMap<String, Map<String, Value>>,
        open_tools: &mut HashMap<i64, String>,
        arg_bufs: &mut HashMap<i64, Vec<String>>,
    ) {
        let mut indices: Vec<i64> = open_tools.keys().copied().collect();
        indices.sort_unstable();
        for index in indices {
            self.validate_closed_tool_args(ctx, tool_schemas, open_tools, arg_bufs, index);
        }
    }

    /// Port of `_price`.
    fn price(&self, ctx: &mut RequestContext, dep: &Deployment, u: &ir::Usage) {
        let model_key = format!("{}/{}", dep.provider.provider_type, dep.model_id);
        ctx.usage = Some(u.clone());
        ctx.stream_usage = None;
        // Reconcile the admission-time tpm estimate (AUDIT #101).
        dep.settle_tokens(&ctx.request_id, u.prompt_tokens + u.completion_tokens);
        let includes_cached = u
            .cached_in_prompt
            .unwrap_or_else(|| prompt_includes_cached(dep));
        let state = self.cost.read().cost_with_status(
            &model_key,
            u.prompt_tokens,
            u.completion_tokens,
            u.cached_tokens,
            u.cache_creation_tokens,
            includes_cached,
            Some(&dep.provider.provider_type),
            Some(&dep.provider.name),
        );
        ctx.cost = state.cost;
        ctx.cache_hit = u.cached_tokens > 0;
        let savings = self.cache_savings(dep, &model_key, u);
        ctx.metadata
            .insert("cache_savings".to_string(), json!(savings));
        if state.unpriced {
            tracing::warn!(
                model = %model_key,
                provider = %dep.provider.name,
                group = %dep.group,
                prompt_tokens = u.prompt_tokens,
                completion_tokens = u.completion_tokens,
                "unpriced_model"
            );
        }
    }

    fn cache_savings(&self, dep: &Deployment, model_key: &str, u: &ir::Usage) -> f64 {
        self.cost.read().cache_savings(
            model_key,
            Some(&dep.provider.provider_type),
            Some(&dep.provider.name),
            u.cached_tokens,
        )
    }

    /// Port of `_price_stream`.
    fn price_stream(&self, ctx: &mut RequestContext, dep: &Deployment, u: &dl::UsageFinal) {
        let model_key = format!("{}/{}", dep.provider.provider_type, dep.model_id);
        ctx.stream_usage = Some(u.clone());
        ctx.usage = Some(ir::Usage {
            prompt_tokens: u.prompt,
            completion_tokens: u.output,
            cached_tokens: u.cached,
            reasoning_tokens: u.reasoning,
            estimated: u.estimated,
            cache_creation_tokens: u.cache_creation,
            cached_in_prompt: u.cached_in_prompt,
        });
        dep.settle_tokens(&ctx.request_id, u.prompt + u.output);
        let includes_cached = u
            .cached_in_prompt
            .unwrap_or_else(|| prompt_includes_cached(dep));
        let state = self.cost.read().cost_with_status(
            &model_key,
            u.prompt,
            u.output,
            u.cached,
            u.cache_creation,
            includes_cached,
            Some(&dep.provider.provider_type),
            Some(&dep.provider.name),
        );
        ctx.cost = state.cost;
        ctx.cache_hit = u.cached > 0;
        let usage = ctx.usage.clone().unwrap_or_default();
        let savings = self.cache_savings(dep, &model_key, &usage);
        ctx.metadata
            .insert("cache_savings".to_string(), json!(savings));
        if state.unpriced {
            tracing::warn!(
                model = %model_key,
                provider = %dep.provider.name,
                group = %dep.group,
                prompt_tokens = u.prompt,
                completion_tokens = u.output,
                "unpriced_model"
            );
        }
    }
}

/// A snapshot of a context for the pending-attempts list (the pump's final
/// fold): identity plus the data the merge reads.
fn snapshot_ctx(ctx: &RequestContext) -> RequestContext {
    let mut out = ctx.fork();
    out.usage = ctx.usage.clone();
    out.cost = ctx.cost;
    out.cache_hit = ctx.cache_hit;
    out.attempts = ctx.attempts.clone();
    out.metadata = ctx.metadata.clone();
    out.deployment = ctx.deployment.clone();
    out.provider_key = ctx.provider_key.clone();
    out.stream_usage = ctx.stream_usage.clone();
    out.stream_start_usage = ctx.stream_start_usage.clone();
    out
}

/// `call_one` for the non-streaming path.
struct CompleteCallOne {
    gw: Arc<Gateway>,
}

impl CallOne<ir::AssistantTurn> for CompleteCallOne {
    fn call<'a>(
        &'a self,
        dep: Arc<Deployment>,
        key: ProviderKeyRef,
        ctx: &'a mut RequestContext,
    ) -> BoxCallFut<'a, ir::AssistantTurn> {
        Box::pin(async move { self.gw.call(dep, key, ctx).await })
    }
}

/// `call_one` for the streaming path: one pump per attempt.
struct StreamCallOne {
    gw: Arc<Gateway>,
    q: mpsc::Sender<dl::IRStreamDelta>,
    pending: Arc<StdMutex<Vec<RequestContext>>>,
    live_metadata: Arc<StdMutex<Map<String, Value>>>,
}

impl CallOne<PumpHandle> for StreamCallOne {
    fn call<'a>(
        &'a self,
        dep: Arc<Deployment>,
        key: ProviderKeyRef,
        ctx: &'a mut RequestContext,
    ) -> BoxCallFut<'a, PumpHandle> {
        Box::pin(async move {
            let pump_ctx = ctx.fork();
            // Prior pre-connect attempts live in `pending` snapshots (merged
            // into the outer ctx at the end), so their count offsets the
            // `wiwi.attempt` number on this attempt's span.
            let attempt_offset = prior_attempt_count(ctx, &self.pending);
            Arc::clone(&self.gw)
                .spawn_pump(
                    dep,
                    key,
                    pump_ctx,
                    self.q.clone(),
                    self.pending.clone(),
                    PumpSpan::Own { attempt_offset },
                    Some(self.live_metadata.clone()),
                )
                .await
        })
    }
}

fn mirror_advisory_metadata(live: &StdMutex<Map<String, Value>>, ctx: &RequestContext) {
    let mut guard = live.lock();
    for key in ["translation_warnings", "tool_args_violations"] {
        let Some(Value::Array(incoming)) = ctx.metadata.get(key) else {
            continue;
        };
        let bucket = guard
            .entry(key.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(arr) = bucket.as_array_mut() {
            for item in incoming {
                if !arr.contains(item) {
                    arr.push(item.clone());
                }
            }
        }
    }
}

fn prior_attempt_count(ctx: &RequestContext, pending: &StdMutex<Vec<RequestContext>>) -> usize {
    ctx.attempts.len()
        + pending
            .lock()
            .iter()
            .map(|s| s.attempts.len())
            .sum::<usize>()
}

fn via_stream_connect_transport_error(e: &reqwest::Error) -> WiwiError {
    let timeout = e.is_timeout();
    let name = transport_exc_name(e, false);
    WiwiError::retryable(
        if timeout { 504 } else { 502 },
        if timeout {
            "timeout"
        } else {
            "api_connection_error"
        },
        format!("upstream {name}"),
    )
}

/// Python `_complete_via_stream._apply_event` + the loop-trip check its read
/// loop runs after each event (and after `parser.flush()`).
#[allow(clippy::too_many_arguments)]
fn apply_via_stream_event(
    gw: &Gateway,
    adapter: &mut dyn ProviderAdapter,
    ctx: &mut RequestContext,
    tool_schemas: &HashMap<String, Map<String, Value>>,
    acc: &mut ViaStreamTurnBuilder,
    loop_detector: &mut LoopDetector,
    loop_limit: i64,
    event: &str,
    data: &str,
    saw_content: &mut bool,
) -> Result<(), WiwiError> {
    let mut loop_tripped = false;
    for d in adapter.decode_stream_event(event, data) {
        if ctx.first_token_at.is_none() && delta_has_content(&d) {
            ctx.first_token_at = Some(std::time::Instant::now());
        }
        let content = match &d {
            dl::IRStreamDelta::TextDelta(t) => {
                if loop_detector.feed(&t.text) {
                    loop_tripped = true;
                }
                delta_has_content(&d)
            }
            dl::IRStreamDelta::ThinkingDelta(t) => {
                if loop_detector.feed(&t.text) {
                    loop_tripped = true;
                }
                delta_has_content(&d)
            }
            dl::IRStreamDelta::ToolCallOpen(_) | dl::IRStreamDelta::ServerToolResultDelta(_) => {
                true
            }
            _ => false,
        };
        let _ = acc.apply(gw, ctx, tool_schemas, d)?;
        if content {
            *saw_content = true;
        }
    }
    if loop_tripped {
        return Err(WiwiError::new(
            400,
            "api_error",
            format!("model loop detected ({loop_limit} repeating chunks)"),
        ));
    }
    Ok(())
}

fn usage_final_from_start(s: &dl::StreamStart) -> dl::UsageFinal {
    dl::UsageFinal {
        prompt: s.prompt,
        cached: s.cached,
        cache_creation: s.cache_creation,
        ..Default::default()
    }
}

fn usage_final_of(u: &ir::Usage) -> dl::UsageFinal {
    dl::UsageFinal {
        prompt: u.prompt_tokens,
        cached: u.cached_tokens,
        reasoning: u.reasoning_tokens,
        output: u.completion_tokens,
        cache_creation: u.cache_creation_tokens,
        estimated: u.estimated,
        cost: 0.0,
        cached_in_prompt: u.cached_in_prompt,
    }
}

/// Fold state for `_complete_via_stream` reassembly. Kept separate from the
/// pump task so the bounded channel can be drained while the pump is running.
#[derive(Default)]
struct ViaStreamTurnBuilder {
    text_parts: Vec<String>,
    think_stream: Vec<dl::IRStreamDelta>,
    tool_calls: Vec<ir::ToolUsePart>,
    open_calls: HashMap<i64, ir::ToolUsePart>,
    arg_bufs: HashMap<i64, Vec<String>>,
    usage: ir::Usage,
    stop_reason: ir::StopReason,
    stop_sequence: Option<String>,
    server_blocks: Vec<Value>,
    logprobs: Option<Map<String, Value>>,
    saw_terminal: bool,
}

impl ViaStreamTurnBuilder {
    /// Fold one delta. Returns `Ok(true)` on `StreamEnd`, `Err` on `StreamError`.
    fn apply(
        &mut self,
        gw: &Gateway,
        ctx: &mut RequestContext,
        tool_schemas: &HashMap<String, Map<String, Value>>,
        d: dl::IRStreamDelta,
    ) -> Result<bool, WiwiError> {
        match d {
            dl::IRStreamDelta::StreamStart(s) => {
                ctx.stream_start_usage = Some(usage_final_from_start(&s));
            }
            dl::IRStreamDelta::TextDelta(t) => {
                self.text_parts.push(t.text);
                self.think_stream.push(dl::IRStreamDelta::StreamEnd);
            }
            dl::IRStreamDelta::ThinkingDelta(t) => {
                self.think_stream.push(dl::IRStreamDelta::ThinkingDelta(t));
            }
            dl::IRStreamDelta::ToolCallOpen(o) => {
                self.open_calls.insert(
                    o.index,
                    ir::ToolUsePart {
                        id: o.id,
                        name: o.name,
                        args: Map::new(),
                        raw_args: Some(String::new()),
                        builtin: o.builtin,
                        block_type: o.block_type,
                        ..Default::default()
                    },
                );
                self.arg_bufs.insert(o.index, Vec::new());
                self.think_stream.push(dl::IRStreamDelta::StreamEnd);
            }
            dl::IRStreamDelta::ToolCallArgsDelta(a) => {
                if let Some(buf) = self.arg_bufs.get_mut(&a.index) {
                    buf.push(a.args_fragment);
                }
            }
            dl::IRStreamDelta::ToolCallClose(c) => {
                let raw = self
                    .arg_bufs
                    .remove(&c.index)
                    .map(|b| b.concat())
                    .unwrap_or_default();
                if let Some(tc) = self.open_calls.remove(&c.index) {
                    let tc = close_tool_use_args(tc, &raw);
                    gw.check_tool_args(ctx, &tc.name, &raw, tool_schemas.get(&tc.name));
                    self.tool_calls.push(tc);
                }
            }
            dl::IRStreamDelta::ServerToolResultDelta(s) => {
                self.server_blocks.push(Value::Object(s.block));
                self.think_stream.push(dl::IRStreamDelta::StreamEnd);
            }
            dl::IRStreamDelta::LogprobsDelta(l) => {
                self.logprobs = dl::merge_logprobs(self.logprobs.take(), l.logprobs.as_ref());
            }
            dl::IRStreamDelta::UsageFinal(u) => {
                self.usage = ir::Usage {
                    prompt_tokens: u.prompt,
                    completion_tokens: u.output,
                    cached_tokens: u.cached,
                    reasoning_tokens: u.reasoning,
                    cache_creation_tokens: u.cache_creation,
                    cached_in_prompt: u.cached_in_prompt,
                    estimated: u.estimated,
                };
            }
            dl::IRStreamDelta::Finish(f) => {
                self.stop_reason = f.stop_reason.unwrap_or(ir::StopReason::Stop);
                self.stop_sequence = f.stop_sequence;
                self.saw_terminal = true;
            }
            dl::IRStreamDelta::StreamEnd => {
                self.saw_terminal = true;
                return Ok(true);
            }
            dl::IRStreamDelta::StreamError(e) => {
                // Python `_complete_via_stream`: `WiwiError(502, "api_error",
                // d.message, retryable=d.kind != "status")`.
                let mut err = WiwiError::retryable(502, "api_error", e.message);
                err.retryable = e.kind != "status";
                return Err(err);
            }
        }
        Ok(false)
    }

    /// Flush still-open tool calls sorted by index, repairing `raw_args` and
    /// running advisory tool-args validation (AUDIT #534).
    fn flush_open_calls(
        &mut self,
        gw: &Gateway,
        ctx: &mut RequestContext,
        tool_schemas: &HashMap<String, Map<String, Value>>,
    ) {
        let mut indices: Vec<i64> = self.open_calls.keys().copied().collect();
        indices.sort_unstable();
        for idx in indices {
            if let Some(tc) = self.open_calls.remove(&idx) {
                let raw = self
                    .arg_bufs
                    .remove(&idx)
                    .map(|b| b.concat())
                    .unwrap_or_default();
                let tc = close_tool_use_args(tc, &raw);
                gw.check_tool_args(ctx, &tc.name, &raw, tool_schemas.get(&tc.name));
                self.tool_calls.push(tc);
            }
        }
    }

    fn into_turn(self) -> ir::AssistantTurn {
        let mut turn = ir::AssistantTurn {
            text: self.text_parts.concat(),
            tool_calls: self.tool_calls,
            stop_reason: self.stop_reason,
            stop_sequence: self.stop_sequence,
            usage: self.usage,
            server_blocks: self.server_blocks,
            logprobs: self.logprobs,
            ..Default::default()
        };
        turn.thinking = fold_thinking_parts(self.think_stream.iter());
        turn
    }
}

fn close_tool_use_args(mut tc: ir::ToolUsePart, raw: &str) -> ir::ToolUsePart {
    if !raw.is_empty() {
        match wiwi_streaming::partial_json::repair_to_object(raw) {
            Some(o) => tc.args = o,
            None => tc.raw_args = Some(raw.to_string()),
        }
    } else {
        tc.raw_args = Some(raw.to_string());
    }
    tc
}

fn tool_schemas(ctx: &RequestContext) -> HashMap<String, Map<String, Value>> {
    ctx.ir_req
        .tools
        .iter()
        .filter(|t| t.builtin.is_none())
        .map(|t| (t.name.clone(), t.parameters_json_schema.clone()))
        .collect()
}

fn failover_mode_of(router: &Router) -> FailoverMode {
    match router.settings.failover_mode {
        wiwi_config::models::FailoverMode::AnyError => FailoverMode::AnyError,
        wiwi_config::models::FailoverMode::Standard => FailoverMode::Standard,
    }
}

/// httpx exception class name approximation for a `reqwest::Error`, so
/// `AttemptRecord.status` matches Python's `type(e).__name__` (`ConnectTimeout`,
/// `ReadTimeout`, `ConnectError`, `ReadError`).
fn transport_exc_name(e: &reqwest::Error, during_body: bool) -> &'static str {
    if e.is_timeout() {
        if !during_body && e.is_connect() {
            "ConnectTimeout"
        } else {
            "ReadTimeout"
        }
    } else if e.is_connect() && !during_body {
        "ConnectError"
    } else {
        "ReadError"
    }
}

fn transport_error(e: &reqwest::Error) -> WiwiError {
    if e.is_timeout() {
        WiwiError::retryable(504, "timeout", transport_message(e))
    } else {
        WiwiError::retryable(502, "api_connection_error", transport_message(e))
    }
}

fn resp_retry_after(resp: &reqwest::Response) -> Option<f64> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_retry_after(Some(v)))
}

fn to_header_map(headers: &HashMap<String, String>) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        let name = match HeaderName::from_bytes(k.as_bytes()) {
            Ok(n) => n,
            Err(_) => continue,
        };
        let value = match HeaderValue::from_str(v) {
            Ok(v) => v,
            Err(_) => continue,
        };
        map.insert(name, value);
    }
    map
}

/// Port of `_decode_response_guarded`.
fn decode_guarded(
    adapter: &mut dyn ProviderAdapter,
    status: u16,
    body: &[u8],
    provider_name: &str,
) -> Result<ir::AssistantTurn, WiwiError> {
    let undecodable = |exc: &str| {
        WiwiError::retryable(
            502,
            "api_error",
            format!("upstream {provider_name} returned an undecodable 200 response: {exc}"),
        )
    };
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        // orjson raises JSONDecodeError on non-JSON bodies; adapters then
        // raise AttributeError when `.get` is called on a non-dict JSON value.
        Err(_) => return Err(undecodable("JSONDecodeError")),
    };
    if !parsed.is_object() {
        return Err(undecodable("AttributeError"));
    }
    Ok(adapter.decode_response(status, body))
}

/// Python `_put_frame` for non-terminal deltas: `put_nowait`, falling back to
/// a bounded 5s put before dropping content (never dropping on transient full).
async fn put_content_frame(q: &mpsc::Sender<dl::IRStreamDelta>, d: dl::IRStreamDelta) {
    if let Err(mpsc::error::TrySendError::Full(d)) = q.try_send(d) {
        let _ = tokio::time::timeout(Duration::from_secs(5), q.send(d)).await;
    }
}

async fn sleep_opt(seconds: Option<f64>) {
    match seconds {
        Some(s) if s > 0.0 => tokio::time::sleep(Duration::from_secs_f64(s)).await,
        Some(_) => tokio::task::yield_now().await,
        None => futures::future::pending::<()>().await,
    }
}

/// Port of `_retry_failure_error` (shared by the non-streaming arms).
#[allow(dead_code)]
fn retry_failure_error(
    status: u16,
    body: &str,
    retry_after: Option<f64>,
    dep: &Deployment,
) -> WiwiError {
    let mut err = error_from_provider_status(status, body, &dep.provider.name);
    if retry_after.is_some() {
        err.retry_after = retry_after;
    }
    err
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiwi_config::models::{
        CacheSettings, GeneralSettings, HealerSettings, RealtimeSettings, TelemetrySettings,
        WiwiSettings,
    };
    use wiwi_ir::{Message, Part, Role, TextPart};

    fn key_def(label: &str) -> wiwi_config::models::KeyDef {
        wiwi_config::models::KeyDef {
            label: label.to_string(),
            key: format!("sk-{label}"),
            weight: 1,
            enabled: true,
        }
    }

    fn router_for(base_url: &str, deployments: usize) -> Arc<Router> {
        let mut providers: Vec<wiwi_config::models::ProviderDef> = Vec::new();
        let mut model_list = Vec::new();
        for i in 0..deployments {
            let name = format!("p{i}");
            providers.push(wiwi_config::models::ProviderDef {
                name: name.clone(),
                provider: wiwi_config::models::ProviderType::Openai,
                base_url: Some(base_url.to_string()),
                timeout_s: Some(5.0),
                extra_headers: Default::default(),
                round_robin: true,
                enabled: true,
                keys: vec![key_def(&format!("k{i}"))],
                alias_id: None,
            });
            let params: wiwi_config::models::DeploymentParams = serde_json::from_value(json!({
                "provider": name,
                "model": "gpt-test",
            }))
            .unwrap();
            model_list.push(wiwi_config::models::ModelEntry {
                model_name: "g".to_string(),
                wiwi_params: params,
            });
        }
        let cfg = wiwi_config::models::WiwiConfig {
            providers,
            model_list,
            router_settings: wiwi_config::models::RouterSettings::default(),
            general_settings: GeneralSettings::default(),
            wiwi_settings: WiwiSettings::default(),
            cache_settings: CacheSettings::default(),
            healer: HealerSettings::default(),
            telemetry: TelemetrySettings::default(),
            realtime: RealtimeSettings::default(),
        };
        Arc::new(Router::new(&cfg).unwrap())
    }

    fn cost_engine() -> SharedCostEngine {
        let mut engine = CostEngine::new(None);
        engine.register("openai/gpt-test", 1e-6, 2e-6);
        Arc::new(RwLock::new(engine))
    }

    fn gateway_for(base_url: &str, deployments: usize) -> Arc<Gateway> {
        Gateway::new(router_for(base_url, deployments), cost_engine(), true)
    }

    fn ctx(stream: bool) -> RequestContext {
        let req = ir::Request {
            model: "g".to_string(),
            messages: vec![Message {
                role: Role::User,
                parts: vec![Part::Text(TextPart {
                    text: "hello".into(),
                    cache_control: None,
                })],
            }],
            stream,
            tools: vec![ir::Tool {
                name: "lookup".into(),
                description: "find".into(),
                parameters_json_schema: json!({"type": "object"}).as_object().unwrap().clone(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut ctx = RequestContext::new(Surface::Chat, req);
        ctx.group = Some("g".to_string());
        ctx
    }

    async fn serve_once(status: u16, extra: Vec<(&'static str, String)>, body: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 2048];
            loop {
                let n = sock.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let mut resp = format!("HTTP/1.1 {status} X\r\n").into_bytes();
            for (k, v) in extra {
                resp.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
            }
            resp.extend_from_slice(
                format!(
                    "Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            );
            resp.extend_from_slice(&body);
            let _ = sock.write_all(&resp).await;
            let _ = sock.flush().await;
        });
        format!("http://{addr}")
    }

    fn completion_body() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "id": "c1",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hello there"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        }))
        .unwrap()
    }

    fn sse_body() -> Vec<u8> {
        [
            r#"data: {"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":null}]}"#,
            "",
            r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#,
            "",
            "data: [DONE]",
            "",
            "",
        ]
        .join("\n")
        .into_bytes()
    }

    #[test]
    fn flatten_text_includes_tool_schemas_and_media_is_separate() {
        let base_ctx = ctx(false);
        let text = flatten_request_text(&base_ctx);
        assert!(text.contains("hello"));
        assert!(text.contains("lookup"));
        assert!(text.contains("parameters") || text.contains("object"));
        assert_eq!(media_tokens(&base_ctx), 0);
        let mut with_image = ctx(false);
        with_image.ir_req.messages[0]
            .parts
            .push(Part::Image(ir::ImagePart {
                b64: Some("A".repeat(400)),
                mime: "image/png".into(),
                ..Default::default()
            }));
        assert!(media_tokens(&with_image) > 0);
    }

    #[test]
    fn speaks_messages_follows_the_wire_not_the_provider_name() {
        let router = router_for("https://x/v1", 1);
        let (_, deps) = router.resolve_group("g");
        let dep = deps[0].clone();
        assert!(!speaks_messages(&dep));
        assert!(prompt_includes_cached(&dep));
    }

    #[test]
    fn merge_sums_usage_and_dedupes_warnings() {
        let mut origin = ctx(false);
        origin.usage = Some(ir::Usage {
            prompt_tokens: 5,
            completion_tokens: 2,
            ..Default::default()
        });
        origin.cost = 0.01;
        origin
            .metadata
            .insert("translation_warnings".into(), json!(["a"]));
        let mut resumed = ctx(false);
        resumed.usage = Some(ir::Usage {
            prompt_tokens: 7,
            completion_tokens: 3,
            cached_tokens: 2,
            estimated: true,
            ..Default::default()
        });
        resumed.cost = 0.02;
        resumed.cache_hit = true;
        resumed
            .metadata
            .insert("translation_warnings".into(), json!(["a", "b"]));
        merged_stream_usage(&mut resumed, 0.5);
        merge_resume_context(&mut origin, Some(&resumed));
        let u = origin.usage.unwrap();
        assert_eq!(
            (u.prompt_tokens, u.completion_tokens, u.cached_tokens),
            (12, 5, 2)
        );
        assert!(u.estimated);
        assert!((origin.cost - 0.03).abs() < 1e-12);
        assert!(origin.cache_hit);
        let warnings = origin.metadata["translation_warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        let su = origin.stream_usage.unwrap();
        assert_eq!((su.prompt, su.output), (7, 3));
        assert!((su.cost - 0.5).abs() < 1e-12);
    }

    fn merged_stream_usage(ctx: &mut RequestContext, cost: f64) {
        ctx.stream_usage = Some(dl::UsageFinal {
            prompt: 7,
            output: 3,
            cost,
            ..Default::default()
        });
    }

    #[test]
    fn accumulated_usage_sums_the_attempt_frames() {
        let mut origin = ctx(false);
        origin.usage = Some(ir::Usage {
            prompt_tokens: 4,
            completion_tokens: 1,
            ..Default::default()
        });
        origin.cost = 0.1;
        let mut resumed = ctx(false);
        resumed.usage = Some(ir::Usage {
            prompt_tokens: 6,
            completion_tokens: 2,
            ..Default::default()
        });
        resumed.cost = 0.2;
        let total = accumulated_stream_usage(&origin, &[resumed]).unwrap();
        assert_eq!((total.prompt, total.output), (10, 3));
        assert!((total.cost - 0.3).abs() < 1e-12);
        assert!(accumulated_stream_usage(&ctx(false), &[]).is_none());
    }

    fn router_with_keys(labels: &[&str]) -> Arc<Router> {
        let cfg = wiwi_config::models::WiwiConfig {
            providers: vec![wiwi_config::models::ProviderDef {
                name: "p0".into(),
                provider: wiwi_config::models::ProviderType::Openai,
                base_url: Some("http://127.0.0.1:9/v1".into()),
                timeout_s: Some(5.0),
                extra_headers: Default::default(),
                round_robin: true,
                enabled: true,
                keys: labels.iter().map(|l| key_def(l)).collect(),
                alias_id: None,
            }],
            model_list: vec![wiwi_config::models::ModelEntry {
                model_name: "g".into(),
                wiwi_params: serde_json::from_value(json!({
                    "provider": "p0",
                    "model": "gpt-test",
                }))
                .unwrap(),
            }],
            router_settings: wiwi_config::models::RouterSettings::default(),
            general_settings: GeneralSettings::default(),
            wiwi_settings: WiwiSettings::default(),
            cache_settings: CacheSettings::default(),
            healer: HealerSettings::default(),
            telemetry: TelemetrySettings::default(),
            realtime: RealtimeSettings::default(),
        };
        Arc::new(Router::new(&cfg).unwrap())
    }

    #[test]
    fn resume_needs_a_deployment_with_a_clean_key() {
        let gw = Gateway::new(router_with_keys(&["k0", "k1"]), cost_engine(), true);
        let ctx = ctx(true);
        assert_eq!(gw.resume_candidates(&ctx).len(), 1);
        // A pre-connect failure or a dropped stream records its credential;
        // the deployment is still a candidate on its sibling key.
        ctx.record_stream_failure("p0", "k0");
        let candidates = gw.resume_candidates(&ctx);
        assert_eq!(candidates.len(), 1);
        let (key, _) = candidates[0]
            .provider
            .pick_key(&ctx.stream_failed_labels_for("p0"), 1.0);
        assert_eq!(key.unwrap().label, "k1");
        // Every key burnt: the deployment must not be resumed on a repeat.
        ctx.record_stream_failure("p0", "k1");
        assert!(gw.resume_candidates(&ctx).is_empty());
    }

    #[test]
    fn log_event_reports_rate_and_attempts() {
        let mut ctx = ctx(true);
        ctx.usage = Some(ir::Usage {
            prompt_tokens: 10,
            completion_tokens: 100,
            ..Default::default()
        });
        ctx.cost = 0.5;
        ctx.status = 200;
        ctx.note_attempt("g/gpt-test", "p", "k", "ok", 120, "", "gpt-test");
        let started = ctx.started;
        ctx.first_token_at = Some(started + Duration::from_millis(200));
        ctx.last_token_at = Some(started + Duration::from_millis(2200));
        let ev = build_log_event(&ctx);
        assert_eq!(ev.tok_out, 100);
        assert_eq!(ev.attempts.len(), 1);
        assert_eq!(ev.attempts[0]["key"], json!("k"));
        assert!((ev.ttft_ms - 200.0).abs() < 1.0);
        assert!((ev.tps - 50.0).abs() < 0.5, "{}", ev.tps);
        assert!(ev.was_stream);
        assert_eq!(ev.model_group, "g");
    }

    #[tokio::test]
    async fn complete_decodes_prices_and_logs_the_attempt() {
        let base = serve_once(
            200,
            vec![("content-type", "application/json".into())],
            completion_body(),
        )
        .await;
        let gw = gateway_for(&base, 1);
        let mut ctx = ctx(false);
        let turn = gw.complete(&mut ctx).await.unwrap();
        assert_eq!(turn.text, "hello there");
        assert_eq!(turn.usage.prompt_tokens, 10);
        let usage = ctx.usage.unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (10, 5));
        // 10 fresh input @ $1e-6 + 5 output @ $2e-6.
        assert!((ctx.cost - (10e-6 + 10e-6)).abs() < 1e-12, "{}", ctx.cost);
        assert_eq!(ctx.attempts.len(), 1);
        assert_eq!(ctx.attempts[0].status, "ok");
    }

    #[tokio::test]
    async fn upstream_429_is_classified_and_cools_the_key() {
        let base = serve_once(
            429,
            vec![("retry-after", "7".into())],
            br#"{"error":{"message":"slow down"}}"#.to_vec(),
        )
        .await;
        let gw = gateway_for(&base, 1);
        let mut ctx = ctx(false);
        let err = gw.complete(&mut ctx).await.unwrap_err();
        assert_eq!((err.status, err.etype.as_str()), (429, "rate_limit_error"));
        assert_eq!(err.retry_after, Some(7.0));
        let acct = gw.router.provider("p0").unwrap();
        assert_eq!(acct.get_key("k0").unwrap().status, "cooling");
    }

    #[tokio::test]
    async fn a_failing_first_deployment_fails_over_to_the_second() {
        // One server answers 500, a second answers 200. The router picks
        // providers by cross-provider WRR, so both are candidates.
        let bad = serve_once(500, vec![], br#"{"error":{"message":"boom"}}"#.to_vec()).await;
        let good = serve_once(
            200,
            vec![("content-type", "application/json".into())],
            completion_body(),
        )
        .await;
        let mut providers = Vec::new();
        let mut model_list = Vec::new();
        for (i, base) in [bad.as_str(), good.as_str()].iter().enumerate() {
            providers.push(wiwi_config::models::ProviderDef {
                name: format!("p{i}"),
                provider: wiwi_config::models::ProviderType::Openai,
                base_url: Some((*base).to_string()),
                timeout_s: Some(5.0),
                extra_headers: Default::default(),
                round_robin: true,
                enabled: true,
                keys: vec![key_def(&format!("k{i}"))],
                alias_id: None,
            });
            let params: wiwi_config::models::DeploymentParams =
                serde_json::from_value(json!({"provider": format!("p{i}"), "model": "gpt-test"}))
                    .unwrap();
            model_list.push(wiwi_config::models::ModelEntry {
                model_name: "g".to_string(),
                wiwi_params: params,
            });
        }
        let cfg = wiwi_config::models::WiwiConfig {
            providers,
            model_list,
            router_settings: wiwi_config::models::RouterSettings::default(),
            general_settings: GeneralSettings::default(),
            wiwi_settings: WiwiSettings::default(),
            cache_settings: CacheSettings::default(),
            healer: HealerSettings::default(),
            telemetry: TelemetrySettings::default(),
            realtime: RealtimeSettings::default(),
        };
        let router = Arc::new(Router::new(&cfg).unwrap());
        let gw = Gateway::new(router, cost_engine(), true);
        let mut ctx = ctx(false);
        let turn = gw.complete(&mut ctx).await.unwrap();
        assert_eq!(turn.text, "hello there");
        assert_eq!(ctx.attempts.len(), 2, "{:?}", ctx.attempts);
        assert!(ctx.attempts.iter().any(|a| a.status == "http_500"));
    }

    #[tokio::test]
    async fn streaming_emits_one_start_text_usage_finish_and_end() {
        let base = serve_once(
            200,
            vec![("content-type", "text/event-stream".into())],
            sse_body(),
        )
        .await;
        let gw = gateway_for(&base, 1);
        let mut ctx = ctx(true);
        ctx.ir_req.stream_options_include_usage = true;
        let mut out = gw.stream(ctx);
        let mut deltas: Vec<dl::IRStreamDelta> = Vec::new();
        while let Some(item) = out.rx.recv().await {
            if let StreamItem::Delta(d) = item {
                deltas.push(d);
            }
        }
        let ctx = out.handle.await.unwrap();
        let starts = deltas
            .iter()
            .filter(|d| matches!(d, dl::IRStreamDelta::StreamStart(_)))
            .count();
        assert_eq!(starts, 1, "{deltas:?}");
        let text: String = deltas
            .iter()
            .filter_map(|d| match d {
                dl::IRStreamDelta::TextDelta(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "hi");
        assert!(deltas
            .iter()
            .any(|d| matches!(d, dl::IRStreamDelta::UsageFinal(_))));
        assert!(deltas
            .iter()
            .any(|d| matches!(d, dl::IRStreamDelta::Finish(_))));
        assert!(matches!(deltas.last(), Some(dl::IRStreamDelta::StreamEnd)));
        let usage = ctx.usage.expect("priced");
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (3, 2));
        assert!(ctx.cost > 0.0);
        assert!(ctx.first_token_at.is_some());
        assert_eq!(ctx.attempts.len(), 1);
    }

    /// Round 242 — the live keep-alive covers every surface, not just
    /// Messages. The ping frame used to be gated on `Surface::Messages`, so a
    /// silent OpenAI-surface upstream left the client with no bytes at all and
    /// an idle proxy could reap the connection. The other surfaces now get the
    /// same SSE comment the replay tail already sends.
    #[tokio::test]
    async fn keep_alive_comment_fires_on_non_anthropic_surfaces() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 2048];
            let _ = sock.read(&mut buf).await;
            sock.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
            sock.flush().await.unwrap();
            // Hold the body back for several ping intervals.
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            let body = sse_body();
            sock.write_all(format!("{:x}\r\n", body.len()).as_bytes())
                .await
                .unwrap();
            sock.write_all(&body).await.unwrap();
            sock.write_all(b"\r\n0\r\n\r\n").await.unwrap();
            sock.flush().await.unwrap();
        });
        let base = format!("http://{addr}");

        let providers = vec![wiwi_config::models::ProviderDef {
            name: "p0".to_string(),
            provider: wiwi_config::models::ProviderType::Openai,
            base_url: Some(base),
            timeout_s: Some(5.0),
            extra_headers: Default::default(),
            round_robin: true,
            enabled: true,
            keys: vec![key_def("k0")],
            alias_id: None,
        }];
        let params: wiwi_config::models::DeploymentParams =
            serde_json::from_value(json!({"provider": "p0", "model": "gpt-test"})).unwrap();
        let model_list = vec![wiwi_config::models::ModelEntry {
            model_name: "g".to_string(),
            wiwi_params: params,
        }];
        let rs = wiwi_config::models::RouterSettings {
            stream_ping_interval_s: 0.1,
            ..Default::default()
        };
        let cfg = wiwi_config::models::WiwiConfig {
            providers,
            model_list,
            router_settings: rs,
            general_settings: GeneralSettings::default(),
            wiwi_settings: WiwiSettings::default(),
            cache_settings: CacheSettings::default(),
            healer: HealerSettings::default(),
            telemetry: TelemetrySettings::default(),
            realtime: RealtimeSettings::default(),
        };
        let router = Arc::new(Router::new(&cfg).unwrap());
        let gw = Gateway::new(router, cost_engine(), true);
        let mut out = gw.stream(ctx(true));
        let mut frames: Vec<Vec<u8>> = Vec::new();
        while let Some(item) = out.rx.recv().await {
            if let StreamItem::Frame(f) = item {
                frames.push(f);
            }
        }
        let _ = out.handle.await.unwrap();
        assert!(
            frames.iter().any(|f| f == b": keep-alive\n\n"),
            "the keep-alive comment did not fire on the chat surface: {frames:?}"
        );
    }

    #[tokio::test]
    async fn streaming_surfaces_an_upstream_error_envelope() {
        let body = [
            r#"data: {"error":{"message":"model exploded","type":"api_error"}}"#,
            "",
            "",
        ]
        .join("\n")
        .into_bytes();
        let base = serve_once(
            200,
            vec![("content-type", "text/event-stream".into())],
            body,
        )
        .await;
        let gw = gateway_for(&base, 1);
        let out = gw.stream(ctx(true));
        let mut rx = out.rx;
        let mut saw_error = false;
        while let Some(item) = rx.recv().await {
            if let StreamItem::Delta(dl::IRStreamDelta::StreamError(e)) = item {
                assert_eq!(e.message, "model exploded");
                saw_error = true;
            }
        }
        assert!(saw_error);
        let _ = out.handle.await;
    }

    #[test]
    fn empty_deltas_are_not_model_output_for_idle_budget() {
        assert!(!delta_has_content(&dl::IRStreamDelta::TextDelta(
            dl::TextDelta {
                text: String::new()
            }
        )));
        assert!(!delta_has_content(&dl::IRStreamDelta::ThinkingDelta(
            dl::ThinkingDelta {
                text: String::new(),
                signature: Some("sig".into()),
                block_type: None,
                data: None,
                encrypted_content: None,
            }
        )));
        assert!(delta_has_content(&dl::IRStreamDelta::TextDelta(
            dl::TextDelta { text: "x".into() }
        )));
    }

    fn flatten_single(part: Part) -> String {
        let mut c = ctx(false);
        c.ir_req.tools.clear();
        c.ir_req.messages[0].parts = vec![part];
        flatten_request_text(&c)
    }

    #[test]
    fn flatten_text_treats_empty_strings_as_falsy() {
        assert_eq!(
            flatten_single(Part::Image(ir::ImagePart {
                url: Some(String::new()),
                file_id: Some("fid".into()),
                mime: "image/png".into(),
                ..Default::default()
            })),
            "fid"
        );
        assert_eq!(
            flatten_single(Part::Image(ir::ImagePart {
                url: Some("https://img".into()),
                file_id: Some("fid".into()),
                mime: "image/png".into(),
                ..Default::default()
            })),
            "https://img"
        );
        assert_eq!(
            flatten_single(Part::ToolUse(ir::ToolUsePart {
                id: "t1".into(),
                name: "lookup".into(),
                args: json!({"a": 1}).as_object().unwrap().clone(),
                raw_args: Some(String::new()),
                ..Default::default()
            })),
            "lookup {\"a\":1}"
        );
        assert_eq!(
            flatten_single(Part::ToolUse(ir::ToolUsePart {
                id: "t1".into(),
                name: "lookup".into(),
                args: json!({"a": 1}).as_object().unwrap().clone(),
                raw_args: Some("{\"raw\":true}".into()),
                ..Default::default()
            })),
            "lookup {\"raw\":true}"
        );
        assert_eq!(
            flatten_single(Part::Document(ir::DocumentPart {
                url: Some(String::new()),
                name: Some("report.pdf".into()),
                context: Some("note".into()),
                mime: "application/pdf".into(),
                ..Default::default()
            })),
            "report.pdf note"
        );
        assert_eq!(
            flatten_single(Part::ToolResult(ir::ToolResultPart {
                content: "out".into(),
                images: vec![ir::ImagePart {
                    url: Some(String::new()),
                    file_id: Some("tr-file".into()),
                    mime: "image/png".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            "out tr-file"
        );
    }

    #[test]
    fn media_tokens_applies_base64_3_4_once() {
        // Python: raw = (1040 * 3) // 4 = 780; 780 // 260 = 3 png tokens.
        let mut c = ctx(false);
        c.ir_req.messages[0].parts.push(Part::Image(ir::ImagePart {
            b64: Some("A".repeat(1040)),
            mime: "image/png".into(),
            ..Default::default()
        }));
        assert_eq!(media_tokens(&c), 3);
        assert_eq!(media_tokens(&c), estimate_media_tokens(1040, "image/png"));

        // PDF: raw = 21000 bytes -> 6 pages * 1500 = 9000 tokens.
        let mut doc = ctx(false);
        doc.ir_req.messages[0]
            .parts
            .push(Part::Document(ir::DocumentPart {
                b64: Some("B".repeat(28_000)),
                mime: "application/pdf".into(),
                ..Default::default()
            }));
        assert_eq!(media_tokens(&doc), 9000);

        // Empty b64 is falsy in Python and costs nothing.
        let mut empty = ctx(false);
        empty.ir_req.messages[0]
            .parts
            .push(Part::Image(ir::ImagePart {
                b64: Some(String::new()),
                mime: "image/png".into(),
                ..Default::default()
            }));
        assert_eq!(media_tokens(&empty), 0);
    }

    #[test]
    fn via_stream_leftover_tool_calls_flush_sorted_repaired_and_validated() {
        let gw = gateway_for("http://127.0.0.1:9", 1);
        let mut c = ctx(false);
        c.ir_req.tools[0].parameters_json_schema = json!({
            "type": "object",
            "required": ["q"],
            "properties": {"q": {"type": "string"}}
        })
        .as_object()
        .unwrap()
        .clone();
        let schemas = tool_schemas(&c);
        let mut acc = ViaStreamTurnBuilder::default();
        for (idx, id) in [(5, "call-five"), (2, "call-two"), (8, "call-eight")] {
            acc.apply(
                &gw,
                &mut c,
                &schemas,
                dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
                    index: idx,
                    id: id.to_string(),
                    name: "lookup".to_string(),
                    builtin: None,
                    block_type: Default::default(),
                }),
            )
            .unwrap();
        }
        for (idx, frag) in [
            (5, "{\"q\":\"hel"),
            (5, "lo\"}"),
            (2, "{\"q\":42}"),
            (8, "123"),
        ] {
            acc.apply(
                &gw,
                &mut c,
                &schemas,
                dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
                    index: idx,
                    args_fragment: frag.to_string(),
                }),
            )
            .unwrap();
        }
        acc.flush_open_calls(&gw, &mut c, &schemas);
        let ids: Vec<&str> = acc.tool_calls.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["call-two", "call-five", "call-eight"]);
        assert_eq!(acc.tool_calls[1].args.get("q"), Some(&json!("hello")));
        // Unrepairable/non-object raw JSON is preserved verbatim in raw_args.
        assert_eq!(acc.tool_calls[2].raw_args.as_deref(), Some("123"));
        let violations = c.metadata["tool_args_violations"]
            .as_array()
            .expect("validation ran on unclosed calls");
        assert!(!violations.is_empty(), "{violations:?}");
    }

    #[test]
    fn via_stream_stream_error_maps_like_python() {
        let gw = gateway_for("http://127.0.0.1:9", 1);
        for (kind, retryable) in [("status", false), ("timeout", true), ("connection", true)] {
            let mut c = ctx(false);
            let mut acc = ViaStreamTurnBuilder::default();
            let schemas = tool_schemas(&c);
            let err = acc
                .apply(
                    &gw,
                    &mut c,
                    &schemas,
                    dl::IRStreamDelta::StreamError(dl::StreamError {
                        message: "boom".into(),
                        kind: kind.to_string(),
                        status: Some(429),
                        etype: Some("rate_limit_error".into()),
                    }),
                )
                .unwrap_err();
            assert_eq!((err.status, err.etype.as_str()), (502, "api_error"));
            assert_eq!(err.retryable, retryable);
            assert_eq!(err.message, "boom");
        }
    }

    #[tokio::test]
    async fn via_stream_drain_handles_over_4096_bounded_deltas_without_deadlock() {
        let gw = gateway_for("http://127.0.0.1:9", 1);
        let (tx, mut q_rx) = mpsc::channel::<dl::IRStreamDelta>(4096);
        let producer = tokio::spawn(async move {
            for _ in 0..10_000 {
                tx.send(dl::IRStreamDelta::TextDelta(dl::TextDelta {
                    text: "x".to_string(),
                }))
                .await
                .unwrap();
            }
            tx.send(dl::IRStreamDelta::StreamEnd).await.unwrap();
        });
        let mut c = ctx(false);
        let schemas = tool_schemas(&c);
        let mut acc = ViaStreamTurnBuilder::default();
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut saw_end = false;
            while let Some(d) = q_rx.recv().await {
                if acc.apply(&gw, &mut c, &schemas, d).unwrap() {
                    saw_end = true;
                    break;
                }
            }
            assert!(saw_end);
        })
        .await
        .expect("consumer drains concurrently with producer instead of deadlocking");
        producer.await.unwrap();
        assert_eq!(acc.text_parts.len(), 10_000);
    }

    fn key_ref(label: &str) -> ProviderKeyRef {
        ProviderKeyRef::new(label.to_string(), format!("sk-{label}"))
    }

    #[tokio::test]
    async fn undecodable_200_records_decode_error_without_pricing() {
        for (raw, exc) in [
            (
                "<html>interstitial</html>".as_bytes().to_vec(),
                "JSONDecodeError",
            ),
            ("[1, 2]".as_bytes().to_vec(), "AttributeError"),
        ] {
            let base = serve_once(200, vec![], raw).await;
            let gw = gateway_for(&base, 1);
            let (_, deps) = gw.router.resolve_group("g");
            let dep = deps[0].clone();
            let mut c = ctx(false);
            let err = gw
                .call_once(dep.clone(), key_ref("k0"), &mut c)
                .await
                .unwrap_err();
            assert_eq!((err.status, err.etype.as_str()), (502, "api_error"));
            assert!(err.retryable);
            assert_eq!(
                err.message,
                format!(
                    "upstream {} returned an undecodable 200 response: {exc}",
                    dep.provider.name
                )
            );
            assert_eq!(c.attempts.len(), 1);
            assert_eq!(c.attempts[0].status, "decode_error");
            assert!(c.usage.is_none(), "decode failure must not price the turn");
            assert_eq!(c.cost, 0.0);
        }
    }

    #[tokio::test]
    async fn truncated_200_body_records_transport_read_error_not_decode_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 5000\r\nConnection: close\r\n\r\n{\"choices\":";
            sock.write_all(resp).await.unwrap();
            let _ = sock.shutdown().await;
        });
        let gw = gateway_for(&format!("http://{addr}"), 1);
        let (_, deps) = gw.router.resolve_group("g");
        let dep = deps[0].clone();
        let mut c = ctx(false);
        let err = gw.call_once(dep, key_ref("k0"), &mut c).await.unwrap_err();
        assert_eq!(
            (err.status, err.etype.as_str()),
            (502, "api_connection_error")
        );
        assert!(err.retryable);
        assert_eq!(c.attempts.len(), 1);
        assert_eq!(c.attempts[0].status, "ReadError");
        assert!(c.usage.is_none());
    }

    fn force_stream_gateway_for(base_url: &str) -> Arc<Gateway> {
        // The >4096-delta test deliberately repeats "x" thousands of times.
        let router_settings = wiwi_config::models::RouterSettings {
            stream_loop_detection: false,
            ..Default::default()
        };
        let cfg = wiwi_config::models::WiwiConfig {
            providers: vec![wiwi_config::models::ProviderDef {
                name: "opencode_p".into(),
                provider: wiwi_config::models::ProviderType::Opencode,
                base_url: Some(base_url.to_string()),
                timeout_s: Some(5.0),
                extra_headers: Default::default(),
                round_robin: true,
                enabled: true,
                keys: vec![key_def("k0")],
                alias_id: None,
            }],
            model_list: vec![wiwi_config::models::ModelEntry {
                model_name: "g".into(),
                wiwi_params: serde_json::from_value(json!({
                    "provider": "opencode_p",
                    "model": "qwen3.8-max",
                }))
                .unwrap(),
            }],
            router_settings,
            general_settings: GeneralSettings::default(),
            wiwi_settings: WiwiSettings::default(),
            cache_settings: CacheSettings::default(),
            healer: HealerSettings::default(),
            telemetry: TelemetrySettings::default(),
            realtime: RealtimeSettings::default(),
        };
        let mut engine = CostEngine::new(None);
        engine.register("opencode/qwen3.8-max", 1e-6, 2e-6);
        Gateway::new(
            Arc::new(Router::new(&cfg).unwrap()),
            Arc::new(RwLock::new(engine)),
            true,
        )
    }

    async fn serve_sse_batches(batches: Vec<Vec<u8>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 2048];
            loop {
                let n = sock.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let head =
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            if sock.write_all(head).await.is_err() {
                return;
            }
            for b in batches {
                if sock.write_all(&b).await.is_err() {
                    return;
                }
                let _ = sock.flush().await;
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            let _ = sock.shutdown().await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn force_stream_via_stream_drains_over_4096_deltas_end_to_end() {
        // 6000 text deltas in batches, so the consumer must keep draining
        // while the pump runs (old code awaited the pump before reading q_rx
        // and deadlocked once the 4096-slot channel filled).
        let mut batches = Vec::new();
        for _ in 0..60 {
            let mut batch = String::new();
            for _ in 0..100 {
                batch.push_str(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"},\"finish_reason\":null}]}\n\n",
                );
            }
            batches.push(batch.into_bytes());
        }
        batches.push(b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":6000}}\n\ndata: [DONE]\n\n".to_vec());
        let base = serve_sse_batches(batches).await;
        let gw = force_stream_gateway_for(&base);
        let (_, deps) = gw.router.resolve_group("g");
        let mut c = ctx(false);
        let turn = tokio::time::timeout(
            Duration::from_secs(10),
            gw.call_once(deps[0].clone(), key_ref("k0"), &mut c),
        )
        .await
        .expect("force_stream completion must not deadlock on >4096 deltas")
        .unwrap();
        assert_eq!(turn.text.len(), 6000, "all 6000 text deltas folded");
        assert_eq!(turn.usage.prompt_tokens, 9);
        assert_eq!(turn.usage.completion_tokens, 6000);
        // Unconditional `price` on success: ctx.usage/cost reflect turn.usage.
        assert_eq!(c.usage.as_ref().map(|u| u.prompt_tokens), Some(9));
        assert!(
            c.cost > 0.0,
            "priced on success even when prompt_tokens > 0"
        );
        assert!(c.attempts.iter().any(|a| a.status == "ok"));
    }

    #[tokio::test]
    async fn force_stream_via_stream_maps_stream_error_and_bills_partial() {
        let sse = [
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial answer\"}}]}",
            "",
            "data: {\"error\":{\"message\":\"boom from upstream\"}}",
            "",
            "",
        ]
        .join("\n")
        .into_bytes();
        let base = serve_once(200, vec![], sse).await;
        let gw = force_stream_gateway_for(&base);
        let (_, deps) = gw.router.resolve_group("g");
        let mut c = ctx(false);
        let err = gw
            .call_once(deps[0].clone(), key_ref("k0"), &mut c)
            .await
            .unwrap_err();
        assert_eq!((err.status, err.etype.as_str()), (502, "api_error"));
        assert!(!err.retryable, "kind=status maps to retryable=False");
        assert_eq!(err.message, "boom from upstream");
        // Partial usage/cost from the pump's _bill_partial was folded into ctx.
        let usage = c.usage.expect("partial usage billed on error");
        assert!(usage.prompt_tokens > 0 || usage.completion_tokens > 0);
    }

    // -- attempt-span telemetry and pump parity tests ------------------------

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Read one HTTP/1.1 request (headers + Content-Length body) from `sock`.
    async fn read_http_head_and_body(
        sock: &mut tokio::net::TcpStream,
        pending: &mut Vec<u8>,
    ) -> Option<(String, Vec<u8>)> {
        loop {
            if let Some(end) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                let head_end = end + 4;
                let head = String::from_utf8_lossy(&pending[..end]).into_owned();
                let mut content_len = 0usize;
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if pending.len() >= head_end + content_len {
                    let rest = pending.split_off(head_end + content_len);
                    let body = pending[head_end..].to_vec();
                    *pending = rest;
                    return Some((head, body));
                }
            }
            let mut tmp = [0u8; 4096];
            let n = sock.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            pending.extend_from_slice(&tmp[..n]);
        }
    }

    fn header_in(head: &str, name: &str) -> Option<String> {
        head.lines().skip(1).find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case(name) {
                Some(v.trim().to_string())
            } else {
                None
            }
        })
    }

    fn raw_http_response(
        status: u16,
        content_type: &str,
        extra_headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {status} Status\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        )
        .into_bytes();
        for (k, v) in extra_headers {
            out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&body);
        out
    }

    /// Serve `responses` on consecutive connections, recording each request's
    /// header block in arrival order.
    async fn serve_sequence(
        responses: Vec<Vec<u8>>,
    ) -> (String, Arc<StdMutex<Vec<String>>>, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let heads = Arc::new(StdMutex::new(Vec::new()));
        let out_heads = heads.clone();
        let handle = tokio::spawn(async move {
            for resp in responses {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut pending = Vec::new();
                if let Some((head, _)) = read_http_head_and_body(&mut sock, &mut pending).await {
                    out_heads.lock().push(head);
                }
                let _ = sock.write_all(&resp).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}"), heads, handle)
    }

    fn router_with_rs(
        base_url: &str,
        tweak: impl FnOnce(&mut wiwi_config::models::RouterSettings),
    ) -> Arc<Router> {
        let mut providers = Vec::new();
        let mut model_list = Vec::new();
        for i in 0..2 {
            let name = format!("p{i}");
            providers.push(wiwi_config::models::ProviderDef {
                name: name.clone(),
                provider: wiwi_config::models::ProviderType::Openai,
                base_url: Some(base_url.to_string()),
                timeout_s: Some(5.0),
                extra_headers: Default::default(),
                round_robin: true,
                enabled: true,
                keys: vec![key_def(&format!("k{i}"))],
                alias_id: None,
            });
            let params: wiwi_config::models::DeploymentParams =
                serde_json::from_value(json!({"provider": name, "model": "gpt-test"})).unwrap();
            model_list.push(wiwi_config::models::ModelEntry {
                model_name: "g".into(),
                wiwi_params: params,
            });
        }
        let cfg = wiwi_config::models::WiwiConfig {
            providers,
            model_list,
            router_settings: {
                let mut rs = wiwi_config::models::RouterSettings::default();
                tweak(&mut rs);
                rs
            },
            general_settings: GeneralSettings::default(),
            wiwi_settings: WiwiSettings::default(),
            cache_settings: CacheSettings::default(),
            healer: HealerSettings::default(),
            telemetry: TelemetrySettings::default(),
            realtime: RealtimeSettings::default(),
        };
        Arc::new(Router::new(&cfg).unwrap())
    }

    async fn run_one_pump(
        gw: &Arc<Gateway>,
        dep: Arc<Deployment>,
        c: RequestContext,
    ) -> (RequestContext, Option<WiwiError>, Vec<dl::IRStreamDelta>) {
        let (q_tx, mut q_rx) = mpsc::channel::<dl::IRStreamDelta>(4096);
        let (ready_tx, ready_rx) = oneshot::channel::<Option<WiwiError>>();
        let pending = Arc::new(StdMutex::new(Vec::new()));
        let task = tokio::spawn({
            let gw = gw.clone();
            async move {
                gw.pump(
                    dep,
                    key_ref("k0"),
                    c,
                    q_tx,
                    ready_tx,
                    pending,
                    PumpSpan::Own { attempt_offset: 0 },
                    None,
                )
                .await
            }
        });
        let ready_result = tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("pump always signals ready")
            .expect("ready sender not dropped");
        let ret = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("pump exits")
            .expect("pump task did not panic");
        let mut deltas = Vec::new();
        while let Ok(d) = q_rx.try_recv() {
            deltas.push(d);
        }
        (ret, ready_result, deltas)
    }

    #[tokio::test]
    async fn truncated_non_200_body_records_transport_read_error() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut pending = Vec::new();
            let _ = read_http_head_and_body(&mut sock, &mut pending).await;
            let resp = b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: 5000\r\nConnection: close\r\n\r\n{\"error\":";
            sock.write_all(resp).await.unwrap();
            let _ = sock.shutdown().await;
        });
        let gw = gateway_for(&format!("http://{addr}"), 1);
        let (_, deps) = gw.router.resolve_group("g");
        let dep = deps[0].clone();
        let mut c = ctx(false);
        let err = gw
            .call_once(dep.clone(), key_ref("k0"), &mut c)
            .await
            .expect_err("truncated 500 body fails as transport error");
        assert_eq!(
            (err.status, err.etype.as_str()),
            (502, "api_connection_error")
        );
        assert!(err.retryable);
        assert_eq!(c.attempts.len(), 1);
        assert_eq!(c.attempts[0].status, "ReadError");
        assert_eq!(dep.inflight(), 0);
    }

    #[tokio::test]
    async fn pump_empty_200_records_no_output_attempt_and_releases_inflight() {
        let resp = raw_http_response(200, "text/event-stream", &[], Vec::new());
        let (base, _, server) = serve_sequence(vec![resp]).await;
        let gw = gateway_for(&base, 1);
        let (_, deps) = gw.router.resolve_group("g");
        let dep = deps[0].clone();
        assert_eq!(dep.inflight(), 0);
        let (ret, ready, _deltas) = run_one_pump(&gw, dep.clone(), ctx(true)).await;
        assert_eq!(ready.unwrap().status, 502);
        assert_eq!(ret.attempts.len(), 1);
        assert_eq!(ret.attempts[0].status, "no_output");
        assert!(ret.attempt_span.is_none());
        assert_eq!(dep.inflight(), 0);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn pump_401_refresh_records_both_attempts_and_ok_after_refresh() {
        let r401 = raw_http_response(
            401,
            "application/json",
            &[],
            br#"{"error":{"message":"token expired"}}"#.to_vec(),
        );
        let r200 = raw_http_response(200, "text/event-stream", &[], sse_body());
        let (base, heads, server) = serve_sequence(vec![r401, r200]).await;
        let gw = gateway_for(&base, 1);
        let (_, deps) = gw.router.resolve_group("g");
        let dep = deps[0].clone();
        let dep_for_hook = dep.clone();
        gw.set_refresh_hook(
            "openai",
            Arc::new(move |_, label| {
                let dep = dep_for_hook.clone();
                Box::pin(async move {
                    dep.provider
                        .update_key(&label, |k| k.secret = "sk-rotated".to_string());
                    true
                })
            }),
        );
        let (ret, ready, _deltas) = run_one_pump(&gw, dep.clone(), ctx(true)).await;
        assert!(ready.is_none(), "pump became ready: {ready:?}");
        assert_eq!(
            ret.attempts
                .iter()
                .map(|a| a.status.as_str())
                .collect::<Vec<_>>(),
            vec!["http_401", "ok_after_refresh"]
        );
        assert!(ret.attempt_span.is_none());
        assert_eq!(dep.inflight(), 0);
        let u = ret.usage.as_ref().expect("stream priced");
        assert_eq!((u.prompt_tokens, u.completion_tokens), (3, 2));
        {
            let heads = heads.lock();
            assert_eq!(heads.len(), 2);
            assert!(header_in(&heads[1], "authorization")
                .unwrap_or_default()
                .contains("sk-rotated"));
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn stream_failover_merges_failed_preconnect_attempt_records() {
        let r429 = raw_http_response(
            429,
            "application/json",
            &[("retry-after", "0")],
            br#"{"error":{"message":"rate limited"}}"#.to_vec(),
        );
        let r200 = raw_http_response(200, "text/event-stream", &[], sse_body());
        let (base, _, _server) = serve_sequence(vec![r429, r200]).await;
        let gw = Gateway::new(
            router_with_rs(&base, |rs| rs.num_retries = 0),
            cost_engine(),
            true,
        );
        let out = gw.stream(ctx(true));
        let mut rx = out.rx;
        let mut saw_end = false;
        while let Some(item) = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("stream terminates")
        {
            if let StreamItem::Delta(dl::IRStreamDelta::StreamEnd) = item {
                saw_end = true;
            }
        }
        assert!(saw_end);
        let merged = out.handle.await.unwrap();
        assert_eq!(
            merged
                .attempts
                .iter()
                .map(|a| a.status.as_str())
                .collect::<Vec<_>>(),
            vec!["http_429", "ok"],
            "pre-connect failed pump attempt must reach ctx.attempts"
        );
    }

    #[tokio::test]
    async fn pump_grace_drain_parses_post_cancel_usage_for_billing() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (sent_tx, sent_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut pending = Vec::new();
            let _ = read_http_head_and_body(&mut sock, &mut pending).await;
            let head =
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let part1 = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n";
            sock.write_all(head).await.unwrap();
            sock.write_all(part1).await.unwrap();
            sock.flush().await.unwrap();
            let _ = sent_tx.send(());
            let _ = release_rx.await;
            let part2 = b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":7}}\n\ndata: [DONE]\n\n";
            sock.write_all(part2).await.unwrap();
            sock.flush().await.unwrap();
            let _ = sock.shutdown().await;
        });
        let gw = Gateway::new(
            router_with_rs(&format!("http://{addr}"), |rs| {
                rs.stream_grace_drain_s = 2.0
            }),
            cost_engine(),
            true,
        );

        let (_, deps) = gw.router.resolve_group("g");
        let dep = deps[0].clone();
        let mut c = ctx(true);
        let cancel = c.cancel_handle();
        c.set_cancel_handle(cancel.clone());
        let (q_tx, mut q_rx) = mpsc::channel::<dl::IRStreamDelta>(64);
        let (ready_tx, ready_rx) = oneshot::channel::<Option<WiwiError>>();
        let pending = Arc::new(StdMutex::new(Vec::new()));
        let pump_task = tokio::spawn({
            let gw = gw.clone();
            async move {
                gw.pump(
                    dep,
                    key_ref("k0"),
                    c,
                    q_tx,
                    ready_tx,
                    pending,
                    PumpSpan::Own { attempt_offset: 0 },
                    None,
                )
                .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), sent_rx)
            .await
            .expect("server sent first chunk")
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), q_rx.recv())
            .await
            .expect("first content delta arrives")
            .expect("channel open");
        assert!(matches!(first, dl::IRStreamDelta::TextDelta(_)));
        assert!(ready_rx.await.unwrap().is_none());
        // Cancel with grace drain armed, then let upstream deliver usage tail.
        cancel.cancel();
        let _ = release_tx.send(());
        let ret = tokio::time::timeout(Duration::from_secs(5), pump_task)
            .await
            .expect("pump drains and exits")
            .unwrap();
        let u = ret.usage.expect("grace-drained usage priced");
        assert!(
            !u.estimated,
            "provider usage parsed during grace drain, got {u:?}"
        );
        assert_eq!((u.prompt_tokens, u.completion_tokens), (5, 7));
    }

    #[tokio::test]
    async fn pump_adapter_stream_error_notes_stream_failure_and_failed_key() {
        let body = b"data: {\"error\":{\"message\":\"model exploded\",\"type\":\"api_error\"}}\n\n"
            .to_vec();
        let r200 = raw_http_response(200, "text/event-stream", &[], body);
        let (base, _, _server) = serve_sequence(vec![r200]).await;
        let gw = gateway_for(&base, 1);
        let (_, deps) = gw.router.resolve_group("g");
        let dep = deps[0].clone();
        let pname = dep.provider.name.clone();
        let (ret, ready, deltas) = run_one_pump(&gw, dep, ctx(true)).await;
        assert!(ready.is_none());
        assert!(ret.stream_failed_labels_for(&pname).contains("k0"));
        assert!(ret.usage.is_some(), "partial delivery priced");
        assert!(deltas.iter().any(|d| matches!(
            d,
            dl::IRStreamDelta::StreamError(e) if e.message == "model exploded"
        )));
    }

    // -- minimal OTLP protobuf reader for telemetry assertions ---------------

    enum PbVal {
        Varint(u64),
        Bytes(Vec<u8>),
    }

    fn pb_varint(buf: &[u8], pos: &mut usize) -> u64 {
        let mut out = 0u64;
        let mut shift = 0;
        while *pos < buf.len() && shift < 64 {
            let b = buf[*pos];
            *pos += 1;
            out |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        out
    }

    fn pb_fields(buf: &[u8]) -> Vec<(u32, PbVal)> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < buf.len() {
            let tag = pb_varint(buf, &mut pos);
            let field = (tag >> 3) as u32;
            match tag & 7 {
                0 => out.push((field, PbVal::Varint(pb_varint(buf, &mut pos)))),
                2 => {
                    let len = pb_varint(buf, &mut pos) as usize;
                    if pos + len > buf.len() {
                        break;
                    }
                    out.push((field, PbVal::Bytes(buf[pos..pos + len].to_vec())));
                    pos += len;
                }
                1 => {
                    if pos + 8 > buf.len() {
                        break;
                    }
                    pos += 8;
                }
                5 => {
                    if pos + 4 > buf.len() {
                        break;
                    }
                    pos += 4;
                }
                _ => break,
            }
        }
        out
    }

    #[derive(Default, Debug)]
    struct DecodedSpan {
        trace_id: Vec<u8>,
        span_id: Vec<u8>,
        parent_id: Option<Vec<u8>>,
        name: String,
        attrs: std::collections::HashMap<String, Value>,
        status_code: Option<u64>,
        status_message: Option<String>,
    }

    fn hex_str(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn pb_bytes(fields: Vec<(u32, PbVal)>, field: u32) -> Vec<Vec<u8>> {
        fields
            .into_iter()
            .filter_map(|(f, v)| match v {
                PbVal::Bytes(b) if f == field => Some(b),
                _ => None,
            })
            .collect()
    }

    fn decode_otlp_bodies(bodies: &[Vec<u8>]) -> Vec<DecodedSpan> {
        let mut spans = Vec::new();
        for body in bodies {
            for rs in pb_bytes(pb_fields(body), 1) {
                for ss in pb_bytes(pb_fields(&rs), 2) {
                    for sp in pb_bytes(pb_fields(&ss), 2) {
                        let mut s = DecodedSpan::default();
                        for (sf, sv) in pb_fields(&sp) {
                            match (sf, sv) {
                                (1, PbVal::Bytes(b)) => s.trace_id = b,
                                (2, PbVal::Bytes(b)) => s.span_id = b,
                                (4, PbVal::Bytes(b)) => s.parent_id = Some(b),
                                (5, PbVal::Bytes(b)) => {
                                    s.name = String::from_utf8_lossy(&b).into_owned();
                                }
                                (9, PbVal::Bytes(kv)) => {
                                    let mut key = String::new();
                                    let mut val = Value::Null;
                                    for (kf, kval) in pb_fields(&kv) {
                                        match (kf, kval) {
                                            (1, PbVal::Bytes(kb)) => {
                                                key = String::from_utf8_lossy(&kb).into_owned();
                                            }
                                            (2, PbVal::Bytes(av)) => {
                                                for (af, aval) in pb_fields(&av) {
                                                    match (af, aval) {
                                                        (1, PbVal::Bytes(sb)) => {
                                                            val = Value::String(
                                                                String::from_utf8_lossy(&sb)
                                                                    .into_owned(),
                                                            );
                                                        }
                                                        (3, PbVal::Varint(n)) => {
                                                            val = json!(n as i64);
                                                        }
                                                        (2, PbVal::Varint(b)) => {
                                                            val = json!(b != 0);
                                                        }
                                                        _ => {}
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                    s.attrs.insert(key, val);
                                }
                                (15, PbVal::Bytes(st)) => {
                                    for (tf, tval) in pb_fields(&st) {
                                        match (tf, tval) {
                                            (2, PbVal::Bytes(mb)) => {
                                                s.status_message =
                                                    Some(String::from_utf8_lossy(&mb).into_owned());
                                            }
                                            (3, PbVal::Varint(c)) => s.status_code = Some(c),
                                            _ => {}
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        spans.push(s);
                    }
                }
            }
        }
        spans
    }

    async fn spawn_otlp_collector() -> (String, Arc<StdMutex<Vec<Vec<u8>>>>, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = Arc::new(StdMutex::new(Vec::new()));
        let sink = bodies.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let sink = sink.clone();
                tokio::spawn(async move {
                    let mut pending = Vec::new();
                    while let Some((_head, body)) =
                        read_http_head_and_body(&mut sock, &mut pending).await
                    {
                        sink.lock().push(body);
                        if sock
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\n\r\n",
                            )
                            .await
                            .is_err()
                        {
                            break;
                        }
                        let _ = sock.flush().await;
                    }
                });
            }
        });
        (format!("http://{addr}/v1/traces"), bodies, handle)
    }

    static TRACER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct ResetGlobalTracer;
    impl Drop for ResetGlobalTracer {
        fn drop(&mut self) {
            crate::telemetry::Tracer::global()
                .configure(&wiwi_config::models::TelemetrySettings::default());
        }
    }

    #[tokio::test]
    async fn telemetry_nonstream_attempt_spans_propagate_and_report_outcomes() {
        use crate::telemetry::{span_to_any, Tracer};
        let _lock = TRACER_TEST_LOCK.lock().await;
        let _reset = ResetGlobalTracer;
        let (otlp_url, bodies, otlp_task) = spawn_otlp_collector().await;
        Tracer::global().configure(&wiwi_config::models::TelemetrySettings {
            enabled: true,
            endpoint: otlp_url,
            sample_ratio: 1.0,
            export_timeout_s: 2.0,
            ..Default::default()
        });
        assert!(Tracer::global().is_active());

        let r400 = raw_http_response(
            400,
            "application/json",
            &[],
            br#"{"error":{"message":"bad request"}}"#.to_vec(),
        );
        let r200 = raw_http_response(200, "application/json", &[], completion_body());
        let (base, heads, server) = serve_sequence(vec![r400, r200]).await;
        let gw = gateway_for(&base, 1);
        let (_, deps) = gw.router.resolve_group("g");
        let dep = deps[0].clone();

        let root = Tracer::global().open("wiwi.request", Some("server"), None, &[]);
        let root_ctx = root.context();
        let mut c = ctx(false);
        c.span = Some(span_to_any(&root));

        let first = gw.call(dep.clone(), key_ref("k0"), &mut c).await;
        assert!(first.is_err());
        assert!(c.attempt_span.is_none());
        let second = gw.call(dep.clone(), key_ref("k0"), &mut c).await;
        assert!(second.is_ok());
        assert!(c.attempt_span.is_none());
        Tracer::global().close(&root, None, &[]);
        assert!(Tracer::global().force_flush(5000).await);
        Tracer::global().configure(&wiwi_config::models::TelemetrySettings::default());
        server.await.unwrap();
        otlp_task.abort();

        // Propagation on the wire: traceparent points at the root trace and
        // each request's own attempt span (distinct span ids, shared trace).
        let heads = heads.lock();
        assert_eq!(heads.len(), 2);
        let tp1 = header_in(&heads[0], "traceparent").expect("traceparent on request 1");
        let tp2 = header_in(&heads[1], "traceparent").expect("traceparent on request 2");
        let p1: Vec<&str> = tp1.split('-').collect();
        let p2: Vec<&str> = tp2.split('-').collect();
        assert_eq!(p1[1], root_ctx.trace_id_hex());
        assert_eq!(p2[1], root_ctx.trace_id_hex());
        assert_ne!(p1[2], p2[2], "each attempt has its own span");

        // The global tracer is process-wide: concurrently running non-tracing
        // gateway tests also emit spans to the currently configured exporter.
        // Only spans in THIS request's trace belong to this assertion.
        let root_trace = root_ctx.trace_id_hex();
        let spans = decode_otlp_bodies(&bodies.lock());
        let up: Vec<&DecodedSpan> = spans
            .iter()
            .filter(|s| s.name == "wiwi.upstream" && hex_str(&s.trace_id) == root_trace)
            .collect();
        assert_eq!(
            up.len(),
            2,
            "exactly two attempt spans in request trace exported"
        );
        let span_id_hex = |s: &DecodedSpan| hex_str(&s.span_id);
        let a1 = up
            .iter()
            .find(|s| p1[2] == span_id_hex(s))
            .copied()
            .expect("span 1 matches wire traceparent");
        let a2 = up
            .iter()
            .find(|s| p2[2] == span_id_hex(s))
            .copied()
            .expect("span 2 matches wire traceparent");
        assert_eq!(
            a1.parent_id.as_ref().map(|b| hex_str(b)),
            Some(root_ctx.span_id_hex())
        );
        assert_eq!(
            a2.parent_id.as_ref().map(|b| hex_str(b)),
            Some(root_ctx.span_id_hex())
        );
        assert_eq!(hex_str(&a1.trace_id), root_ctx.trace_id_hex());
        assert_eq!(a1.attrs.get("wiwi.attempt"), Some(&json!(1)));
        assert_eq!(a2.attrs.get("wiwi.attempt"), Some(&json!(2)));
        assert_eq!(
            a1.attrs.get("wiwi.deployment"),
            Some(&json!(format!("{}/{}", dep.group, dep.model_id)))
        );
        assert_eq!(a1.attrs.get("wiwi.provider"), Some(&json!("openai")));
        assert_eq!(
            a1.attrs.get("wiwi.attempt_status"),
            Some(&json!("http_400"))
        );
        assert_eq!(a1.status_code, Some(2));
        assert_eq!(a1.status_message.as_deref(), Some("http_500"));
        assert!(a1
            .attrs
            .get("wiwi.latency_ms")
            .and_then(Value::as_i64)
            .is_some());
        assert_eq!(a2.attrs.get("wiwi.attempt_status"), Some(&json!("ok")));
        assert_ne!(a2.status_code, Some(2), "ok attempt span is not ERROR");
    }

    #[tokio::test]
    async fn telemetry_stream_401_refresh_reuses_one_attempt_span_with_ok_after_refresh() {
        use crate::telemetry::{span_to_any, Tracer};
        let _lock = TRACER_TEST_LOCK.lock().await;
        let _reset = ResetGlobalTracer;
        let (otlp_url, bodies, otlp_task) = spawn_otlp_collector().await;
        Tracer::global().configure(&wiwi_config::models::TelemetrySettings {
            enabled: true,
            endpoint: otlp_url,
            sample_ratio: 1.0,
            export_timeout_s: 2.0,
            ..Default::default()
        });

        let r401 = raw_http_response(
            401,
            "application/json",
            &[],
            br#"{"error":{"message":"token expired"}}"#.to_vec(),
        );
        let r200 = raw_http_response(200, "text/event-stream", &[], sse_body());
        let (base, heads, server) = serve_sequence(vec![r401, r200]).await;
        let gw = gateway_for(&base, 1);
        let (_, deps) = gw.router.resolve_group("g");
        let dep = deps[0].clone();
        gw.set_refresh_hook("openai", Arc::new(|_, _| Box::pin(async { true })));

        let root = Tracer::global().open("wiwi.request", Some("server"), None, &[]);
        let mut c = ctx(true);
        c.span = Some(span_to_any(&root));
        let ret = gw
            .pump(
                dep,
                key_ref("k0"),
                c,
                mpsc::channel(4096).0,
                oneshot::channel().0,
                Arc::new(StdMutex::new(Vec::new())),
                PumpSpan::Own { attempt_offset: 0 },
                None,
            )
            .await;
        assert!(ret.attempt_span.is_none());
        Tracer::global().close(&root, None, &[]);
        assert!(Tracer::global().force_flush(5000).await);
        Tracer::global().configure(&wiwi_config::models::TelemetrySettings::default());
        server.await.unwrap();
        otlp_task.abort();

        let heads = heads.lock();
        assert_eq!(heads.len(), 2);
        let tp1 = header_in(&heads[0], "traceparent").expect("traceparent on 401 request");
        let tp2 = header_in(&heads[1], "traceparent").expect("traceparent on refresh request");
        assert_eq!(
            tp1, tp2,
            "401-refresh retry rebuilds headers with the SAME attempt span"
        );
        let p1: Vec<&str> = tp1.split('-').collect();

        let root_trace = root.context().trace_id_hex();
        let spans = decode_otlp_bodies(&bodies.lock());
        let up: Vec<&DecodedSpan> = spans
            .iter()
            .filter(|s| s.name == "wiwi.upstream" && hex_str(&s.trace_id) == root_trace)
            .collect();
        assert_eq!(
            up.len(),
            1,
            "one upstream attempt => one wiwi.upstream span in trace"
        );
        let s = up[0];
        assert_eq!(hex_str(&s.span_id), p1[2]);
        assert_eq!(hex_str(&s.trace_id), root.context().trace_id_hex());
        assert_eq!(
            s.parent_id.as_ref().map(|b| hex_str(b)),
            Some(root.context().span_id_hex())
        );
        assert_eq!(
            s.attrs.get("wiwi.attempt_status"),
            Some(&json!("ok_after_refresh"))
        );
        assert_ne!(s.status_code, Some(2));
    }

    #[tokio::test]
    async fn telemetry_inherit_pump_uses_outer_span_without_opening_or_closing_it() {
        use crate::telemetry::{span_to_any, Tracer};
        let _lock = TRACER_TEST_LOCK.lock().await;
        let _reset = ResetGlobalTracer;
        let (otlp_url, bodies, otlp_task) = spawn_otlp_collector().await;
        Tracer::global().configure(&wiwi_config::models::TelemetrySettings {
            enabled: true,
            endpoint: otlp_url,
            sample_ratio: 1.0,
            export_timeout_s: 2.0,
            ..Default::default()
        });

        let r200 = raw_http_response(200, "text/event-stream", &[], sse_body());
        let (base, heads, server) = serve_sequence(vec![r200]).await;
        let gw = gateway_for(&base, 1);
        let (_, deps) = gw.router.resolve_group("g");
        let dep = deps[0].clone();

        let mut outer = ctx(true);
        let root = Tracer::global().open("wiwi.request", Some("server"), None, &[]);
        outer.span = Some(span_to_any(&root));
        let outer_span = attempt_span(&dep, &mut outer, 0);
        let outer_span_id = outer_span.context().span_id_hex();
        let root_trace = outer_span.context().trace_id_hex();

        let mut pump_ctx = outer.fork();
        pump_ctx.attempt_span = outer.attempt_span.clone();
        let (ready_tx, ready_rx) = oneshot::channel::<Option<WiwiError>>();
        let ret = gw
            .pump(
                dep,
                key_ref("k0"),
                pump_ctx,
                mpsc::channel(4096).0,
                ready_tx,
                Arc::new(StdMutex::new(Vec::new())),
                PumpSpan::Inherit,
                None,
            )
            .await;
        assert!(ready_rx.await.unwrap().is_none());
        assert!(ret.usage.is_some());
        assert!(
            outer_span.is_recording(),
            "Inherit pump must not close the caller's attempt span"
        );
        Tracer::global().close(&outer_span, None, &[]);
        Tracer::global().close(&root, None, &[]);
        assert!(Tracer::global().force_flush(5000).await);
        Tracer::global().configure(&wiwi_config::models::TelemetrySettings::default());
        server.await.unwrap();
        otlp_task.abort();

        let heads = heads.lock();
        let tp = header_in(&heads[0], "traceparent").expect("traceparent propagated");
        let p: Vec<&str> = tp.split('-').collect();
        assert_eq!(p[1], root_trace);
        assert_eq!(p[2], outer_span_id);

        let spans = decode_otlp_bodies(&bodies.lock());
        let up: Vec<&DecodedSpan> = spans
            .iter()
            .filter(|s| s.name == "wiwi.upstream" && hex_str(&s.trace_id) == root_trace)
            .collect();
        assert_eq!(up.len(), 1, "no second attempt span opened by Inherit pump");
        assert_eq!(hex_str(&up[0].span_id), outer_span_id);
    }
}

#[cfg(test)]
mod gateway_gap_tests {
    use super::*;
    use serde_json::json;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use wiwi_config::models::{
        CacheSettings, GeneralSettings, HealerSettings, ProviderDef, ProviderType, RouterSettings,
        TelemetrySettings, WiwiSettings,
    };
    use wiwi_ir::{Message, Part, Role, TextPart};

    fn router_with(
        pt: ProviderType,
        base_url: &str,
        model_id: &str,
        tweak: impl FnOnce(&mut RouterSettings),
    ) -> Arc<Router> {
        let mut rs = RouterSettings {
            num_retries: 0,
            ..Default::default()
        };
        tweak(&mut rs);
        let pdef = ProviderDef {
            name: "p0".to_string(),
            provider: pt,
            base_url: Some(base_url.to_string()),
            timeout_s: Some(5.0),
            extra_headers: Default::default(),
            round_robin: true,
            enabled: true,
            keys: vec![wiwi_config::models::KeyDef {
                label: "k0".to_string(),
                key: "sk-test-key".to_string(),
                enabled: true,
                weight: 1,
            }],
            alias_id: None,
        };
        let params: wiwi_config::models::DeploymentParams =
            serde_json::from_value(json!({"provider": "p0", "model": model_id})).unwrap();
        let cfg = wiwi_config::models::WiwiConfig {
            providers: vec![pdef],
            model_list: vec![wiwi_config::models::ModelEntry {
                model_name: "g".to_string(),
                wiwi_params: params,
            }],
            router_settings: rs,
            general_settings: GeneralSettings::default(),
            wiwi_settings: WiwiSettings::default(),
            cache_settings: CacheSettings::default(),
            healer: HealerSettings::default(),
            telemetry: TelemetrySettings::default(),
            realtime: wiwi_config::models::RealtimeSettings::default(),
        };
        Arc::new(Router::new(&cfg).unwrap())
    }

    fn cost_for(pt: &str, model_id: &str) -> SharedCostEngine {
        let mut engine = CostEngine::new(None);
        engine.register(&format!("{pt}/{model_id}"), 1e-5, 2e-5);
        Arc::new(RwLock::new(engine))
    }

    fn req_ctx(stream: bool) -> RequestContext {
        let req = ir::Request {
            model: "g".to_string(),
            messages: vec![Message {
                role: Role::User,
                parts: vec![Part::Text(TextPart {
                    text: "hello world".to_string(),
                    cache_control: None,
                })],
            }],
            stream,
            ..Default::default()
        };
        let mut c = RequestContext::new(Surface::Chat, req);
        c.group = Some("g".to_string());
        c
    }

    fn http_response(status: u16, extra: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {status} Status\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        )
        .into_bytes();
        for (k, v) in extra {
            out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(body);
        out
    }

    async fn serve_many(responses: Vec<Vec<u8>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for resp in responses {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = sock.write_all(&resp).await;
                let _ = sock.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn http_pool_limits_defaults_match_python_httpx_limits() {
        let d = HttpPoolLimits::default();
        assert_eq!((d.max_connections, d.max_keepalive_connections), (200, 40));
        assert_eq!(d.keepalive_expiry_s, 30.0);
    }

    #[tokio::test]
    async fn with_http_limits_builds_custom_pool_client() {
        let base = serve_many(vec![http_response(
            200,
            &[("content-type", "application/json")],
            br#"{"id":"c1","object":"chat.completion","created":1,"model":"gpt-test","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}}"#,
        )])
        .await;
        let router = router_with(ProviderType::Openai, &base, "gpt-test", |_| {});
        let gw = Gateway::with_http_limits(
            router,
            cost_for("openai", "gpt-test"),
            true,
            HttpPoolLimits {
                max_connections: 5,
                max_keepalive_connections: 0,
                keepalive_expiry_s: 0.2,
            },
        );
        let mut c = req_ctx(false);
        let turn = gw
            .complete(&mut c)
            .await
            .expect("custom pool serves request");
        assert_eq!(turn.text, "ok");
    }

    #[tokio::test]
    async fn pump_forwards_stream_start_usage_once_on_opening_frame() {
        let sse = [
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-test\",\"usage\":{\"input_tokens\":12,\"output_tokens\":1,\"cache_read_input_tokens\":7,\"cache_creation_input_tokens\":4}}}\n",
            "",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n",
            "",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n",
            "",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n",
            "",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n",
            "",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n",
            "",
            "",
        ]
        .join("\n");
        let base = serve_many(vec![http_response(
            200,
            &[("content-type", "text/event-stream")],
            sse.as_bytes(),
        )])
        .await;
        let router = router_with(ProviderType::Anthropic, &base, "claude-test", |_| {});
        let gw = Gateway::new(router, cost_for("anthropic", "claude-test"), true);
        let mut out = gw.stream(req_ctx(true));
        let mut deltas = Vec::new();
        while let Some(item) = out.rx.recv().await {
            if let StreamItem::Delta(d) = item {
                deltas.push(d);
            }
        }
        let _ = out.handle.await.unwrap();
        let starts: Vec<&dl::StreamStart> = deltas
            .iter()
            .filter_map(|d| match d {
                dl::IRStreamDelta::StreamStart(s) => Some(s),
                _ => None,
            })
            .collect();
        assert_eq!(
            starts.len(),
            1,
            "only one StreamStart may be emitted: {deltas:?}"
        );
        assert_eq!(
            (starts[0].prompt, starts[0].cached, starts[0].cache_creation),
            (12, 7, 4),
            "opening StreamStart must carry upstream message_start counts"
        );
        assert!(matches!(
            deltas.first(),
            Some(dl::IRStreamDelta::StreamStart(_))
        ));
    }

    fn chat_chunk(text: &str) -> String {
        format!(
            "data: {}\n\n",
            json!({
                "id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "gpt-test",
                "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]
            })
        )
    }

    #[tokio::test]
    async fn via_stream_success_credits_key_once_without_pump_side_effects() {
        let body = format!(
            "{}data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-test\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":4,\"completion_tokens\":1}}}}\n\ndata: [DONE]\n\n",
            chat_chunk("hi")
        );
        let base = serve_many(vec![http_response(
            200,
            &[("content-type", "text/event-stream")],
            body.as_bytes(),
        )])
        .await;
        let router = router_with(ProviderType::Opencode, &base, "qwen3.8-max", |_| {});
        let gw = Gateway::new(router, cost_for("opencode", "qwen3.8-max"), true);
        let mut c = req_ctx(false);
        let turn = gw.complete(&mut c).await.expect("via-stream completes");
        assert_eq!(turn.text, "hi");
        assert_eq!(
            c.attempts.len(),
            1,
            "inline via-stream records one attempt, not pump + retry duplicates: {:?}",
            c.attempts
        );
        assert_eq!(c.attempts[0].status, "ok");
        let (_, deps) = gw.router.resolve_group("g");
        let keys = deps[0].provider.keys();
        let k0 = keys.iter().find(|k| k.label == "k0").unwrap();
        assert_eq!(
            k0.req_count, 1,
            "key must be credited on_result(200) exactly once by execute_with_retries"
        );
    }

    #[tokio::test]
    async fn via_stream_stream_error_maps_502_and_bills_partial_once() {
        // An SSE `error` object decodes to StreamError kind="status", which
        // Python maps to WiwiError(502, "api_error", msg, retryable=False).
        let body = format!(
            "{}data: {{\"error\":{{\"message\":\"quota refused\"}}}}\n\n",
            chat_chunk("hello partial")
        );
        let base = serve_many(vec![http_response(
            200,
            &[("content-type", "text/event-stream")],
            body.as_bytes(),
        )])
        .await;
        let router = router_with(ProviderType::Opencode, &base, "qwen3.8-max", |_| {});
        let gw = Gateway::new(router, cost_for("opencode", "qwen3.8-max"), true);
        let mut c = req_ctx(false);
        let err = gw.complete(&mut c).await.unwrap_err();
        assert_eq!((err.status, err.etype.as_str()), (502, "api_error"));
        assert!(!err.retryable, "kind=status must map to retryable=false");
        assert_eq!(err.message, "quota refused");
        assert!(
            c.usage.is_some(),
            "partial delivery must be priced into ctx before failing"
        );
        assert!(c.attempts.iter().all(|a| a.status != "ok"));
    }

    #[tokio::test]
    async fn via_stream_truncated_and_loop_and_idle_map_like_python() {
        // 1. Truncated stream: content then EOF with no Finish/[DONE].
        let trunc_base = serve_many(vec![http_response(
            200,
            &[("content-type", "text/event-stream")],
            chat_chunk("partial text").as_bytes(),
        )])
        .await;
        let r1 = router_with(ProviderType::Opencode, &trunc_base, "qwen3.8-max", |_| {});
        let gw1 = Gateway::new(r1, cost_for("opencode", "qwen3.8-max"), true);
        let mut c1 = req_ctx(false);
        let e1 = gw1.complete(&mut c1).await.unwrap_err();
        assert_eq!(
            (e1.status, e1.etype.as_str(), e1.retryable),
            (502, "api_connection_error", true)
        );
        assert_eq!(e1.message, "upstream stream ended without completion");
        assert!(c1.usage.is_some());

        // 2. Repetition loop -> non-retryable 400 with exact message.
        let mut loop_body = String::new();
        for _ in 0..40 {
            loop_body.push_str(&chat_chunk("repeat "));
        }
        let loop_base = serve_many(vec![http_response(
            200,
            &[("content-type", "text/event-stream")],
            loop_body.as_bytes(),
        )])
        .await;
        let r2 = router_with(ProviderType::Opencode, &loop_base, "qwen3.8-max", |rs| {
            rs.stream_loop_detection = true;
            rs.stream_loop_limit = 10;
        });
        let gw2 = Gateway::new(r2, cost_for("opencode", "qwen3.8-max"), true);
        let mut c2 = req_ctx(false);
        let e2 = gw2.complete(&mut c2).await.unwrap_err();
        assert_eq!(
            (e2.status, e2.etype.as_str(), e2.retryable),
            (400, "api_error", false)
        );
        assert_eq!(e2.message, "model loop detected (10 repeating chunks)");
        assert!(c2.usage.is_some());

        // 3. Pre-content idle timeout -> 504 timeout with retryable=true.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 8192];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
                    .await;
                tokio::time::sleep(Duration::from_millis(1200)).await;
            }
        });
        let r3 = router_with(
            ProviderType::Opencode,
            &format!("http://{addr}"),
            "qwen3.8-max",
            |rs| {
                rs.stream_first_chunk_timeout_s = 0.2;
                rs.stream_idle_timeout_s = 0.3;
            },
        );
        let gw3 = Gateway::new(r3, cost_for("opencode", "qwen3.8-max"), true);
        let mut c3 = req_ctx(false);
        let t0 = Instant::now();
        let e3 = gw3.complete(&mut c3).await.unwrap_err();
        assert!(
            t0.elapsed() < Duration::from_millis(1000),
            "watchdog must fire"
        );
        assert_eq!(
            (e3.status, e3.etype.as_str(), e3.retryable),
            (504, "timeout", true)
        );
        assert_eq!(e3.message, "upstream produced no output within 0.2s");
    }

    #[tokio::test]
    async fn truncated_live_stream_notes_failure_and_records_failed_key() {
        let body = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n";
        let base = serve_many(vec![http_response(
            200,
            &[("content-type", "text/event-stream")],
            body,
        )])
        .await;
        let router = router_with(ProviderType::Openai, &base, "gpt-test", |_| {});
        let gw = Gateway::new(router, cost_for("openai", "gpt-test"), true);
        let out = gw.stream(req_ctx(true));
        let mut rx = out.rx;
        let mut errors = Vec::new();
        while let Some(item) = rx.recv().await {
            if let StreamItem::Delta(dl::IRStreamDelta::StreamError(e)) = item {
                errors.push(e);
            }
        }
        let ctx = out.handle.await.unwrap();
        assert_eq!(errors.len(), 1, "exactly one terminal StreamError");
        assert_eq!(
            (errors[0].message.as_str(), errors[0].kind.as_str()),
            ("upstream stream ended without completion", "connection")
        );
        assert!(ctx.usage.is_some(), "partial usage priced before failure");
        assert!(
            ctx.stream_failed_labels_for("p0").contains("k0"),
            "truncated stream must record failed key so resume cannot pick it"
        );
    }

    #[tokio::test]
    async fn pump_deltas_count_chars_forward_start_and_detect_loop() {
        let base = "http://127.0.0.1:9";
        let router = router_with(ProviderType::Openai, base, "gpt-test", |_| {});
        let gw = Gateway::new(router, cost_for("openai", "gpt-test"), true);
        let mut c = req_ctx(true);
        let (tx, mut rx) = mpsc::channel(16);
        let mut text_len = 0usize;
        let mut usage = None;
        let mut finish = None;
        let mut saw_terminal = false;
        let mut saw_content = false;
        let mut detector = LoopDetector::new(10);
        let schemas = tool_schemas(&c);
        let mut open = HashMap::new();
        let mut args = HashMap::new();
        let deltas = vec![
            dl::IRStreamDelta::StreamStart(dl::StreamStart {
                prompt: 9,
                ..Default::default()
            }),
            dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "é🙂".to_string(),
            }),
        ];
        let f = gw
            .apply_pump_deltas(
                deltas,
                &mut c,
                &tx,
                false,
                &mut text_len,
                &mut usage,
                &mut finish,
                &mut saw_terminal,
                &mut saw_content,
                &mut detector,
                10,
                &schemas,
                &mut open,
                &mut args,
            )
            .await;
        assert!(f.is_none());
        assert_eq!(
            text_len, 2,
            "text_len must count chars like Python len(), not UTF-8 bytes"
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(dl::IRStreamDelta::StreamStart(_))
        ));
        assert!(saw_content);
        assert_eq!(c.stream_start_usage.as_ref().map(|u| u.prompt), Some(9));

        // Same delta path aborts on a repetition loop with note=false kind="unknown".
        let loop_deltas: Vec<_> = (0..30)
            .map(|_| {
                dl::IRStreamDelta::TextDelta(dl::TextDelta {
                    text: "loop".to_string(),
                })
            })
            .collect();
        let f2 = gw
            .apply_pump_deltas(
                loop_deltas,
                &mut c,
                &tx,
                false,
                &mut text_len,
                &mut usage,
                &mut finish,
                &mut saw_terminal,
                &mut saw_content,
                &mut detector,
                10,
                &schemas,
                &mut open,
                &mut args,
            )
            .await
            .expect("loop must trip");
        assert_eq!((f2.1.as_str(), f2.4, f2.5), ("unknown", false, true));
        assert!(f2.0.starts_with("model loop detected"));
    }

    #[tokio::test]
    async fn preconnect_stream_failure_is_out_of_band_with_retry_after() {
        let body = br#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#;
        let base = serve_many(vec![http_response(
            429,
            &[("content-type", "application/json"), ("retry-after", "7")],
            body,
        )])
        .await;
        let router = router_with(ProviderType::Openai, &base, "gpt-test", |_| {});
        let gw = Gateway::new(router, cost_for("openai", "gpt-test"), true);
        let mut out = gw.stream(req_ctx(true));
        let mut items = Vec::new();
        while let Some(i) = out.rx.recv().await {
            items.push(i);
        }
        assert!(
            !items
                .iter()
                .any(|i| matches!(i, StreamItem::Delta(dl::IRStreamDelta::StreamError(_)))),
            "pre-connect failure must not be delivered as an in-band StreamError item"
        );
        let ctx = out.handle.await.unwrap();
        assert_eq!(ctx.status, 429);
        let err = ctx
            .error
            .as_deref()
            .and_then(|e| e.downcast_ref::<WiwiError>())
            .expect("ctx.error carries the WiwiError");
        assert_eq!((err.status, err.etype.as_str()), (429, "rate_limit_error"));
        assert_eq!(err.retry_after, Some(7.0));
        assert!(
            !ctx.attempts.is_empty(),
            "failed attempt still recorded on ctx"
        );
    }

    #[test]
    fn prior_attempt_count_includes_unmerged_pending_snapshots() {
        let mut c = req_ctx(true);
        for _ in 0..2 {
            c.note_attempt("g/m", "p0", "k0", "http_500", 1, "", "m");
        }
        let mut snap = req_ctx(true);
        for _ in 0..3 {
            snap.note_attempt("g/m", "p0", "k0", "http_429", 1, "", "m");
        }
        let pending = StdMutex::new(vec![snap]);
        assert_eq!(prior_attempt_count(&c, &pending), 5);
    }
    #[test]
    fn delta_has_content_excludes_empty_and_signature_only_deltas() {
        // Round 234 parity: an empty TextDelta, or a signature-only
        // ThinkingDelta (no text/data/encrypted_content), must not count
        // as content -- it must not cut the generous pre-content idle
        // budget down to the tight between-content budget before any
        // real token has arrived.
        assert!(!delta_has_content(&dl::IRStreamDelta::TextDelta(
            dl::TextDelta {
                text: String::new(),
            }
        )));
        assert!(delta_has_content(&dl::IRStreamDelta::TextDelta(
            dl::TextDelta {
                text: "x".to_string(),
            }
        )));
        assert!(!delta_has_content(&dl::IRStreamDelta::ThinkingDelta(
            dl::ThinkingDelta {
                text: String::new(),
                signature: Some("sig-1".to_string()),
                block_type: None,
                data: None,
                ..Default::default()
            },
        )));
        assert!(delta_has_content(&dl::IRStreamDelta::ThinkingDelta(
            dl::ThinkingDelta {
                text: "thinking...".to_string(),
                ..Default::default()
            },
        )));
    }

    #[tokio::test]
    async fn stream_text_decodes_as_utf8_regardless_of_charset_header() {
        // Round 234 parity: upstream SSE bytes are always decoded as UTF-8
        // (`String::from_utf8_lossy`), never via a charset the Content-Type
        // header names. A `charset=utf-16` (or any non-UTF-8 charset) header
        // on an actually-UTF-8 body must not crash or mojibake the text --
        // Python had to stop trusting `resp.encoding` for this; the Rust
        // port never reads that header for decoding at all.
        let text = "héllo 世界";
        let body = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        );
        let base = serve_many(vec![http_response(
            200,
            &[("content-type", "text/event-stream; charset=utf-16")],
            body.as_bytes(),
        )])
        .await;
        let router = router_with(ProviderType::Openai, &base, "gpt-test", |_| {});
        let gw = Gateway::new(router, cost_for("openai", "gpt-test"), true);
        let out = gw.stream(req_ctx(true));
        let mut rx = out.rx;
        let mut collected = String::new();
        while let Some(item) = rx.recv().await {
            if let StreamItem::Delta(dl::IRStreamDelta::TextDelta(t)) = item {
                collected.push_str(&t.text);
            }
        }
        let _ctx = out.handle.await.unwrap();
        assert_eq!(collected, text);
    }
}
