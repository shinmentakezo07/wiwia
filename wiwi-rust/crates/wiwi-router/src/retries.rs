//! Port of `execute_with_retries` and its companions from
//! `wiwi/router/router.py`.
//!
//! Walks: primary group deployments (retries per settings), then fallback
//! groups. Cycle failover: after a key/provider has served N consecutive
//! successful requests the next pick excludes it. In `any_error` mode any
//! non-200 applies a short cooldown so the next pick rotates to a different
//! key; keys retire permanently only after `key_max_consecutive_fails`
//! consecutive failures (auth errors count double).

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use wiwi_context::RequestContext;
use wiwi_providers::base::{status_for_key_pool, ProviderKeyRef, WiwiError};

use crate::clock::{monotonic, sleep_seconds};
use crate::deployment::Deployment;
use crate::key::{FailoverMode, PickedKey};
use crate::router::{failover_mode_of, Router};

/// Historical retry sleep between failover attempts, extracted verbatim:
/// `min(5, max(retry_after, 0.5*2**attempt)) + uniform(0, 0.25)`.
pub fn retry_backoff(attempt: i64, retry_after: Option<f64>) -> f64 {
    let exp = 0.5 * 2f64.powi(attempt.max(0) as i32);
    let ra = retry_after.filter(|r| *r > 0.0).unwrap_or(0.0);
    let mut d = 5.0f64.min(ra.max(exp));
    d += rand::random::<f64>() * 0.25;
    d
}

/// Outcome of one upstream attempt: `call_one(dep, key) -> result`.
pub type BoxCallFut<'a, T> = Pin<Box<dyn Future<Output = Result<T, WiwiError>> + Send + 'a>>;

/// The `call_one` seam. Implemented for any closure with the right shape so
/// the gateway can pass an inline async block.
pub trait CallOne<T>: Send + Sync {
    fn call<'a>(
        &'a self,
        dep: Arc<Deployment>,
        key: ProviderKeyRef,
        ctx: &'a mut RequestContext,
    ) -> BoxCallFut<'a, T>;
}

impl<T, F> CallOne<T> for F
where
    F: for<'a> Fn(Arc<Deployment>, ProviderKeyRef, &'a mut RequestContext) -> BoxCallFut<'a, T>
        + Send
        + Sync,
{
    fn call<'a>(
        &'a self,
        dep: Arc<Deployment>,
        key: ProviderKeyRef,
        ctx: &'a mut RequestContext,
    ) -> BoxCallFut<'a, T> {
        self(dep, key, ctx)
    }
}

/// Port of `deployment_scoped_failure` — `408`/`5xx`/`529` are deployment
/// faults. So is a `429` that states no `Retry-After` (AUDIT #469).
pub fn deployment_scoped_failure(status: Option<u16>, retry_after: Option<f64>) -> bool {
    let Some(status) = status else {
        return false;
    };
    if matches!(status, 408 | 500 | 502 | 503 | 504 | 529) {
        return true;
    }
    status == 429 && !retry_after.map(|r| r > 0.0).unwrap_or(false)
}

/// Port of `entitlement_refusal` — the upstream refused on
/// account/allowance/policy grounds, so the same deployment answers the same
/// way and the retry budget must not be spent re-asking it (AUDIT #600). A
/// `401 authentication_error` is deliberately NOT one of these.
pub fn entitlement_refusal(e: &WiwiError) -> bool {
    e.etype == "permission_error"
}

/// Port of `_refund_deployment_slot`.
fn refund_deployment_slot(dep: &Deployment, ctx: &RequestContext) {
    dep.release_slot(&ctx.request_id);
}

/// Port of `_pickable_within` — true when a deployment in *deps* can be
/// picked after *delay* seconds.
///
/// Nothing is dispatched during a backoff, so availability only improves
/// while it lasts (cooldowns and rpm/tpm windows expire; nothing new is
/// marked): asking about its end answers for the whole window (AUDIT #628).
/// Consults `Deployment.admissible_at` so rpm/tpm cap saturation counts too.
fn pickable_within(deps: &[Arc<Deployment>], delay: f64, est_tokens: i64) -> bool {
    let at = monotonic() + delay;
    deps.iter().any(|d| d.admissible_at(at, est_tokens))
}

