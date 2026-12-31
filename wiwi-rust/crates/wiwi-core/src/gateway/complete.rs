//! Gateway::complete and the non-streaming attempt path.

use super::*;

impl Gateway {
    /// Port of `Gateway.complete`.
    pub async fn complete(
        self: &Arc<Self>,
        ctx: &mut RequestContext,
    ) -> Result<ir::AssistantTurn, WiwiError> {
        execute_with_retries(&self.router, ctx, &CompleteCallOne { gw: self.clone() }).await
    }

    /// Port of `Gateway._call`.
    pub(crate) async fn call(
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
    pub(crate) async fn call_once(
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
    pub(crate) fn decode_attempt(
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
    pub(crate) async fn complete_via_stream(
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
}
