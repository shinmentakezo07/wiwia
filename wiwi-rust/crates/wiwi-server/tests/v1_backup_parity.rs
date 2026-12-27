//! Python-parity tests for `/v1/models`, `/v1/responses/{id}`, `/public/models`,
//! realtime usage extraction, and backup section parsing / merge semantics.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use serde_json::{json, Map, Value};
use tower::ServiceExt;

use wiwi_auth::CreateKeyParams;
use wiwi_server::app::create_app;
use wiwi_server::backup::{
    apply_backup, build_backup, default_sections, parse_import_sections, parse_sections, truthy,
    validate_backup, BuildOptions, SECTIONS,
};
use wiwi_server::routers::realtime::realtime_usage;
use wiwi_server::state::AppState;

fn unique_db(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "wiwi-v1-backup-parity-{tag}-{}-{nanos}.db",
        std::process::id()
    ));
    path.to_string_lossy().into_owned()
}

fn yaml_with_db(path: &str) -> String {
    format!(
        r#"
providers:
  - name: openai-main
    provider: openai
    base_url: https://api.openai.com/v1
    extra_headers: {{Authorization: 'Bearer hdr-secret-token', X-Team: blue}}
    keys: [{{label: main, key: 'sk-source-secret-1', weight: 1}}]
model_list:
  - model_name: gpt-4o
    wiwi_params: {{provider: openai-main, model: gpt-4o}}
  - model_name: claude-sonnet
    wiwi_params: {{provider: openai-main, model: claude-sonnet-4}}
router_settings:
  model_group_alias:
    yaml-fast: gpt-4o
general_settings:
  master_key: 'sk-master-v1-parity'
  database_url: '{path}'
"#
    )
}

async fn make_state(tag: &str) -> Arc<AppState> {
    let raw = yaml_with_db(&unique_db(tag));
    let config = wiwi_config::load_config_from_string(&raw).expect("config parses");
    let state = AppState::new(config).expect("state builds");
    state.init_db().await.expect("db initialises");
    state
}

async fn make_key(state: &AppState, alias: &str, plaintext: &str, models: Option<Value>) -> String {
    let auth = state.auth.read().await.clone().expect("auth service");
    auth.create_key(CreateKeyParams {
        alias: alias.to_string(),
        models,
        max_budget: None,
        rpm: None,
        tpm: None,
        ttl_seconds: None,
        custom_key: Some(plaintext.to_string()),
        owner_id: None,
        priority: None,
    })
    .await
    .expect("vkey created");
    let info = auth
        .authenticate(plaintext)
        .await
        .expect("auth query")
        .expect("key authenticates");
    info.key_id
}

async fn send_json(
    app: &axum::Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        b = b.header("authorization", format!("Bearer {token}"));
    }
    let req = match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.expect("router responds");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 16 << 20).await.unwrap();
    let val: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|e| panic!("JSON response expected ({e}): {bytes:?}"));
    (status, val)
}

fn obj(v: &Value) -> Map<String, Value> {
    v.as_object().cloned().expect("object")
}

// ---------------------------------------------------------------------------
// /public/models and /v1/models
// ---------------------------------------------------------------------------

#[tokio::test]
async fn public_models_has_exact_shape_and_live_aliases() {
    let state = make_state("pub").await;
    let app = create_app(state.clone());

    let (status, body) = send_json(&app, "GET", "/public/models", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let map = obj(&body);
    assert_eq!(map.len(), 2, "only groups and aliases: {body}");
    assert_eq!(body["aliases"]["yaml-fast"], json!("gpt-4o"));

    let groups = body["groups"].as_array().expect("groups list");
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["name"], json!("claude-sonnet"));
    assert_eq!(groups[1]["name"], json!("gpt-4o"));
    let dep = &groups[1]["deployments"][0];
    assert_eq!(
        dep,
        &json!({"provider": "openai-main", "type": "openai", "model_id": "gpt-4o"})
    );

    // A live admin alias update (overlay) must be reflected immediately —
    // Python mutates router.settings.model_group_alias in place.
    let mut live = state.router.effective_aliases();
    live.insert(
        "admin-alias".to_string(),
        wiwi_config::models::AliasValue::Str("gpt-4o".into()),
    );
    state.router.set_aliases(live);
    let (_, after) = send_json(&app, "GET", "/public/models", None, None).await;
    assert_eq!(after["aliases"]["admin-alias"], json!("gpt-4o"));
}

