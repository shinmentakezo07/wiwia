//! Tests for the observational `RESPONSE` state machine wiring and
//! `ResponseStore` parity with Python (`wiwi/server/response_store.py`):
//! key scoping with master bypass, read-time TTL expiry (`response_state`),
//! non-positive TTL disabling expiry, and `store_responses` gating in init_db.

use std::time::Duration;

use serde_json::json;
use wiwi_auth::{Db, SqlVal};
use wiwi_core::state_machines::{response_state, RESPONSE};
use wiwi_server::state::ConfigStore;
use wiwi_server::state::{open_db, AppState, ResponseStore};

fn unique_db(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "wiwi-rs-sm-{}-{}-{nanos}.db",
        tag,
        std::process::id()
    ));
    path.to_string_lossy().into_owned()
}

async fn make_store(tag: &str, ttl_s: f64) -> ResponseStore {
    let url = format!("sqlite:{}", unique_db(tag));
    let db = open_db(&url).await.expect("open sqlite");
    // ConfigStore::startup creates the stored_responses table (same DDL list).
    let store = ConfigStore::new(db.clone());
    store.startup().await.expect("ddl");
    ResponseStore::new(db, ttl_s)
}

#[tokio::test]
async fn put_get_delete_drive_the_response_state_machine_and_key_scoping() {
    let st = make_store("lifecycle", 3600.0).await;
    let id = "resp_sm_lifecycle_unique1";
    RESPONSE.fire("delete", id); // reset tracked state baseline
    st.put(
        id,
        "key-A",
        "gpt-4o",
        &[json!({"role": "user", "content": "hi"})],
        &json!({"id": id, "output_text": "hello"}),
    )
    .await
    .expect("put");
    assert_eq!(RESPONSE.state(id), "stored");

    // Another virtual key cannot read or delete the transcript.
    assert!(st.get(id, "key-B").await.unwrap().is_none());
    assert!(!st.delete(id, "key-B").await.unwrap());
    assert_eq!(RESPONSE.state(id), "stored", "refused delete does not fire");

    // Master key can read and delete any key's stored response (Python rule).
    let got = st.get(id, "master").await.unwrap().expect("master reads");
    assert_eq!(got.key_id, "key-A");
    assert_eq!(got.output["output_text"], "hello");
    assert!(st.delete(id, "master").await.unwrap());
    assert_eq!(RESPONSE.state(id), "deleted");
    assert!(st.get(id, "master").await.unwrap().is_none());

    // Re-putting over a deleted id walks `deleted -> stored` cleanly.
    st.put(id, "key-A", "gpt-4o", &[], &json!({"ok": true}))
        .await
        .expect("re-put");
    assert_eq!(RESPONSE.state(id), "stored");
}

#[tokio::test]
async fn expiry_is_enforced_on_read_and_fires_expire() {
    let st = make_store("expiry", 0.2).await;
    let id = "resp_sm_expiry_unique2";
    st.put(id, "key-A", "m", &[], &json!({"ok": true}))
        .await
        .unwrap();
    assert_eq!(RESPONSE.state(id), "stored");
    assert!(st.get(id, "key-A").await.unwrap().is_some());

    tokio::time::sleep(Duration::from_millis(260)).await;
    assert!(
        st.get(id, "key-A").await.unwrap().is_none(),
        "expired on read"
    );
    assert_eq!(RESPONSE.state(id), "expired");

    // Deleted from an expired row is a legal `expired -> deleted` transition.
    assert!(st.delete(id, "key-A").await.unwrap());
    assert_eq!(RESPONSE.state(id), "deleted");
}

#[tokio::test]
async fn non_positive_ttl_disables_expiry_and_sweep() {
    let st = make_store("nottl", 0.0).await;
    let id = "resp_sm_notimeout_unique3";
    st.put(id, "key-A", "m", &[], &json!({"ok": true}))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(response_state(1.0, 0.0, 9e9), "stored");
    assert!(st.get(id, "key-A").await.unwrap().is_some());
    assert_eq!(st.sweep().await.unwrap(), 0);
    assert!(st.get(id, "key-A").await.unwrap().is_some());
}

