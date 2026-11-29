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

/// Fill `{param}` and `{param:path}` segments with a literal so the route
/// matcher is reached (the handler's own 404 is then a real answer).
fn concrete(path: &str) -> String {
    let mut out = String::new();
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('}') else { break };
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
        let path = concrete(route.path);
        let req = Request::builder()
            .method(Method::from_bytes(route.method.as_bytes()).unwrap())
            .uri(&path)
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let resp = app.clone().oneshot(req).await.expect("router responds");
        if resp.status() == StatusCode::NOT_FOUND || resp.status() == StatusCode::METHOD_NOT_ALLOWED {
            missing.push(format!("{} {} -> {}", route.method, route.path, resp.status()));
        }
    }
    assert!(missing.is_empty(), "unregistered routes:\n{}", missing.join("\n"));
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
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(body.get("status").is_some());
    assert!(body.get("providers").is_some());
    assert_eq!(body["providers"], serde_json::json!(1));
}
