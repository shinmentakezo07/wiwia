//! Per-attempt telemetry spans and their RAII guards.

use super::*;

/// Port of `_attempt_span`: open the client span for one upstream attempt,
/// publish it on `ctx.attempt_span` so `_headers` can propagate its
/// `traceparent`, and return the `Span` handle for closing.
/// `attempt_offset` accounts for prior attempts recorded outside `ctx.attempts`
/// (pump tasks run on forked contexts whose local `attempts` vec starts empty).
pub(crate) fn attempt_span(
    dep: &Deployment,
    ctx: &mut RequestContext,
    attempt_offset: usize,
) -> Span {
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
pub(crate) fn end_attempt_span(span: Option<Span>, ctx: &mut RequestContext, before: usize) {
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
pub(crate) struct AttemptSpanGuard {
    pub(crate) dep: Arc<Deployment>,
    pub(crate) request_id: Option<String>,
    pub(crate) span: Option<Span>,
    pub(crate) active: bool,
}

impl AttemptSpanGuard {
    pub(crate) fn finish(mut self, ctx: &mut RequestContext, before: usize) {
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
pub(crate) struct ReadyGuard(pub(crate) Option<oneshot::Sender<Option<WiwiError>>>);

impl ReadyGuard {
    pub(crate) fn send(&mut self, err: Option<WiwiError>) {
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
pub(crate) enum PumpSpan {
    Own {
        attempt_offset: usize,
    },
    #[cfg(test)]
    Inherit,
}