#[tokio::test]
async fn v1_models_lists_sorted_groups_and_skips_allowlist() {
    let state = make_state("v1models").await;
    // A key restricted to an unrelated model still lists all groups (model="*").
    make_key(
        &state,
        "restricted",
        "sk-restricted-vkey-parity",
        Some(json!(["some-other-model"])),
    )
    .await;
    let app = create_app(state);

    let (status, err) = send_json(&app, "GET", "/v1/models", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(err["error"]["type"], json!("authentication_error"));

    let (status, body) = send_json(
        &app,
        "GET",
        "/v1/models",
        Some("sk-restricted-vkey-parity"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "object": "list",
            "data": [
                {"id": "claude-sonnet", "object": "model", "owned_by": "wiwi"},
                {"id": "gpt-4o", "object": "model", "owned_by": "wiwi"},
            ]
        })
    );
}

// ---------------------------------------------------------------------------
// /v1/responses/{id} key scoping and 404 body
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stored_responses_are_key_scoped_with_openai_responses_404() {
    let state = make_state("resp").await;
    let owner_id = make_key(&state, "alice", "sk-alice-resp-key-parity-1", None).await;
    let _other_id = make_key(&state, "bob", "sk-bob-resp-key-parity-002", None).await;
    let store = state.response_store().await.expect("response store");

    store
        .put(
            "resp_owned_1",
            &owner_id,
            "gpt-4o",
            &[json!({"role": "user", "content": "hi"})],
            &json!({"id": "resp_owned_1", "object": "response", "output_text": "hello"}),
        )
        .await
        .expect("put response");
    store
        .put(
            "resp_expired_1",
            &owner_id,
            "gpt-4o",
            &[],
            &json!({"id": "resp_expired_1"}),
        )
        .await
        .expect("put expiring response");
    state
        .db()
        .await
        .expect("db")
        .execute(
            "UPDATE stored_responses SET created_at = 1.0 WHERE id = 'resp_expired_1'",
            &[],
        )
        .await
        .expect("backdate response");

    let app = create_app(state);

    // Foreign key: GET and DELETE both 404 with the Responses envelope, and the
    // owner's row is NOT deleted.
    for method in ["GET", "DELETE"] {
        let (status, err) = send_json(
            &app,
            method,
            "/v1/responses/resp_owned_1",
            Some("sk-bob-resp-key-parity-002"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            err,
            json!({"error": {
                "message": "response 'resp_owned_1' not found",
                "type": "not_found_error",
                "code": "not_found_error",
                "param": null,
            }})
        );
    }

    // Master key can read any key's response (Python ResponseStore rule).
    let (status, got) = send_json(
        &app,
        "GET",
        "/v1/responses/resp_owned_1",
        Some("sk-master-v1-parity"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got["output_text"], json!("hello"));

    // Expired row is 404 even for its owner.
    let (status, _) = send_json(
        &app,
        "GET",
        "/v1/responses/resp_expired_1",
        Some("sk-alice-resp-key-parity-1"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Owner deletes and gets the exact deletion body.
    let (status, deleted) = send_json(
        &app,
        "DELETE",
        "/v1/responses/resp_owned_1",
        Some("sk-alice-resp-key-parity-1"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        deleted,
        json!({"id": "resp_owned_1", "object": "response.deleted", "deleted": true})
    );
}

// ---------------------------------------------------------------------------
// realtime usage extraction
// ---------------------------------------------------------------------------

#[test]
fn realtime_usage_matches_python_extraction_rules() {
    // Top-level non-object `usage` falls back to `response.usage`.
    assert_eq!(
        realtime_usage(
            r#"{"usage": null, "response": {"usage": {"input_tokens": 10, "output_tokens": 5}}}"#
        ),
        Some((10, 5))
    );
    assert_eq!(
        realtime_usage(
            r#"{"usage": "bad", "response": {"usage": {"input_tokens": 3, "output_tokens": 4}}}"#
        ),
        Some((3, 4))
    );
    // Numeric strings and missing keys coerce like `int(x or 0)`.
    assert_eq!(
        realtime_usage(r#"{"response": {"usage": {"input_tokens": "12", "output_tokens": ""}}}"#),
        Some((12, 0))
    );
    assert_eq!(realtime_usage(r#"{"usage": {}}"#), Some((0, 0)));
    assert_eq!(
        realtime_usage(r#"{"usage": {"input_tokens": "abc"}}"#),
        None
    );
    assert_eq!(realtime_usage("not json"), None);
}

// ---------------------------------------------------------------------------
// sections / truthy parsing
// ---------------------------------------------------------------------------

#[test]
fn section_parsing_and_truthy_match_python() {
    let defaults = default_sections();
    let err = parse_sections(Some("bogus2, providers ,bogus1"), &defaults)
        .expect_err("unknown sections rejected");
    assert_eq!(err.status, 400);
    assert_eq!(err.etype, "invalid_request_error");
    assert_eq!(
        err.message,
        format!(
            "unknown backup section(s): bogus1, bogus2; valid sections are {}",
            SECTIONS.join(", ")
        )
    );

    assert_eq!(
        parse_sections(Some("prices, providers, prices"), &defaults).unwrap(),
        vec!["providers".to_string(), "prices".to_string()]
    );
    assert_eq!(
        parse_sections(Some(" , "), &defaults).unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(parse_sections(None, &defaults).unwrap(), defaults);

    // Import selection follows carried content, not the declared hint.
    let doc = obj(&json!({
        "sections": ["users"],
        "aliases": {"a": "gpt-4o"},
        "providers": [],
        "settings": {},
        "keys": null
    }));
    assert_eq!(
        parse_import_sections(None, &doc).unwrap(),
        vec!["aliases".to_string()]
    );
    let empty_doc = obj(&json!({"aliases": {}, "keys": []}));
    assert_eq!(parse_import_sections(None, &empty_doc).unwrap(), defaults);

    assert!(truthy(Some(&" YES ".to_string())));
    assert!(truthy(Some(&" On".to_string())));
    assert!(truthy(Some(&"1".to_string())));
    assert!(!truthy(Some(&"2".to_string())));
    assert!(!truthy(Some(&"true-ish".to_string())));
    assert!(!truthy(None));
}

// ---------------------------------------------------------------------------
// selected-only validation and secret-preserving merge
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unselected_invalid_sections_are_not_validated_or_applied() {
    let state = make_state("selonly").await;
    let doc = obj(&json!({
        "kind": "wiwi.backup",
        "version": 1,
        "aliases": {"merge-me": "gpt-4o"},
        "keys": [{"provider_name": "does-not-exist"}],
        "users": ["not-an-object"]
    }));
    let plan = validate_backup(&state, &doc, vec!["aliases".to_string()])
        .await
        .expect("unselected invalid sections must not reject the import");
    assert!(plan.keys.is_empty() && plan.users.is_empty());
    assert_eq!(plan.summary_counts(), obj(&json!({"aliases": 1})));

    let result = apply_backup(&state, &plan).await.expect("apply");
    let rmap = obj(&Value::Object(result.clone()));
    assert_eq!(rmap.len(), 1, "only selected section reported: {rmap:?}");
    assert_eq!(result["aliases"], json!(1));
    assert_eq!(
        state.router.effective_aliases().get("merge-me"),
        Some(&wiwi_config::models::AliasValue::Str("gpt-4o".into()))
    );
}

#[tokio::test]
async fn secretless_export_and_merge_preserve_target_secret_and_header() {
    let state = make_state("nosecret").await;
    let store = state.config_store().await.expect("config store");

    let export_opts = |include_secrets| BuildOptions {
        include_secrets,
        include_bodies: false,
        sections: vec!["providers".into(), "keys".into(), "deployments".into()],
        log_days: 0,
        log_limit: 0,
    };

    let redacted = build_backup(&state, export_opts(false))
        .await
        .expect("export");
    let prov = &redacted["providers"][0];
    let headers = prov["extra_headers"].as_object().expect("headers object");
    assert!(!headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("authorization")));
    assert_eq!(headers.get("X-Team"), Some(&json!("blue")));

    let key_row = &redacted["keys"][0];
    assert!(
        key_row.get("secret").is_none(),
        "no secret key in file: {key_row}"
    );
    assert_eq!(key_row["weight"], json!(1));

    let dep_row = &redacted["deployments"][0];
    assert!(
        dep_row.get("prompt_cache").is_none(),
        "default false prompt_cache omitted: {dep_row}"
    );

    // Rotate the target's stored key credential and provider secret header.
    let acct = state.router.provider("openai-main").expect("provider");
    acct.update_key("main", |k| {
        k.secret = "sk-target-rotated-secret".to_string();
        k.weight = 9;
    });
    store
        .add_key("openai-main", "main", "sk-target-rotated-secret", 9, true)
        .await
        .expect("db key rotated");
    let mut rotated_headers = acct.extra_headers.clone();
    rotated_headers.insert(
        "Authorization".to_string(),
        "Bearer target-rotated-header".to_string(),
    );
    let new_acct = Arc::new(wiwi_router::ProviderAccount::new(
        "openai-main",
        "openai",
        "https://api.openai.com/v1",
        acct.timeout_s,
        rotated_headers,
        acct.round_robin,
        true,
        acct.keys(),
        None,
    ));
    state.router.upsert_provider(new_acct);

    // Merge the secret-less document (weight in file is 1).
    let mut red_map = obj(&redacted);
    // Rebuild weights in the file to 2 to prove routing fields do update.
    if let Some(Value::Array(keys)) = red_map.get_mut("keys") {
        for k in keys {
            if let Some(m) = k.as_object_mut() {
                m.insert("weight".into(), json!(2));
            }
        }
    }
    let plan = validate_backup(
        &state,
        &red_map,
        vec!["providers".into(), "keys".into(), "deployments".into()],
    )
    .await
    .expect("validates");
    apply_backup(&state, &plan).await.expect("applies");

    let live_key = state
        .router
        .provider("openai-main")
        .unwrap()
        .get_key("main")
        .expect("key present");
    assert_eq!(live_key.secret, "sk-target-rotated-secret");
    assert_eq!(live_key.weight, 2);
    assert_eq!(
        store
            .get_key_secret("openai-main", "main")
            .await
            .unwrap()
            .as_deref(),
        Some("sk-target-rotated-secret")
    );

    let live_acct = state.router.provider("openai-main").unwrap();
    assert_eq!(
        live_acct
            .extra_headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer target-rotated-header")
    );
    assert_eq!(
        live_acct.extra_headers.get("X-Team").map(String::as_str),
        Some("blue")
    );
}

#[tokio::test]
async fn deployment_limits_absent_null_and_scoped_only_prices() {
    let state = make_state("limits").await;
    let store = state.config_store().await.expect("config store");

    store
        .upsert_deployment(
            "gpt-4o",
            "openai-main",
            "gpt-4o",
            1,
            Some(120),
            Some(5000),
            Some(45.0),
            Some(2048),
            Some(true),
        )
        .await
        .expect("seed limits");
    state.router.update_deployment_limits(
        "gpt-4o",
        "openai-main",
        "gpt-4o",
        Some(120),
        Some(5000),
        Some(45.0),
        Some(2048),
        true,
    );

    // Validation enforces positive limits and strict positive timeout.
    let bad_rpm = obj(&json!({
        "kind": "wiwi.backup", "version": 1,
        "deployments": [{"group_name": "gpt-4o", "provider_name": "openai-main", "model_id": "gpt-4o", "rpm": 0}]
    }));
    let err = validate_backup(&state, &bad_rpm, vec!["deployments".into()])
        .await
        .expect_err("rpm 0 rejected");
    assert_eq!(err.message, "deployments[0].rpm must be at least 1");
    let bad_timeout = obj(&json!({
        "kind": "wiwi.backup", "version": 1,
        "deployments": [{"group_name": "gpt-4o", "provider_name": "openai-main", "model_id": "gpt-4o", "timeout": 0}]
    }));
    let err = validate_backup(&state, &bad_timeout, vec!["deployments".into()])
        .await
        .expect_err("timeout 0 rejected");
    assert_eq!(err.message, "deployments[0].timeout must be greater than 0");

    // Omitted limits keep stored values; explicit null clears rpm while
    // prompt_cache null leaves prompt_cache untouched.
    let merge_doc = obj(&json!({
        "kind": "wiwi.backup", "version": 1,
        "deployments": [{"group_name": "gpt-4o", "provider_name": "openai-main", "model_id": "gpt-4o",
                         "weight": 4, "rpm": null, "prompt_cache": null}]
    }));
    let plan = validate_backup(&state, &merge_doc, vec!["deployments".into()])
        .await
        .expect("validates");
    apply_backup(&state, &plan).await.expect("applies");
    let dep = state
        .router
        .group("gpt-4o")
        .into_iter()
        .find(|d| d.provider.name == "openai-main" && d.model_id == "gpt-4o")
        .expect("deployment");
    assert_eq!(dep.rpm, None);
    assert_eq!(dep.tpm, Some(5000));
    assert_eq!(dep.timeout, Some(45.0));
    assert_eq!(dep.max_tokens, Some(2048));
    assert!(
        dep.prompt_cache,
        "null prompt_cache must not reset to false"
    );

    let db_rows = state
        .db()
        .await
        .unwrap()
        .fetch_all(
            "SELECT rpm, tpm, prompt_cache FROM deployments WHERE group_name='gpt-4o' \
             AND provider_name='openai-main' AND model_id='gpt-4o'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(db_rows.len(), 1);
    assert_eq!(db_rows[0].opt_int(0).unwrap(), None);
    assert_eq!(db_rows[0].opt_int(1).unwrap(), Some(5000));
    assert_eq!(db_rows[0].opt_int(2).unwrap(), Some(1));

    // Scope-only price entries export and import without inventing a 0-rate base row.
    store
        .upsert_price_scope(
            "scope-only-model",
            "openai",
            &obj(&json!({"input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6})),
        )
        .await
        .expect("scope price stored");
    let price_export = build_backup(
        &state,
        BuildOptions {
            include_secrets: false,
            include_bodies: false,
            sections: vec!["prices".into()],
            log_days: 0,
            log_limit: 0,
        },
    )
    .await
    .expect("price export");
    let scoped_entry = price_export["prices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["model_id"] == json!("scope-only-model"))
        .expect("scope-only model exported")
        .clone();
    assert!(scoped_entry.get("input_cost_per_token").is_none());
    assert_eq!(
        scoped_entry["providers"]["openai"]["input_cost_per_token"],
        json!(1e-6)
    );

    let target = make_state("limits-dst").await;
    let price_doc = obj(&json!({"kind": "wiwi.backup", "version": 1, "prices": [scoped_entry]}));
    let plan = validate_backup(&target, &price_doc, vec!["prices".into()])
        .await
        .expect("price validates");
    apply_backup(&target, &plan).await.expect("price applies");
    let target_store = target.config_store().await.unwrap();
    assert!(
        !target_store
            .load_prices()
            .await
            .unwrap()
            .iter()
            .any(|(m, _)| m == "scope-only-model"),
        "no 0-rate base row invented for pure scoped price"
    );
    let scopes = target_store.load_price_scopes().await.unwrap();
    assert!(scopes
        .iter()
        .any(|(m, s, _)| m == "scope-only-model" && s == "openai"));
}
