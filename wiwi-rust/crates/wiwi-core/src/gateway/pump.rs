//! The per-attempt upstream stream pump.

use super::*;

/// The failure a pump records before it returns: (message, kind, status,
/// etype, note, price).
type PumpFailure = (String, String, Option<i64>, Option<String>, bool, bool);

impl Gateway {
    // -- the pump ------------------------------------------------------------

    /// Port of `_pump`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn pump(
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
    pub(crate) async fn pump_once(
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
    pub(crate) async fn apply_pump_deltas(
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
    pub(crate) async fn emit_pump_failure(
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

    pub(crate) fn push_pending(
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
    pub(crate) fn note_stream_failure(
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

    pub(crate) fn validate_closed_tool_args(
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

    pub(crate) fn check_tool_args(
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

    pub(crate) fn validate_leftover_tool_args(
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
}