/// Port of `execute_with_retries`.
pub async fn execute_with_retries<T, C: CallOne<T>>(
    router: &Router,
    ctx: &mut RequestContext,
    call_one: &C,
) -> Result<T, WiwiError> {
    let cycle_n = router.settings.cycle_every_n.max(0);
    let failover_mode: FailoverMode = failover_mode_of(&router.settings);
    let key_max_fails = router.settings.key_max_consecutive_fails;
    let num_retries = router.settings.num_retries;

    let mut first_error: Option<WiwiError> = None;
    let mut queue: Vec<String> = Vec::new();
    if let Some(group) = ctx.group.clone().filter(|g| !g.is_empty()) {
        queue.push(group);
    }
    let mut seen: HashSet<String> = queue.iter().cloned().collect();
    let req_id = ctx.request_id.clone();

    while !queue.is_empty() {
        let group_name = queue.remove(0);
        let (_, deps) = router.resolve_group(&group_name);
        if deps.is_empty() {
            continue;
        }
        let mut last_err: Option<WiwiError> = None;
        let mut group_first_err: Option<WiwiError> = None;
        let mut tried_dep_ids: HashSet<u64> = HashSet::new();
        // (provider name, key label)
        let mut tried_key_labels: HashSet<(String, String)> = HashSet::new();

        // `num_retries` buys attempts beyond the first, but a retry of the SAME
        // deployment on a DIFFERENT key is not an extra try — it is the
        // failover the setting is advertised to provide (AUDIT #597).
        let attempts = (num_retries + 1).max(2);
        let mut attempt: i64 = 0;
        while attempt < attempts {
            // cycle: if the chosen provider has served N consecutive requests
            // already, prefer a different one this round.
            let mut prefer_exclude: HashSet<u64> = tried_dep_ids.clone();
            if cycle_n > 0 {
                // Iterate PROVIDER NAMES, not deployments, and pop the credit
                // once per provider (AUDIT #305/#361).
                let names: HashSet<String> = deps.iter().map(|d| d.provider.name.clone()).collect();
                let mut consec = router.provider_consec();
                for pname in names {
                    if *consec.get(&pname).unwrap_or(&0) >= cycle_n {
                        for d in deps.iter().filter(|d| d.provider.name == pname) {
                            prefer_exclude.insert(d.id);
                        }
                        consec.remove(&pname);
                    }
                }
                drop(consec);
            }
            let picked = router
                .pick_deployment(&deps, ctx, &prefer_exclude)
                .or_else(|| router.pick_deployment(&deps, ctx, &tried_dep_ids));
            let Some(dep) = picked else {
                // Distinguish "nothing healthy" (503) from "everything healthy
                // but at its cap" (429 with a horizon) — and from a lane
                // refusal (503 written by pick_deployment) (AUDIT #101).
                let now = monotonic();
                let shed = ctx.metadata.remove("shed_reason").is_some();
                let capped: Vec<&Arc<Deployment>> = deps
                    .iter()
                    .filter(|d| d.available() && d.rate_limited(Some(now), ctx.est_tokens))
                    .collect();
                if shed {
                    // Concurrency saturation is a 503, not a 429 (the cap is a
                    // horizon-free "this server is full right now").
                    let retry_after = router.settings.inflight_retry_after_s;
                    last_err = Some(WiwiError {
                        retry_after: Some(retry_after),
                        ..WiwiError::new(
                            503,
                            "server_overloaded",
                            format!(
                                "all deployments for '{group_name}' are at their \
                                     concurrency limit"
                            ),
                        )
                    });
                    router.log_proxy_event(
                        "warn",
                        &format!(
                            "deployment concurrency limit reached for '{group_name}': \
                             retry in {retry_after}s"
                        ),
                        &req_id,
                    );
                } else if !capped.is_empty() {
                    let retry_after = capped
                        .iter()
                        .map(|d| d.retry_after_s(Some(now)))
                        .min()
                        .unwrap_or(1);
                    last_err = Some(WiwiError {
                        retry_after: Some(retry_after as f64),
                        ..WiwiError::new(
                            429,
                            "rate_limit_error",
                            format!("all deployments for '{group_name}' are at their rpm/tpm cap"),
                        )
                    });
                    router.log_proxy_event(
                        "warn",
                        &format!(
                            "deployment cap reached for '{group_name}': retry in {retry_after}s"
                        ),
                        &req_id,
                    );
                } else {
                    last_err = Some(WiwiError::retryable(
                        503,
                        "service_unavailable",
                        format!("no healthy deployment for '{group_name}'"),
                    ));
                }
                break;
            };

            let mut key_exclude: HashSet<String> = tried_key_labels
                .iter()
                .filter(|(pn, _)| *pn == dep.provider.name)
                .map(|(_, lbl)| lbl.clone())
                .collect();
            if cycle_n > 0 {
                // Key-level cadence: after a key has served cycle_n consecutive
                // successes, skip it for this pick. The counter is *consumed*
                // here rather than left climbing (AUDIT #226).
                let mut consec = router.key_consec();
                let matching: Vec<(String, String)> = consec
                    .iter()
                    .filter(|((pn, _), n)| *pn == dep.provider.name && **n >= cycle_n)
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in matching {
                    key_exclude.insert(k.1.clone());
                    consec.remove(&k);
                }
                drop(consec);
            }
            let (picked_key, retry_in) =
                dep.provider.pick_key(&key_exclude, router.probation_weight);
            let Some(key): Option<PickedKey> = picked_key else {
                // The slot was reserved at pick time but no upstream call will
                // happen: refund it, or a key outage would hold the deployment's
                // window for the full 60s.
                refund_deployment_slot(&dep, ctx);
                tried_dep_ids.insert(dep.id);
                tried_key_labels.insert((dep.provider.name.clone(), "*".to_string()));
                last_err = Some(WiwiError {
                    retry_after: Some(retry_in.max(1.0)),
                    ..WiwiError::new(
                        429,
                        "rate_limit_error",
                        format!("all keys cooling for provider '{}'", dep.provider.name),
                    )
                });
                let fresh = deps
                    .iter()
                    .any(|d| d.available() && !tried_dep_ids.contains(&d.id));
                if !fresh {
                    // All keys cooling and no fresh deployments: wait for a key
                    // to recover, then clear exclusions so the deployment can be
                    // retried instead of breaking with a 503.
                    if attempt < num_retries {
                        sleep_seconds(retry_in.clamp(1.0, 5.0)).await;
                        tried_dep_ids.clear();
                        tried_key_labels.clear();
                    }
                    attempt += 1;
                    continue;
                }
                attempt += 1;
                continue; // siblings may have live keys
            };
            if attempt > num_retries
                && tried_key_labels.contains(&(dep.provider.name.clone(), key.label.clone()))
            {
                // The clamp's extra attempt (`num_retries: 0`) is a
                // credential failover, not a retry (AUDIT #597): it must land
                // on a key that has not already failed this request. With no
                // sibling key the relaxed pick hands the same one back, and
                // dispatching again would contact it twice. The sole key's
                // own cooling used to hide that; the rule is stated here
                // instead (AUDIT #627).
                refund_deployment_slot(&dep, ctx);
                break;
            }
            tried_key_labels.insert((dep.provider.name.clone(), key.label.clone()));

            match call_one
                .call(
                    dep.clone(),
                    ProviderKeyRef::new(key.label.clone(), key.secret.clone()),
                    ctx,
                )
                .await
            {
                Ok(result) => {
                    // Success: account the key — except for streaming, where
                    // `call_one` returns at *connect* time. Crediting here would
                    // let a key that connects and then dies mid-stream keep
                    // getting picked first (AUDIT #6).
                    if !ctx.defer_key_credit {
                        dep.provider.on_result_locked(
                            Some(&key.label),
                            Some(200),
                            None,
                            failover_mode,
                            key_max_fails,
                        );
                        // A clean completion decays the deployment's failure
                        // streak (AUDIT #93).
                        dep.record_success();
                        if dep.probation() {
                            dep.set_probation(false);
                            router.log_proxy_event(
                                "info",
                                &format!(
                                    "deployment '{}/{}' graduated from probation",
                                    dep.group, dep.model_id
                                ),
                                &req_id,
                            );
                            tracing::info!(
                                kind = "deployment",
                                provider = %dep.provider.name,
                                group = %dep.group,
                                "healer_probation_graduated"
                            );
                        }
                    }
                    if cycle_n > 0 {
                        *router
                            .provider_consec()
                            .entry(dep.provider.name.clone())
                            .or_insert(0) += 1;
                        *router
                            .key_consec()
                            .entry((dep.provider.name.clone(), key.label.clone()))
                            .or_insert(0) += 1;
                    }
                    // Only a SUCCESSFUL attempt pins the prompt prefix.
                    router.pin_prefix_after_success(ctx, &dep);
                    return Ok(result);
                }
                Err(e) => {
                    refund_deployment_slot(&dep, ctx);
                    // Record the credential that failed before the stream
                    // connected too: a later mid-stream resume must not go
                    // back to it (AUDIT #627). `note_stream_failure` owns
                    // this set for failures after content; the shared set
                    // rides on the originating context, so a resume sees
                    // both halves of the stream's history.
                    ctx.record_stream_failure(&dep.provider.name, &key.label);
                    let status = status_for_key_pool(&e);
                    // A 429 carrying an explicit Retry-After is a statement
                    // about the credential's quota; the deployment is not spent
                    // (AUDIT #597).
                    if !(status == Some(429) && e.retry_after.map(|r| r > 0.0).unwrap_or(false)) {
                        tried_dep_ids.insert(dep.id);
                    }
                    if group_first_err.is_none() {
                        group_first_err = Some(e.clone());
                    }
                    last_err = Some(e.clone());
                    // any error: clear this key/provider's cycle credit
                    router
                        .key_consec()
                        .remove(&(dep.provider.name.clone(), key.label.clone()));
                    router.provider_consec().remove(&dep.provider.name);
                    // `status` is the *key-pool* signal, not the HTTP status: an
                    // entitlement refusal returns None so the key is left alone.
                    if let Some(status) = status {
                        dep.provider.on_result_locked(
                            Some(&key.label),
                            Some(status),
                            e.retry_after,
                            failover_mode,
                            key_max_fails,
                        );
                    }
                    // The vendor's own label leads the line.
                    let cause = match e.upstream_type.as_ref().filter(|t| !t.is_empty()) {
                        Some(t) => format!("{t}: "),
                        None => String::new(),
                    };
                    if e.etype == "permission_error" && matches!(e.status, 401..=403) {
                        let reset = match e.retry_after.filter(|r| *r > 0.0) {
                            Some(ra) => format!("; resets in {}s", ra as i64),
                            None => String::new(),
                        };
                        router.log_proxy_event(
                            "warn",
                            &format!(
                                "{} refused {}/{} [{}] — {}account entitlement ({}): {}{}",
                                dep.provider.name,
                                dep.group,
                                dep.model_id,
                                key.label,
                                cause,
                                e.status,
                                e.message,
                                reset
                            ),
                            &req_id,
                        );
                    } else if let Some(status) = status {
                        router.log_proxy_event(
                            "warn",
                            &format!(
                                "upstream {} on {}/{} [{}/{}]: {}{}",
                                status,
                                dep.group,
                                dep.model_id,
                                dep.provider.name,
                                key.label,
                                cause,
                                e.message
                            ),
                            &req_id,
                        );
                    }
                    if deployment_scoped_failure(status, e.retry_after) {
                        dep.record_fail(
                            router.settings.allowed_fails,
                            router.settings.cooldown_time,
                        );
                    }
                    if !e.retryable {
                        // Non-retryable, but context-window errors should still
                        // try context_window_fallbacks before giving up.
                        if e.etype == "context_window_exceeded" {
                            for fb in
                                router.fallback_targets(&group_name, "context_window_fallbacks")
                            {
                                if !seen.contains(&fb) {
                                    seen.insert(fb.clone());
                                    queue.push(fb);
                                }
                            }
                            break; // let the while-loop process the fallback queue
                        }
                        return Err(e);
                    }
                    let fresh = deps
                        .iter()
                        .any(|d| d.available() && !tried_dep_ids.contains(&d.id));
                    if !fresh {
                        if entitlement_refusal(&e) {
                            // The upstream refused on account/allowance grounds,
                            // so the same deployment answers the same way. Leave
                            // the group for the fallback queue (AUDIT #600).
                            router.log_proxy_event(
                                "info",
                                &format!(
                                    "'{group_name}' has no other deployment to try after an \
                                     entitlement refusal — not retrying"
                                ),
                                &req_id,
                            );
                            break;
                        }
                        if attempt < num_retries {
                            let delay = retry_backoff(attempt, e.retry_after);
                            // The sleep is worth taking only when something
                            // can be picked when it ends. With every key
                            // cooling past the backoff it merely delayed the
                            // error the request already had — by the 5 s cap
                            // for a refusal carrying a long Retry-After
                            // (AUDIT #628).
                            if pickable_within(&deps, delay, ctx.est_tokens) {
                                sleep_seconds(delay).await;
                            }
                        }
                    }
                }
            }
            attempt += 1;
        }

        if first_error.is_none() {
            first_error = group_first_err.or(last_err.clone());
        }
        // enqueue fallbacks for this group
        for fb in router.fallback_targets(&group_name, "fallbacks") {
            if !seen.contains(&fb) {
                seen.insert(fb.clone());
                queue.push(fb.clone());
                router.log_proxy_event(
                    "info",
                    &format!("failing over '{group_name}' to fallback group '{fb}'"),
                    &req_id,
                );
            }
        }
        // Context-window fallbacks (e.g. a model with a larger context window).
        if last_err
            .as_ref()
            .map(|e| e.etype == "context_window_exceeded")
            .unwrap_or(false)
        {
            for fb in router.fallback_targets(&group_name, "context_window_fallbacks") {
                if !seen.contains(&fb) {
                    seen.insert(fb.clone());
                    queue.push(fb.clone());
                    router.log_proxy_event(
                        "info",
                        &format!("context-window fallback for '{group_name}' -> '{fb}'"),
                        &req_id,
                    );
                }
            }
        }
    }

    Err(first_error.unwrap_or_else(|| {
        WiwiError::new(
            503,
            "service_unavailable",
            "no deployment could serve request",
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use wiwi_config::models::{
        CacheSettings, GeneralSettings, HealerSettings, ModelEntry, ProviderDef, ProviderType,
        RealtimeSettings, RouterSettings, TelemetrySettings, WiwiConfig, WiwiSettings,
    };
    use wiwi_context::Surface;

    use crate::key::{ProviderAccount, ProviderKey};

    fn account(keys: Vec<ProviderKey>) -> Arc<ProviderAccount> {
        Arc::new(ProviderAccount::new(
            "p",
            "openai",
            "https://x/v1",
            120.0,
            Default::default(),
            true,
            true,
            keys,
            None,
        ))
    }

    fn deployment(keys: Vec<ProviderKey>) -> Arc<Deployment> {
        Arc::new(Deployment::new(
            "g",
            account(keys),
            "m",
            1,
            None,
            None,
            None,
            None,
            Default::default(),
            Default::default(),
            false,
            None,
            true,
            None,
        ))
    }

    fn router_for(keys: &[&str], num_retries: i64) -> Router {
        let settings = RouterSettings {
            num_retries,
            ..Default::default()
        };
        let cfg = WiwiConfig {
            providers: vec![ProviderDef {
                name: "p".into(),
                provider: ProviderType::Openai,
                base_url: Some("https://x/v1".into()),
                timeout_s: Some(5.0),
                extra_headers: Default::default(),
                round_robin: true,
                enabled: true,
                keys: keys
                    .iter()
                    .map(|label| wiwi_config::models::KeyDef {
                        label: (*label).to_string(),
                        key: format!("sk-{label}"),
                        weight: 1,
                        enabled: true,
                    })
                    .collect(),
                alias_id: None,
            }],
            model_list: vec![ModelEntry {
                model_name: "g".into(),
                wiwi_params: serde_json::from_value(serde_json::json!({
                    "provider": "p",
                    "model": "m",
                }))
                .unwrap(),
            }],
            router_settings: settings,
            general_settings: GeneralSettings::default(),
            wiwi_settings: WiwiSettings::default(),
            cache_settings: CacheSettings::default(),
            healer: HealerSettings::default(),
            telemetry: TelemetrySettings::default(),
            realtime: RealtimeSettings::default(),
        };
        Router::new(&cfg).unwrap()
    }

    struct CountingCall(Arc<AtomicUsize>);

    impl CallOne<()> for CountingCall {
        fn call<'a>(
            &'a self,
            _dep: Arc<Deployment>,
            _key: ProviderKeyRef,
            _ctx: &'a mut RequestContext,
        ) -> BoxCallFut<'a, ()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(WiwiError::retryable(503, "api_error", "boom")) })
        }
    }

    #[test]
    fn pickable_within_looks_past_the_backoff() {
        let dep = deployment(vec![ProviderKey::new("k", "sk", 1, true)]);
        assert!(pickable_within(std::slice::from_ref(&dep), 0.0, 0));
        dep.provider.update_key("k", |k| k.mark_cooling(30.0));
        assert!(!pickable_within(std::slice::from_ref(&dep), 1.0, 0));
        assert!(pickable_within(std::slice::from_ref(&dep), 31.0, 0));
    }

    #[test]
    fn pickable_within_consults_rpm_and_tpm_admissibility() {
        // Deployment itself stays `available_at` throughout, but its rpm
        // window is saturated: a short backoff will NOT make it pickable,
        // whereas waiting out the 60s window will (AUDIT #628 + rpm/tpm).
        let rpm_dep = Arc::new(Deployment::new(
            "g",
            account(vec![ProviderKey::new("k", "sk", 1, true)]),
            "m",
            1,
            Some(1),
            None,
            None,
            None,
            Default::default(),
            Default::default(),
            false,
            None,
            true,
            None,
        ));
        rpm_dep.reserve_slot("r1", 0);
        assert!(rpm_dep.available_at(monotonic() + 0.5));
        assert!(!pickable_within(std::slice::from_ref(&rpm_dep), 0.5, 0));
        assert!(pickable_within(std::slice::from_ref(&rpm_dep), 61.0, 0));

        // TPM cap: est_tokens decides whether admission fits at backoff end.
        let tpm_dep = Arc::new(Deployment::new(
            "g",
            account(vec![ProviderKey::new("k", "sk", 1, true)]),
            "m",
            1,
            None,
            Some(100),
            None,
            None,
            Default::default(),
            Default::default(),
            false,
            None,
            true,
            None,
        ));
        tpm_dep.reserve_slot("t1", 60);
        assert!(pickable_within(std::slice::from_ref(&tpm_dep), 0.5, 40));
        assert!(!pickable_within(std::slice::from_ref(&tpm_dep), 0.5, 41));
    }

    #[tokio::test]
    async fn the_clamped_extra_attempt_never_recontacts_the_same_key() {
        // `num_retries: 0` still gets the AUDIT #597 credential-failover
        // attempt (`(0 + 1).max(2)`). On a one-key pool the relaxed pick
        // hands back the key that just failed, and the clamp must refuse to
        // dispatch it twice (AUDIT #627).
        let router = router_for(&["k"], 0);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut ctx = RequestContext::new(Surface::Chat, wiwi_ir::Request::new("g"));
        ctx.group = Some("g".into());
        let err = execute_with_retries(&router, &mut ctx, &CountingCall(calls.clone()))
            .await
            .unwrap_err();
        assert_eq!(err.status, 503);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // The failure was recorded for the stream, so a later resume cannot
        // return to the same credential (AUDIT #627).
        assert!(ctx.stream_failed_labels_for("p").contains("k"));
    }

    #[test]
    fn backoff_matches_the_python_inline_math() {
        // attempt 0, no retry_after: max(0.5, 0.0) -> 0.5 (+ jitter < 0.25)
        let d = retry_backoff(0, None);
        assert!((0.5..0.75).contains(&d), "{d}");
        // attempt 3 -> 4.0; attempt 4 -> 5.0 cap.
        assert!((4.0..4.25).contains(&retry_backoff(3, None)));
        assert!((5.0..5.25).contains(&retry_backoff(4, None)));
        // An upstream window wins over the exponential, still capped at 5.
        assert!((2.0..2.25).contains(&retry_backoff(0, Some(2.0))));
        assert!((5.0..5.25).contains(&retry_backoff(0, Some(30.0))));
    }

    #[test]
    fn failure_scoping_rules() {
        for status in [408u16, 500, 502, 503, 504, 529] {
            assert!(deployment_scoped_failure(Some(status), None), "{status}");
        }
        // A 429 without a window is the deployment's problem.
        assert!(deployment_scoped_failure(Some(429), None));
        assert!(deployment_scoped_failure(Some(429), Some(0.0)));
        // A 429 WITH a window is the credential's.
        assert!(!deployment_scoped_failure(Some(429), Some(12.0)));
        assert!(!deployment_scoped_failure(Some(400), None));
        assert!(!deployment_scoped_failure(None, None));
    }

    #[test]
    fn entitlement_refusals_are_group_scoped() {
        assert!(entitlement_refusal(&WiwiError::new(
            402,
            "permission_error",
            "x"
        )));
        assert!(!entitlement_refusal(&WiwiError::new(
            401,
            "authentication_error",
            "x"
        )));
        assert!(!entitlement_refusal(&WiwiError::new(500, "api_error", "x")));
    }

    #[tokio::test]
    async fn retryable_context_window_error_triggers_group_end_fallback() {
        let mut router = router_for(&["k"], 0);
        router
            .settings
            .context_window_fallbacks
            .insert("g".to_string(), vec!["g_big".to_string()]);
        let big_dep = Arc::new(Deployment::new(
            "g_big",
            account(vec![ProviderKey::new("k2", "sk-k2", 1, true)]),
            "m-big",
            1,
            None,
            None,
            None,
            None,
            Default::default(),
            Default::default(),
            false,
            None,
            true,
            None,
        ));
        router.add_deployment(big_dep);

        struct CwCall;
        impl CallOne<&'static str> for CwCall {
            fn call<'a>(
                &'a self,
                dep: Arc<Deployment>,
                _key: ProviderKeyRef,
                _ctx: &'a mut RequestContext,
            ) -> BoxCallFut<'a, &'static str> {
                Box::pin(async move {
                    if dep.group == "g_big" {
                        Ok("fallback-ok")
                    } else {
                        Err(WiwiError::retryable(
                            400,
                            "context_window_exceeded",
                            "context too long",
                        ))
                    }
                })
            }
        }
        let call = CwCall;
        let mut ctx = RequestContext::new(Surface::Chat, wiwi_ir::Request::new("g"));
        ctx.group = Some("g".into());
        let out = execute_with_retries(&router, &mut ctx, &call).await;
        assert_eq!(out.unwrap(), "fallback-ok");
    }
}
