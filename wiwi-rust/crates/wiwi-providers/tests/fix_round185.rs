//! Round 185 — egress-scoped refusals carry a machine-readable marker
//! (AUDIT #557). Rust twin of `tests/test_fix_round185.py`.

use serde_json::json;
use wiwi_providers::base::{error_from_provider_status, status_for_key_pool, WiwiError};

fn network_block() -> String {
    json!({
        "error": {
            "message": "OpenCode's free models aren't available from your current network because we've detected abusive traffic from this IP address. This isn't related to your account."
        }
    })
    .to_string()
}

#[test]
fn network_block_is_egress_scoped() {
    let err = error_from_provider_status(403, &network_block(), "opencode");
    assert_eq!(err.status, 403);
    assert_eq!(err.etype, "permission_error");
    assert!(err.retryable);
    assert!(err.egress_scoped);
}

#[test]
fn network_block_leaves_the_key_pool_alone() {
    let err = error_from_provider_status(403, &network_block(), "opencode");
    assert_eq!(status_for_key_pool(&err), None);
}

#[test]
fn request_shape_refusal_is_not_egress_scoped() {
    let body = json!({
        "error": {
            "type": "FreeTierError",
            "message": "OpenCode's free tier can only be used from within OpenCode."
        }
    })
    .to_string();
    let err = error_from_provider_status(403, &body, "opencode");
    assert_eq!(err.status, 402);
    assert!(!err.egress_scoped);
}

#[test]
fn quota_refusal_is_not_egress_scoped() {
    let body = json!({
        "error": {
            "type": "FreeUsageLimitError",
            "message": "Free usage limit reached. Subscribe to OpenCode Go to keep going."
        }
    })
    .to_string();
    let err = error_from_provider_status(429, &body, "opencode");
    assert_eq!(err.status, 402);
    assert!(!err.egress_scoped);
}

#[test]
fn credential_rejection_is_not_egress_scoped() {
    let body = json!({"error": {"type": "AuthError", "message": "Invalid API key."}}).to_string();
    let err = error_from_provider_status(401, &body, "opencode");
    assert_eq!(err.status, 401);
    assert!(!err.egress_scoped);
}

#[test]
fn default_is_false() {
    assert!(!WiwiError::new(500, "api_error", "boom").egress_scoped);
}
