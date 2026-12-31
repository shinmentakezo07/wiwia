//! Post-request settlement: TPM usage recording, spend recording, and budget
//! reservation release.

use super::*;

pub(super) async fn record_tpm_usage(state: &AppState, info: &AuthInfo, ctx: &RequestContext) {
    if let Some(u) = &ctx.usage {
        state
            .limiter
            .record_tokens(
                &info.key_id,
                u.prompt_tokens + u.completion_tokens,
                &ctx.request_id,
            )
            .await;
    }
}

/// Port of `_release_tpm_reservation`.
pub(super) async fn release_reservation(
    state: &AppState,
    info: &AuthInfo,
    ctx: &mut RequestContext,
) {
    // Never refund a turn that already has usage: its cost is settled via
    // `record_spend` (`_settle_partial_or_release`).
    if ctx.usage.is_some() {
        return;
    }
    if ctx.budget_reserved > 0.0 {
        if let Some(auth) = state.auth.read().await.clone() {
            let reserved = ctx.budget_reserved;
            match auth
                .release_budget_reservation(&info.key_id, reserved)
                .await
            {
                Ok(_) => ctx.budget_reserved = 0.0,
                Err(e) => {
                    // Stranded reservation still shrinks headroom in the DB:
                    // count it and leave `budget_reserved` set for a retry.
                    state.spend_charge_failures.fetch_add(1, Ordering::Relaxed);
                    tracing::error!(
                        key_id = %info.key_id,
                        reserved,
                        error = %e,
                        "spend_reservation_release_failed"
                    );
                }
            }
        }
    }
    state.limiter.release(&info.key_id, &ctx.request_id).await;
}

/// Port of `_settle_partial_or_release` (`app.py:2041-2067`).
pub(super) async fn settle_partial_or_release(
    state: &AppState,
    info: &AuthInfo,
    ctx: &mut RequestContext,
) {
    if ctx
        .metadata
        .get("_spend_settled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return;
    }
    if ctx.usage.is_some() {
        record_tpm_usage(state, info, ctx).await;
        if info.key_type != wiwi_auth::KeyType::Master {
            let _ = record_spend(state, info, ctx).await;
        } else if ctx.budget_reserved > 0.0 {
            if let Some(auth) = state.auth.read().await.clone() {
                if auth
                    .release_budget_reservation(&info.key_id, ctx.budget_reserved)
                    .await
                    .is_ok()
                {
                    ctx.budget_reserved = 0.0;
                }
            }
        }
        ctx.metadata
            .insert("_spend_settled".to_string(), Value::Bool(true));
        return;
    }
    release_reservation(state, info, ctx).await;
}

