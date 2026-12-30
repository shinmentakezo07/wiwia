//! Round 183 (key-pool half) — a quota 429 reports nothing to the pool, so
//! the shared anonymous sentinel stays in rotation (AUDIT #556).

use std::collections::HashMap;
use wiwi_providers::base::{error_from_provider_status, status_for_key_pool};
use wiwi_router::deployment_scoped_failure;
use wiwi_router::key::{FailoverMode, ProviderAccount, ProviderKey};

const ZEN: &str = "io";

const FREE_QUOTA_429: &str = r#"{"type":"error","error":{"type":"FreeUsageLimitError","message":"io rate limited: Free usage limit reached. Free models work in OpenCode (https://opencode.ai); subscribe to OpenCode Go to keep going: https://opencode.ai/go"}}"#;

fn zen_account() -> ProviderAccount {
    ProviderAccount::new(
        "zen",
        "opencode",
        "https://zen.example",
        30.0,
        HashMap::new(),
        true,
        true,
        vec![ProviderKey::new("anonymous", "anonymous", 1, true)],
        None,
    )
}

#[test]
fn a_quota_429_leaves_the_shared_sentinel_in_rotation() {
    for failover_mode in [FailoverMode::AnyError, FailoverMode::Standard] {
        let err = error_from_provider_status(429, FREE_QUOTA_429, ZEN);
        let acct = zen_account();
        let status = status_for_key_pool(&err);
        acct.on_result(Some("anonymous"), status, err.retry_after, failover_mode, 5);
        assert_eq!(status, None);
        let key = acct.get_key("anonymous").expect("anonymous key");
        assert_eq!(key.status, "active");
        assert!(key.available());
        assert_eq!(key.err_count, 0);
    }
}

#[test]
fn a_quota_429_is_not_a_deployment_fault_either() {
    let err = error_from_provider_status(429, FREE_QUOTA_429, ZEN);
    assert!(!deployment_scoped_failure(
        status_for_key_pool(&err),
        err.retry_after
    ));
}
