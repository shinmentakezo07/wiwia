//! Port of `tests/test_fix_round74.py` — the router proxy log must still
//! surface entitlement refusals (`permission_error` on 401/402/403) as
//! `account entitlement (<status>)` warnings while leaving the key pool
//! untouched.

use std::sync::{Arc, Mutex};

use wiwi_context::{RequestContext, Surface};
use wiwi_providers::base::{error_from_provider_status, status_for_key_pool, WiwiError};
use wiwi_router::retries::{execute_with_retries, BoxCallFut, CallOne};
use wiwi_router::router::Router;

const ZEN_FREE_TIER_403: &str = r#"{"type":"error","error":{"type":"FreeTierError","message":"Error from provider (Console): OpenCode's free tier can only be used from within OpenCode"}}"#;

fn router(num_retries: i64) -> Router {
    let raw = format!(concat!(
        "providers:\n  - name: io\n    provider: opencode\n    base_url: https://opencode.ai/zen/v1\n    keys: [{{label: main, key: sk-zen-test}}]\n",
        "model_list:\n  - model_name: zen\n    wiwi_params: {{provider: io, model: muse-spark-1.3-contributor-free}}\n",
        "general_settings:\n  master_key: sk-wiwi-master-test\n  database_url: \"sqlite+aiosqlite:///:memory:\"\n",
        "router_settings:\n  num_retries: {num_retries}\n"
    ), num_retries = num_retries);
    let cfg = wiwi_config::load_config_from_string(&raw).expect("config parses");
    Router::new(&cfg).expect("router builds")
}

fn ctx() -> RequestContext {
    let mut c = RequestContext::new(Surface::Chat, wiwi_ir::Request::new("zen"));
    c.group = Some("zen".to_string());
    c
}

fn capture(router: &Router) -> Arc<Mutex<Vec<(String, String)>>> {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    router.set_log_proxy(Arc::new(move |level, message, _req_id| {
        sink.lock()
            .unwrap()
            .push((level.to_string(), message.to_string()));
    }));
    lines
}

struct FailingCall(WiwiError);

impl CallOne<()> for FailingCall {
    fn call<'a>(
        &'a self,
        _dep: Arc<wiwi_router::deployment::Deployment>,
        _key: wiwi_providers::base::ProviderKeyRef,
        _ctx: &'a mut RequestContext,
    ) -> BoxCallFut<'a, ()> {
        let err = self.0.clone();
        Box::pin(async move { Err(err) })
    }
}

async fn run(router: &Router, err: WiwiError) {
    let e = execute_with_retries(router, &mut ctx(), &FailingCall(err.clone()))
        .await
        .expect_err("the call always fails");
    assert_eq!(e.status, err.status);
    assert_eq!(e.etype, err.etype);
}

#[tokio::test]
async fn entitlement_refusal_is_logged_as_account_entitlement() {
    let r = router(0);
    let lines = capture(&r);
    let err = error_from_provider_status(403, ZEN_FREE_TIER_403, "io");
    assert_eq!((err.status, err.etype.as_str()), (402, "permission_error"));
    assert_eq!(status_for_key_pool(&err), None);

    run(&r, err).await;

    let lines = lines.lock().unwrap();
    let entitlement: Vec<&String> = lines
        .iter()
        .map(|(_, m)| m)
        .filter(|m| m.contains("account entitlement (402)"))
        .collect();
    assert!(!entitlement.is_empty(), "{lines:?}");
    let first = entitlement[0];
    assert!(first.contains("refused"), "{first}");
    assert!(first.contains("io"), "{first}");
    assert!(
        first.contains("zen/muse-spark-1.3-contributor-free"),
        "{first}"
    );
    assert!(first.contains("[main]"), "{first}");
    assert!(first.contains("requires billing"), "{first}");
    assert!(lines.iter().any(|(lvl, m)| lvl == "warn" && m == first));
}

#[tokio::test]
async fn policy_refusal_403_is_logged_as_account_entitlement() {
    let r = router(0);
    let lines = capture(&r);
    let err = error_from_provider_status(
        401,
        r#"{"type":"error","error":{"type":"RegionError","message":"not available in your country"}}"#,
        "io",
    );
    assert_eq!((err.status, err.etype.as_str()), (403, "permission_error"));

    run(&r, err).await;

    let lines = lines.lock().unwrap();
    assert!(
        lines
            .iter()
            .any(|(_, m)| m.contains("account entitlement (403)") && m.contains("denied access")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn entitlement_refusal_never_charges_key_pool() {
    let r = router(3);
    let _lines = capture(&r);
    let err = error_from_provider_status(403, ZEN_FREE_TIER_403, "io");

    run(&r, err).await;

    let keys = r.provider("io").expect("io provider").keys();
    assert_eq!(keys[0].err_count, 0);
    assert_eq!(keys[0].status, "active");
}

#[tokio::test]
async fn credential_rejection_keeps_historical_log_shape() {
    let r = router(0);
    let lines = capture(&r);
    let err = error_from_provider_status(
        401,
        r#"{"type":"error","error":{"type":"AuthError","message":"Invalid API key."}}"#,
        "io",
    );
    assert_eq!(err.etype, "authentication_error");
    assert_eq!(status_for_key_pool(&err), Some(401));

    run(&r, err).await;

    let lines = lines.lock().unwrap();
    let historical: Vec<&String> = lines
        .iter()
        .map(|(_, m)| m)
        .filter(|m| m.contains("upstream 401"))
        .collect();
    assert!(!historical.is_empty(), "{lines:?}");
    assert!(
        historical[0].contains("zen/muse-spark-1.3-contributor-free"),
        "{}",
        historical[0]
    );
    assert!(historical[0].contains("[io/main]"), "{}", historical[0]);
    drop(lines);
    let keys = r.provider("io").expect("io provider").keys();
    assert!(keys[0].err_count >= 2, "{}", keys[0].err_count);
}

#[tokio::test]
async fn caller_400_stays_silent_in_proxy_log() {
    let r = router(0);
    let lines = capture(&r);

    run(&r, WiwiError::new(400, "invalid_request_error", "bad body")).await;

    assert!(
        lines.lock().unwrap().is_empty(),
        "{:?}",
        lines.lock().unwrap()
    );
}

#[tokio::test]
async fn server_5xx_keeps_historical_log_shape() {
    let r = router(0);
    let lines = capture(&r);
    let err = error_from_provider_status(500, r#"{"error":{"message":"boom"}}"#, "io");
    assert_eq!(err.status, 502);

    run(&r, err).await;

    let lines = lines.lock().unwrap();
    assert!(
        lines.iter().any(|(_, m)| m.contains("upstream 502")),
        "{lines:?}"
    );
}
