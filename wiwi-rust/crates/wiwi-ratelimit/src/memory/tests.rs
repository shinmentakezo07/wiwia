use super::*;

#[test]
fn rpm_cap_rejects_and_reports_a_horizon() {
    let l = RateLimiter::new(None, None);
    assert_eq!(l.check("k", Some(2), None, 0, "r1"), (true, 0));
    assert_eq!(l.check("k", Some(2), None, 0, "r2"), (true, 0));
    let (ok, retry) = l.check("k", Some(2), None, 0, "r3");
    assert!(!ok);
    assert!((1..=60).contains(&retry), "{retry}");
}

#[test]
fn record_tokens_replaces_the_estimate() {
    let l = RateLimiter::new(None, Some(100));
    assert!(l.check("k", None, Some(100), 60, "r1").0);
    l.record_tokens("k", 40, "r1");
    assert_eq!(l.scope_total("k:tpm"), 40);
    assert_eq!(l.scope_total("global:tpm"), 40);
    // A second settle adjusts rather than appends.
    l.record_tokens("k", 45, "r1");
    assert_eq!(l.scope_total("k:tpm"), 45);
}

#[test]
fn release_refunds_only_estimated_events() {
    let l = RateLimiter::new(None, Some(100));
    assert!(l.check("k", None, Some(100), 50, "r1").0);
    l.record_tokens("k", 50, "r1");
    l.release("k", "r1");
    // Confirmed usage is not refundable (AUDIT #48).
    assert_eq!(l.scope_total("k:tpm"), 50);

    assert!(l.check("k", None, Some(100), 30, "r2").0);
    l.release("k", "r2");
    assert_eq!(l.scope_total("k:tpm"), 50);
}

#[test]
fn a_stale_id_never_refunds_another_requests_slot() {
    let l = RateLimiter::new(None, None);
    assert!(l.check("k", Some(10), None, 0, "r2").0);
    // r1's own event is gone (or was never admitted): refunding must not
    // pop r2's live reservation.
    l.release("k", "r1");
    assert_eq!(l.scope_total("k:rpm"), 1);
}

#[test]
fn a_zero_limit_fails_closed() {
    let l = RateLimiter::new(None, None);
    let (ok, retry) = l.check("k", Some(0), None, 0, "r1");
    assert!(!ok);
    assert_eq!(retry, 60);
}

#[test]
fn global_scope_counts_every_key() {
    let l = RateLimiter::new(Some(2), None);
    assert!(l.check("a", None, None, 0, "r1").0);
    assert!(l.check("b", None, None, 0, "r2").0);
    assert!(!l.check("c", None, None, 0, "r3").0);
    assert_eq!(l.scope_total("global:rpm"), 2);
}

#[test]
fn memory_retry_after_truncation_and_exact_sixty_second_boundary() {
    // memory.py: `int(max(1.0, 60.0 - (now - w.events[0].ts))) + 1`,
    // then `min(retry_after, 60)`; prune removes only `ts < now - 60`.
    let l = RateLimiter::new(None, None);
    assert_eq!(l.check_at(1000.0, "k", Some(2), None, 0, "r1"), (true, 0));
    assert_eq!(l.check_at(1000.0, "k", Some(2), None, 0, "r2"), (true, 0));

    assert_eq!(l.check_at(1029.5, "k", Some(2), None, 0, "r3"), (false, 31));
    // Exact 30.0 s remaining still gets `+ 1`.
    assert_eq!(l.check_at(1030.0, "k", Some(2), None, 0, "r3"), (false, 31));
    assert_eq!(l.check_at(1030.1, "k", Some(2), None, 0, "r3"), (false, 30));
    // Sub-second remainder clamps to 1.0 BEFORE int() + 1, so a non-empty
    // memory window's minimum horizon is 2 (never 1).
    assert_eq!(l.check_at(1059.5, "k", Some(2), None, 0, "r3"), (false, 2));
    // ts == now - 60 is still live (`ts < cutoff` is strict).
    assert_eq!(l.check_at(1060.0, "k", Some(2), None, 0, "r3"), (false, 2));
    // Refusals never reserve an RPM event.
    assert_eq!(l.scope_total("k:rpm"), 2);

    assert_eq!(l.check_at(1060.001, "k", Some(2), None, 0, "r3"), (true, 0));
    assert_eq!(l.scope_total("k:rpm"), 1);
}

