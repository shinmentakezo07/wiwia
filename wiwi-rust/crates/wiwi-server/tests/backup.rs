//! Backup/restore round-trip, redaction, envelope validation, and per-row
//! failure isolation.
//!
//! Each test builds its own `AppState` over a throwaway SQLite file (the
//! project convention — no shared fixtures), so the suite can run in parallel.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use wiwi_server::backup::{
    apply_backup, build_backup, default_sections, parse_import_sections, validate_backup,
    BuildOptions, SECTIONS,
};
use wiwi_server::state::AppState;

fn unique_db(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "wiwi-backup-{tag}-{}-{nanos}.db",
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
    keys: [{{label: main, key: 'sk-test-backup-1'}}]
model_list:
  - model_name: gpt-4o
    wiwi_params: {{provider: openai-main, model: gpt-4o}}
general_settings:
  master_key: 'sk-test-master'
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

fn opts(sections: Vec<String>, include_secrets: bool, include_bodies: bool) -> BuildOptions {
    BuildOptions {
        include_secrets,
        include_bodies,
        sections,
        log_days: 0,
        log_limit: 0,
    }
}

fn all_sections() -> Vec<String> {
    SECTIONS.iter().map(|s| s.to_string()).collect()
}

fn obj(v: &Value) -> Map<String, Value> {
    v.as_object().cloned().expect("object")
}

// ---------------------------------------------------------------------------
// envelope validation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn envelope_validation_rejects_bad_documents() {
    let state = make_state("env").await;

    let bad_kind = obj(&json!({"kind": "other", "version": 1}));
    let err = validate_backup(&state, &bad_kind, default_sections())
        .await
        .expect_err("wrong kind rejected");
    assert!(
        err.message.contains("not a wiwi backup document"),
        "{}",
        err.message
    );

    let bad_version = obj(&json!({"kind": "wiwi.backup", "version": 2}));
    let err = validate_backup(&state, &bad_version, default_sections())
        .await
        .expect_err("future version rejected");
    assert!(
        err.message.contains("unsupported backup version"),
        "{}",
        err.message
    );

    // An unknown top-level key is a typo, not a future extension: reject it so
    // a misspelled section cannot silently restore nothing.
    let unknown = obj(&json!({"kind": "wiwi.backup", "version": 1, "bogus": true}));
    let err = validate_backup(&state, &unknown, default_sections())
        .await
        .expect_err("unknown key rejected");
    assert!(err.message.contains("bogus"), "{}", err.message);

    // A minimal, well-formed document validates and plans zero rows.
    let ok = obj(&json!({"kind": "wiwi.backup", "version": 1}));
    let plan = validate_backup(&state, &ok, default_sections())
        .await
        .expect("minimal document validates");
    assert!(plan.providers.is_empty());
    assert!(plan.vkeys.is_empty());
}

#[tokio::test]
async fn import_section_selection_follows_the_document() {
    let doc = obj(&json!({
        "kind": "wiwi.backup",
        "version": 1,
        "aliases": {"fast": "gpt-4o"},
        "responses": {"stored_responses": [{"id": "r1"}]}
    }));
    let chosen = parse_import_sections(None, &doc).expect("selection resolves");
    assert_eq!(chosen, vec!["aliases".to_string(), "responses".to_string()]);

    // An explicit query list overrides the document's carried sections.
    let forced = parse_import_sections(Some("aliases"), &doc).expect("selection resolves");
    assert_eq!(forced, vec!["aliases".to_string()]);
}

// ---------------------------------------------------------------------------
// redaction
// ---------------------------------------------------------------------------

#[tokio::test]
async fn oauth_settings_are_redacted_field_by_field() {
    let state = make_state("redact").await;
    let store = state.config_store().await.expect("store present");
    let record = json!({
        "access_token": "tok-secret",
        "refresh_token": "ref-secret",
        "client_secret": "client-secret",
        "email": "operator@example.test",
        "expires_at": 1234.0
    });
    store
        .set_setting("hermes_oauth:acct1", &record)
        .await
        .expect("setting stored");

    let redacted = build_backup(&state, opts(vec!["settings".into()], false, false))
        .await
        .expect("export");
    let v = &redacted["settings"]["hermes_oauth:acct1"];
    assert!(v.get("access_token").is_none(), "token leaked: {v}");
    assert!(v.get("refresh_token").is_none(), "token leaked: {v}");
    assert!(v.get("client_secret").is_none(), "secret leaked: {v}");
    assert_eq!(v["email"], json!("operator@example.test"));
    assert_eq!(v["expires_at"], json!(1234.0));
    assert_eq!(v["connected"], json!(true));
    assert_eq!(v["redacted"], json!(true));

    let full = build_backup(&state, opts(vec!["settings".into()], true, false))
        .await
        .expect("export with secrets");
    assert_eq!(
        full["settings"]["hermes_oauth:acct1"]["access_token"],
        json!("tok-secret")
    );
    assert!(full["settings"]["hermes_oauth:acct1"]
        .get("redacted")
        .is_none());
}

