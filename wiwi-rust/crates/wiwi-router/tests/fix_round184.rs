//! Round 184 (key-pool half) — a flagged-network 403 leaves the key alone.

use std::collections::HashMap;
use wiwi_providers::base::{error_from_provider_status, status_for_key_pool};
use wiwi_router::key::{FailoverMode, ProviderAccount, ProviderKey};

const ZEN: &str = "io";

const LIVE_NETWORK_403: &str = r#"{"error":{"message":"OpenCode's free models aren't available from your current network because we've detected abusive traffic from this IP address. This isn't related to your account. If you're on a VPN or proxy, turn it off and try again, or subscribe to OpenCode Go at https://opencode.ai/go to keep building."}}"#;

#[test]
fn a_flagged_network_does_not_retire_the_key() {
    let err = error_from_provider_status(403, LIVE_NETWORK_403, ZEN);
    let acct = ProviderAccount::new(
        "zen",
        "opencode",
        "https://zen.example",
        30.0,
        HashMap::new(),
        true,
        true,
        vec![ProviderKey::new("anonymous", "anonymous", 1, true)],
        None,
    );
    let status = status_for_key_pool(&err);
    acct.on_result(Some("anonymous"), status, None, FailoverMode::Standard, 5);
    assert_eq!(status, None);
    let key = acct.get_key("anonymous").expect("anonymous key");
    assert_eq!(key.status, "active");
    assert!(key.available());
    assert_eq!(key.err_count, 0);
}
