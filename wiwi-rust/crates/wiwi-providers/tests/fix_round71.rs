//! Port of `tests/test_fix_round71.py` — OpenCode Zen header scoping +
//! free-tier policy (403 `FreeTierError`) classified as a 402
//! `permission_error` that leaves the key pool untouched.

use std::sync::Mutex;

use serde_json::json;
use wiwi_providers::base::{error_from_provider_status, status_for_key_pool, ProviderKeyRef};
use wiwi_providers::opencode_adapter::{
    decode_responses_response, encode_responses_request, route_for_model, OpencodeAdapter, Route,
};
use wiwi_providers::opencode_version as ov;
use wiwi_providers::ProviderAdapter;
use wiwi_wire::openai_chat as oc;

static UA_CACHE_LOCK: Mutex<()> = Mutex::new(());

fn chat_req(text: &str) -> wiwi_ir::Request {
    let body = json!({"model": "m", "messages": [{"role": "user", "content": text}]})
        .as_object()
        .unwrap()
        .clone();
    oc::decode_request(&body).expect("chat request decodes")
}

fn key(secret: &str) -> ProviderKeyRef {
    ProviderKeyRef::new("main", secret)
}

fn seed_ua(version: &str) {
    ov::set_cached_for_tests(Some(version), None);
}

fn clear_ua() {
    ov::set_cached_for_tests(None, None);
}

#[test]
fn muse_spark_routes_to_responses() {
    assert_eq!(
        route_for_model("muse-spark-1.3-contributor-free"),
        Route::Responses
    );
}

#[test]
fn anthropic_version_only_on_messages_route() {
    let _g = UA_CACHE_LOCK.lock().unwrap();
    seed_ua("1.18.31");
    for (model, want) in [
        ("muse-spark-1.3-contributor-free", false),
        ("gpt-5.5", false),
        ("mimo-v2.5-free", false),
        ("glm-5.3-flash", false),
        ("gemini-3-flash", false),
        ("union-alpha", true),
        ("claude-sonnet-5", true),
    ] {
        let mut a = OpencodeAdapter::new();
        a.encode_request(&chat_req("hi"), model, &Default::default());
        a.build_url("https://opencode.ai/zen/v1", model, false);
        let h = a.headers(&key("zen-key-123"));
        assert_eq!(h.contains_key("anthropic-version"), want, "{model}");
        assert!(
            h.get("x-opencode-session")
                .is_some_and(|s| s.starts_with("ses_")),
            "{model}"
        );
        assert_eq!(h.get("x-opencode-client").map(String::as_str), Some("cli"));
        assert_eq!(
            h.get("User-Agent").map(String::as_str),
            Some("opencode/1.18.31")
        );
    }
    clear_ua();
}

#[test]
fn muse_spark_responses_body_shape() {
    let mut warnings = Vec::new();
    let body = encode_responses_request(
        &chat_req("hello"),
        "muse-spark-1.3-contributor-free",
        &Default::default(),
        &mut warnings,
    );
    assert_eq!(body["model"], "muse-spark-1.3-contributor-free");
    assert_eq!(body["stream"], false);
    assert_eq!(
        body["input"],
        json!([{"type": "message", "role": "user",
               "content": [{"type": "input_text", "text": "hello"}]}])
    );
}

#[test]
fn muse_spark_responses_usage_decode() {
    let raw = serde_json::to_vec(&json!({
        "status": "completed",
        "output": [{"type": "message",
                    "content": [{"type": "output_text", "text": "hi"}]}],
        "usage": {"input_tokens": 7, "output_tokens": 3,
                  "input_tokens_details": {"cached_tokens": 2},
                  "output_tokens_details": {"reasoning_tokens": 5}},
    }))
    .unwrap();
    let turn = decode_responses_response(&raw);
    assert_eq!(turn.text, "hi");
    assert_eq!(turn.stop_reason, wiwi_ir::StopReason::Stop);
    assert_eq!(turn.usage.prompt_tokens, 7);
    assert_eq!(turn.usage.completion_tokens, 3);
    assert_eq!(turn.usage.cached_tokens, 2);
    assert_eq!(turn.usage.reasoning_tokens, 5);
}

const ZEN_FREE_TIER_403: &str = r#"{"type":"error","error":{"type":"FreeTierError","message":"Error from provider (Console): OpenCode's free tier can only be used from within OpenCode"}}"#;

#[test]
fn zen_free_tier_403_is_permission_not_auth() {
    let err = error_from_provider_status(403, ZEN_FREE_TIER_403, "io");
    assert_eq!(err.status, 402);
    assert_eq!(err.etype, "permission_error");
    assert!(err.retryable);
    assert!(!err.message.contains("rejected credentials"));
    assert!(err.message.contains("requires billing"));
}

#[test]
fn zen_free_tier_403_leaves_key_pool_untouched() {
    let err = error_from_provider_status(403, ZEN_FREE_TIER_403, "io");
    assert_eq!(status_for_key_pool(&err), None);
}

#[test]
fn real_credential_401_still_marks_key_unhealthy() {
    let err = error_from_provider_status(
        401,
        r#"{"type":"error","error":{"type":"AuthError","message":"Invalid API key."}}"#,
        "io",
    );
    assert_eq!(err.etype, "authentication_error");
    assert_eq!(err.status, 401);
    assert_eq!(status_for_key_pool(&err), Some(401));
}

#[test]
fn billing_401_markers_become_402_permission() {
    for body in [
        r#"{"type":"error","error":{"type":"CreditsError","message":"No payment method."}}"#,
        r#"{"type":"error","error":{"type":"MonthlyLimitError","message":"workspace limit"}}"#,
        r#"{"type":"error","error":{"type":"UserLimitError","message":"member limit"}}"#,
    ] {
        let err = error_from_provider_status(401, body, "io");
        assert_eq!(err.status, 402, "{body}");
        assert_eq!(err.etype, "permission_error", "{body}");
        assert_eq!(status_for_key_pool(&err), None, "{body}");
    }
}

#[test]
fn policy_401_markers_stay_403_permission() {
    for body in [
        r#"{"type":"error","error":{"type":"RegionError","message":"not available in your country"}}"#,
        r#"{"type":"error","error":{"type":"ModelError","message":"Model x is not supported"}}"#,
    ] {
        let err = error_from_provider_status(401, body, "io");
        assert_eq!(err.status, 403, "{body}");
        assert_eq!(err.etype, "permission_error", "{body}");
        assert_eq!(status_for_key_pool(&err), None, "{body}");
    }
}

#[test]
fn entitlement_phrase_fallback_without_type_marker() {
    let err = error_from_provider_status(
        403,
        r#"{"error":{"message":"OpenCode's free tier can only be used from within OpenCode"}}"#,
        "io",
    );
    assert_eq!(err.status, 402);
    assert_eq!(err.etype, "permission_error");
    assert_eq!(status_for_key_pool(&err), None);
}

#[test]
fn plain_403_still_auth_classified() {
    let err = error_from_provider_status(403, r#"{"error":{"message":"forbidden"}}"#, "io");
    assert_eq!(err.etype, "authentication_error");
    assert_eq!(err.status, 403);
    assert_eq!(status_for_key_pool(&err), Some(403));
}
