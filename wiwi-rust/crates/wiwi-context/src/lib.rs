//! Port of `wiwi/core/context.py` — `RequestContext`, the single holder
//! passed through handlers, router, and pump.
//!
//! Porting note: in Python this module is imported by `wire/`,
//! `providers/`, `router/` and `core/` alike, and its `auth`/`deployment`/
//! `provider_key`/`error`/`span` fields are deliberately typed `Any` to
//! avoid import cycles. In Rust those fields are
//! `Option<Arc<dyn Any + Send + Sync>>` — the same looseness, downcast at
//! the use sites. This crate sits below `wire`/`providers`/`router`/`core`
//! in the dependency graph so none of them cycle.

use std::any::Any;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{Map, Value};
use tokio::sync::Notify;

use wiwi_ir::{Request, Usage};
use wiwi_streaming::deltas::UsageFinal;

/// Port of `Surface`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Surface {
    Chat,
    Responses,
    Messages,
    Completions,
    Playground,
}

impl Surface {
    pub fn as_str(&self) -> &'static str {
        match self {
            Surface::Chat => "chat",
            Surface::Responses => "responses",
            Surface::Messages => "messages",
            Surface::Completions => "completions",
            Surface::Playground => "playground",
        }
    }
}

/// Port of `AttemptRecord`.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct AttemptRecord {
    pub deployment: String,
    pub provider: String,
    pub provider_key_label: String,
    /// "ok" | error kind.
    pub status: String,
    pub latency_ms: i64,
    #[serde(default)]
    pub detail: String,
    /// The provider-native model id this attempt was sent to. `deployment`
    /// is `"<group>/<model_id>"` and BOTH halves may contain "/" (OpenRouter
    /// ids such as `stealth/ox-alpha` are the normal case), so the model
    /// cannot be recovered by splitting on "/" (round 65). Record it instead
    /// of re-deriving.
    #[serde(default)]
    pub model_id: String,
}

/// Port of `RequestContext` — the single mutable holder threaded through
/// every stage (carries surface, params, auth, and the chosen deployment).
///
/// The `Any` fields mirror Python's `Any` typing exactly:
/// * `auth` — `Arc<AuthInfo>` from the auth service
/// * `deployment` — `Arc<Deployment>` from the router
/// * `provider_key` — `Arc<ProviderKey>` from the router
/// * `error` — `Arc<WiwiError>` from the gateway
/// * `span` / `attempt_span` — telemetry spans (None when tracing is off)
#[derive(Debug)]
pub struct RequestContext {
    pub surface: Surface,
    pub ir_req: Request,
    pub started: Instant,
    pub request_id: String,
    pub auth: Option<Arc<dyn Any + Send + Sync>>,
    // routing
    pub group: Option<String>,
    pub deployment: Option<Arc<dyn Any + Send + Sync>>,
    pub provider_key: Option<Arc<dyn Any + Send + Sync>>,
    pub attempts: Vec<AttemptRecord>,
    // stream state
    pub first_token_at: Option<Instant>,
    pub last_token_at: Option<Instant>,