#[tokio::test]
async fn init_db_honours_store_responses_and_configured_ttl() {
    let db = unique_db("off");
    let raw = format!(
        "general_settings:\n  master_key: 'sk-master-sm'\n  database_url: '{db}'\nwiwi_settings:\n  store_responses: false\n"
    );
    let cfg = wiwi_config::load_config_from_string(&raw).unwrap();
    let state = AppState::new(cfg).unwrap();
    state.init_db().await.unwrap();
    assert!(
        state.response_store().await.is_none(),
        "store_responses: false must leave response_store unset"
    );

    let raw2 = format!(
        "general_settings:\n  master_key: 'sk-master-sm'\n  database_url: '{db}'\nwiwi_settings:\n  response_store_ttl_s: 4321\n"
    );
    let cfg2 = wiwi_config::load_config_from_string(&raw2).unwrap();
    let state2 = AppState::new(cfg2).unwrap();
    state2.init_db().await.unwrap();
    let store = state2
        .response_store()
        .await
        .expect("store enabled by default");
    // 4321s TTL (not the hardcoded 3600s): backdate a row by 3700s and read it.
    store
        .put("resp_ttl_check", "master", "m", &[], &json!({"v": 1}))
        .await
        .unwrap();
    let raw_db: Db = open_db(&format!("sqlite:{db}")).await.unwrap();
    raw_db
        .execute(
            "UPDATE stored_responses SET created_at = created_at - 3700 WHERE id = :id",
            &[("id", SqlVal::text("resp_ttl_check"))],
        )
        .await
        .unwrap();
    assert!(
        store
            .get("resp_ttl_check", "master")
            .await
            .unwrap()
            .is_some(),
        "configured 4321s TTL governs expiry, not a hardcoded 3600s"
    );

    // And a short configured TTL expires it on read.
    let raw3 = format!(
        "general_settings:\n  master_key: 'sk-master-sm'\n  database_url: '{db}'\nwiwi_settings:\n  response_store_ttl_s: 60\n"
    );
    let cfg3 = wiwi_config::load_config_from_string(&raw3).unwrap();
    let state3 = AppState::new(cfg3).unwrap();
    state3.init_db().await.unwrap();
    let store3 = state3.response_store().await.unwrap();
    assert!(store3
        .get("resp_ttl_check", "master")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_sweeper_deletes_expired_rows_and_stops_cleanly() {
    let db_path = unique_db("sweeper");
    let url = format!("sqlite:{db_path}");
    let raw = format!(
        "general_settings:\n  master_key: 'sk-master-sm'\n  database_url: '{db_path}'\nwiwi_settings:\n  response_store_ttl_s: 60\n  response_store_sweep_interval_s: 0.1\n"
    );
    let cfg = wiwi_config::load_config_from_string(&raw).unwrap();
    let state = AppState::new(cfg).unwrap();
    state.init_db().await.unwrap();

    let st = state.response_store().await.unwrap();
    st.put("resp_sweep_old", "master", "m", &[], &json!({"ok": 1}))
        .await
        .unwrap();
    st.put("resp_sweep_fresh", "master", "m", &[], &json!({"ok": 2}))
        .await
        .unwrap();

    // Backdate only the first row past the 60s TTL.
    let db: Db = open_db(&url).await.unwrap();
    db.execute(
        "UPDATE stored_responses SET created_at = created_at - 3600 WHERE id = :id",
        &[("id", SqlVal::text("resp_sweep_old"))],
    )
    .await
    .unwrap();

    // Within ~400 ms (4 ticks of the 0.1s sweeper) the expired row is gone.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut gone = false;
    while tokio::time::Instant::now() < deadline {
        let row = db
            .fetch_optional(
                "SELECT COUNT(*) FROM stored_responses WHERE id = :id",
                &[("id", SqlVal::text("resp_sweep_old"))],
            )
            .await
            .unwrap()
            .expect("count row");
        let cnt = row.opt_int(0).unwrap().unwrap_or(1);
        if cnt == 0 {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        gone,
        "background sweeper must physically delete expired rows"
    );
    // Fresh row survives.
    let still = st.get("resp_sweep_fresh", "master").await.unwrap();
    assert!(still.is_some());

    state.shutdown().await;
    assert!(state.response_sweep_task.lock().is_none());
}