#[test]
fn rejected_tpm_check_does_not_consume_rpm_or_other_scope_tokens() {
    let l = RateLimiter::new(Some(10), Some(100));
    assert_eq!(
        l.check_at(1000.0, "k", Some(5), Some(100), 80, "r1"),
        (true, 0)
    );
    // 80 + 50 > global_tpm (100): refused at global:tpm before any reserve.
    let (ok, retry) = l.check_at(1001.0, "k", Some(5), Some(100), 50, "r2");
    assert!(!ok);
    assert!((1..=60).contains(&retry));
    assert_eq!(l.scope_total("global:rpm"), 1);
    assert_eq!(l.scope_total("k:rpm"), 1);
    assert_eq!(l.scope_total("global:tpm"), 80);
    assert_eq!(l.scope_total("k:tpm"), 80);

    // A request that fits after the reconciliation is admitted normally.
    l.record_tokens_at(1002.0, "k", 20, "r1");
    assert_eq!(
        l.check_at(1002.0, "k", Some(5), Some(100), 50, "r3"),
        (true, 0)
    );
    assert_eq!(l.scope_total("k:rpm"), 2);
    assert_eq!(l.scope_total("global:rpm"), 2);
}

#[test]
fn key_zero_negative_and_global_truthiness_rules() {
    let l = RateLimiter::new(None, None);
    assert_eq!(l.check_at(0.0, "k", Some(0), None, 0, "r"), (false, 60));
    assert_eq!(l.check_at(0.0, "k", Some(-3), None, 0, "r"), (false, 60));
    assert_eq!(l.check_at(0.0, "k", None, Some(0), 0, "r"), (false, 60));

    // Oversized est_tokens on an empty window returns the full 60 s window.
    assert_eq!(
        l.check_at(0.0, "k", None, Some(100), 500, "big"),
        (false, 60)
    );
    assert_eq!(l.scope_total("k:tpm"), 0);

    // Python `cost = est_tokens` in the budget check is NOT clamped, while
    // the reserved event stores `max(0, est_tokens)`.
    assert_eq!(
        l.check_at(0.0, "k2", Some(1), Some(100), -50, "neg"),
        (true, 0)
    );
    assert_eq!(l.scope_total("k2:tpm"), 0);
    assert_eq!(l.scope_total("k2:rpm"), 1);

    // Global 0 means cap off (truthy check); global negative is truthy and
    // fails closed via `limit <= 0`.
    let off = RateLimiter::new(Some(0), Some(0));
    for i in 0..5 {
        assert!(
            off.check_at(0.0, "k", None, None, 10_000, &format!("r{i}"))
                .0
        );
    }
    assert_eq!(off.window_count(), 0);

    let neg_global = RateLimiter::new(Some(-1), None);
    assert_eq!(
        neg_global.check_at(0.0, "k", None, None, 0, "r"),
        (false, 60)
    );
}

#[test]
fn rejected_first_scope_still_materialises_all_checked_windows() {
    // memory.py builds `checks` with `self._window(...)` before the loop.
    let l = RateLimiter::new(Some(1), Some(50));
    assert!(l.check_at(0.0, "first", None, None, 0, "a").0);
    assert_eq!(
        l.check_at(1.0, "k", Some(5), Some(100), 10, "b"),
        (false, 60)
    );
    let inner = l.inner.lock();
    for scope in ["global:rpm", "global:tpm", "k:rpm", "k:tpm"] {
        assert!(inner.windows.contains_key(scope), "missing {scope}");
    }
    assert_eq!(inner.windows["global:tpm"].total, 0);
    assert_eq!(inner.windows["k:tpm"].total, 0);
    assert_eq!(inner.windows["k:rpm"].total, 0);
}

