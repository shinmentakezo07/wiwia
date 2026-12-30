//! Round 240 parity: admin writes persist before mutating live state, and
//! integer weights are bounded to the SQLite int64 range.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use wiwi_server::app::create_app;
use wiwi_server::state::AppState;

const MASTER: &str = "sk-wiwi-master-test";
const MAX_INT64: i64 = i64::MAX;

fn unique_db(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir()
        .join(format!(
            "wiwi-fix-round240-{tag}-{}-{nanos}.db",
            std::process::id()
        ))
        .to_string_lossy()
        .into_owned()
}

fn yaml_for(path: &str) -> String {
    format!(
        "providers:\n\
         \x20 - name: p1\n\
         \x20   provider: openai\n\
         \x20   base_url: https://api.example.com/v1\n\
         \x20   keys: [{{label: a, key: 'sk-upstream-123456', weight: 3}}]\n\
         model_list:\n\
         \x20 - model_name: m\n\
         \x20   wiwi_params: {{provider: p1, model: mm}}\n\
         general_settings:\n\
         \x20 master_key: '{MASTER}'\n\
         \x20 database_url: '{path}'\n",
    )
}

async fn live_app(tag: &str) -> (axum::Router, Arc<AppState>) {
    let raw = yaml_for(&unique_db(tag));
    let config = wiwi_config::load_config_from_string(&raw).expect("config parses");
    let state = AppState::new(config).expect("state builds");
    state.init_db().await.expect("db initialises");
    let app = create_app(state.clone());
    (app, state)
}

async fn call(
    app: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let rb = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {MASTER}"))
        .header("content-type", "application/json");
    let payload = body.map(|v| v.to_string()).unwrap_or_default();
    let req = rb.body(Body::from(payload)).unwrap();
    let resp = app.clone().oneshot(req).await.expect("router responds");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 16 * 1024 * 1024).await.unwrap();
    let json_body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json_body)
}

async fn exec_sql(state: &AppState, sql: &str) {
    state
        .db()
        .await
        .expect("db open")
        .execute(sql, &[])
        .await
        .expect("sql succeeds");
}

