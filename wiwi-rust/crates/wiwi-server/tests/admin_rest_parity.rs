//! HTTP-level parity tests for the admin REST surfaces against Python's
//! `admin_keys` / `key_admin`, `admin_providers`, `admin_pricing`,
//! `admin_users`, `admin_logs`, `admin_stats`, `admin_cache` and
//! `admin_cline_settings` contracts.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use wiwi_router::{Deployment, ProviderAccount};
use wiwi_server::app::create_app;
use wiwi_server::state::AppState;

const MASTER: &str = "sk-master-admin-rest-parity";

async fn live_state(tag: &str) -> (axum::Router, Arc<AppState>) {
    let path = std::env::temp_dir().join(format!(
        "wiwi-admin-rest-{tag}-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let raw = format!(
        "providers:\n\
         \x20 - name: openai-main\n\
         \x20   provider: openai\n\
         \x20   base_url: http://127.0.0.1:9/v1\n\
         \x20   alias_id: oai-alias\n\
         \x20   keys: [{{label: main, key: 'sk-test-openai-main-secret'}}]\n\
         model_list:\n\
         \x20 - model_name: gpt-4o\n\
         \x20   wiwi_params: {{provider: openai-main, model: gpt-4o}}\n\
         general_settings:\n\
         \x20 master_key: '{MASTER}'\n\
         \x20 database_url: '{}'\n\
         router_settings:\n\
         \x20 priority_lanes:\n\
         \x20   interactive: 0.5\n\
         \x20   bulk: 0.25\n",
        path.to_string_lossy()
    );
    let config = wiwi_config::load_config_from_string(&raw).expect("config parses");
    let state = AppState::new(config).expect("state builds");
    state.init_db().await.expect("db initialises");
    let app = create_app(state.clone());
    (app, state)
}

async fn req(
    app: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
    cookie: Option<&str>,
) -> (StatusCode, Value) {
    let mut rb = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(c) = cookie {
        rb = rb.header("cookie", format!("wiwi_session={c}"));
    } else {
        rb = rb.header("authorization", format!("Bearer {MASTER}"));
    }
    let payload = body.map(|v| v.to_string()).unwrap_or_default();
    let r = rb.body(Body::from(payload)).unwrap();
    let resp = app.clone().oneshot(r).await.expect("router responds");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 64 * 1024 * 1024).await.unwrap();
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, v)
}

fn msg(body: &Value) -> &str {
    body["error"]["message"].as_str().unwrap_or("")
}

fn etype(body: &Value) -> &str {
    body["error"]["type"].as_str().unwrap_or("")
}

async fn cookie_for(state: &Arc<AppState>, uid: &str, role: &str) -> String {
    let users = state.users.read().await.clone().expect("users service");
    wiwi_auth::sign_session(
        users.session_secret(),
        uid,
        role,
        wiwi_recovery::wall_clock() + 3600.0,
    )
}