// ---------------------------------------------------------------------------
// round-trip
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bulk_and_identity_sections_round_trip() {
    let source = make_state("rt-src").await;
    let db = source.db().await.expect("db present");
    db.execute(
        "INSERT INTO users (id, username, password_hash, role, disabled, created_at, \
         updated_at) VALUES ('u1', 'alice', 'pbkdf2-hash', 'admin', 0, 1.0, 1.0)",
        &[],
    )
    .await
    .expect("user inserted");
    db.execute(
        "INSERT INTO vkeys (id, key_hash, key_alias, models, max_budget, spend_to_date, \
         budget_reserved, rpm, tpm, expires_at, disabled, owner_id, priority, created_at, \
         updated_at) VALUES ('vk1', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', \
         'dev-key', '[\"gpt-4o\"]', 10.0, 1.5, 0.0, 60, 1000, NULL, 0, 'u1', 'high', 2.0, 2.0)",
        &[],
    )
    .await
    .expect("vkey inserted");
    db.execute(
        "INSERT INTO request_logs (ts, request_id, surface, model_group, provider, status, \
         tok_in, tok_out, cost, was_stream, attempts) VALUES (10.0, 'req-1', 'chat', \
         'gpt-4o', 'openai-main', 200, 12, 34, 0.005, 1, '[]')",
        &[],
    )
    .await
    .expect("log inserted");
    db.execute(
        "INSERT INTO request_rollups (bucket_ts, key_id, model_group, provider, \
         serving_model, requests, errors, cost) VALUES (10.0, 'vk1', 'gpt-4o', \
         'openai-main', 'gpt-4o', 1, 0, 0.005)",
        &[],
    )
    .await
    .expect("rollup inserted");
    db.execute(
        "INSERT INTO stored_responses (id, created_at, key_id, surface, model_group, \
         input_json, output_json) VALUES ('resp_1', 3.0, 'vk1', 'responses', 'gpt-4o', \
         '[]', '{}')",
        &[],
    )
    .await
    .expect("response inserted");
    let store = source.config_store().await.expect("store present");
    store
        .upsert_price(
            "gpt-4o",
            &json!({"input_cost_per_token": 0.000001, "output_cost_per_token": 0.000002}),
        )
        .await
        .expect("price stored");

    let doc = build_backup(&source, opts(all_sections(), true, true))
        .await
        .expect("export");

    // Restore into a clean gateway.
    let target = make_state("rt-dst").await;
    let doc_map = obj(&doc);
    let sections = parse_import_sections(None, &doc_map).expect("sections resolve");
    let plan = validate_backup(&target, &doc_map, sections)
        .await
        .expect("document validates");
    let applied = apply_backup(&target, &plan).await.expect("import applies");
    assert_eq!(applied["logs"], json!(1));
    assert_eq!(applied["rollups"]["written"], json!(1));
    assert_eq!(applied["rollups"]["failed"], json!(0));
    assert_eq!(applied["responses"]["written"], json!(1));
    assert_eq!(applied["vkeys"], json!(1));
    assert_eq!(applied["users"], json!(1));

    let restored = build_backup(&target, opts(all_sections(), true, true))
        .await
        .expect("re-export");
    assert_eq!(restored["counts"]["logs"]["request_logs"], json!(1));
    assert_eq!(restored["counts"]["rollups"]["request_rollups"], json!(1));
    assert_eq!(
        restored["counts"]["responses"]["stored_responses"],
        json!(1)
    );
    assert_eq!(restored["counts"]["users"], json!(1));
    assert_eq!(restored["counts"]["vkeys"], json!(1));

    let log = &restored["logs"]["request_logs"][0];
    assert_eq!(log["request_id"], json!("req-1"));
    assert_eq!(log["cost"], json!(0.005));
    assert_eq!(log["was_stream"], json!(true));

    let vkey = &restored["vkeys"][0];
    assert_eq!(vkey["key_alias"], json!("dev-key"));
    assert_eq!(vkey["owner_id"], json!("u1"));
    assert_eq!(vkey["rpm"], json!(60));

    let user = &restored["users"][0];
    assert_eq!(user["username"], json!("alice"));
    assert_eq!(user["role"], json!("admin"));

    let price = restored["prices"]
        .as_array()
        .expect("prices list")
        .iter()
        .find(|p| p["model_id"] == json!("gpt-4o"))
        .expect("price round-tripped");
    assert_eq!(price["input_cost_per_token"], json!(1e-6));
    assert_eq!(price["output_cost_per_token"], json!(2e-6));

    // Re-applying the same document is idempotent: merge-only, no duplicates.
    let plan2 = validate_backup(&target, &doc_map, all_sections())
        .await
        .expect("re-validates");
    let again = apply_backup(&target, &plan2).await.expect("re-applies");
    assert_eq!(again["logs"], json!(0));
    assert_eq!(again["rollups"]["written"], json!(1));
    assert_eq!(again["responses"]["failed"], json!(1));
    let logs = target
        .db()
        .await
        .expect("db")
        .fetch_all("SELECT COUNT(*) FROM request_logs", &[])
        .await
        .expect("count");
    assert_eq!(logs[0].int(0).unwrap(), 1);
}

