//! Gateway::stream and the retry/failover driver that spawns pumps.

use super::*;

impl Gateway {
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
    pub(crate) async fn drive_stream(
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

    pub(crate) fn wait_timeout(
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
    pub(crate) async fn spawn_pump(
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
    pub(crate) fn resume_candidates(&self, ctx: &RequestContext) -> Vec<Arc<Deployment>> {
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
    pub(crate) async fn attempt_resume(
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
}
