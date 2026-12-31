//! CallOne adapters bridging the router retry driver to gateway attempts.

use super::*;

/// A snapshot of a context for the pending-attempts list (the pump's final
/// fold): identity plus the data the merge reads.
pub(crate) fn snapshot_ctx(ctx: &RequestContext) -> RequestContext {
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
pub(crate) struct CompleteCallOne {
    pub(crate) gw: Arc<Gateway>,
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
pub(crate) struct StreamCallOne {
    pub(crate) gw: Arc<Gateway>,
    pub(crate) q: mpsc::Sender<dl::IRStreamDelta>,
    pub(crate) pending: Arc<StdMutex<Vec<RequestContext>>>,
    pub(crate) live_metadata: Arc<StdMutex<Map<String, Value>>>,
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

pub(crate) fn mirror_advisory_metadata(live: &StdMutex<Map<String, Value>>, ctx: &RequestContext) {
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

pub(crate) fn prior_attempt_count(
    ctx: &RequestContext,
    pending: &StdMutex<Vec<RequestContext>>,
) -> usize {
    ctx.attempts.len()
        + pending
            .lock()
            .iter()
            .map(|s| s.attempts.len())
            .sum::<usize>()
}
