//! Parity tests for backup transactions / store error propagation / imported
//! deployment defaults, admin 405 & persistence behavior, and `/v1/realtime`
//! plain-HTTP scope behavior.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use wiwi_auth::SqlVal;

use wiwi_server::app::create_app;
use wiwi_server::backup::{apply_backup, validate_backup};
use wiwi_server::state::AppState;

const MASTER: &str = "sk-master-admin-gap-parity";

fn unique_db(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir()
        .join(format!(
            "wiwi-admin-gap-{tag}-{}-{nanos}.db",
            std::process::id()
        ))
        .to_string_lossy()
        .into_owned()
}

fn yaml_for(path: &str, realtime_enabled: bool) -> String {
    format!(
        "providers:\n\
         \x20 - name: openai-main\n\
         \x20   provider: openai\n\
         \x20   base_url: http://127.0.0.1:9/v1\n\
         \x20   keys: [{{label: main, key: 'sk-test-openai-main'}}]\n\
         model_list:\n\
         \x20 - model_name: gpt-4o\n\
         \x20   wiwi_params: {{provider: openai-main, model: gpt-4o}}\n\
         realtime:\n\
         \x20 enabled: {realtime_enabled}\n\
         general_settings:\n\
         \x20 master_key: '{MASTER}'\n\
         \x20 database_url: '{path}'\n"
    )
}

async fn live_app(tag: &str, realtime_enabled: bool) -> (axum::Router, Arc<AppState>) {
    let raw = yaml_for(&unique_db(tag), realtime_enabled);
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
    extra_headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>, Value) {
    let mut rb = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {MASTER}"))
        .header("content-type", "application/json");
    for (k, v) in extra_headers {
        rb = rb.header(*k, *v);
    }
    let payload = body.map(|v| v.to_string()).unwrap_or_default();
    let req = rb.body(Body::from(payload)).unwrap();
    let resp = app.clone().oneshot(req).await.expect("router responds");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 16 * 1024 * 1024).await.unwrap();
    let json_body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, bytes.into_iter().collect(), json_body)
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

async fn scalar_i64(state: &AppState, sql: &str) -> i64 {
    let db = state.db().await.expect("db open");
    let row = db
        .fetch_optional(sql, &[])
        .await
        .expect("query ok")
        .expect("row returned");
    row.int(0).expect("int column")
}

async fn setting_row_exists(state: &AppState, key: &str) -> bool {
    let db = state.db().await.expect("db open");
    db.fetch_optional(
        "SELECT 1 FROM settings WHERE key = :k",
        &[("k", SqlVal::text(key))],
    )
    .await
    .expect("query ok")
    .is_some()
}

// ---------------------------------------------------------------------------
// 405 vs 404 & model-group {name:path} semantics
// ---------------------------------------------------------------------------

