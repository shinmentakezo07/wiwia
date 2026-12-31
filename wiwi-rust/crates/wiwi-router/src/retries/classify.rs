//! Error-classification predicates and backoff math used by
//! `execute_with_retries`.
//!
//! Split out of `retries.rs` so each AUDIT-tagged rule is a small,
//! independently testable function instead of inline logic buried in the
//! retry loop's body.

use wiwi_providers::base::WiwiError;

/// Historical retry sleep between failover attempts, extracted verbatim:
/// `min(5, max(retry_after, 0.5*2**attempt)) + uniform(0, 0.25)`.
pub fn retry_backoff(attempt: i64, retry_after: Option<f64>) -> f64 {
    let exp = 0.5 * 2f64.powi(attempt.max(0) as i32);
    let ra = retry_after.filter(|r| *r > 0.0).unwrap_or(0.0);
    let mut d = 5.0f64.min(ra.max(exp));
    d += rand::random::<f64>() * 0.25;
    d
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
