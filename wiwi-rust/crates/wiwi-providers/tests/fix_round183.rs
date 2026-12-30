//! Round 183 — a free-tier quota 429 is a quota, not a rate limit (AUDIT
//! #556). Rust twin of `tests/test_fix_round183.py`: classification,
//! key-pool reporting, and the mid-stream envelope.

use serde_json::json;
use wiwi_providers::base::{error_from_provider_status, is_quota_refusal, status_for_key_pool};
use wiwi_providers::opencode_adapter::OpencodeAdapter;
use wiwi_providers::ProviderAdapter;
use wiwi_streaming::deltas as dl;

const ZEN: &str = "io";

const FREE_QUOTA_429: &str = r#"{"type":"error","error":{"type":"FreeUsageLimitError","message":"io rate limited: Free usage limit reached. Free models work in OpenCode (https://opencode.ai); subscribe to OpenCode Go to keep going: https://opencode.ai/go"}}"#;

fn stream_errors(out: &[dl::IRStreamDelta]) -> Vec<&dl::StreamError> {
    out.iter()
        .filter_map(|d| match d {
            dl::IRStreamDelta::StreamError(e) => Some(e),
            _ => None,
        })
        .collect()
}

#[test]
fn quota_429_is_an_entitlement_refusal_not_a_rate_limit() {
    let err = error_from_provider_status(429, FREE_QUOTA_429, ZEN);
    assert_eq!(err.status, 402);
    assert_eq!(err.etype, "permission_error");
    assert!(
        err.retryable,
        "it must still fail over to another deployment"
    );
    assert_eq!(
        err.upstream_type.as_deref(),
        Some("FreeUsageLimitError"),
        "the vendor's own label survives"
    );
    assert!(err.message.contains("quota exhausted"));
    assert!(
        err.message.contains("Free usage limit reached"),
        "the vendor wording is preserved"
    );
}

#[test]
fn quota_429_is_recognised_from_the_wording_alone() {
    let body = r#"{"error":{"message":"Free usage limit reached. Subscribe to OpenCode Go to keep going: https://opencode.ai/go"}}"#;
    let err = error_from_provider_status(429, body, ZEN);
    assert_eq!((err.status, err.etype.as_str()), (402, "permission_error"));
    assert!(is_quota_refusal(body, ""));
}

#[test]
fn a_plain_429_is_still_a_rate_limit() {
    let body = r#"{"error":{"message":"Rate limit exceeded. Please retry after 1s."}}"#;
    let err = error_from_provider_status(429, body, "openai");
    assert_eq!((err.status, err.etype.as_str()), (429, "rate_limit_error"));
    assert_eq!(
        status_for_key_pool(&err),
        Some(429),
        "an ordinary rate limit still cools the key"
    );
}

#[test]
fn a_quota_429_reports_nothing_to_the_key_pool() {
    let err = error_from_provider_status(429, FREE_QUOTA_429, ZEN);
    assert_eq!(status_for_key_pool(&err), None);
}

#[test]
fn a_quota_429_stating_a_window_still_does_not_cool_the_key() {
    let mut err = error_from_provider_status(429, FREE_QUOTA_429, ZEN);
    err.retry_after = Some(32217.0);
    assert_eq!(status_for_key_pool(&err), None);
    assert_eq!(err.retry_after, Some(32217.0));
}

#[test]
fn a_quota_refusal_inside_the_stream_is_classified_too() {
    let mut adapter = OpencodeAdapter::new();
    let out = adapter.decode_stream_event("", FREE_QUOTA_429);
    let errors = stream_errors(&out);
    assert_eq!(errors.len(), 1);
    let d = errors[0];
    assert_eq!(
        (d.status, d.etype.as_deref()),
        (Some(402), Some("permission_error"))
    );
    assert_eq!(dl::stream_error_type(d), "permission_error");
}

#[test]
fn a_bare_string_quota_envelope_is_recognised() {
    let mut adapter = OpencodeAdapter::new();
    let out = adapter.decode_stream_event(
        "",
        r#"{"error":"Free usage limit reached. Subscribe to OpenCode Go."}"#,
    );
    let errors = stream_errors(&out);
    assert_eq!(errors.len(), 1);
    assert_eq!(
        (errors[0].status, errors[0].etype.as_deref()),
        (Some(402), Some("permission_error"))
    );
}

#[test]
fn a_plain_stream_error_keeps_its_generic_classification() {
    let mut adapter = OpencodeAdapter::new();
    let out = adapter.decode_stream_event("", r#"{"error":"rate limited"}"#);
    let errors = stream_errors(&out);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].status, None);
    assert_eq!(errors[0].etype, None);
    assert_eq!(dl::stream_error_type(errors[0]), "api_error");
}

fn responses_adapter() -> OpencodeAdapter {
    let a = OpencodeAdapter::new();
    // The route is derived from the model by build_url; gpt-5 routes Responses.
    a.build_url("https://opencode.ai", "gpt-5", false);
    a
}

#[test]
fn the_responses_failed_event_carries_the_quota_classification() {
    let mut a = responses_adapter();
    let payload = json!({
        "type": "response.failed",
        "response": {
            "status": "failed",
            "error": {
                "type": "FreeUsageLimitError",
                "message": "Free usage limit reached"
            }
        }
    })
    .to_string();
    let out = a.decode_stream_event("response.failed", &payload);
    let errors = stream_errors(&out);
    assert_eq!(errors.len(), 1);
    assert_eq!(
        (errors[0].status, errors[0].etype.as_deref()),
        (Some(402), Some("permission_error"))
    );
}

#[test]
fn the_responses_failed_control_stays_generic() {
    let mut a = responses_adapter();
    let payload = json!({
        "type": "response.failed",
        "response": {"status": "failed", "error": {"message": "boom"}}
    })
    .to_string();
    let out = a.decode_stream_event("response.failed", &payload);
    let errors = stream_errors(&out);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].status, None);
    assert_eq!(errors[0].etype, None);
}
