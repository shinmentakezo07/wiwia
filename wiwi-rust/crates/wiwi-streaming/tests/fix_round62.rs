//! Port of tests/test_fix_round62.py — per-deployment rpm/tpm enforcement
//! (AUDIT #101). All 14 cases live in the cross-crate router/gateway layer:
//! deployment window admission/settlement is wiwi-router/src/deployment.rs
//! and wiwi-router/src/retries.rs (see the native unit tests cited per case),
//! and the pricing/pump settlements are wiwi-core. They are ignored here
//! rather than duplicated against another crate.

// ---------------------------------------------------------------------------
// rpm: admission and diversion
// ---------------------------------------------------------------------------

/// A deployment with rpm=2 serves exactly two requests per window; the third
/// is refused with 429 before reaching the upstream. (wiwi-router/src/deployment.rs:664)
#[test]
#[ignore = "cross-crate: wiwi-router deployment rpm admission (wiwi-router/src/deployment.rs:664)"]
fn test_deployment_rpm_cap_is_enforced() {}

/// A saturated deployment diverts traffic to an uncapped sibling instead of
/// failing the request. (wiwi-router/src/deployment.rs:643)
#[test]
#[ignore = "cross-crate: wiwi-router deployment pickable_within (wiwi-router/src/deployment.rs:643)"]
fn test_rpm_saturated_deployment_yields_to_sibling() {}

/// Every candidate at its cap is a 429 rate limit (retryable, with a positive
/// retry_after horizon), never a 503 outage. (wiwi-router/src/deployment.rs:700)
#[test]
#[ignore = "cross-crate: wiwi-router saturated-window retry_after (wiwi-router/src/deployment.rs:700)"]
fn test_all_deployments_at_cap_report_429_not_503() {}

// ---------------------------------------------------------------------------
// tpm: estimate -> actual reconciliation, and refunds
// ---------------------------------------------------------------------------

/// Settling replaces the admission token estimate with actual usage in the
/// sliding window rather than adding to it. (wiwi-router/src/deployment.rs:676)
#[test]
#[ignore = "cross-crate: wiwi-router deployment tpm settlement (wiwi-router/src/deployment.rs:676)"]
fn test_deployment_tpm_settles_estimate_to_actual() {}

/// A failed attempt release refunds the estimate and rpm slot, but confirmed
/// (settled) usage is never refunded. (wiwi-router/src/deployment.rs:676)
#[test]
#[ignore = "cross-crate: wiwi-router deployment release/settle split (wiwi-router/src/deployment.rs:676)"]
fn test_deployment_release_refunds_estimate_but_never_confirmed_usage() {}

/// Settling the same request twice adjusts the charge instead of appending a
/// second event that charges the cap twice. (wiwi-router/src/deployment.rs:687)
#[test]
#[ignore = "cross-crate: wiwi-router settle idempotence (wiwi-router/src/deployment.rs:687)"]
fn test_double_settle_does_not_double_charge_the_cap() {}

/// Control for the off-by-one: a partially filled window still admits; only
/// reaching the cap refuses. (wiwi-router/src/deployment.rs:711)
#[test]
#[ignore = "cross-crate: wiwi-router deployment admissibility boundary (wiwi-router/src/deployment.rs:711)"]
fn test_cap_admits_until_reached() {}

/// TPM admission uses ctx.est_tokens: an estimate over the cap refuses before
/// the upstream call, while an estimate under the cap admits.
/// (wiwi-router/src/retries.rs:643)
#[test]
#[ignore = "cross-crate: wiwi-router tpm admission via ctx estimate (wiwi-router/src/retries.rs:643)"]
fn test_tpm_admission_uses_ctx_estimate() {}

/// A mid-stream resume picks a deployment directly, so it must run its own
/// admission check and skip a deployment at its cap. (wiwi-core gateway resume)
#[test]
#[ignore = "cross-crate: wiwi-core gateway resume admission (wiwi-core/src/gateway.rs)"]
fn test_resume_skips_a_deployment_at_its_cap() {}

/// An attempt that fails before pricing refunds its deployment slot so a
/// later legitimate request is not throttled. (wiwi-router/src/retries.rs:85)
#[test]
#[ignore = "cross-crate: wiwi-router failed-attempt slot refund (wiwi-router/src/retries.rs:85)"]
fn test_failed_attempt_refunds_the_deployment_slot() {}

// ---------------------------------------------------------------------------
// pricing settles the reservation (non-streaming and streaming)
// ---------------------------------------------------------------------------

/// Non-streaming pricing settles the deployment's token reservation to actual
/// usage. (wiwi-core gateway pricing)
#[test]
#[ignore = "cross-crate: wiwi-core gateway non-streaming pricing settlement"]
fn test_non_streaming_pricing_settles_deployment_tokens() {}

/// Streaming pricing settles the deployment's token reservation to actual
/// usage. (wiwi-core gateway stream pricing)
#[test]
#[ignore = "cross-crate: wiwi-core gateway streaming pricing settlement"]
fn test_streaming_pricing_settles_deployment_tokens() {}

/// End-to-end stream pump reconciles the admission estimate with the usage
/// the provider actually reported. (wiwi-core gateway stream pump)
#[test]
#[ignore = "cross-crate: wiwi-core gateway stream pump settlement (HTTP mock + pump)"]
fn test_stream_pump_settles_deployment_tokens() {}

// ---------------------------------------------------------------------------
// config validation: a nonsensical cap is rejected, not silently ignored
// ---------------------------------------------------------------------------

/// rpm=0 and negative tpm are rejected by config validation; a positive cap
/// still loads and is carried onto the deployment. (wiwi-config DeploymentParams)
#[test]
#[ignore = "cross-crate: wiwi-config DeploymentParams positive-limit validation"]
fn test_deployment_limits_must_be_positive() {}