// ---------------------------------------------------------------------------
// per-row isolation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn response_rows_are_isolated_and_counted() {
    let state = make_state("iso").await;
    let db = state.db().await.expect("db present");
    db.execute(
        "INSERT INTO stored_responses (id, created_at, key_id, surface, model_group, \
         input_json, output_json) VALUES ('dup', 1.0, 'k', 'responses', 'g', '[]', '{}')",
        &[],
    )
    .await
    .expect("existing response inserted");

    let doc = obj(&json!({
        "kind": "wiwi.backup",
        "version": 1,
        "responses": {"stored_responses": [
            {"id": "dup", "created_at": 1.0, "key_id": "k", "surface": "responses",
             "model_group": "g", "input_json": "[]", "output_json": "{}"},
            {"id": "fresh", "created_at": 2.0, "key_id": "k", "surface": "responses",
             "model_group": "g", "input_json": "[]", "output_json": "{}"}
        ]}
    }));
    let sections = parse_import_sections(None, &doc).expect("sections resolve");
    assert_eq!(sections, vec!["responses".to_string()]);
    let plan = validate_backup(&state, &doc, sections)
        .await
        .expect("document validates");
    let result = apply_backup(&state, &plan).await.expect("import applies");

    // One conflict is counted and skipped; the good row still lands.
    assert_eq!(result["responses"]["written"], json!(1));
    assert_eq!(result["responses"]["failed"], json!(1));
    let rows = db
        .fetch_all("SELECT id FROM stored_responses ORDER BY id", &[])
        .await
        .expect("read back");
    assert_eq!(rows.len(), 2);
}

#[tokio::test]
async fn detached_deployment_and_alias_tombstone_are_the_only_removals() {
    let state = make_state("tomb").await;

    // Install a live alias, then null it out: a `null` entry is a tombstone.
    let set_alias = obj(&json!({
        "kind": "wiwi.backup",
        "version": 1,
        "aliases": {"fast": "gpt-4o"}
    }));
    let plan = validate_backup(&state, &set_alias, vec!["aliases".into()])
        .await
        .expect("validates");
    apply_backup(&state, &plan).await.expect("applies");
    assert!(state.router.aliases_snapshot().get("fast").is_some());

    let remove_alias = obj(&json!({
        "kind": "wiwi.backup",
        "version": 1,
        "aliases": {"fast": null}
    }));
    let plan = validate_backup(&state, &remove_alias, vec!["aliases".into()])
        .await
        .expect("validates");
    apply_backup(&state, &plan).await.expect("applies");
    assert!(state.router.aliases_snapshot().get("fast").is_none());

    // A detached deployment row removes the live deployment.
    assert!(state
        .router
        .group("gpt-4o")
        .iter()
        .any(|d| d.provider.name == "openai-main" && d.model_id == "gpt-4o"));
    let detach = obj(&json!({
        "kind": "wiwi.backup",
        "version": 1,
        "deployments": [{
            "group_name": "gpt-4o", "provider_name": "openai-main",
            "model_id": "gpt-4o", "detached": true
        }]
    }));
    let plan = validate_backup(&state, &detach, vec!["deployments".into()])
        .await
        .expect("validates");
    apply_backup(&state, &plan).await.expect("applies");
    assert!(state
        .router
        .group("gpt-4o")
        .iter()
        .all(|d| d.model_id != "gpt-4o"));
}