#[tokio::test]
async fn failed_deployment_writes_leave_router_unchanged() {
    let (app, state) = live_app("dep").await;
    exec_sql(
        &state,
        "CREATE TRIGGER fail_dep_ins BEFORE INSERT ON deployments \
         BEGIN SELECT RAISE(ABORT, 'forced deployment insert failure'); END",
    )
    .await;
    let (st, _) = call(
        &app,
        Method::POST,
        "/admin/model-groups/new-group/deployments",
        Some(json!({"provider": "p1", "model_id": "mm", "weight": 5})),
    )
    .await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(state.router.group("new-group").is_empty());
    exec_sql(&state, "DROP TRIGGER fail_dep_ins").await;
    let (st, _) = call(
        &app,
        Method::POST,
        "/admin/model-groups/new-group/deployments",
        Some(json!({"provider": "p1", "model_id": "mm", "weight": 5})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(state.router.group("new-group")[0].weight, 5);

    exec_sql(
        &state,
        "CREATE TRIGGER fail_dep_del BEFORE UPDATE ON deployments \
         WHEN NEW.detached = 1 BEGIN SELECT RAISE(ABORT, 'forced deployment delete failure'); END",
    )
    .await;
    exec_sql(
        &state,
        "CREATE TRIGGER fail_dep_del_ins BEFORE INSERT ON deployments \
         WHEN NEW.detached = 1 BEGIN SELECT RAISE(ABORT, 'forced deployment delete failure'); END",
    )
    .await;
    let (st, _) = call(
        &app,
        Method::DELETE,
        "/admin/model-groups/m/deployments?provider=p1&model_id=mm",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(state.router.group("m").len(), 1);
    exec_sql(&state, "DROP TRIGGER fail_dep_del").await;
    exec_sql(&state, "DROP TRIGGER fail_dep_del_ins").await;
    let (st, _) = call(
        &app,
        Method::DELETE,
        "/admin/model-groups/m/deployments?provider=p1&model_id=mm",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(state.router.group("m").is_empty());
}

#[tokio::test]
async fn failed_alias_setting_leaves_alias_map_unchanged() {
    let (app, state) = live_app("alias").await;
    for trg in [
        "CREATE TRIGGER fail_alias_ins BEFORE INSERT ON settings \
         WHEN NEW.key = 'model_group_alias' BEGIN SELECT RAISE(ABORT, 'forced alias write failure'); END",
        "CREATE TRIGGER fail_alias_upd BEFORE UPDATE ON settings \
         WHEN OLD.key = 'model_group_alias' BEGIN SELECT RAISE(ABORT, 'forced alias write failure'); END",
    ] {
        exec_sql(&state, trg).await;
    }
    let (st, _) = call(
        &app,
        Method::POST,
        "/admin/aliases",
        Some(json!({"set": {"new-alias": "m"}})),
    )
    .await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!state.router.effective_aliases().contains_key("new-alias"));
    exec_sql(&state, "DROP TRIGGER fail_alias_ins").await;
    exec_sql(&state, "DROP TRIGGER fail_alias_upd").await;
    let (st, _) = call(
        &app,
        Method::POST,
        "/admin/aliases",
        Some(json!({"set": {"new-alias": "m"}})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(state.router.effective_aliases().contains_key("new-alias"));
}

#[tokio::test]
async fn failed_key_writes_leave_pool_unchanged() {
    let (app, state) = live_app("keys").await;
    let acct = state.router.provider("p1").expect("provider exists");

    for trg in [
        "CREATE TRIGGER fail_key_ins BEFORE INSERT ON provider_keys \
         BEGIN SELECT RAISE(ABORT, 'forced key write failure'); END",
        "CREATE TRIGGER fail_key_upd BEFORE UPDATE ON provider_keys \
         BEGIN SELECT RAISE(ABORT, 'forced key write failure'); END",
    ] {
        exec_sql(&state, trg).await;
    }
    let (st, _) = call(
        &app,
        Method::PATCH,
        "/admin/providers/p1/keys/a",
        Some(json!({"enabled": false, "weight": 9,
                    "secret": "sk-replacement-123456", "reset_status": true})),
    )
    .await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    let key = acct.get_key("a").expect("key a survives");
    assert!(key.enabled);
    assert_eq!(key.weight, 3);
    assert_eq!(key.secret, "sk-upstream-123456");
    exec_sql(&state, "DROP TRIGGER fail_key_upd").await;

    let (st, _) = call(
        &app,
        Method::POST,
        "/admin/providers/p1/keys",
        Some(json!({"label": "b", "key": "sk-new-123456", "weight": 4})),
    )
    .await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(acct.get_key("b").is_none());
    assert_eq!(acct.keys().len(), 1);
    exec_sql(&state, "DROP TRIGGER fail_key_ins").await;

    exec_sql(
        &state,
        "CREATE TRIGGER fail_key_tomb BEFORE INSERT ON provider_keys \
         WHEN NEW.detached = 1 BEGIN SELECT RAISE(ABORT, 'forced key delete failure'); END",
    )
    .await;
    exec_sql(
        &state,
        "CREATE TRIGGER fail_key_tomb_upd BEFORE UPDATE ON provider_keys \
         WHEN NEW.detached = 1 BEGIN SELECT RAISE(ABORT, 'forced key delete failure'); END",
    )
    .await;
    let (st, _) = call(&app, Method::DELETE, "/admin/providers/p1/keys/a", None).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(acct.get_key("a").is_some());
    assert_eq!(acct.keys().len(), 1);
    exec_sql(&state, "DROP TRIGGER fail_key_tomb").await;
    exec_sql(&state, "DROP TRIGGER fail_key_tomb_upd").await;
    let (st, _) = call(
        &app,
        Method::PATCH,
        "/admin/providers/p1/keys/a",
        Some(json!({"enabled": false, "weight": 9})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let key = acct.get_key("a").expect("key a survives");
    assert!(!key.enabled && key.weight == 9);
}

#[tokio::test]
async fn add_and_patch_endpoints_reject_oversized_weights() {
    let (app, state) = live_app("weight").await;
    let acct = state.router.provider("p1").expect("provider exists");
    for bad in [
        json!(1e30_f64),
        json!(format!("1{}", "0".repeat(30))),
        json!(format!("{}", MAX_INT64 as i128 + 1)),
        json!(true),
        json!(1.5),
    ] {
        let (st, _) = call(
            &app,
            Method::POST,
            "/admin/model-groups/huge-group/deployments",
            Some(json!({"provider": "p1", "model_id": "mm", "weight": bad})),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "dep weight {bad}");
        assert!(state.router.group("huge-group").is_empty());
        let (st, _) = call(
            &app,
            Method::POST,
            "/admin/providers/p1/keys",
            Some(json!({"label": "huge", "key": "sk-huge-123456", "weight": bad})),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "key weight {bad}");
        assert!(acct.get_key("huge").is_none());
    }
    let (st, _) = call(
        &app,
        Method::POST,
        "/admin/model-groups/huge-group/deployments",
        Some(json!({"provider": "p1", "model_id": "mm", "weight": MAX_INT64})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(state.router.group("huge-group")[0].weight, MAX_INT64);

    let (st, _) = call(
        &app,
        Method::PATCH,
        "/admin/model-groups/m",
        Some(json!({"weights": {"p1/mm": 1e30_f64}})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(state.router.group("m")[0].weight, 1);
    let (st, _) = call(
        &app,
        Method::PATCH,
        "/admin/providers/p1/keys/a",
        Some(json!({"weight": 1e30_f64})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(acct.get_key("a").unwrap().weight, 3);
}
