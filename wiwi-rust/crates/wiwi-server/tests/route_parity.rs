//! Route parity: the axum app must serve every route in
//! [`wiwi_server::route_inventory::expected_routes`].
//!
//! Axum 0.8 exposes no route introspection, so the contract is exercised at
//! the HTTP layer: a request to an unregistered path falls through to the SPA
//! fallback (404 when the built UI is absent), while every registered route
//! answers with something else — 200, 400, 401, 403, 405-on-wrong-method, …

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use tower::ServiceExt;

use wiwi_server::app::create_app;
use wiwi_server::route_inventory::expected_routes;
use wiwi_server::state::AppState;

fn test_app() -> axum::Router {
    let raw = "providers:
  - name: openai-main
    provider: openai
    keys: [{label: main, key: 'sk-test-route-parity'}]
model_list:
  - model_name: gpt-4o
    wiwi_params: {provider: openai-main, model: gpt-4o}
general_settings:
  master_key: 'sk-master-route-parity'
";
    let config = wiwi_config::load_config_from_string(raw).expect("config parses");
    let state = AppState::new(config).expect("state builds");
    create_app(state)
}

/// The same app over a throwaway SQLite file with its database initialised,
/// so the execution pipeline has an auth service to admit against.
async fn live_app(tag: &str) -> axum::Router {
    // A 1 MiB cap, so the oversized case fits in memory.
    let extra = "wiwi_settings:\n  max_request_body_mb: 1\n";
    let path = std::env::temp_dir().join(format!(
        "wiwi-route-parity-{tag}-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let raw = format!(
        "providers:\n  - name: openai-main\n    provider: openai\n    base_url: http://127.0.0.1:9/v1\n    keys: [{{label: main, key: 'sk-test-route-parity'}}]\nmodel_list:\n  - model_name: gpt-4o\n    wiwi_params: {{provider: openai-main, model: gpt-4o}}\ngeneral_settings:\n  master_key: 'sk-master-route-parity'\n  database_url: '{}'\n{}",
        path.to_string_lossy(),
        extra
    );
    let config = wiwi_config::load_config_from_string(&raw).expect("config parses");
    let state = AppState::new(config).expect("state builds");
    state.init_db().await.expect("db initialises");
    let app = create_app(state);
    let _ = std::fs::remove_file(&path);
    app
}

/// Fill `{param}` and `{param:path}` segments with a literal so the route
/// matcher is reached (the handler's own 404 is then a real answer).
fn concrete(path: &str) -> String {
    let mut out = String::new();
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('}') else {
            break;
        };
        out.push_str("probe");
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

#[tokio::test]
async fn every_expected_route_is_registered() {
    let app = test_app();
    let mut missing = Vec::new();
    for route in expected_routes() {
        // `/v1/realtime` is a WebSocket-only route in Python: plain HTTP GET
        // returns 404 (SPA/API 404), verified live against `create_app`.
        // WebSocket behavior is covered by `tests/realtime.rs`.
        if route.path == "/v1/realtime" {
            continue;
        }
        let path = concrete(route.path);
        let req = Request::builder()
            .method(Method::from_bytes(route.method.as_bytes()).unwrap())
            .uri(&path)
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let resp = app.clone().oneshot(req).await.expect("router responds");
        if resp.status() == StatusCode::NOT_FOUND || resp.status() == StatusCode::METHOD_NOT_ALLOWED
        {
            missing.push(format!(
                "{} {} -> {}",
                route.method,
                route.path,
                resp.status()
            ));
        }
    }
    assert!(
        missing.is_empty(),
        "unregistered routes:\n{}",
        missing.join("\n")
    );
}

#[tokio::test]
async fn health_reports_structure_without_a_database() {
    let app = test_app();
    let req = Request::builder()
        .uri("/health")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(body.get("status").is_some());
    assert!(body.get("providers").is_some());
    assert_eq!(body["providers"], serde_json::json!(1));
}

/// The configured `max_request_body_mb` (50 by default) is the only body
/// cap. axum's 2 MiB extractor default used to sit in front of `json_body`, so
/// a body over the configured cap was refused with a plain-text rejection instead of a 413 in
/// the caller's dialect.
#[tokio::test]
async fn oversized_body_is_a_dialect_413_not_the_extractor_default() {
    let app = live_app("oversized").await;
    let filler = "x".repeat(2 * 1024 * 1024);
    let body = format!(
        r#"{{"model":"gpt-4o","max_tokens":16,"messages":[{{"role":"user","content":"{filler}"}}]}}"#
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .header("x-api-key", "sk-master-route-parity")
        .body(Body::from(body))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        json["type"], "error",
        "the refusal is in the Messages dialect"
    );
    assert_eq!(json["error"]["type"], "invalid_request_error");
}

/// A connect-time stream failure (no upstream listening) surfaces as a real
/// JSON 502 rather than an SSE body or a hang, and joins the pump so its
/// reservations are handed back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_time_stream_failure_is_a_json_502() {
    let app = live_app("stream-failure").await;
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer sk-master-route-parity")
        .body(Body::from(
            r#"{"model":"gpt-4o","stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();
    let resp = tokio::time::timeout(std::time::Duration::from_secs(20), app.oneshot(req))
        .await
        .expect("the refused stream must not hang")
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(json["error"]["message"].is_string());
}

/// AUDIT #626: a present-but-non-string `previous_response_id` is a 400 in the
/// Responses dialect, not a driver 500 or a lookup of a number. Presence, not
/// truthiness, is the trigger — `0`, `false`, `[]` and `{}` are all typed
/// wrong.
#[tokio::test]
async fn responses_rejects_a_non_string_previous_response_id() {
    let app = live_app("prev-id-type").await;
    for bad in [
        serde_json::json!(0),
        serde_json::json!(false),
        serde_json::json!([]),
        serde_json::json!({}),
    ] {
        let body = serde_json::json!({
            "model": "gpt-4o",
            "input": "hi",
            "previous_response_id": bad,
        })
        .to_string();
        let req = Request::builder()
            .method(Method::POST)
            .uri("/v1/responses")
            .header("content-type", "application/json")
            .header("authorization", "Bearer sk-master-route-parity")
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad}");
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["error"]["type"], "invalid_request_error", "{bad}");
        assert!(
            json["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("must be a string"),
            "{bad}: {json}"
        );
    }
}

/// The empty string is a string: it reaches the store and names no response
/// (404). JSON `null` is the absent value and the request runs.
#[tokio::test]
async fn responses_empty_id_is_a_lookup_and_null_is_absent() {
    let app = live_app("prev-id-empty-null").await;
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header("content-type", "application/json")
        .header("authorization", "Bearer sk-master-route-parity")
        .body(Body::from(
            r#"{"model":"gpt-4o","input":"hi","previous_response_id":""}"#,
        ))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header("content-type", "application/json")
        .header("authorization", "Bearer sk-master-route-parity")
        .body(Body::from(
            r#"{"model":"gpt-4o","input":"hi","previous_response_id":null}"#,
        ))
        .unwrap();
    let resp = tokio::time::timeout(std::time::Duration::from_secs(20), app.oneshot(req))
        .await
        .expect("a null id must not hang")
        .unwrap();
    // It passed the id gate and reached the unreachable upstream instead of
    // answering 400/404.
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
}

/// FastAPI `{param:path}` routes accept slashes inside the parameter (model
/// ids like `openai/gpt-4o`, group names like `team/a`). Axum `{param}` only
/// matches one segment, so these routes use catch-alls.
#[tokio::test]
async fn multi_segment_path_params_reach_their_handlers() {
    let app = test_app();
    let master = "sk-master-route-parity";
    for (method, path, want_ok) in [
        ("PUT", "/admin/pricing/openai/gpt-4o", true),
        ("DELETE", "/admin/pricing/openai/gpt-4o", true),
        ("PATCH", "/admin/model-groups/team/a", true),
        ("POST", "/admin/model-groups/team/a/deployments", true),
        (
            "DELETE",
            "/admin/model-groups/team/a/deployments?provider=p&model_id=m",
            true,
        ),
        ("PATCH", "/admin/model-groups/team/a/deployments", true),
        (
            "DELETE",
            "/admin/cline/settings/default-models/openai/gpt-4o",
            true,
        ),
    ] {
        let req = Request::builder()
            .method(Method::from_bytes(method.as_bytes()).unwrap())
            .uri(path)
            .header("authorization", format!("Bearer {master}"))
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let json: Option<serde_json::Value> = serde_json::from_slice(&bytes).ok();
        let fallback_404 = status == StatusCode::NOT_FOUND
            && (ct.starts_with("text/html")
                || json
                    .as_ref()
                    .and_then(|j| j.get("detail"))
                    .and_then(|d| d.as_str())
                    == Some("Not Found")
                || bytes.is_empty());
        if want_ok {
            assert!(
                !fallback_404,
                "{method} {path} fell through to 404/HTML fallback"
            );
            assert_ne!(
                status,
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} {path} got 405"
            );
        } else {
            assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        }
    }
}