/// Port of `_warning_header_value` (`app.py:685-709`): join non-empty strings
/// with `"; "`, cap at 900 chars (`...` suffix), coerce to latin-1 and strip
/// controls/edge whitespace.
fn warning_header_value(raw: Option<&Value>) -> Option<String> {
    const MAX_WARNING_HEADER: usize = 900;
    let arr = raw?.as_array()?;
    let msgs: Vec<&str> = arr
        .iter()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    if msgs.is_empty() {
        return None;
    }
    let joined = msgs.join("; ");
    let value = if joined.chars().count() > MAX_WARNING_HEADER {
        let head: String = joined.chars().take(MAX_WARNING_HEADER - 3).collect();
        format!("{head}...")
    } else {
        joined
    };
    let clean = latin1_header_value(&value);
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

/// Port of `_with_warnings` (`app.py:712-745`): caller-visible translation and
/// tool-args advisory headers, omitted when empty or unencodable.
pub(super) fn apply_warning_headers(headers: &mut HeaderMap, metadata: &Map<String, Value>) {
    for (key, header_name) in [
        ("translation_warnings", "x-wiwi-translation-warnings"),
        ("tool_args_violations", "x-wiwi-tool-args-warnings"),
    ] {
        if let Some(value) = warning_header_value(metadata.get(key)) {
            // Wire encoding is latin-1 (one byte per code point <= 0xff).
            let bytes: Vec<u8> = value.chars().map(|c| c as u8).collect();
            if let Ok(hv) = HeaderValue::from_bytes(&bytes) {
                headers.insert(header_name, hv);
            }
        }
    }
}

/// Port of `record_spend` (conditional charge + unconditional true-up).
pub(super) async fn record_spend(
    state: &AppState,
    info: &AuthInfo,
    ctx: &mut RequestContext,
) -> bool {
    let cost = ctx.cost;
    // Batched path: the buffer aggregates the charge and the reservation
    // release into one flush-time UPDATE and flushes synchronously near cap.
    if let Some(spend) = state.spend.read().await.clone() {
        let mut info_mut = info.clone();
        let recorded = spend.charge(&mut info_mut, cost, ctx.budget_reserved);
        ctx.budget_reserved = 0.0;
        spend.maybe_flush_near_cap(&info_mut, cost).await;
        return recorded;
    }
    let Some(auth) = state.auth.read().await.clone() else {
        return true;
    };
    if ctx.budget_reserved > 0.0 {
        let reserved = ctx.budget_reserved;
        match auth
            .release_budget_reservation(&info.key_id, reserved)
            .await
        {
            Ok(_) => ctx.budget_reserved = 0.0,
            Err(e) => {
                // A stranded reservation permanently shrinks headroom; count
                // it and keep ctx.budget_reserved so a later release retries.
                state
                    .spend_charge_failures
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::error!(
                    key_id = %info.key_id, reserved, error = %e,
                    "spend_reservation_release_failed"
                );
            }
        }
    }
    match auth.update_spend(&info.key_id, cost).await {
        Ok(recorded) => {
            if !recorded {
                // Over-cap crossing: record unconditionally via true-up so the
                // NEXT request fails admission. If true-up fails, count it.
                if let Err(e) = auth.apply_spend_trueup(&info.key_id, cost).await {
                    state
                        .spend_charge_failures
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tracing::error!(
                        key_id = %info.key_id, cost, error = %e,
                        "spend_charge_unrecorded"
                    );
                }
            }
            recorded
        }
        Err(e) => {
            // Transient write failure: loud log + counter, then unconditional
            // retry. Only a failed true-up too returns false.
            state
                .spend_charge_failures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::error!(
                key_id = %info.key_id, cost, error = %e,
                "spend_charge_failed"
            );
            match auth.apply_spend_trueup(&info.key_id, cost).await {
                Ok(_) => true,
                Err(e2) => {
                    tracing::error!(
                        key_id = %info.key_id, cost, error = %e2,
                        "spend_charge_unrecorded"
                    );
                    false
                }
            }
        }
    }
}

#[cfg(test)]
mod app_gap_tests {
    use super::*;

    #[test]
    fn warning_header_join_filter_latin1_and_truncation() {
        assert!(warning_header_value(None).is_none());
        assert!(warning_header_value(Some(&json!([]))).is_none());
        assert!(warning_header_value(Some(&json!("not a list"))).is_none());
        assert!(warning_header_value(Some(&json!(["", 7, Value::Null]))).is_none());

        // Non-strings/empties skipped, "; " join, C0 -> space, non-latin1 -> '?',
        // outer whitespace trimmed, latin-1 wire bytes (é is single byte 0xe9).
        let meta = json!({
            "translation_warnings": ["\nfirst\r", "", 42, "café → 日本"],
            "tool_args_violations": ["lookup.n expected integer"],
        });
        let mut hm = HeaderMap::new();
        apply_warning_headers(&mut hm, meta.as_object().unwrap());
        let hv = hm
            .get("x-wiwi-translation-warnings")
            .expect("header present");
        assert_eq!(hv.as_bytes(), b"first ; caf\xe9 ? ??");
        assert_eq!(
            hm.get("x-wiwi-tool-args-warnings").map(|v| v.as_bytes()),
            Some(&b"lookup.n expected integer"[..])
        );

        // >900 char values truncate to 897 chars + literal "..." (never U+2026).
        let long = "é".repeat(950);
        let v = warning_header_value(Some(&json!([long]))).unwrap();
        assert_eq!(v.chars().count(), 900);
        assert!(v.ends_with("..."));
    }

    #[test]
    fn session_id_header_authority_query_fallback_and_bounds() {
        let mut h = HeaderMap::new();
        assert_eq!(session_id(&h, Some(" qsess ")), Some("qsess".to_string()));
        assert_eq!(session_id(&h, Some("")), None);
        h.insert("x-wiwi-session-id", HeaderValue::from_static(""));
        assert_eq!(
            session_id(&h, Some("qsess")),
            Some("qsess".to_string()),
            "empty header is falsy in Python and falls back to query"
        );
        h.insert("x-wiwi-session-id", HeaderValue::from_static("   "));
        assert_eq!(
            session_id(&h, Some("qsess")),
            None,
            "non-empty whitespace header is truthy in Python, strips to None"
        );
        h.insert("x-wiwi-session-id", HeaderValue::from_static("hdr"));
        assert_eq!(session_id(&h, Some("qsess")), Some("hdr".to_string()));

        let long_q = "x".repeat(200);
        assert_eq!(
            session_id(&HeaderMap::new(), Some(&long_q)).unwrap().len(),
            128
        );
    }

    #[tokio::test]
    async fn release_reservation_never_refunds_request_with_usage() {
        let dir = std::env::temp_dir().join(format!(
            "wiwi-app-gap-rel-{}-{}.db",
            std::process::id(),
            wiwi_recovery::wall_clock().to_string().replace('.', "")
        ));
        let raw = format!(
            "general_settings:\n  master_key: 'sk-master-gap-test'\n  database_url: '{}'\n",
            dir.to_string_lossy()
        );
        let config = wiwi_config::load_config_from_string(&raw).expect("config");
        let state = AppState::new(config).expect("state");
        state.init_db().await.expect("init_db");

        let req = ir::Request::new("gpt-4o");
        let mut ctx = RequestContext::new(Surface::Chat, req);
        ctx.budget_reserved = 4.25;
        ctx.usage = Some(ir::Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            ..Default::default()
        });
        // Master AuthInfo is not needed once the guard returns; fetch a real
        // master identity via authenticate to be faithful.
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer sk-master-gap-test"),
        );
        let info = authenticate(&state, &headers, "gpt-4o", Surface::Chat, None)
            .await
            .expect("master auth");
        release_reservation(&state, &info, &mut ctx).await;
        assert_eq!(
            ctx.budget_reserved, 4.25,
            "budget reservation must not be refunded when usage exists"
        );
    }
}