#[test]
fn record_tokens_strict_id_match_append_fallback_and_idless_estimate() {
    let l = RateLimiter::new(Some(10), Some(1000));
    assert!(l.check_at(0.0, "k", Some(10), Some(1000), 50, "r1").0);
    assert!(l.check_at(1.0, "k", Some(10), Some(1000), 40, "r2").0);

    // Unknown id must NOT adopt another request's estimate (AUDIT #32):
    // append a confirmed event instead.
    l.record_tokens_at(2.0, "k", 30, "missing");
    assert_eq!(l.scope_total("k:tpm"), 120);
    assert_eq!(l.scope_total("global:tpm"), 120);

    // Matching id adjusts the live estimate and confirms it.
    l.record_tokens_at(3.0, "k", 35, "r2");
    assert_eq!(l.scope_total("k:tpm"), 115);

    // Reconciling again with the same id adjusts in place (no duplicate).
    l.record_tokens_at(3.5, "k", 25, "r2");
    assert_eq!(l.scope_total("k:tpm"), 105);
    assert_eq!(l.scope_total("global:tpm"), 105);

    // `release` never refunds confirmed TPM usage, but RPM events stay
    // estimated and ARE refunded for that request id (AUDIT #48).
    l.release_at(4.0, "k", "r2");
    assert_eq!(l.scope_total("k:tpm"), 105);
    assert_eq!(l.scope_total("k:rpm"), 1);
    assert_eq!(l.scope_total("global:rpm"), 1);

    // Id-less reconcile replaces only the newest *estimated* event (r1:
    // 50 -> 10); once none remain it appends a confirmed event.
    l.record_tokens_at(5.0, "k", 10, "");
    assert_eq!(l.scope_total("k:tpm"), 65);
    l.record_tokens_at(6.0, "k", 10, "");
    assert_eq!(l.scope_total("k:tpm"), 75);
}

#[test]
fn record_tokens_after_reservation_aged_out_appends_actual_usage() {
    let l = RateLimiter::new(None, None);
    assert_eq!(l.check_at(0.0, "k", None, Some(100), 80, "r1"), (true, 0));
    l.record_tokens_at(60.01, "k", 25, "r1");
    assert_eq!(l.scope_total("k:tpm"), 25);
    l.release_at(60.02, "k", "r1");
    assert_eq!(l.scope_total("k:tpm"), 25);
}

#[test]
fn release_with_empty_key_id_refunds_only_global_scopes() {
    // memory.py `release("")` skips key-scoped scopes (`":tpm"`/`":rpm"`)
    // but still refunds the global windows that `check("")` reserved in.
    let l = RateLimiter::new(Some(5), Some(100));
    assert_eq!(l.check_at(0.0, "", None, Some(80), 80, "r1"), (true, 0));
    assert_eq!(l.scope_total(":tpm"), 80);
    l.release_at(1.0, "", "r1");
    assert_eq!(l.scope_total("global:rpm"), 0);
    assert_eq!(l.scope_total("global:tpm"), 0);
    assert_eq!(l.scope_total(":tpm"), 80);
}

#[test]
fn sweep_is_throttled_and_reclaims_only_empty_windows() {
    let l = RateLimiter::new(None, None);
    for i in 0..MAX_WINDOWS {
        assert!(
            l.check_at(100.0, &format!("k{i}"), Some(10), None, 0, "r")
                .0
        );
    }
    // 10_000th insertion ran one sweep; a fresh empty window right after
    // is NOT swept because of the 5 s throttle (`_SWEEP_INTERVAL_S`).
    assert_eq!(
        l.check_at(100.0, "parked", Some(0), None, 0, "x"),
        (false, 60)
    );
    assert_eq!(l.window_count(), MAX_WINDOWS + 1);

    // Once the interval elapses and the windows have aged out, one pass
    // reclaims every empty window; the new admission itself stays.
    assert_eq!(l.check_at(200.0, "fresh", Some(5), None, 0, "r"), (true, 0));
    assert_eq!(l.window_count(), 1);
    assert_eq!(l.scope_total("fresh:rpm"), 1);
}
