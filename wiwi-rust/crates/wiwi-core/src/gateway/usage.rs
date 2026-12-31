//! RequestContext merge/estimation helpers and log-event construction.

use super::*;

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
pub(crate) fn delta_has_content(d: &dl::IRStreamDelta) -> bool {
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
