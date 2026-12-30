//! Round 184 — the flagged-network 403 was charged to the credential
//! (AUDIT #557). Rust twin of `tests/test_fix_round184.py`.

use wiwi_providers::base::{error_from_provider_status, status_for_key_pool};

const ZEN: &str = "io";

const LIVE_NETWORK_403: &str = r#"{"error":{"message":"OpenCode's free models aren't available from your current network because we've detected abusive traffic from this IP address. This isn't related to your account. If you're on a VPN or proxy, turn it off and try again, or subscribe to OpenCode Go at https://opencode.ai/go to keep building."}}"#;

#[test]
fn a_flagged_network_is_an_entitlement_refusal() {
    let bodies = [
        LIVE_NETWORK_403,
        r#"{"error":{"message":"Forbidden, OpenCode Free Model Gateway Detect Abuse Traffic"}}"#,
        r#"{"error":{"message":"Abuse of traffic"}}"#,
        r#"{"error":{"message":"Free models are not available from your current network."}}"#,
    ];
    for body in bodies {
        let err = error_from_provider_status(403, body, ZEN);
        assert_eq!((err.status, err.etype.as_str()), (403, "permission_error"));
        assert!(
            err.retryable,
            "a fallback on another provider can still serve"
        );
        assert!(
            err.message.contains("network"),
            "the message must name the real cause"
        );
        assert_eq!(
            status_for_key_pool(&err),
            None,
            "the key is not the problem"
        );
    }
}

#[test]
fn a_genuine_auth_failure_is_unchanged() {
    let err = error_from_provider_status(
        403,
        r#"{"error":{"message":"Invalid API key provided."}}"#,
        "openai",
    );
    assert_eq!(err.etype, "authentication_error");
    assert_eq!(status_for_key_pool(&err), Some(403));
}

#[test]
fn the_shape_refusal_is_still_a_billing_refusal() {
    let body = r#"{"error":{"type":"FreeTierError","message":"OpenCode's free tier can only be used from within OpenCode."}}"#;
    let err = error_from_provider_status(403, body, ZEN);
    assert_eq!((err.status, err.etype.as_str()), (402, "permission_error"));
    assert!(err.message.contains("requires billing"));
    assert_eq!(status_for_key_pool(&err), None);
}