#[tokio::test]
async fn model_group_and_admin_wrong_method_return_python_405() {
    let (app, _state) = live_app("m405", false).await;

    for method in [Method::POST, Method::DELETE] {
        let (status, headers, _, body) = call(
            &app,
            method.clone(),
            "/admin/model-groups/foo",
            Some(json!({})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method}");
        assert_eq!(body, json!({"detail": "Method Not Allowed"}));
        let ct = headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.starts_with("application/json"), "content-type: {ct}");
    }

    // Group name `deployments` alone is only on the PATCH route: POST is 405.
    let (status, _, _, body) = call(
        &app,
        Method::POST,
        "/admin/model-groups/deployments",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body, json!({"detail": "Method Not Allowed"}));

    // Python `PATCH /model-groups/{name:path}` matches `foo/deployments` with
    // `name = "foo/deployments"` (not a 405).
    let (status, _, _, body) = call(
        &app,
        Method::PATCH,
        "/admin/model-groups/foo/deployments",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body["error"]["message"],
        json!("unknown model group 'foo/deployments'")
    );

    // General wrong-method 405s on admin routes also carry JSON detail body.
    let (status, _, _, body) =
        call(&app, Method::PUT, "/admin/providers", Some(json!({})), &[]).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body, json!({"detail": "Method Not Allowed"}));

    // And POST with `/deployments` still reaches the deployment handler.
    let (status, _, _, body) = call(
        &app,
        Method::POST,
        "/admin/model-groups/newgrp/deployments",
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

// ---------------------------------------------------------------------------
// /v1/realtime plain HTTP vs WebSocket scope
// ---------------------------------------------------------------------------

#[tokio::test]
async fn realtime_plain_http_returns_404_like_websocket_only_route() {
    for enabled in [false, true] {
        let (app, _state) = live_app("rt-http", enabled).await;
        let (status, headers, _, body) =
            call(&app, Method::GET, "/v1/realtime?model=m", None, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "enabled={enabled}: {body}");
        assert_eq!(body["error"]["message"], json!("Not Found"));
        assert_eq!(body["error"]["type"], json!("not_found_error"));
        assert_eq!(
            headers.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        // Non-GET plain HTTP hits StaticFiles' 405 in Python's SPA mount.
        let (status, _, _, body) =
            call(&app, Method::POST, "/v1/realtime?model=m", None, &[]).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{body}");
        assert_eq!(body, json!({"detail": "Method Not Allowed"}));

        // A broken upgrade attempt (Upgrade: websocket without the rest of the
        // handshake) is NOT a plain HTTP request: extractor rejection surfaces.
        let (status, _, _, _) = call(
            &app,
            Method::GET,
            "/v1/realtime?model=m",
            None,
            &[("upgrade", "websocket")],
        )
        .await;
        assert_ne!(status, StatusCode::NOT_FOUND);
        assert_ne!(status, StatusCode::SWITCHING_PROTOCOLS);
    }
}

// ---------------------------------------------------------------------------
// Backup bulk transactions, SAVEPOINTs and users transaction
// ---------------------------------------------------------------------------

fn rollup_row(bucket_ts: Value, key_id: &str) -> serde_json::Map<String, Value> {
    json!({
        "bucket_ts": bucket_ts,
        "key_id": key_id,
        "model_group": "g1",
        "provider": "openai-main",
        "serving_model": "gpt-4o",
        "requests": 2,
        "errors": 0
    })
    .as_object()
    .unwrap()
    .clone()
}

#[tokio::test]
async fn bulk_log_failure_rolls_back_earlier_sections_and_returns_500() {
    let (_app, state) = live_app("bulk-rb", false).await;
    let doc = json!({
        "kind": "wiwi.backup",
        "version": 1,
        "logs": {"request_logs": []},
        "rollups": {"request_rollups": []}
    });
    let mut plan = validate_backup(
        &state,
        doc.as_object().unwrap(),
        vec!["logs".into(), "rollups".into(), "responses".into()],
    )
    .await
    .expect("plan validates");

    // First log row succeeds and is inserted inside the tx; the second row's
    // NULL `ts` violates `ts REAL NOT NULL`. Previously (per-row autocommit)
    // the first log row stayed committed despite the 500 "rolled back in full".
    plan.logs.push(
        json!({"request_id": "req-good-1", "ts": 100.0})
            .as_object()
            .unwrap()
            .clone(),
    );
    plan.logs.push(
        json!({"request_id": "req-bad", "ts": Value::Null})
            .as_object()
            .unwrap()
            .clone(),
    );
    plan.rollups.push(rollup_row(json!(3600.0), "rk-keep"));

    let err = apply_backup(&state, &plan)
        .await
        .expect_err("bulk log failure aborts import");
    assert_eq!(err.status, 500);
    assert_eq!(err.etype, "api_error");
    assert!(
        err.message.contains(
            "import failed while writing the log/rollup/response sections and was rolled back in full"
        ),
        "{}",
        err.message
    );
    assert_eq!(
        scalar_i64(
            &state,
            "SELECT COUNT(*) FROM request_logs WHERE request_id = 'req-good-1'"
        )
        .await,
        0,
        "earlier log rows inserted in the bulk pass must roll back on a later log failure"
    );
    assert_eq!(
        scalar_i64(
            &state,
            "SELECT COUNT(*) FROM request_rollups WHERE key_id = 'rk-keep'"
        )
        .await,
        0
    );
    assert_eq!(
        scalar_i64(
            &state,
            "SELECT COUNT(*) FROM request_logs WHERE request_id = 'req-bad'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn rollup_and_response_bad_rows_fail_alone_via_savepoints() {
    let (_app, state) = live_app("bulk-sp", false).await;
    exec_sql(
        &state,
        "CREATE TRIGGER fail_bad_rollup BEFORE INSERT ON request_rollups \
         WHEN NEW.key_id = 'rk-bad' BEGIN SELECT RAISE(ABORT, 'forced bad rollup'); END",
    )
    .await;
    exec_sql(
        &state,
        "CREATE TRIGGER fail_bad_resp BEFORE INSERT ON stored_responses \
         WHEN NEW.id = 'resp-bad' BEGIN SELECT RAISE(ABORT, 'forced bad response'); END",
    )
    .await;

    let doc = json!({
        "kind": "wiwi.backup",
        "version": 1,
        "rollups": {"request_rollups": []},
        "responses": {"stored_responses": []}
    });
    let mut plan = validate_backup(
        &state,
        doc.as_object().unwrap(),
        vec!["rollups".into(), "responses".into()],
    )
    .await
    .expect("plan validates");
    plan.rollups.push(rollup_row(json!(3600.0), "rk-good"));
    plan.rollups.push(rollup_row(json!(7200.0), "rk-bad"));
    plan.responses.push(
        json!({
            "id": "resp-good", "created_at": 100.0, "key_id": "k1",
            "input_json": "[]", "output_json": "{}"
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    plan.responses.push(
        json!({
            "id": "resp-bad", "created_at": 101.0, "key_id": "k1",
            "input_json": "[]", "output_json": "{}"
        })
        .as_object()
        .unwrap()
        .clone(),
    );

    let result = apply_backup(&state, &plan)
        .await
        .expect("bad rollup/response rows must not abort the pass");
    assert_eq!(result["rollups"]["written"], json!(1), "{result:?}");
    assert_eq!(result["rollups"]["failed"], json!(1), "{result:?}");
    assert_eq!(result["responses"]["written"], json!(1), "{result:?}");
    assert_eq!(result["responses"]["failed"], json!(1), "{result:?}");
    assert_eq!(
        scalar_i64(
            &state,
            "SELECT COUNT(*) FROM request_rollups WHERE key_id = 'rk-good'"
        )
        .await,
        1
    );
    assert_eq!(
        scalar_i64(
            &state,
            "SELECT COUNT(*) FROM request_rollups WHERE key_id = 'rk-bad'"
        )
        .await,
        0
    );
    assert_eq!(
        scalar_i64(
            &state,
            "SELECT COUNT(*) FROM stored_responses WHERE id = 'resp-good'"
        )
        .await,
        1
    );
    assert_eq!(
        scalar_i64(
            &state,
            "SELECT COUNT(*) FROM stored_responses WHERE id = 'resp-bad'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn users_section_error_rolls_back_whole_section_and_returns_500() {
    let (_app, state) = live_app("users-tx", false).await;
    exec_sql(
        &state,
        "CREATE TRIGGER fail_second_user BEFORE INSERT ON users \
         WHEN NEW.username = 'z-bad' BEGIN SELECT RAISE(ABORT, 'forced user integrity failure'); END",
    )
    .await;
    let doc = json!({
        "kind": "wiwi.backup",
        "version": 1,
        "users": [
            {"id": "src-1", "username": "a-good", "role": "user", "password_hash": "hash1"}
        ]
    });
    let mut plan = validate_backup(&state, doc.as_object().unwrap(), vec!["users".into()])
        .await
        .expect("plan validates");
    plan.users.push(
        json!({"id": "src-2", "username": "z-bad", "role": "admin", "password_hash": "hash2"})
            .as_object()
            .unwrap()
            .clone(),
    );

    let err = apply_backup(&state, &plan)
        .await
        .expect_err("second user failure must roll back the section");
    assert_eq!(err.status, 500);
    assert_eq!(err.etype, "api_error");
    assert!(
        err.message
            .starts_with("import failed while writing the users section:"),
        "{}",
        err.message
    );
    assert_eq!(
        scalar_i64(
            &state,
            "SELECT COUNT(*) FROM users WHERE username IN ('a-good', 'z-bad')"
        )
        .await,
        0,
        "a-good must not survive the rolled-back users transaction"
    );
}

#[tokio::test]
async fn backup_import_defaults_opencode_free_tier_cloak_true() {
    let (app, state) = live_app("oc-def", false).await;
    let doc = json!({
        "kind": "wiwi.backup",
        "version": 1,
        "deployments": [
            {"group_name": "oc-grp", "provider_name": "openai-main", "model_id": "gpt-4o-oc"}
        ]
    });
    let (status, _, _, body) =
        call(&app, Method::POST, "/admin/backup/import", Some(doc), &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let oc_deps = state.router.group("oc-grp");
    assert_eq!(oc_deps.len(), 1);
    assert!(
        oc_deps[0].opencode_free_tier_cloak,
        "imported Deployment must default opencode_free_tier_cloak to true like Python"
    );
}

#[tokio::test]
async fn backup_section_store_write_errors_propagate_not_reported_applied() {
    let (_app, state) = live_app("store-err", false).await;
    exec_sql(
        &state,
        "CREATE TRIGGER fail_alert_setting BEFORE INSERT ON settings \
         WHEN NEW.key = 'alert_rules' BEGIN SELECT RAISE(ABORT, 'forced setting write failure'); END",
    )
    .await;
    exec_sql(
        &state,
        "CREATE TRIGGER fail_alert_setting_upd BEFORE UPDATE ON settings \
         WHEN OLD.key = 'alert_rules' BEGIN SELECT RAISE(ABORT, 'forced setting write failure'); END",
    )
    .await;
    let doc = json!({
        "kind": "wiwi.backup",
        "version": 1,
        "settings": {"alert_rules": [{"metric": "spend"}]},
        "deployments": [
            {"group_name": "db-fail-grp", "provider_name": "openai-main", "model_id": "m1"}
        ]
    });
    let err = apply_backup(
        &state,
        &validate_backup(&state, doc.as_object().unwrap(), vec!["settings".into()])
            .await
            .expect("plan ok"),
    )
    .await
    .expect_err("failing set_setting must fail the backup apply");
    assert_eq!(err.status, 500);
    assert!((*state.alert_rules.read().await).is_empty());

    exec_sql(
        &state,
        "CREATE TRIGGER fail_dep_write BEFORE INSERT ON deployments \
         BEGIN SELECT RAISE(ABORT, 'forced deployment write failure'); END",
    )
    .await;
    let dep_err = apply_backup(
        &state,
        &validate_backup(&state, doc.as_object().unwrap(), vec!["deployments".into()])
            .await
            .expect("dep plan ok"),
    )
    .await
    .expect_err("failing upsert_deployment must fail backup apply");
    assert_eq!(dep_err.status, 500);
    assert!(state.router.group("db-fail-grp").is_empty());
}

// ---------------------------------------------------------------------------
// Admin handlers: store DB failure → 500, no diverged in-memory state
// ---------------------------------------------------------------------------

#[tokio::test]
async fn admin_handlers_propagate_store_errors_without_mutating_memory() {
    let (app, state) = live_app("admin-db-err", false).await;

    // put_alert_rules
    exec_sql(
        &state,
        "CREATE TRIGGER fail_alert_rules BEFORE INSERT ON settings \
         WHEN NEW.key = 'alert_rules' BEGIN SELECT RAISE(ABORT, 'forced alert_rules write failure'); END",
    )
    .await;
    exec_sql(
        &state,
        "CREATE TRIGGER fail_alert_rules_upd BEFORE UPDATE ON settings \
         WHEN OLD.key = 'alert_rules' BEGIN SELECT RAISE(ABORT, 'forced alert_rules write failure'); END",
    )
    .await;
    let (status, _, _, _) = call(
        &app,
        Method::PUT,
        "/admin/alert-rules",
        Some(json!({"rules": [{"metric": "errors"}]})),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(state.alert_rules.read().await.is_empty());
    assert!(!setting_row_exists(&state, "alert_rules").await);
    exec_sql(&state, "DROP TRIGGER fail_alert_rules").await;

    // deployment create
    exec_sql(
        &state,
        "CREATE TRIGGER fail_dep_insert BEFORE INSERT ON deployments \
         BEGIN SELECT RAISE(ABORT, 'forced deployment insert failure'); END",
    )
    .await;
    let (status, _, _, _) = call(
        &app,
        Method::POST,
        "/admin/model-groups/brand-new/deployments",
        Some(json!({"provider": "openai-main", "model_id": "gpt-4o"})),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(state.router.group("brand-new").is_empty());
    exec_sql(&state, "DROP TRIGGER fail_dep_insert").await;

    // deployment delete (default group gpt-4o has one deployment on openai-main)
    assert_eq!(state.router.group("gpt-4o").len(), 1);
    exec_sql(
        &state,
        "CREATE TRIGGER fail_dep_delete BEFORE UPDATE ON deployments \
         WHEN NEW.detached = 1 BEGIN SELECT RAISE(ABORT, 'forced deployment delete failure'); END",
    )
    .await;
    exec_sql(
        &state,
        "CREATE TRIGGER fail_dep_delete_ins BEFORE INSERT ON deployments \
         WHEN NEW.detached = 1 BEGIN SELECT RAISE(ABORT, 'forced deployment tombstone failure'); END",
    )
    .await;
    let (status, _, _, _) = call(
        &app,
        Method::DELETE,
        "/admin/model-groups/gpt-4o/deployments?provider=openai-main&model_id=gpt-4o",
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        state.router.group("gpt-4o").len(),
        1,
        "router deployment must remain when DB delete failed"
    );
}

