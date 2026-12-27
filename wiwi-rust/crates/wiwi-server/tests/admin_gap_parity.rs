//! Parity tests for backup transactions / store error propagation / Cline
//! defaults, admin 405 & persistence behavior, Cline OAuth grant persistence
//! failures, and `/v1/realtime` plain-HTTP scope behavior.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use base64::Engine as _;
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
         \x20 - name: cline-main\n\
         \x20   provider: cline\n\
         \x20   base_url: https://api.cline.bot/v1\n\
         \x20   keys: [{{label: k1, key: 'sk-cline-pool-original'}}]\n\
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
// Backup bulk transactions, SAVEPOINTs, users transaction & cline defaults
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
async fn cline_default_models_reconciled_via_route_and_cloak_defaults_true() {
    let (app, state) = live_app("cline-def", false).await;
    let doc = json!({
        "kind": "wiwi.backup",
        "version": 1,
        "settings": {"cline_settings:default_models": ["glm-5.2", "sonnet-4"]},
        "deployments": [
            {"group_name": "oc-grp", "provider_name": "openai-main", "model_id": "gpt-4o-oc"}
        ]
    });
    // `deployments` and `settings` are both selected here, matching the console.
    let (status, _, _, body) =
        call(&app, Method::POST, "/admin/backup/import", Some(doc), &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.get("cline_default_models").is_none(),
        "route must pop cline_default_models before serializing: {body}"
    );
    assert_eq!(body["settings"], json!(1), "{body}");

    for mid in ["glm-5.2", "sonnet-4"] {
        let g = format!("cline:{mid}");
        let deps = state.router.group(&g);
        assert_eq!(deps.len(), 1, "expected deployment in {g}");
        assert_eq!(deps[0].provider.name, "cline-main");
        assert_eq!(deps[0].model_id, mid);
    }

    let oc_deps = state.router.group("oc-grp");
    assert_eq!(oc_deps.len(), 1);
    assert!(
        oc_deps[0].opencode_free_tier_cloak,
        "imported Deployment must default opencode_free_tier_cloak to true like Python"
    );

    // Direct `apply_backup` puts the key in `result` when settings is selected,
    // and omits it when settings was deselected after planning.
    let mut plan = validate_backup(
        &state,
        json!({
            "kind": "wiwi.backup", "version": 1,
            "settings": {"cline_settings:default_models": ["m-x"]}
        })
        .as_object()
        .unwrap(),
        vec!["settings".into()],
    )
    .await
    .expect("settings plan");
    let res = apply_backup(&state, &plan).await.expect("apply settings");
    assert_eq!(res["cline_default_models"], json!(["m-x"]));

    plan.sections = vec!["aliases".into()];
    let res2 = apply_backup(&state, &plan)
        .await
        .expect("apply aliases only");
    assert!(res2.get("cline_default_models").is_none(), "{res2:?}");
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

// ---------------------------------------------------------------------------
// Cline OAuth grant persistence failures
// ---------------------------------------------------------------------------

fn cline_code(access: &str, refresh: &str) -> String {
    let payload = json!({
        "accessToken": access,
        "refreshToken": refresh,
        "expiresAt": "2030-01-01T00:00:00Z",
        "email": "dev@example.com"
    });
    base64::engine::general_purpose::STANDARD.encode(payload.to_string())
}

async fn pool_key_secret(state: &AppState, provider: &str, label: &str) -> String {
    state
        .router
        .provider(provider)
        .expect("provider exists")
        .get_key(label)
        .expect("key exists")
        .secret
}

#[tokio::test]
async fn cline_connect_and_disconnect_abort_on_grant_db_failure() {
    let (app, state) = live_app("cline-grant", false).await;
    let code1 = cline_code("cline-access-token-one", "refresh-one");

    // Control: healthy DB persists record then updates pool key.
    let (status, _, _, body) = call(
        &app,
        Method::POST,
        "/admin/cline/oauth/connect",
        Some(json!({"provider": "cline-main", "code": code1})),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        pool_key_secret(&state, "cline-main", "k1").await,
        "cline-access-token-one"
    );
    assert!(setting_row_exists(&state, "cline_oauth:cline-main").await);

    // Now make settings writes fail: the new single-use grant must NOT land on
    // pool keys or report 200 when its record was never persisted.
    // Avoid `:` inside SQL string literals: `Db::execute` scans raw SQL for
    // `:name` bind markers without skipping string literals.
    exec_sql(
        &state,
        "CREATE TRIGGER fail_cline_grant BEFORE INSERT ON settings \
         WHEN substr(NEW.key, 1, 11) = 'cline_oauth' BEGIN SELECT RAISE(ABORT, 'forced grant write failure'); END",
    )
    .await;
    exec_sql(
        &state,
        "CREATE TRIGGER fail_cline_grant_upd BEFORE UPDATE ON settings \
         WHEN substr(OLD.key, 1, 11) = 'cline_oauth' BEGIN SELECT RAISE(ABORT, 'forced grant write failure'); END",
    )
    .await;
    let code2 = cline_code("cline-access-token-two", "refresh-two");
    let (status, _, _, _) = call(
        &app,
        Method::POST,
        "/admin/cline/oauth/connect",
        Some(json!({"provider": "cline-main", "code": code2})),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        pool_key_secret(&state, "cline-main", "k1").await,
        "cline-access-token-one",
        "pool key must not be overwritten when the grant record failed to persist"
    );

    // Browser callback path: same rule — DB failure aborts before pool writes.
    state.oauth_pending.write().await.insert(
        "cb-state-1".to_string(),
        json!({
            "provider": "cline-main",
            "return_path": "/console/oauth",
            "created_at": wiwi_recovery::wall_clock(),
            "ttl_s": 600.0
        }),
    );
    let cb_uri = format!("/cline/oauth/callback?code={}&state=cb-state-1", code2);
    let (status, _, _, _) = call(&app, Method::GET, &cb_uri, None, &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        pool_key_secret(&state, "cline-main", "k1").await,
        "cline-access-token-one"
    );

    // Disconnect: failing `delete_setting` must abort before reporting success.
    exec_sql(
        &state,
        "CREATE TRIGGER fail_cline_grant_del BEFORE DELETE ON settings \
         WHEN substr(OLD.key, 1, 11) = 'cline_oauth' BEGIN SELECT RAISE(ABORT, 'forced grant delete failure'); END",
    )
    .await;
    let (status, _, _, _) = call(
        &app,
        Method::DELETE,
        "/admin/cline/oauth/disconnect",
        Some(json!({"provider": "cline-main"})),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(setting_row_exists(&state, "cline_oauth:cline-main").await);
}