    pub usage: Option<Usage>,
    pub cost: f64,
    /// Estimated prompt+completion tokens for this request, charged against
    /// a deployment's per-deployment tpm cap at admission and reconciled to
    /// actual usage at pricing time (AUDIT #101). 0 means "unknown".
    pub est_tokens: i64,
    /// Budget dollars reserved at admission for a budget-capped virtual key
    /// (AUDIT #324). 0.0 = nothing reserved. Reconciled to the actual cost
    /// after the response; every early return between reserve and reconcile
    /// must refund it.
    pub budget_reserved: f64,
    // outcomes
    pub cache_hit: bool,
    pub stop_reason: Option<String>,
    pub status: u16,
    pub error: Option<Arc<dyn Any + Send + Sync>>,
    pub metadata: Map<String, Value>,
    /// Client-supplied session identity (`x-wiwi-session-id`). Read by the
    /// router for deployment affinity, and by nothing else: it is a routing
    /// hint the client controls, never an authorization or accounting input.
    pub session_id: Option<String>,
    /// Inbound request headers the client expects the upstream to see
    /// (Anthropic's Messages format is header-and-body coupled:
    /// `anthropic-beta` gates features that body fields rely on).
    pub forward_headers: std::collections::HashMap<String, String>,
    /// The active `wiwi.request` telemetry span, or None when tracing is off.
    pub span: Option<Arc<dyn Any + Send + Sync>>,
    /// The in-flight `wiwi.upstream` attempt span, or None.
    pub attempt_span: Option<Arc<dyn Any + Send + Sync>>,
    /// Port of the `cancel` asyncio.Event: watchers await `cancel.notified()`,
    /// cancellators call `ctx.cancel()`.
    cancelled: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    /// Set by the streaming path: `execute_with_retries` must NOT credit the
    /// key at connect time. The pump credits the key once the stream
    /// actually completes (AUDIT #6).
    pub defer_key_credit: bool,
    /// The `UsageFinal` frame this request was priced from. Published by
    /// `_price_stream`, summed by a mid-stream resume merge, and read by the
    /// client encoders' final usage block (port of `ctx._stream_usage`).
    pub stream_usage: Option<UsageFinal>,
    /// The attempt's opening `StreamStart`, when it carried provider-reported
    /// prompt/cache counts (Anthropic's `message_start`). `usage_fallback`
    /// reads it for an attempt that dies before its closing usage frame
    /// (port of `ctx._stream_start_usage`).
    pub stream_start_usage: Option<UsageFinal>,
    /// Credentials that have failed somewhere on this stream, as
    /// `(provider name, key label)`. One set shared by every context of the
    /// stream (the retry driver, its pumps, and every resume) so a mid-stream
    /// resume never picks a credential that already failed before or after
    /// connect (AUDIT #627; port of `ctx.stream_failed_keys`).
    pub stream_failed_keys: Arc<Mutex<HashSet<(String, String)>>>,
}

impl RequestContext {
    pub fn new(surface: Surface, ir_req: Request) -> Self {
        RequestContext {
            surface,
            ir_req,
            started: Instant::now(),
            request_id: uuid::Uuid::new_v4().simple().to_string()[..16].to_string(),
            auth: None,
            group: None,
            deployment: None,
            provider_key: None,
            attempts: Vec::new(),
            first_token_at: None,
            last_token_at: None,
            usage: None,
            cost: 0.0,
            est_tokens: 0,
            budget_reserved: 0.0,
            cache_hit: false,
            stop_reason: None,
            status: 200,
            error: None,
            metadata: Map::new(),
            session_id: None,
            forward_headers: std::collections::HashMap::new(),
            span: None,
            attempt_span: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            cancel_notify: Arc::new(Notify::new()),
            defer_key_credit: false,
            stream_usage: None,
            stream_start_usage: None,
            stream_failed_keys: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Record that `(provider, key_label)` failed during this stream.
    pub fn record_stream_failure(&self, provider: &str, key_label: &str) {
        self.stream_failed_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((provider.to_string(), key_label.to_string()));
    }

    /// The failed key labels recorded for `provider` on this stream.
    pub fn stream_failed_labels_for(&self, provider: &str) -> HashSet<String> {
        self.stream_failed_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(name, _)| name == provider)
            .map(|(_, label)| label.clone())
            .collect()
    }

    /// Port of `note_attempt`.
    #[allow(clippy::too_many_arguments)]
    pub fn note_attempt(
        &mut self,
        deployment: impl Into<String>,
        provider: impl Into<String>,
        key_label: impl Into<String>,
        status: impl Into<String>,
        latency_ms: i64,
        detail: impl Into<String>,
        model_id: impl Into<String>,
    ) {
        self.attempts.push(AttemptRecord {
            deployment: deployment.into(),
            provider: provider.into(),
            provider_key_label: key_label.into(),
            status: status.into(),
            latency_ms,
            detail: detail.into(),
            model_id: model_id.into(),
        });
    }

    /// True once `cancel()` has been called.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Port of `asyncio.Event.set()`.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.cancel_notify.notify_waiters();
    }