#[tokio::test]
async fn key_generate_disable_patch_and_list_match_python() {
    let (app, _state) = live_state("keys").await;

    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/keys/generate",
        Some(json!({})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(b["key"].as_str().unwrap().len() > 10);
    assert_eq!(
        b["note"],
        json!("store this key now; it is not shown again")
    );
    let kid = b["id"].as_str().unwrap().to_string();

    for bad_models in [json!("abc"), json!(["ok", 1]), json!(123)] {
        let (st, b) = req(
            &app,
            Method::POST,
            "/admin/keys/generate",
            Some(json!({"models": bad_models})),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
        assert_eq!(etype(&b), "invalid_request_error");
        assert_eq!(msg(&b), "'models' must be a list of strings");
    }

    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/keys/generate",
        Some(json!({"priority": 3})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "'priority' must be a string");

    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/keys/generate",
        Some(json!({"priority": "unknown"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        msg(&b),
        "unknown priority lane 'unknown'; configured lanes: ['bulk', 'interactive']"
    );

    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/keys/generate",
        Some(json!({"rpm": "abc"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "rpm must be an integer");

    // Whitespace-only priority normalizes to None; max_budget 0 is a valid cap.
    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/keys/generate",
        Some(json!({"priority": "   ", "max_budget": 0, "rpm": "60"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let kid2 = b["id"].as_str().unwrap().to_string();

    // Disable default is TRUE when body omitted or `{}`.
    let (st, b) = req(
        &app,
        Method::POST,
        &format!("/admin/keys/{kid2}/disable"),
        Some(json!({})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(b, json!({"key_id": kid2, "disabled": true}));

    let (st, b) = req(
        &app,
        Method::POST,
        &format!("/admin/keys/{kid2}/disable"),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(b["disabled"], json!(true));

    let (st, b) = req(
        &app,
        Method::POST,
        &format!("/admin/keys/{kid2}/disable"),
        Some(json!({"disabled": "false"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "disabled must be a boolean");

    let (st, b) = req(
        &app,
        Method::POST,
        &format!("/admin/keys/{kid2}/disable"),
        Some(json!({"disabled": false})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(b["disabled"], json!(false));

    // Patch coerces rpm strings, strips priority, ignores unknown `note`.
    let (st, b) = req(
        &app,
        Method::PATCH,
        &format!("/admin/keys/{kid}"),
        Some(json!({"rpm": "120", "priority": " bulk ", "note": "hi"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["key"]["rpm"], json!(120.0));
    assert_eq!(b["key"]["priority"], json!("bulk"));
    assert!(b["key"].get("note").is_none());
    assert!(b["key"].get("owner_id").is_some());

    let (st, b) = req(
        &app,
        Method::PATCH,
        &format!("/admin/keys/{kid}"),
        Some(json!({"priority": "  "})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(b["key"]["priority"], Value::Null);

    let (st, b) = req(
        &app,
        Method::PATCH,
        "/admin/keys/does-not-exist",
        Some(json!({})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(etype(&b), "not_found_error");
    assert_eq!(msg(&b), "unknown key 'does-not-exist'");

    let (st, b) = req(&app, Method::GET, "/admin/keys", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(b["priority_lanes"].is_array());
    assert_eq!(b["priority_lanes"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn non_admin_key_rules_match_key_admin_service() {
    let (app, state) = live_state("keys-nonadmin").await;
    let users = state.users.read().await.clone().unwrap();
    let user = users
        .create_user("tenant-one", "password-1234")
        .await
        .unwrap();
    let cookie = cookie_for(&state, &user.id, "user").await;

    // User mints own key, cannot set priority on generate.
    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/keys/generate",
        Some(json!({"priority": "bulk"})),
        Some(&cookie),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(etype(&b), "permission_error");
    assert_eq!(msg(&b), "field 'priority' may only be set by an admin");

    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/keys/generate",
        Some(json!({"name": "mine"})),
        Some(&cookie),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let own_kid = b["id"].as_str().unwrap().to_string();

    // Owner cannot patch operator-only fields (403, not 400).
    let (st, b) = req(
        &app,
        Method::PATCH,
        &format!("/admin/keys/{own_kid}"),
        Some(json!({"max_budget": 50})),
        Some(&cookie),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(msg(&b), "field 'max_budget' may only be set by an admin");

    let (st, b) = req(
        &app,
        Method::PATCH,
        &format!("/admin/keys/{own_kid}"),
        Some(json!({"priority": "bulk"})),
        Some(&cookie),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(msg(&b), "field 'priority' may only be set by an admin");

    // Non-admin list omits owner_id.
    let (st, b) = req(&app, Method::GET, "/admin/keys", None, Some(&cookie)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(!b["keys"].as_array().unwrap().is_empty());
    assert!(b["keys"][0].get("owner_id").is_none());

    // Admin-generated (unowned) key is not the user's to disable; body is
    // still validated before the ownership check.
    let (_, ab) = req(
        &app,
        Method::POST,
        "/admin/keys/generate",
        Some(json!({})),
        None,
    )
    .await;
    let admin_kid = ab["id"].as_str().unwrap().to_string();
    let (st, b) = req(
        &app,
        Method::POST,
        &format!("/admin/keys/{admin_kid}/disable"),
        Some(json!({"disabled": "yes"})),
        Some(&cookie),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "disabled must be a boolean");

    let (st, b) = req(
        &app,
        Method::POST,
        &format!("/admin/keys/{admin_kid}/disable"),
        Some(json!({})),
        Some(&cookie),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(msg(&b), "not your key");
}

#[tokio::test]
async fn provider_crud_key_pool_rename_export_import_delete() {
    let (app, state) = live_state("providers").await;

    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/providers",
        Some(json!({"name": "p2", "provider_type": "openai", "key": "sk-p2-secret", "alias_id": "p2-alias"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["name"], json!("p2"));
    assert_eq!(b["base_url"], json!("https://api.openai.com/v1"));
    assert_eq!(b["alias_id"], json!("p2-alias"));
    assert!(b.get("provider").is_none());

    // Validation order and messages.
    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/providers",
        Some(json!({"name": "p2", "provider_type": "bogus-type", "key": "k"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(msg(&b), "provider 'p2' already exists");

    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/providers",
        Some(json!({"name": "px", "provider_type": "bogus-type", "key": "k"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "unsupported provider type 'bogus-type'");

    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/providers",
        Some(json!({"name": "px"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "name and key are required");

    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/providers",
        Some(json!({"name": "px", "key": "k"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        msg(&b),
        "base_url is required for provider type 'openai-compatible'"
    );

    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/providers",
        Some(
            json!({"name": "px", "provider_type": "openai", "key": "k", "alias_id": "openai-main"}),
        ),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(
        msg(&b),
        "alias_id 'openai-main' is the name of an existing provider — pick a different alias"
    );

    // Partial-mutation guard on patch_provider.
    let (st, _) = req(
        &app,
        Method::PATCH,
        "/admin/providers/p2",
        Some(json!({"enabled": false, "round_robin": true})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, b) = req(
        &app,
        Method::PATCH,
        "/admin/providers/p2",
        Some(json!({"enabled": true, "round_robin": "false"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "round_robin must be a boolean");
    let (_, list) = req(&app, Method::GET, "/admin/providers", None, None).await;
    let p2_view = list["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "p2")
        .unwrap()
        .clone();
    assert_eq!(p2_view["enabled"], json!(false));

    // Provider key CRUD and non-blanking secret persistence.
    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/providers/p2/keys",
        Some(json!({"label": "k2", "key": "sk-k2-secret", "weight": 3})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(b["key"]["weight"], json!(3));

    let (st, b) = req(
        &app,
        Method::PATCH,
        "/admin/providers/p2/keys/k2",
        Some(json!({"weight": "5", "enabled": false})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["key"]["weight"], json!(5));
    assert_eq!(b["key"]["enabled"], json!(false));

    let (st, b) = req(
        &app,
        Method::PATCH,
        "/admin/providers/p2/keys/k2",
        Some(json!({"weight": 9, "secret": "   "})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "secret must be a non-empty string");

    let (st, b) = req(
        &app,
        Method::PATCH,
        "/admin/providers/p2/keys/k2",
        Some(json!({"weight": 2.5})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "weight must be an integer");

    let store = state.config_store().await.unwrap();
    assert_eq!(
        store.get_key_secret("p2", "k2").await.unwrap().as_deref(),
        Some("sk-k2-secret")
    );

    // Rename preserves alias when `alias_id` is omitted, rewrites on `null`.
    let (st, b) = req(
        &app,
        Method::PATCH,
        "/admin/providers/p2",
        Some(json!({"name": "p2-renamed"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["name"], json!("p2-renamed"));
    assert_eq!(b["alias_id"], json!("p2-alias"));
    let (_, list) = req(&app, Method::GET, "/admin/providers", None, None).await;
    assert_eq!(list["alias_to_provider"]["p2-alias"], json!("p2-renamed"));

    let (st, b) = req(
        &app,
        Method::PATCH,
        "/admin/providers/p2-renamed",
        Some(json!({"alias_id": null})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(b["alias_id"], Value::Null);

    // Export/import roundtrip and whole-batch validation.
    let (st, b) = req(
        &app,
        Method::GET,
        "/admin/providers/export?provider=openai-main",
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(b["version"], json!(1));
    assert_eq!(b["providers"].as_array().unwrap().len(), 1);
    assert_eq!(
        b["providers"][0]["keys"][0]["secret"],
        json!("sk-test-openai-main-secret")
    );
    assert!(!b["providers"][0]["deployments"]
        .as_array()
        .unwrap()
        .is_empty());

    let (st, _) = req(
        &app,
        Method::GET,
        "/admin/providers/export?provider=missing-prov",
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let bad_batch = json!({"providers": [
        {"name": "imp-first", "provider_type": "openai", "keys": [{"label": "a", "secret": "s1"}]},
        {"name": "imp-second", "provider_type": "not-real", "keys": [{"label": "b", "secret": "s2"}]}
    ]});
    let (st, _) = req(
        &app,
        Method::POST,
        "/admin/providers/import",
        Some(bad_batch),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(state.router.provider("imp-first").is_none());

    let good_batch = json!({"providers": [
        {"name": "imp-ok", "provider_type": "openai", "alias_id": "imp-alias",
         "keys": [{"label": "a", "secret": "secret-one"}],
         "deployments": [{"group_name": "imp-group", "model_id": "m-imp", "weight": 4}]}
    ]});
    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/providers/import",
        Some(good_batch),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(
        b,
        json!({
            "imported_providers": 1,
            "imported_keys": 1,
            "imported_deployments": 1,
            "providers": ["imp-ok"],
        })
    );
    assert_eq!(state.router.group("imp-group").len(), 1);

    // Delete tombstones provider + cascaded deployments in DB.
    let (st, b) = req(&app, Method::DELETE, "/admin/providers/imp-ok", None, None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["deleted"], json!(true));
    assert_eq!(b["name"], json!("imp-ok"));
    assert_eq!(
        b["detached_deployments"],
        json!([{"group": "imp-group", "model_id": "m-imp"}])
    );
    assert!(state.router.provider("imp-ok").is_none());
    assert!(state.router.group("imp-group").is_empty());

    let all = store.load_all().await.unwrap();
    let prov = all["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "imp-ok")
        .expect("tombstone row present");
    assert_eq!(prov["detached"], json!(true));

    let (st, b) = req(&app, Method::DELETE, "/admin/providers/imp-ok", None, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(msg(&b), "unknown provider 'imp-ok'");
}

#[test]
fn python_round_is_half_to_even() {
    assert_eq!(wiwi_cost::py_round(0.125, 2), 0.12);
    assert_eq!(wiwi_cost::py_round(0.375, 2), 0.38);
    assert_eq!(wiwi_cost::py_round(2.675, 2), 2.67);
    assert_eq!(wiwi_cost::py_round(0.0000015, 6), 0.000002);
}

#[tokio::test]
async fn pricing_scope_validation_and_scoped_delete() {
    let (app, _state) = live_state("pricing").await;

    let (st, b) = req(
        &app,
        Method::PUT,
        "/admin/pricing/slash/model?provider=not-a-scope",
        Some(json!({"input_per_1m": 1.0, "output_per_1m": 2.0})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(etype(&b), "invalid_request_error");
    assert!(msg(&b).starts_with(
        "unknown provider scope 'not-a-scope'; expected a configured provider account or one of: "
    ));
    let after = msg(&b).split("one of: ").nth(1).unwrap();
    assert!(!after.contains("openai-main"));
    assert!(after.contains("anthropic"));

    let (st, b) = req(
        &app,
        Method::PUT,
        "/admin/pricing/slash/model?provider=openai-main",
        Some(json!({"input_per_1m": 1.5, "output_per_1m": 3.0})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["provider"], json!("openai-main"));
    assert_eq!(b["input_per_1m"], json!(1.5));
    assert!(b.get("retroactive").is_some());

    let (st, b) = req(
        &app,
        Method::DELETE,
        "/admin/pricing/slash/model?provider=openai-main",
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        b,
        json!({"deleted": true, "model_id": "slash/model", "provider": "openai-main"})
    );

    let (st, b) = req(
        &app,
        Method::DELETE,
        "/admin/pricing/slash/model?provider=openai-main",
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(b["deleted"], json!(false));
}

#[tokio::test]
async fn user_patch_last_admin_lock_and_validation() {
    let (app, state) = live_state("users").await;
    let users = state.users.read().await.clone().unwrap();
    let u1 = users
        .create_user("admin-one", "password-1234")
        .await
        .unwrap();
    let u2 = users
        .create_user("admin-two", "password-1234")
        .await
        .unwrap();
    users.patch(&u1.id, Some("admin"), None).await.unwrap();
    users.patch(&u2.id, Some("admin"), None).await.unwrap();

    let (st, b) = req(
        &app,
        Method::PATCH,
        &format!("/admin/users/{}", u1.id),
        Some(json!({"role": 123})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "role must be 'user' or 'admin'");

    let (st, b) = req(
        &app,
        Method::PATCH,
        &format!("/admin/users/{}", u1.id),
        Some(json!({"disabled": "no"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "disabled must be a boolean");

    // `disabled: null` is treated as unchanged by Python.
    let (st, b) = req(
        &app,
        Method::PATCH,
        &format!("/admin/users/{}", u1.id),
        Some(json!({"disabled": null})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["disabled"], json!(false));
    assert_eq!(b["revoked_keys"], json!(0));

    // Demote u2 -> 200, leaving u1 as the last active admin.
    let (st, _) = req(
        &app,
        Method::PATCH,
        &format!("/admin/users/{}", u2.id),
        Some(json!({"role": "user"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    for patch in [json!({"role": "user"}), json!({"disabled": true})] {
        let (st, b) = req(
            &app,
            Method::PATCH,
            &format!("/admin/users/{}", u1.id),
            Some(patch),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(msg(&b), "cannot demote or disable the last admin");
    }

    // Disabling a non-last admin expires its keys with keep_newest=0.
    let acookie = cookie_for(&state, &u2.id, "user").await;
    let (st, kb) = req(
        &app,
        Method::POST,
        "/admin/keys/generate",
        Some(json!({})),
        Some(&acookie),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{kb}");

    let (st, b) = req(
        &app,
        Method::PATCH,
        &format!("/admin/users/{}", u2.id),
        Some(json!({"disabled": true})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["disabled"], json!(true));
    assert_eq!(b["revoked_keys"], json!(1));
    assert_eq!(b["username"], json!("admin-two"));

    let (st, b) = req(
        &app,
        Method::PATCH,
        "/admin/users/u-missing",
        Some(json!({})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(msg(&b), "user not found");
}

#[tokio::test]
async fn logs_stats_cache_backup_query_validation() {
    let (app, _state) = live_state("queries").await;

    for (uri, expected) in [
        (
            "/admin/logs/requests?limit=abc",
            "limit: Input should be a valid integer, unable to parse string as an integer",
        ),
        (
            "/admin/logs/audit?limit=xyz",
            "limit: Input should be a valid integer, unable to parse string as an integer",
        ),
        (
            "/admin/stats/overview?minutes=nope",
            "minutes: Input should be a valid integer, unable to parse string as an integer",
        ),
        (
            "/admin/stats/keys-usage?hours=bad",
            "hours: Input should be a valid integer, unable to parse string as an integer",
        ),
    ] {
        let (st, b) = req(&app, Method::GET, uri, None, None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri}: {b}");
        assert_eq!(msg(&b), expected, "{uri}");
    }

    // Timeseries bucket/metric validated even when DB sink exists.
    let (st, b) = req(
        &app,
        Method::GET,
        "/admin/stats/timeseries?bucket=hour",
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "unsupported bucket 'hour'");

    let (st, b) = req(
        &app,
        Method::GET,
        "/admin/stats/timeseries?metric=cost",
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "unsupported metric 'cost'");

    let (st, b) = req(
        &app,
        Method::POST,
        "/admin/cache/invalidate?all=maybe",
        Some(json!({})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        msg(&b),
        "all: Input should be a valid boolean, unable to interpret input"
    );

    for uri in [
        "/admin/cache/invalidate",
        "/admin/cache/invalidate?all=false",
        "/admin/cache/invalidate?tag=",
    ] {
        let (st, b) = req(&app, Method::POST, uri, Some(json!({})), None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(
            msg(&b),
            "specify tag=<label>, model=<model_name>, or all=true"
        );
    }

    let (st, b) = req(
        &app,
        Method::GET,
        "/admin/backup?sections=zzz,aaa",
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(msg(&b).starts_with("unknown backup section(s): aaa, zzz; valid sections are"));

    let (st, b) = req(&app, Method::GET, "/admin/backup?log_days=abc", None, None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(msg(&b), "invalid literal for int() with base 10: 'abc'");
}

#[tokio::test]
async fn cline_defaults_apply_to_every_cline_account_and_preserve_others() {
    let (app, state) = live_state("cline").await;
    for name in ["cline-a", "cline-b"] {
        state.router.upsert_provider(Arc::new(ProviderAccount::new(
            name,
            "cline",
            "http://127.0.0.1:9/v1",
            120.0,
            HashMap::new(),
            true,
            true,
            vec![],
            None,
        )));
    }

    let (st, b) = req(
        &app,
        Method::PUT,
        "/admin/cline/settings",
        Some(json!({"default_models": ["model-x", "  model-x  "]})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(
        b,
        json!({"default_models": ["model-x"], "applied": 2, "skipped": 0})
    );
    assert_eq!(state.router.group("cline:model-x").len(), 2);

    let (st, b) = req(
        &app,
        Method::PUT,
        "/admin/cline/settings",
        Some(json!({"default_models": ["model-x"]})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        b,
        json!({"default_models": ["model-x"], "applied": 0, "skipped": 2})
    );

    // A hand-attached non-Cline deployment in the same group is left alone.
    let openai_acct = state.router.provider("openai-main").unwrap();
    state.router.add_deployment(Arc::new(Deployment::new(
        "cline:model-x",
        openai_acct,
        "model-x",
        1,
        None,
        None,
        None,
        None,
        Default::default(),
        serde_json::Map::new(),
        false,
        None,
        true,
        None,
    )));

    let (st, b) = req(
        &app,
        Method::DELETE,
        "/admin/cline/settings/default-models/model-x",
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b, json!({"deleted": "model-x", "removed_deployments": 2}));
    let remaining = state.router.group("cline:model-x");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].provider.name, "openai-main");

    let (st, b) = req(&app, Method::GET, "/admin/cline/settings", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(b, json!({"default_models": []}));
}
