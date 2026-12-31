//! The shared chat pipeline: `run_chat_like`, the streaming machinery
//! (`start_stream`, journal helpers, `Encoder`), and header/forwarding utils.

use super::spend::{
    apply_warning_headers, record_spend, record_tpm_usage, release_reservation,
    settle_partial_or_release,
};
use super::*;

/// Header names the gateway forwards verbatim to an upstream that reads them
/// (Anthropic's Messages dialect is header-and-body coupled).
const FORWARDABLE_HEADERS: &[&str] = &["anthropic-beta"];

/// First priced deployment's rates in the group (`(0.0, 0.0)` when unpriced),
/// for the model-aware admission budget reserve. The cost lock is released
/// before returning so no guard is ever held across `.await`.
fn first_group_rates(state: &AppState, group: &str) -> (f64, f64) {
    let (_, deps) = state.router.resolve_group(group);
    let cost = state.cost.read();
    for dep in &deps {
        let key = format!("{}/{}", dep.provider.provider_type, dep.model_id);
        if let Some(p) = cost.resolve(
            &key,
            Some(&dep.provider.provider_type),
            Some(&dep.provider.name),
        ) {
            let rin = p
                .get("input_cost_per_token")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let rout = p
                .get("output_cost_per_token")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            return (rin, rout);
        }
    }
    (0.0, 0.0)
}

/// Port of `_admission_reserve`.
fn admission_reserve(
    prompt_tokens: i64,
    max_output_tokens: Option<i64>,
    input_rate: f64,
    output_rate: f64,
) -> f64 {
    const DEFAULT_RESERVE_OUTPUT_TOKENS: i64 = 256;
    let out = max_output_tokens
        .filter(|&m| m > 0)
        .unwrap_or(DEFAULT_RESERVE_OUTPUT_TOKENS);
    (prompt_tokens.max(0) as f64) * input_rate + (out as f64) * output_rate
}

/// Per-stage monotonic marks for the optional `x-wiwi-timings` header
/// (`wiwi_settings.perf_timings`).
#[derive(Clone, Copy)]
struct StageTimings {
    enabled: bool,
    start: std::time::Instant,
    marks: [Option<std::time::Instant>; 6],
}

impl StageTimings {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            start: std::time::Instant::now(),
            marks: [None; 6],
        }
    }

    /// Indices follow Python's order: decode, auth, admit, dispatch, upstream,
    /// encode.
    fn mark(&mut self, idx: usize) {
        if self.enabled {
            self.marks[idx] = Some(std::time::Instant::now());
        }
    }

    fn header_value(&self) -> Option<String> {
        const ORDER: [&str; 6] = ["decode", "auth", "admit", "dispatch", "upstream", "encode"];
        if !self.enabled {
            return None;
        }
        let mut prev = self.start;
        let mut parts = Vec::new();
        for (i, name) in ORDER.iter().enumerate() {
            if let Some(at) = self.marks[i] {
                let ms = ((at - prev).as_secs_f64() * 1000.0) as i64;
                parts.push(format!("{name}={ms}"));
                prev = at;
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(";"))
        }
    }
}

/// Port of `_stored_input_items`.
fn stored_input_items(body: &Map<String, Value>) -> Vec<Value> {
    match body.get("input") {
        Some(Value::String(s)) => vec![json!({"type": "message", "role": "user", "content": s})],
        Some(Value::Array(items)) => items.iter().filter(|i| i.is_object()).cloned().collect(),
        _ => Vec::new(),
    }
}

/// Render an `_err` body with `middleware_rid` and optional `x-wiwi-trace-id`.
fn err_response_with_rid(e: &APIError, middleware_rid: &str, trace_id: Option<String>) -> Response {
    let mut headers = vec![("x-wiwi-request-id", middleware_rid.to_string())];
    if let Some(tid) = trace_id {
        headers.push(("x-wiwi-trace-id", tid));
    }
    json_response(e.status, Value::Object(render(e, middleware_rid)), &headers)
}

/// Port of `_err(..., span=ctx.span)`: close the request span with the error
/// outcome FIRST (closing preserves the span context), then read the trace
/// id and render the dialect error body with the middleware request id.
fn err_response_for_span(e: &APIError, middleware_rid: &str, span: &Span) -> Response {
    let tracer = Tracer::global();
    tracer.close(
        span,
        Some(e.status),
        &[
            ("wiwi.status", json!(e.status)),
            ("wiwi.error_type", json!(e.etype.clone())),
        ],
    );
    let tid = tracer.trace_id_of_span(span);
    err_response_with_rid(e, middleware_rid, tid)
}

/// Port of `run_chat_like` (non-streaming + streaming): thin outer wrapper
/// that owns the `wiwi.request` server span (`app.py:2375-2402`).
pub async fn run_chat_like(
    state: &SharedState,
    surface: Surface,
    body: Map<String, Value>,
    bearer_override: Option<String>,
    headers: &HeaderMap,
    body_len: usize,
) -> Result<Response, APIError> {
    run_chat_like_with_query(
        state,
        surface,
        body,
        bearer_override,
        headers,
        body_len,
        None,
    )
    .await
}