    /// Port of `asyncio.Event.wait()` — resolves when cancelled.
    pub async fn wait_cancelled(&self) {
        while !self.is_cancelled() {
            let notified = self.cancel_notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// Shared cancellation handle for a request.
///
/// Python's `RequestContext.cancel` is an `asyncio.Event` object shared by
/// every task that receives the context. Rust needs the same sharing across
/// the stream pump, so the two Arcs are handed out as one cloneable handle.
#[derive(Clone)]
pub struct CancelHandle {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancelHandle {
    /// Port of `asyncio.Event.set()`.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Port of `asyncio.Event.wait()`.
    pub async fn wait(&self) {
        while !self.is_cancelled() {
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

impl RequestContext {
    /// The shared cancel handle (see [`CancelHandle`]).
    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle {
            cancelled: self.cancelled.clone(),
            notify: self.cancel_notify.clone(),
        }
    }

    /// Attach a shared cancel handle (used by forked contexts).
    pub fn set_cancel_handle(&mut self, handle: CancelHandle) {
        self.cancelled = handle.cancelled;
        self.cancel_notify = handle.notify;
    }

    /// A per-attempt copy of this context.
    ///
    /// The stream pump and resume attempts run on their own context in the
    /// Python (`RequestContext(surface=..., ir_req=..., auth=..., ...)`) and
    /// are folded back into the originating request afterwards. The same
    /// split here keeps the pump's writes off the consumer's `&mut` while
    /// preserving identity (`request_id` keys the rpm/tpm reservation the
    /// pump settles), auth, session affinity and cancellation.
    pub fn fork(&self) -> RequestContext {
        let mut out = RequestContext::new(self.surface, self.ir_req.clone());
        out.request_id = self.request_id.clone();
        out.auth = self.auth.clone();
        out.group = self.group.clone();
        out.est_tokens = self.est_tokens;
        out.session_id = self.session_id.clone();
        out.forward_headers = self.forward_headers.clone();
        out.span = self.span.clone();
        out.set_cancel_handle(self.cancel_handle());
        // One stream, one record of its failed credentials: every fork (pump,
        // retry, resume) shares the same set (AUDIT #627).
        out.stream_failed_keys = self.stream_failed_keys.clone();
        // Metadata starts empty: the Python's resume/pump contexts are fresh
        // objects, and the consumer merges their advisory channels back.
        out.metadata = Map::new();
        out
    }
}

/// Downcast helper for the `Any` fields.
pub fn downcast<T: Any + Send + Sync>(v: &Option<Arc<dyn Any + Send + Sync>>) -> Option<Arc<T>> {
    v.as_ref().and_then(|a| a.clone().downcast::<T>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiwi_ir::Role;

    #[test]
    fn ctx_basic() {
        let req = Request::new("gpt-4o");
        let mut ctx = RequestContext::new(Surface::Chat, req);
        assert_eq!(ctx.status, 200);
        assert_eq!(ctx.request_id.len(), 16);
        assert!(!ctx.is_cancelled());
        ctx.note_attempt(
            "g/deepseek-chat",
            "dsk",
            "k1",
            "ok",
            42,
            "",
            "deepseek-chat",
        );
        assert_eq!(ctx.attempts.len(), 1);
        assert_eq!(ctx.attempts[0].model_id, "deepseek-chat");
        let _ = Role::User; // touch ir
    }

    #[tokio::test]
    async fn ctx_cancel_event() {
        let req = Request::new("m");
        let ctx = Arc::new(RequestContext::new(Surface::Messages, req));
        let ctx2 = ctx.clone();
        let waiter = tokio::spawn(async move {
            ctx2.wait_cancelled().await;
        });
        // Give the waiter a chance to park, then cancel.
        tokio::task::yield_now().await;
        ctx.cancel();
        tokio::time::timeout(std::time::Duration::from_millis(100), waiter)
            .await
            .expect("waiter resolves")
            .expect("join ok");
        assert!(ctx.is_cancelled());
    }

    #[test]
    fn stream_failed_keys_are_shared_across_forks() {
        let req = Request::new("m");
        let ctx = RequestContext::new(Surface::Chat, req);
        let fork = ctx.fork();
        fork.record_stream_failure("p", "k1");
        assert!(ctx.stream_failed_labels_for("p").contains("k1"));
        ctx.record_stream_failure("p", "k2");
        assert!(fork.stream_failed_labels_for("p").contains("k2"));
        assert!(!ctx.stream_failed_labels_for("other").contains("k1"));
    }

    #[test]
    fn any_fields_downcast() {
        let req = Request::new("m");
        let mut ctx = RequestContext::new(Surface::Chat, req);
        ctx.deployment = Some(Arc::new(42i64));
        let v = downcast::<i64>(&ctx.deployment);
        assert_eq!(v, Some(Arc::new(42i64)));
        assert!(downcast::<String>(&ctx.deployment).is_none());
    }
}