/// Same as `run_chat_like`, plus the request's `session_id` query parameter
/// (Python `_session_id` falls back to `request.query_params["session_id"]`).
#[allow(clippy::too_many_arguments)]
pub async fn run_chat_like_with_query(
    state: &SharedState,
    surface: Surface,
    body: Map<String, Value>,
    bearer_override: Option<String>,
    headers: &HeaderMap,
    body_len: usize,
    query_session: Option<String>,
) -> Result<Response, APIError> {
    let tracer = Tracer::global();
    let mut middleware_rid = headers
        .get("x-wiwi-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if middleware_rid.is_empty() {
        middleware_rid = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
    }
    let parent = tracer.extract(
        headers
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|val| (k.as_str(), val))),
    );
    let req_span = tracer.open(
        "wiwi.request",
        Some("server"),
        parent.as_ref(),
        &[
            ("wiwi.surface", json!(surface.as_str())),
            ("wiwi.request_id", json!(middleware_rid)),
            (
                "wiwi.model",
                body.get("model").cloned().unwrap_or(Value::Null),
            ),
        ],
    );
    let handed_off = Arc::new(AtomicBool::new(false));
    let result = run_chat_like_inner(
        state,
        surface,
        body,
        bearer_override,
        headers,
        body_len,
        req_span.clone(),
        handed_off.clone(),
        middleware_rid.clone(),
        query_session,
    )
    .await;
    match result {
        Ok(mut resp) => {
            if !handed_off.load(Ordering::Acquire) {
                let st = resp.status().as_u16();
                tracer.close(
                    &req_span,
                    if st >= 400 { Some(st) } else { None },
                    &[("wiwi.status", json!(st))],
                );
            }
            if !resp.headers().contains_key("x-wiwi-trace-id") {
                if let Some(tid) = tracer.trace_id_of_span(&req_span) {
                    if let Ok(v) = HeaderValue::from_str(&tid) {
                        resp.headers_mut().insert("x-wiwi-trace-id", v);
                    }
                }
            }
            Ok(resp)
        }
        Err(e) => Ok(err_response_for_span(&e, &middleware_rid, &req_span)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_chat_like_inner(
    state: &SharedState,
    surface: Surface,
    body: Map<String, Value>,
    bearer_override: Option<String>,
    headers: &HeaderMap,
    body_len: usize,
    req_span: Span,
    handed_off: Arc<AtomicBool>,
    middleware_rid: String,
    query_session: Option<String>,
) -> Result<Response, APIError> {
    // TTFT/latency are measured from handler entry, so they include decode,
    // auth, rate-limit and budget admission — the same origin the Python
    // `_chat_like` uses after the admission-boundary fix.
    let request_started = std::time::Instant::now();
    let codec = codec_for(surface);
    let surf = surface;
    let perf = state.config.read().await.wiwi_settings.perf_timings;
    let mut timings = StageTimings::new(perf);
    // Server-held Responses history (key-scoped; an id is never a capability).
    let mut body = body;
    let mut merged_history = false;
    if let Some(history) = codec.history {
        // Presence, not truthiness: a falsy non-string (`0`, `false`, `[]`,
        // `{}`) is still a typed-wrong value and must take the 400 below
        // rather than falling through as though the field were absent
        // (AUDIT #626). An explicit `null` is the absent value.
        let prev_raw = body.get("previous_response_id").cloned();
        if let Some(prev_val) = prev_raw.filter(|v| !v.is_null()) {
            let info0 = authenticate(
                state,
                headers,
                body.get("model").and_then(Value::as_str).unwrap_or(""),
                surf,
                bearer_override.as_deref(),
            )
            .await?;
            // An id is a string. A list or object used to escape as a driver
            // error (a 500), and a number was looked up as though it named a
            // response (AUDIT #626).
            let Some(prev_id) = prev_val.as_str() else {
                return Err(APIError::new(
                    400,
                    "invalid_request_error",
                    "'previous_response_id' must be a string",
                    surf,
                ));
            };
            let store = state.response_store().await;
            let rspan = Tracer::global().span(
                "wiwi.retrieve",
                None,
                Some(&req_span.context()),
                &[("wiwi.previous_response_id", json!(prev_id))],
            );
            let prev = match store {
                Some(s) => s.get(prev_id, &info0.key_id).await.ok().flatten(),
                None => None,
            };
            rspan.set_attribute("wiwi.found", json!(prev.is_some()));
            Tracer::global().close(&rspan, None, &[]);
            let Some(prev) = prev else {
                return Err(APIError::new(
                    404,
                    "not_found_error",
                    format!("response '{prev_id}' not found"),
                    surf,
                ));
            };
            let output_items: Vec<Value> = prev
                .output
                .get("output")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            body = history(&body, &output_items, Some(&prev.input));
            merged_history = true;
        }
    }
    let ir_req = (codec.decode)(&body).map_err(|e| {
        let _ = e;
        APIError::new(400, "invalid_request_error", e.0, surf)
    })?;
    timings.mark(0);
    let info = authenticate(
        state,
        headers,
        &ir_req.model,
        surf,
        bearer_override.as_deref(),
    )
    .await?;
    timings.mark(1);
    let group = state.router.resolve_group(&ir_req.model).0;
    let Some(group) = group else {
        return Err(APIError::new(
            404,
            "not_found_error",
            format!("model '{}' not found", ir_req.model),
            surf,
        ));
    };
    // ForceMapping rewrite (`app.py:2509-2515`): a first-hop rich alias with
    // `force_mapping: false` reveals the resolved group in the response.
    let resp_model = match state.router.settings.model_group_alias.get(&ir_req.model) {
        Some(wiwi_config::models::AliasValue::Entry(entry))
            if !entry.force_mapping && group != ir_req.model =>
        {
            group.clone()
        }
        _ => ir_req.model.clone(),
    };
    let est = if merged_history {
        (serde_json::to_vec(&body)
            .map(|b| b.len())
            .unwrap_or(body_len) as i64)
            / 4
    } else if body_len > 0 {
        (body_len / 4) as i64
    } else {
        let est_ctx = RequestContext::new(surf, ir_req.clone());
        wiwi_core::gateway::estimate_request_tokens(&est_ctx, Some(&ir_req.model)).await
    };
    let unpriced_model = if info.key_type != wiwi_auth::KeyType::Master
        && info.max_budget.is_some()
        && !ir_req.model.is_empty()
        && ir_req.model != "*"
        && matches!(
            state
                .config
                .read()
                .await
                .general_settings
                .unpriced_model_policy,
            wiwi_config::models::UnpricedModelPolicy::Warn
        )
        && model_group_is_unpriced(state, &ir_req.model)
    {
        ir_req.model.clone()
    } else {
        String::new()
    };
    let request_id = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
    // Admission: rate limit, then budget reservation.
    let (allowed, retry_after) = state
        .limiter
        .check(&info.key_id, info.rpm, info.tpm, est, &request_id)
        .await;
    if !allowed {
        let api_err = APIError::new(
            429,
            "rate_limit_error",
            format!("rate limit exceeded, retry in {retry_after}s"),
            surf,
        );
        let mut resp = err_response_for_span(&api_err, &middleware_rid, &req_span);
        resp.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&retry_after.max(1).to_string()).unwrap(),
        );
        return Ok(resp);
    }
    let mut reserved = 0.0;
    if info.key_type != wiwi_auth::KeyType::Master && info.max_budget.is_some() {
        let (rate_in, rate_out) = first_group_rates(state, &group);
        let est_spend = if rate_in != 0.0 || rate_out != 0.0 {
            admission_reserve(est, ir_req.gen_params.max_tokens, rate_in, rate_out)
        } else {
            est as f64 / 4.0 * 1e-6 + 0.000_1
        };
        if est_spend > 0.0 {
            let mut ok = true;
            if let Some(auth) = state.auth.read().await.clone() {
                match auth.reserve_budget(&info.key_id, est_spend).await {
                    Ok(reserved_ok) => ok = reserved_ok,
                    Err(e) => {
                        // A reservation store outage degrades to post-hoc
                        // budget settlement, never a spurious 402 (AUDIT #324).
                        state
                            .spend_charge_failures
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        state.logs.log_proxy(
                            wiwi_logging::events::ProxyLevel::Error,
                            format!(
                                "budget reservation failed for key {}; admission gate degrades to post-hoc",
                                info.key_id
                            ),
                            request_id.clone(),
                        );
                        tracing::error!(key_id = %info.key_id, error = %e, "budget_reservation_failed");
                        ok = true;
                    }
                }
            }
            if ok {
                reserved = est_spend;
            } else {
                state.limiter.release(&info.key_id, &request_id).await;
                let mut refused = RequestContext::new(surf, ir_req.clone());
                refused.started = request_started;
                refused.request_id = request_id.clone();
                refused.auth = Some(Arc::new(info.clone()));
                refused.group = Some(group.clone());
                refused.status = 402;
                refused.error = Some(Arc::new(wiwi_providers::base::WiwiError::new(
                    402,
                    "budget_exceeded",
                    "budget exhausted at admission",
                )));
                state.logs.log_request(build_log_event(&refused));
                return Err(APIError::new(
                    402,
                    "budget_exceeded",
                    format!(
                        "budget exhausted ({:.4}/{})",
                        info.spend_to_date,
                        py_float_str(info.max_budget.unwrap_or(0.0))
                    ),
                    surf,
                ));
            }
        }
    }
    timings.mark(2);
    let mut ctx = RequestContext::new(surf, ir_req.clone());
    ctx.started = request_started;
    ctx.request_id = request_id.clone();
    ctx.auth = Some(Arc::new(info.clone()));
    ctx.group = Some(group.clone());
    ctx.budget_reserved = reserved;
    ctx.est_tokens = est;
    ctx.session_id = session_id(headers, query_session.as_deref());
    ctx.forward_headers = forward_headers(headers);
    ctx.span = Some(span_to_any(&req_span));
    if state
        .config
        .read()
        .await
        .wiwi_settings
        .store_prompts_in_spend_logs
    {
        ctx.metadata
            .insert("request_body".to_string(), Value::Object(body.clone()));
    }
    let gateway = state.gateway.read().await.clone();
    let mut success_headers = vec![("x-wiwi-request-id", request_id.clone())];
    if let Some(tid) = Tracer::global().trace_id_of_span(&req_span) {
        success_headers.push(("x-wiwi-trace-id", tid));
    }
    if !unpriced_model.is_empty() {
        success_headers.push((
            "x-wiwi-unpriced-model",
            latin1_header_value(&unpriced_model),
        ));
    }

    timings.mark(3);
    // -- durable stream replay (`app.py:2688-2812`) ---------------------------
    let rs = state.config.read().await.router_settings.clone();
    let replay_id = headers
        .get("x-wiwi-stream-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let lei = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let replay_after: i64 = lei.trim().parse::<i64>().unwrap_or(0);
    let mut journal_id = ctx.request_id.clone();
    if rs.stream_journal_enabled && !replay_id.is_empty() && replay_after >= 0 {
        let rstate = state.journals.replay_state(&replay_id, replay_after).await;
        let owner_ok = rstate.owner.as_deref() == Some(info.key_id.as_str())
            || (rstate.owner.is_none() && !state.journals.has_owner_intent(&replay_id))
            || (rstate.owner.as_deref() == Some("master") && info.key_id == "master");
        if owner_ok && (!rstate.frames.is_empty() || rstate.complete || rstate.active) {
            ctx.metadata
                .insert("stream_replayed".to_string(), json!(true));
            state.logs.log_request(build_log_event(&ctx));
            release_reservation(state, &info, &mut ctx).await;
            Tracer::global().close(
                &req_span,
                None,
                &[("wiwi.status", json!(200)), ("wiwi.replayed", json!(true))],
            );
            let last = rstate
                .frames
                .last()
                .map(|(seq, _)| *seq)
                .unwrap_or(replay_after);
            let tail = if rstate.complete {
                None
            } else {
                Some(state.journals.tail_reader(&replay_id, last))
            };
            let st = ReplayTailState {
                initial: rstate.frames.into_iter().map(|(_, chunk)| chunk).collect(),
                pending: VecDeque::new(),
                tail,
                journals: state.journals.clone(),
                replay_id: replay_id.clone(),
                deadline: std::time::Instant::now()
                    + std::time::Duration::from_secs_f64(rs.stream_journal_ttl_s.max(0.0)),
                keepalive_s: rs.stream_ping_interval_s,
                next_keepalive: if rs.stream_ping_interval_s > 0.0 {
                    Some(
                        std::time::Instant::now()
                            + std::time::Duration::from_secs_f64(rs.stream_ping_interval_s),
                    )
                } else {
                    None
                },
            };
            let stream = futures::stream::unfold(st, |mut st| async move {
                if let Some(first) = st.initial.pop_front() {
                    return Some((Ok::<_, std::io::Error>(first), st));
                }
                loop {
                    if let Some(next) = st.pending.pop_front() {
                        return Some((Ok(next), st));
                    }
                    let tail = st.tail.as_mut()?;
                    if std::time::Instant::now() >= st.deadline {
                        return None;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    let items = tail.read_next_async().await;
                    let mut finished = false;
                    for (_, chunk, done) in items {
                        if done {
                            finished = true;
                            break;
                        }
                        if !chunk.is_empty() {
                            st.pending.push_back(chunk);
                        }
                    }
                    if finished {
                        st.tail = None;
                        if let Some(next) = st.pending.pop_front() {
                            return Some((Ok(next), st));
                        }
                        return None;
                    }
                    if let Some(next) = st.pending.pop_front() {
                        return Some((Ok(next), st));
                    }
                    if let Some(nk) = st.next_keepalive {
                        if std::time::Instant::now() >= nk {
                            if st.keepalive_s > 0.0 {
                                st.next_keepalive = Some(
                                    std::time::Instant::now()
                                        + std::time::Duration::from_secs_f64(st.keepalive_s),
                                );
                            }
                            return Some((Ok(b": keep-alive\n\n".to_vec()), st));
                        }
                    }
                    if tail.truncated_async().await
                        || st.journals.is_expired_async(&st.replay_id, None).await
                    {
                        return None;
                    }
                }
            });
            let mut resp = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .header(header::CACHE_CONTROL, "no-cache")
                .header("x-accel-buffering", "no")
                .header("x-wiwi-request-id", ctx.request_id.clone())
                .header("x-wiwi-stream-replay", replay_id.clone())
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            if let Some(tid) = Tracer::global().trace_id_of_span(&req_span) {
                if let Ok(v) = HeaderValue::from_str(&tid) {
                    resp.headers_mut().insert("x-wiwi-trace-id", v);
                }
            }
            return Ok(resp);
        }
        if owner_ok {
            journal_id = replay_id;
        }
    }
    if ir_req.stream {
        return start_stream(
            state,
            gateway,
            ctx,
            surf,
            resp_model,
            info,
            codec,
            body,
            timings,
            unpriced_model,
            journal_id,
            req_span,
            handed_off,
            middleware_rid,
        )
        .await;
    }

    // ---- response cache lookup (exact-match, non-streaming) ----------------
    // Admission is gated on determinism and the bypass header, exactly as on
    // the Python path: cached answers are only served for requests that would
    // reproduce the same response, scoped to key + surface + group + model.
    let cs = state.config.read().await.cache_settings.clone();
    let cache = state.response_cache.clone();
    let cache_bypass = cache.is_some()
        && headers
            .get(cs.bypass_header.as_str())
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !matches!(v, "" | "0" | "false"));
    let anthropic_beta = headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let has_builtin_tools = ir_req.tools.iter().any(|t| t.builtin.is_some());
    let cacheable = !ir_req.stream && !has_builtin_tools && is_cacheable_request(&ir_req);
    let mut cache_key = String::new();
    let mut cache_tags: Vec<String> = Vec::new();
    let mut cached_body: Option<Value> = None;
    let mut cached_kind = "HIT";
    let sem_namespace = format!("{}:{}", surf.as_str(), group);
    let mut sem_vector: Option<Vec<f64>> = None;
    if let Some(c) = cache.as_ref() {
        if !cache_bypass && cacheable {
            cache_key = response_cache_key(
                &ir_req,
                &group,
                surf.as_str(),
                &info.key_id,
                &anthropic_beta,
            );
            let mut tags = BTreeSet::new();
            tags.insert(format!("model:{}", ir_req.model));
            tags.insert(format!("model:{resp_model}"));
            if !group.is_empty() {
                tags.insert(format!("group:{group}"));
            }
            cache_tags = tags.into_iter().collect();
            let grace = if cs.stale_grace_s > 0.0 {
                cs.stale_grace_s
            } else {
                0.0
            };
            let (mut entry, freshness) = if grace > 0.0 {
                c.get_for_freshness(&cache_key, Some(grace)).await
            } else {
                match c.get(&cache_key).await {
                    Some(e) => (Some(e), "fresh"),
                    None => (None, "miss"),
                }
            };
            // XFetch probabilistic early refresh: on a hot key, occasionally
            // treat a still-fresh entry as a miss so the refresh happens
            // before every caller hits expiry at once.
            let recompute = match entry.as_ref() {
                Some(e) if freshness == "fresh" && cs.xfetch_enabled && cs.xfetch_beta > 0.0 => {
                    let remaining = if e.stored_at > 0.0 {
                        e.stored_at + cs.ttl_s - wiwi_cache::now_epoch_s()
                    } else {
                        cs.ttl_s
                    };
                    let avg_fill = c
                        .stats_snapshot()
                        .get("avg_fill_s")
                        .and_then(Value::as_f64)
                        .unwrap_or(1.0);
                    should_xfetch_recompute(remaining, avg_fill, cs.xfetch_beta, None)
                }
                _ => false,
            };
            if recompute {
                entry = None;
                ctx.metadata
                    .insert("xfetch_revalidate".to_string(), Value::Bool(true));
            }
            if let Some(entry) = entry {
                // A cache is advisory: a backend that stored something that is
                // not a JSON object must degrade to a miss, never a 500.
                match serde_json::from_slice::<Value>(&entry.payload) {
                    Ok(Value::Object(parsed)) => {
                        cached_kind = if freshness == "stale" { "STALE" } else { "HIT" };
                        cached_body = Some(Value::Object(parsed));
                    }
                    _ => {
                        tracing::warn!(
                            request_id = %ctx.request_id,
                            "response_cache_corrupt_entry"
                        );
                        c.delete(&cache_key).await;
                    }
                }
            } else if let Some(sc) = state.semantic_cache.as_ref() {
                // Exact miss: try a high-threshold paraphrase match scoped to
                // the same virtual key + surface + model group. A vector that
                // matched nothing is kept so the upstream fill below can be
                // indexed under its new cache key.
                let sem_text = wiwi_cache::semantic_prompt_text(&ir_req, 8000);
                if !sem_text.is_empty() {
                    let res = sc.lookup(&sem_text, &sem_namespace, &info.key_id).await;
                    sem_vector = res.vector;
                    if let Some(hentry) = res.entry {
                        if let Ok(Value::Object(parsed)) =
                            serde_json::from_slice::<Value>(&hentry.payload)
                        {
                            cached_kind = "SEMANTIC";
                            cached_body = Some(Value::Object(parsed));
                        }
                    }
                }
            }
        }
    }
    if let Some(mut served) = cached_body {
        // Served locally: the upstream consumed zero tokens, so the estimated
        // reservation taken at admission is refunded.
        rebase_cached_body(&mut served, &ctx.request_id);
        ctx.status = 200;
        // `cache_hit` stays false: that field means a provider prompt-cache
        // hit; a gateway response-cache hit is `response_cache_hit` and must
        // not inflate the prompt-cache counter.
        ctx.metadata
            .insert("response_cache_hit".to_string(), Value::Bool(true));
        if cached_kind == "STALE" {
            ctx.metadata
                .insert("response_cache_stale".to_string(), Value::Bool(true));
        } else if cached_kind == "SEMANTIC" {
            ctx.metadata
                .insert("semantic_cache_hit".to_string(), Value::Bool(true));
        }
        state.logs.log_proxy(
            wiwi_logging::events::ProxyLevel::Info,
            format!("response cache {} served", cached_kind.to_ascii_lowercase()),
            ctx.request_id.clone(),
        );
        if codec.store_response && body.get("store") != Some(&Value::Bool(false)) {
            if let Some(store) = state.response_store().await {
                if let Err(e) = store
                    .put(
                        &format!("resp_{}", ctx.request_id),
                        &info.key_id,
                        &group,
                        &stored_input_items(&body),
                        &served,
                    )
                    .await
                {
                    tracing::warn!(request_id = %ctx.request_id, error = %e, "response_store_put_on_cache_hit_failed");
                }
            }
        }
        state.logs.log_request(build_log_event(&ctx));
        release_reservation(state, &info, &mut ctx).await;
        Tracer::global().close(
            &req_span,
            None,
            &[("wiwi.status", json!(200)), ("wiwi.cache_hit", json!(true))],
        );
        if cached_kind == "STALE" && !cache_key.is_empty() {
            schedule_stale_refresh(
                state,
                &gateway,
                &info,
                &ctx,
                &cache_key,
                &cache_tags,
                codec,
                &resp_model,
            );
        }
        let mut headers = success_headers.clone();
        headers.push(("x-wiwi-cache", cached_kind.to_string()));
        return Ok(json_response(200, served, &headers));
    }

    // ---- singleflight identity ---------------------------------------------
    // Reuse the cache key when the cache computed one; otherwise derive the
    // same digest, which is exactly the request-equivalence relation (and
    // includes key_id, so different virtual keys never share a result).
    let mut flight_key = String::new();
    if state.singleflight.is_some() && !cache_bypass && cacheable {
        flight_key = if !cache_key.is_empty() {
            cache_key.clone()
        } else {
            response_cache_key(
                &ir_req,
                &group,
                surf.as_str(),
                &info.key_id,
                &anthropic_beta,
            )
        };
    }
    let dispatch_t0 = std::time::Instant::now();
    let mut ctx = ctx;
    let (result, joined, mut ctx) = if !flight_key.is_empty() {
        let sf = state
            .singleflight
            .as_ref()
            .expect("flight_key is set only when singleflight is on");
        let gw = gateway.clone();
        let rm = resp_model.clone();
        sf.run_owned(&flight_key, ctx, move |mut ctx| {
            let gw = gw.clone();
            let rm = rm.clone();
            async move {
                let outcome = gw.complete(&mut ctx).await;
                let result = outcome.map(|turn| {
                    let payload = (codec.encode)(&turn, &rm, &ctx.request_id);
                    wiwi_cache::FlightResult {
                        payload: Value::Object(payload),
                        usage: ctx.usage.clone(),
                        cost: ctx.cost,
                        turn: Some(turn),
                    }
                });
                (result, ctx)
            }
        })
        .await
    } else {
        let outcome = gateway.complete(&mut ctx).await;
        let result = outcome.map(|turn| {
            let payload = (codec.encode)(&turn, &resp_model, &ctx.request_id);
            wiwi_cache::FlightResult {
                payload: Value::Object(payload),
                usage: ctx.usage.clone(),
                cost: ctx.cost,
                turn: Some(turn),
            }
        });
        (result, false, ctx)
    };

    match (result, joined) {
        (Ok(flight), true) => {
            // Served from the leader's upstream call: charge nothing, refund
            // the admission reservation, and log the request with the shared
            // usage — the same accounting as a response-cache hit.
            release_reservation(state, &info, &mut ctx).await;
            ctx.usage = flight.usage;
            ctx.cost = 0.0;
            ctx.status = 200;
            ctx.metadata
                .insert("singleflight_joined".to_string(), Value::Bool(true));
            let mut served = flight.payload;
            rebase_cached_body(&mut served, &ctx.request_id);
            if codec.store_response && body.get("store") != Some(&Value::Bool(false)) {
                if let Some(store) = state.response_store().await {
                    if let Err(e) = store
                        .put(
                            &format!("resp_{}", ctx.request_id),
                            &info.key_id,
                            &group,
                            &stored_input_items(&body),
                            &served,
                        )
                        .await
                    {
                        tracing::warn!(request_id = %ctx.request_id, error = %e, "response_store_put_on_singleflight_failed");
                    }
                }
            }
            state.logs.log_request(build_log_event(&ctx));
            let mut headers = success_headers.clone();
            headers.push(("x-wiwi-singleflight", "JOINED".to_string()));
            Ok(json_response(200, served, &headers))
        }
        (Ok(flight), false) => {
            timings.mark(4);
            timings.mark(5);
            let payload = match flight.payload {
                Value::Object(m) => m,
                // `codec.encode` always returns an object; an unexpected shape
                // is still served as an empty object rather than a 500.
                _ => Map::new(),
            };
            ctx.status = 200;
            record_tpm_usage(state, &info, &ctx).await;
            if info.key_type != wiwi_auth::KeyType::Master
                && !record_spend(state, &info, &mut ctx).await
            {
                ctx.status = 402;
                state.logs.log_request(build_log_event(&ctx));
                return Err(APIError::new(
                    402,
                    "budget_exceeded",
                    "virtual key budget exhausted",
                    surf,
                ));
            }
            // Cache only AFTER the budget decision (AUDIT #116): caching above
            // this point stored the payload of a request that is about to be
            // refused with 402, and the hit path serves it as a free 200 with
            // zero spend recorded for the whole TTL.
            if let Some(c) = cache.as_ref() {
                if !cache_key.is_empty() && ctx.status == 200 && ctx.error.is_none() {
                    let bytes =
                        serde_json::to_vec(&Value::Object(payload.clone())).unwrap_or_default();
                    c.set(
                        &cache_key,
                        wiwi_cache::CacheEntry {
                            payload: bytes,
                            media_headers: HashMap::from([(
                                "content-type".to_string(),
                                "application/json".to_string(),
                            )]),
                            stored_at: wiwi_cache::now_epoch_s(),
                            request_id: ctx.request_id.clone(),
                            model: resp_model.clone(),
                            tags: cache_tags,
                        },
                    )
                    .await;
                    c.record_fill(dispatch_t0.elapsed().as_secs_f64());
                    if let Some(sc) = state.semantic_cache.as_ref() {
                        if let Some(vec) = sem_vector.as_deref() {
                            sc.record(&cache_key, Some(vec), &sem_namespace, &info.key_id);
                        }
                    }
                }
            }
            if codec.store_response && body.get("store") != Some(&Value::Bool(false)) {
                if let Some(store) = state.response_store().await {
                    let pspan = Tracer::global().span(
                        "wiwi.persist",
                        None,
                        Some(&req_span.context()),
                        &[("wiwi.store_id", json!(format!("resp_{}", ctx.request_id)))],
                    );
                    if let Err(e) = store
                        .put(
                            &format!("resp_{}", ctx.request_id),
                            &info.key_id,
                            &group,
                            &stored_input_items(&body),
                            &Value::Object(payload.clone()),
                        )
                        .await
                    {
                        state.logs.log_proxy(
                            wiwi_logging::events::ProxyLevel::Error,
                            format!("response store persist failed: {e}"),
                            ctx.request_id.clone(),
                        );
                    }
                    Tracer::global().close(&pspan, None, &[]);
                }
            }
            state.logs.log_request(build_log_event(&ctx));
            let mut headers = success_headers.clone();
            if let Some(t) = timings.header_value() {
                headers.push(("x-wiwi-timings", t));
            }
            Tracer::global().close(
                &req_span,
                None,
                &[
                    ("wiwi.status", json!(ctx.status)),
                    (
                        "wiwi.cost",
                        if ctx.cost != 0.0 {
                            json!(ctx.cost)
                        } else {
                            Value::Null
                        },
                    ),
                ],
            );
            let mut resp = json_response(200, Value::Object(payload), &headers);
            apply_warning_headers(resp.headers_mut(), &ctx.metadata);
            Ok(resp)
        }
        (Err(e), _) => {
            let (status, etype, message, retry_after) =
                (e.status, e.etype.clone(), e.message.clone(), e.retry_after);
            ctx.status = status;
            ctx.error = Some(Arc::new(e));
            state.logs.log_request(build_log_event(&ctx));
            settle_partial_or_release(state, &info, &mut ctx).await;
            let api_err = APIError::new(status, etype, message, surf);
            let mut resp = err_response_for_span(&api_err, &middleware_rid, &req_span);
            // The window the upstream stated rides along: `int(max(1.0, retry_after))`
            // (Python `if e.retry_after:` — 0.0 is falsy and adds no header).
            if let Some(r) = retry_after.filter(|r| *r != 0.0) {
                if let Ok(v) = HeaderValue::from_str(&format!("{}", r.max(1.0) as u64)) {
                    resp.headers_mut().insert(header::RETRY_AFTER, v);
                }
            }
            Ok(resp)
        }
    }
}

/// State for the `_replay_iter` tail loop (`app.py:2718-2759`).
struct ReplayTailState {
    initial: VecDeque<Vec<u8>>,
    pending: VecDeque<Vec<u8>>,
    tail: Option<wiwi_streaming::tape_store::JournalTail>,
    journals: Arc<wiwi_streaming::tape_store::JournalStore>,
    replay_id: String,
    deadline: std::time::Instant,
    keepalive_s: f64,
    next_keepalive: Option<std::time::Instant>,
}

/// Recompute an expired-but-served stale cache entry once in the background.
/// One refresh per key: `state.cache_refreshing` holds the in-flight keys.
#[allow(clippy::too_many_arguments)]
fn schedule_stale_refresh(
    state: &SharedState,
    gateway: &Arc<Gateway>,
    info: &AuthInfo,
    source_ctx: &RequestContext,
    cache_key: &str,
    cache_tags: &[String],
    codec: Codec,
    resp_model: &str,
) {
    if !state.cache_refreshing.lock().insert(cache_key.to_string()) {
        return;
    }
    let Some(cache) = state.response_cache.clone() else {
        state.cache_refreshing.lock().remove(cache_key);
        return;
    };
    let state = state.clone();
    let gateway = gateway.clone();
    let info = info.clone();
    let cache_key = cache_key.to_string();
    let key_for_task = cache_key.clone();
    let cache_tags = cache_tags.to_vec();
    let resp_model = resp_model.to_string();
    let mut refresh_ctx = RequestContext::new(source_ctx.surface, source_ctx.ir_req.clone());
    refresh_ctx.auth = Some(Arc::new(info.clone()));
    refresh_ctx.group = source_ctx.group.clone();
    refresh_ctx.forward_headers = source_ctx.forward_headers.clone();
    refresh_ctx.session_id = source_ctx.session_id.clone();
    refresh_ctx
        .metadata
        .insert("cache_background_refresh".to_string(), Value::Bool(true));
    tokio::spawn(async move {
        let t0 = std::time::Instant::now();
        let mut refresh_ctx = refresh_ctx;
        let outcome = gateway.complete(&mut refresh_ctx).await;
        match outcome {
            Ok(turn) => {
                let payload = (codec.encode)(&turn, &resp_model, &refresh_ctx.request_id);
                refresh_ctx.status = 200;
                if info.key_type != wiwi_auth::KeyType::Master {
                    let _ = record_spend(&state, &info, &mut refresh_ctx).await;
                }
                record_tpm_usage(&state, &info, &refresh_ctx).await;
                let bytes = serde_json::to_vec(&Value::Object(payload.clone())).unwrap_or_default();
                cache
                    .set(
                        &cache_key,
                        wiwi_cache::CacheEntry {
                            payload: bytes,
                            media_headers: HashMap::from([(
                                "content-type".to_string(),
                                "application/json".to_string(),
                            )]),
                            stored_at: wiwi_cache::now_epoch_s(),
                            request_id: refresh_ctx.request_id.clone(),
                            model: resp_model,
                            tags: cache_tags,
                        },
                    )
                    .await;
                cache.record_fill(t0.elapsed().as_secs_f64());
                state.logs.log_request(build_log_event(&refresh_ctx));
            }
            Err(e) => {
                // Keep serving the old entry next TTL; the failure is logged.
                tracing::warn!(
                    request_id = %refresh_ctx.request_id,
                    detail = %e,
                    "cache_background_refresh_failed"
                );
            }
        }
        state.cache_refreshing.lock().remove(&key_for_task);
    });
}

/// Port of `_persist_journal_owner` (AUDIT #320, `app.py:2070-2124`).
async fn persist_journal_owner(
    state: &AppState,
    journal: &Arc<wiwi_streaming::tape_store::StreamJournal>,
    journal_id: &str,
    kid: &str,
) -> bool {
    if kid.is_empty() || kid == "master" || state.journals.owner_intent_durable(journal_id) {
        return true;
    }
    match journal.persist_owner(kid).await {
        Ok(()) => {
            state.journals.note_owner_durable(journal_id);
            true
        }
        Err(e) => {
            state.logs.log_proxy(
                wiwi_logging::events::ProxyLevel::Error,
                format!(
                    "journal owner persist failed for {journal_id}; dropping the journal so no ownerless replay data is written, and streaming without reconnect-resume: {e}"
                ),
                journal_id.to_string(),
            );
            false
        }
    }
}

/// Port of `_abandon_journal` (`app.py:2126-2138`).
async fn abandon_journal(
    state: &AppState,
    journal: &Option<Arc<wiwi_streaming::tape_store::StreamJournal>>,
    journal_id: &str,
) {
    if let Some(j) = journal {
        let _ = j.aclose().await;
        state.journals.release(journal_id);
    }
}

/// Port of `_drop_journal` (`app.py:2140-2180`): close, unlink and forget intent.
async fn drop_journal(
    state: &AppState,
    journal: &Arc<wiwi_streaming::tape_store::StreamJournal>,
    journal_id: &str,
) {
    let _ = journal.aclose().await;
    state.journals.release(journal_id);
    let _ = tokio::fs::remove_file(&journal.path).await;
    state.journals.forget_owner(journal_id);
}

/// Port of the inner `_emit` of `_stream_response` (`app.py:3535-3558`).
/// Returns false when the client receiver is gone.
async fn stream_emit(
    chunk: &[u8],
    seq: &mut i64,
    chunks: &mut i64,
    event_ids: bool,
    journal: &Option<Arc<wiwi_streaming::tape_store::StreamJournal>>,
    tx: &tokio::sync::mpsc::Sender<Result<Vec<u8>, std::io::Error>>,
) -> bool {
    let frames = wiwi_streaming::sse::split_frames(chunk);
    if frames.is_empty() {
        return true;
    }
    *chunks += 1;
    let first_seq = *seq + 1;
    let tagged = if event_ids {
        let (tagged, last_id) = inject_id(chunk, first_seq);
        *seq = last_id;
        tagged
    } else {
        *seq += frames.len() as i64;
        chunk.to_vec()
    };
    if let Some(j) = journal {
        let _ = j.append(*seq, &tagged, false, Some(first_seq)).await;
    }
    tx.send(Ok(tagged)).await.is_ok()
}

#[allow(clippy::too_many_arguments)]
async fn start_stream(
    state: &SharedState,
    gateway: Arc<Gateway>,
    ctx: RequestContext,
    surface: Surface,
    model: String,
    info: AuthInfo,
    codec: Codec,
    body: Map<String, Value>,
    timings: StageTimings,
    unpriced_model: String,
    journal_id: String,
    req_span: Span,
    handed_off: Arc<AtomicBool>,
    middleware_rid: String,
) -> Result<Response, APIError> {
    let req_id = ctx.request_id.clone();
    let include_usage = ctx.ir_req.stream_options_include_usage;
    let rs = state.config.read().await.router_settings.clone();
    let stream_journal_enabled = rs.stream_journal_enabled;
    let event_ids = rs.stream_event_ids;
    let _ = codec;
    // Open the journal BEFORE dispatch (`app.py:3002`): a reconnect arriving
    // while this attempt waits for its first token finds it active and tails it.
    let mut journal = if stream_journal_enabled {
        Some(state.journals.open(&journal_id, Some(&info.key_id)).await)
    } else {
        None
    };
    let initial_metadata = ctx.metadata.clone();
    let store_prompts = state
        .config
        .read()
        .await
        .wiwi_settings
        .store_prompts_in_spend_logs;
    let mut out = gateway.stream(ctx);
    // Python `app.py:3024-3056` pulls ONE item: a pre-connect `WiwiError`
    // raises out of `anext` (Rust `drive_stream` puts it on `ctx.error` and
    // closes `rx` without emitting an item). A pump `StreamError` AFTER connect
    // IS a stream item and goes to `_stream_response` as in-band SSE 200.
    let first = out.rx.recv().await;
    let mut finished_ctx: Option<RequestContext> = None;
    if first.is_none() {
        if let Ok(mut pctx) = (&mut out.handle).await {
            if let Some(we) = pctx
                .error
                .as_deref()
                .and_then(|e| e.downcast_ref::<wiwi_providers::base::WiwiError>())
            {
                let status = we.status;
                let etype = we.etype.clone();
                let message = we.message.clone();
                let retry_after = we.retry_after;
                pctx.status = status;
                state.logs.log_request(build_log_event(&pctx));
                drop(out.rx);
                abandon_journal(state, &journal, &journal_id).await;
                settle_partial_or_release(state, &info, &mut pctx).await;
                let api_err = APIError::new(status, etype, message, surface);
                let mut resp = err_response_for_span(&api_err, &middleware_rid, &req_span);
                if let Some(r) = retry_after.filter(|r| *r != 0.0) {
                    if let Ok(v) = HeaderValue::from_str(&format!("{}", r.max(1.0) as u64)) {
                        resp.headers_mut().insert(header::RETRY_AFTER, v);
                    }
                }
                return Ok(resp);
            }
            finished_ctx = Some(pctx);
        }
    }
    // Merge pump-recorded translation warnings (mirrored before the pump's
    // first body line) with any advisory metadata already on the request ctx.
    let mut warning_metadata = out.live_metadata.lock().clone();
    for (k, v) in &initial_metadata {
        if k == "translation_warnings" || k == "tool_args_violations" {
            warning_metadata
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
    }
    // `_persist_journal_owner` gate before any data frame (`app.py:3074`).
    let mut journal_disabled = false;
    if let Some(j) = journal.take() {
        if persist_journal_owner(state, &j, &journal_id, &info.key_id).await {
            journal = Some(j);
        } else {
            drop_journal(state, &j, &journal_id).await;
            journal_disabled = true;
        }
    }
    let trace_id = Tracer::global().trace_id_of_span(&req_span);
    let encoder = Encoder::new(surface, &model, &req_id, include_usage);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(64);
    let state2 = state.clone();
    let body2 = body;
    let info2 = info.clone();
    let model2 = model.clone();
    tokio::spawn(async move {
        // `_stream_response` fallback journal open (`app.py:3382-3401`).
        let mut journal = journal;
        if journal.is_none() && !journal_disabled && stream_journal_enabled {
            let j = state2.journals.open(&journal_id, Some(&info2.key_id)).await;
            if persist_journal_owner(&state2, &j, &journal_id, &info2.key_id).await {
                journal = Some(j);
            } else {
                drop_journal(&state2, &j, &journal_id).await;
            }
        }
        let mut encoder = encoder;
        let mut seq: i64 = 0;
        let mut chunks: i64 = 0;
        let mut completed = false;
        let mut errored = false;
        let mut disconnected = false;
        let mut first_opt = first;
        let capture =
            surface == Surface::Responses && body2.get("store") != Some(&Value::Bool(false));
        let mut stream_deltas: Vec<dl::IRStreamDelta> = Vec::new();
        // `_capture_delta` accumulators for spend-log `response_body` and
        // `ctx.stop_reason` (`app.py:3317-3352`).
        let capture_logs = store_prompts || capture;
        let mut stream_text = String::new();
        let mut stream_thinking: Vec<String> = Vec::new();
        // BTreeMap iterates sorted by tool index (`sorted(stream_tools.items())`).
        let mut stream_tools: std::collections::BTreeMap<
            i64,
            (String, String, String, Option<String>),
        > = std::collections::BTreeMap::new();
        let mut stream_usage: Option<dl::UsageFinal> = None;
        let mut stream_error_message: Option<String> = None;
        let mut stream_stop_reason: Option<String> = None;
        loop {
            let item = match first_opt.take() {
                Some(i) => Some(i),
                None => out.rx.recv().await,
            };
            let Some(item) = item else { break };
            match item {
                StreamItem::Delta(d) => {
                    if capture {
                        stream_deltas.push(d.clone());
                    }
                    match &d {
                        dl::IRStreamDelta::StreamEnd => completed = true,
                        dl::IRStreamDelta::StreamError(e) => {
                            if !errored {
                                stream_error_message = Some(e.message.clone());
                            }
                            errored = true;
                        }
                        dl::IRStreamDelta::UsageFinal(u) => {
                            stream_usage = Some(u.clone());
                        }
                        _ => {}
                    }
                    if capture_logs {
                        match &d {
                            dl::IRStreamDelta::TextDelta(t) => stream_text.push_str(&t.text),
                            dl::IRStreamDelta::ThinkingDelta(t) => {
                                stream_thinking.push(t.text.clone());
                            }
                            dl::IRStreamDelta::ToolCallOpen(o) => {
                                stream_tools.insert(
                                    o.index,
                                    (
                                        o.id.clone(),
                                        o.name.clone(),
                                        String::new(),
                                        o.builtin.clone(),
                                    ),
                                );
                            }
                            dl::IRStreamDelta::ToolCallArgsDelta(a) => {
                                if let Some(entry) = stream_tools.get_mut(&a.index) {
                                    entry.2.push_str(&a.args_fragment);
                                }
                            }
                            _ => {}
                        }
                    }
                    if let dl::IRStreamDelta::Finish(f) = &d {
                        stream_stop_reason = Some(
                            f.stop_reason
                                .unwrap_or(ir::StopReason::Stop)
                                .as_str()
                                .to_string(),
                        );
                    }
                    if let Some(chunk) = encoder.feed(&d) {
                        if !chunk.is_empty()
                            && !stream_emit(&chunk, &mut seq, &mut chunks, event_ids, &journal, &tx)
                                .await
                        {
                            disconnected = true;
                            break;
                        }
                    }
                }
                StreamItem::Frame(frame) => {
                    if !stream_emit(&frame, &mut seq, &mut chunks, event_ids, &journal, &tx).await {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        // Drop the receiver so a pump still sending (client disconnected)
        // unblocks, then collect its context for logging/spend.
        drop(out.rx);
        // Terminal frames, in the dialect's required order — routed through
        // `stream_emit` like Python so they get ids and land in the journal.
        if !disconnected {
            if errored {
                if surface == Surface::Messages {
                    let tail = encoder.terminal();
                    if !tail.is_empty() {
                        let _ = stream_emit(&tail, &mut seq, &mut chunks, event_ids, &journal, &tx)
                            .await;
                    }
                    let _ = stream_emit(
                        b"event: message_stop\ndata: {\"type\": \"message_stop\"}\n\n",
                        &mut seq,
                        &mut chunks,
                        event_ids,
                        &journal,
                        &tx,
                    )
                    .await;
                }
            } else if surface == Surface::Chat || surface == Surface::Playground {
                let tail = encoder.terminal();
                if !tail.is_empty() {
                    let _ =
                        stream_emit(&tail, &mut seq, &mut chunks, event_ids, &journal, &tx).await;
                }
                let _ = stream_emit(
                    b"data: [DONE]\n\n",
                    &mut seq,
                    &mut chunks,
                    event_ids,
                    &journal,
                    &tx,
                )
                .await;
            } else if surface == Surface::Messages {
                let tail = encoder.terminal();
                if !tail.is_empty() {
                    let _ =
                        stream_emit(&tail, &mut seq, &mut chunks, event_ids, &journal, &tx).await;
                }
                let _ = stream_emit(
                    b"event: message_stop\ndata: {\"type\": \"message_stop\"}\n\n",
                    &mut seq,
                    &mut chunks,
                    event_ids,
                    &journal,
                    &tx,
                )
                .await;
            } else {
                let tail = encoder.terminal();
                if !tail.is_empty() {
                    let _ =
                        stream_emit(&tail, &mut seq, &mut chunks, event_ids, &journal, &tx).await;
                }
            }
        }
        // `_teardown_tail` (`app.py:3420`): journal finish + release runs before
        // spend/persist; `aclose()` semantics are `finish(seq)`'s own close.
        if let Some(j) = &journal {
            let _ = j.finish(seq).await;
            state2.journals.release(&journal_id);
        }
        let mut ctx = match finished_ctx {
            Some(c) => c,
            None => match out.handle.await {
                Ok(c) => c,
                Err(_) => {
                    Tracer::global().close(
                        &req_span,
                        None,
                        &[
                            ("wiwi.status", json!(if errored { 502 } else { 200 })),
                            ("wiwi.cost", Value::Null),
                            ("wiwi.streamed", json!(true)),
                            ("wiwi.errored", json!(true)),
                            ("wiwi.chunks", json!(chunks)),
                            ("wiwi.ttft_ms", Value::Null),
                        ],
                    );
                    return;
                }
            },
        };
        if let Some(sr) = stream_stop_reason {
            ctx.stop_reason = Some(sr);
        }
        if errored {
            ctx.status = 502;
            ctx.error = Some(Arc::new(wiwi_providers::base::WiwiError::new(
                502,
                "api_error",
                stream_error_message.unwrap_or_default(),
            )));
        }
        if store_prompts {
            let usage_body = stream_usage
                .as_ref()
                .or(ctx.stream_usage.as_ref())
                .map(|u| {
                    json!({
                        "prompt_tokens": u.prompt,
                        "completion_tokens": u.output,
                        "cached_tokens": u.cached,
                        "reasoning_tokens": u.reasoning,
                    })
                })
                .unwrap_or(Value::Null);
            let thinking: Vec<Value> = stream_thinking.iter().map(|t| json!({"text": t})).collect();
            let tool_calls: Vec<Value> = stream_tools
                .values()
                .map(|(id, name, args, builtin)| {
                    json!({
                        "id": id,
                        "name": name,
                        "arguments": args,
                        "builtin": builtin,
                    })
                })
                .collect();
            ctx.metadata.insert(
                "response_body".to_string(),
                json!({
                    "text": stream_text,
                    "thinking": thinking,
                    "tool_calls": tool_calls,
                    "stop_reason": ctx.stop_reason.as_deref().unwrap_or("stop"),
                    "usage": usage_body,
                    "streamed": true,
                }),
            );
        }
        // Teardown bookkeeping: log, settle usage/spend, persist the stored
        // Responses object when the turn completed cleanly.
        state2.logs.log_request(build_log_event(&ctx));
        record_tpm_usage(&state2, &info2, &ctx).await;
        if ctx.usage.is_some() {
            if info2.key_type != wiwi_auth::KeyType::Master {
                record_spend(&state2, &info2, &mut ctx).await;
            }
        } else {
            release_reservation(&state2, &info2, &mut ctx).await;
        }
        if surface == Surface::Responses
            && completed
            && !errored
            && body2.get("store") != Some(&Value::Bool(false))
        {
            if let Some(store) = state2.response_store().await {
                let payload =
                    wiwi_wire::openai_responses::ResponsesStreamEncoder::rebuild_stored_payload(
                        model2.clone(),
                        ctx.request_id.clone(),
                        &stream_deltas,
                    );
                let parent_ctx = context_of(&ctx.span).or_else(|| Some(req_span.context()));
                let pspan = Tracer::global().span(
                    "wiwi.persist",
                    None,
                    parent_ctx.as_ref(),
                    &[("wiwi.store_id", json!(format!("resp_{}", ctx.request_id)))],
                );
                if let Err(e) = store
                    .put(
                        &format!("resp_{}", ctx.request_id),
                        &info2.key_id,
                        ctx.group.as_deref().unwrap_or(""),
                        &stored_input_items(&body2),
                        &Value::Object(payload),
                    )
                    .await
                {
                    state2.logs.log_proxy(
                        wiwi_logging::events::ProxyLevel::Error,
                        format!("response store persist failed: {e}"),
                        ctx.request_id.clone(),
                    );
                }
                Tracer::global().close(&pspan, None, &[]);
            }
        }
        let ttft_ms = ctx
            .first_token_at
            .map(|ft| {
                json!((ft.saturating_duration_since(ctx.started).as_secs_f64() * 1000.0) as i64)
            })
            .unwrap_or(Value::Null);
        Tracer::global().close(
            &req_span,
            None,
            &[
                (
                    "wiwi.status",
                    json!(if ctx.status != 0 { ctx.status } else { 200 }),
                ),
                (
                    "wiwi.cost",
                    if ctx.cost != 0.0 {
                        json!(ctx.cost)
                    } else {
                        Value::Null
                    },
                ),
                ("wiwi.streamed", json!(true)),
                ("wiwi.errored", json!(errored)),
                ("wiwi.chunks", json!(chunks)),
                ("wiwi.ttft_ms", ttft_ms),
            ],
        );
    });
    handed_off.store(true, Ordering::Release);
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .header("x-wiwi-request-id", req_id)
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    if let Some(tid) = trace_id {
        if let Ok(v) = HeaderValue::from_str(&tid) {
            resp.headers_mut().insert("x-wiwi-trace-id", v);
        }
    }
    if !unpriced_model.is_empty() {
        if let Ok(v) = HeaderValue::from_str(&latin1_header_value(&unpriced_model)) {
            resp.headers_mut().insert("x-wiwi-unpriced-model", v);
        }
    }
    if let Some(t) = timings.header_value() {
        if let Ok(v) = HeaderValue::from_str(&t) {
            resp.headers_mut().insert("x-wiwi-timings", v);
        }
    }
    apply_warning_headers(resp.headers_mut(), &warning_metadata);
    Ok(resp)
}

enum Encoder {
    Chat(wiwi_wire::openai_chat::ChatStreamEncoder),
    Completions(wiwi_wire::openai_completions::CompletionStreamEncoder),
    Messages(wiwi_wire::anthropic_messages::AnthropicStreamEncoder),
    Responses(wiwi_wire::openai_responses::ResponsesStreamEncoder),
}

impl Encoder {
    fn new(surface: Surface, model: &str, req_id: &str, include_usage: bool) -> Self {
        match surface {
            Surface::Messages => Encoder::Messages(
                wiwi_wire::anthropic_messages::AnthropicStreamEncoder::new(model, req_id),
            ),
            Surface::Responses => Encoder::Responses(
                wiwi_wire::openai_responses::ResponsesStreamEncoder::new(model, req_id),
            ),
            Surface::Completions => {
                Encoder::Completions(wiwi_wire::openai_completions::CompletionStreamEncoder::new(
                    model,
                    req_id,
                    include_usage,
                ))
            }
            _ => Encoder::Chat(wiwi_wire::openai_chat::ChatStreamEncoder::new(
                model,
                req_id,
                include_usage,
            )),
        }
    }

    fn feed(&mut self, d: &dl::IRStreamDelta) -> Option<Vec<u8>> {
        match self {
            Encoder::Chat(e) => e.feed(d),
            Encoder::Completions(e) => e.feed(d),
            Encoder::Messages(e) => e.feed(d),
            Encoder::Responses(e) => Some(e.feed(d)),
        }
    }

    fn terminal(&mut self) -> Vec<u8> {
        match self {
            Encoder::Chat(e) => e.final_frame(None, None),
            Encoder::Completions(e) => e.final_frame(None, None),
            Encoder::Messages(e) => e.final_frame(),
            Encoder::Responses(e) => e.completed(),
        }
    }
}

/// Split a chunk into its complete SSE frames (blank-line delimited).
pub fn split_frames(chunk: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i + 1 < chunk.len() {
        if &chunk[i..i + 2] == b"\n\n" {
            out.push(&chunk[start..i + 2]);
            i += 2;
            start = i;
            continue;
        }
        i += 1;
    }
    if start < chunk.len() {
        out.push(&chunk[start..]);
    }
    out
}

/// Port of `_inject_id(chunk, first_id) -> (bytes, last_id)` (`app.py:1652`):
/// tag every non-empty frame with its own id starting at `first_id` and
/// return the last id assigned (unchanged when *chunk* holds no frame).
fn inject_id(chunk: &[u8], first_id: i64) -> (Vec<u8>, i64) {
    let frames = wiwi_streaming::sse::split_frames(chunk);
    if frames.is_empty() {
        return (chunk.to_vec(), first_id);
    }
    let mut out = Vec::with_capacity(chunk.len() + frames.len() * 12);
    let mut event_id = first_id;
    for (i, frame) in frames.iter().enumerate() {
        if i > 0 {
            event_id += 1;
        }
        out.extend_from_slice(format!("id: {event_id}\n").as_bytes());
        out.extend_from_slice(frame);
        out.extend_from_slice(b"\n\n");
    }
    (out, event_id)
}

fn forward_headers(headers: &HeaderMap) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for name in FORWARDABLE_HEADERS {
        if let Some(v) = headers.get(*name).and_then(|v| v.to_str().ok()) {
            if !v.is_empty() {
                out.insert((*name).to_string(), v.to_string());
            }
        }
    }
    out
}

/// Port of `_session_id`: a header is authoritative, the query parameter is
/// the header-less fallback. Truncated to 128 chars.
pub fn session_id(headers: &HeaderMap, query_session: Option<&str>) -> Option<String> {
    let raw = headers
        .get("x-wiwi-session-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| query_session.map(|s| s.to_string()))?;
    let raw = raw.trim();
    if raw.is_empty() {
        None
    } else {
        Some(raw.chars().take(128).collect())
    }
}

// -- app factory ------------------------------------------------------------
