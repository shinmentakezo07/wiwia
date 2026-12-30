//! Port of tests/test_fix_round110.py — journal owner-record write failure
//! must fail the #67 replay gate closed (AUDIT #317): a lost owner write keeps
//! the in-memory intent so the owner is still recognised and everyone else is
//! denied; legacy journals with no intent stay readable.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use wiwi_streaming::{JournalStore, StreamJournal};

const VICTIM: &str = "0d76f7149cb048dc";

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("wiwi-streaming-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    fn join(&self, seg: &str) -> PathBuf {
        self.0.join(seg)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn store(tag: &str) -> (TempDir, JournalStore) {
    let tmp = TempDir::new(tag);
    let s = JournalStore::new(tmp.join("journals"), 600.0, 1_048_576);
    (tmp, s)
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// The replay-gate predicate from server/app.py:1463-1468.
fn gate(store: &JournalStore, request_id: &str, caller_kid: &str) -> bool {
    match store.owner_of(request_id) {
        None => true,
        Some(jowner) => caller_kid == jowner || (jowner == "master" && caller_kid == "master"),
    }
}

/// Simulates the owner-record write being lost (ENOSPC): open() has recorded
/// the in-memory intent, but the on-disk owner line never landed.
async fn open_with_lost_owner_write(
    store: &JournalStore,
    request_id: &str,
    key_id: &str,
) -> Arc<StreamJournal> {
    let j = store.open(request_id, Some(key_id)).await;
    std::fs::write(store.path_for(request_id), b"").unwrap();
    j
}

#[tokio::test]
async fn test_owner_write_failure_does_not_open_the_gate_to_other_keys() {
    let (_tmp, store) = store("r110-open");
    let j = open_with_lost_owner_write(&store, VICTIM, "kid-A").await;
    j.append(1, b"data: SECRET-FROM-KEY-A\n\n", false, None)
        .await
        .unwrap();
    j.finish(1).await.unwrap();

    assert!(
        !gate(&store, VICTIM, "kid-B"),
        "a failed owner write must fail closed, not open"
    );
    assert!(!gate(&store, VICTIM, "master"));
    assert!(!gate(&store, VICTIM, "kid-anything-else"));
}

#[tokio::test]
async fn test_owner_write_failure_still_allows_the_real_owner() {
    let (_tmp, store) = store("r110-owner");
    let _j = open_with_lost_owner_write(&store, VICTIM, "kid-A").await;
    assert!(gate(&store, VICTIM, "kid-A"));
}

#[tokio::test]
async fn test_healthy_owner_write_is_unchanged() {
    let (_tmp, store) = store("r110-healthy");
    let j = store.open(VICTIM, Some("kid-A")).await;
    j.append(1, b"data: a\n\n", false, None).await.unwrap();
    j.finish(1).await.unwrap();

    assert_eq!(store.owner_of(VICTIM).as_deref(), Some("kid-A"));
    assert!(gate(&store, VICTIM, "kid-A"));
    assert!(!gate(&store, VICTIM, "kid-B"));
    assert!(!gate(&store, VICTIM, "master"));
}

#[tokio::test]
async fn test_legacy_journal_with_no_intent_stays_readable() {
    let (_tmp, store) = store("r110-legacy");
    let j = store.open(VICTIM, None).await;
    j.append(1, b"data: legacy\n\n", false, None).await.unwrap();
    j.finish(1).await.unwrap();
    store.release(VICTIM);

    assert!(store.owner_of(VICTIM).is_none());
    assert!(
        gate(&store, VICTIM, "kid-anyone"),
        "pre-scoping journals must stay replayable after a restart"
    );
}

#[tokio::test]
async fn test_intent_outlives_release_and_is_reclaimed_by_sweep() {
    let (_tmp, store) = store("r110-intent");
    let _j = open_with_lost_owner_write(&store, VICTIM, "kid-A").await;
    store.release(VICTIM); // sync — it just drops the active entry

    assert!(
        store.has_owner_intent(VICTIM),
        "a finished journal is still replayable, so it still needs its gate"
    );
    assert!(!gate(&store, VICTIM, "kid-B"));

    // Sweep past the TTL reclaims it, keeping the map bounded by the journals
    // actually on disk.
    store
        .sweep_async(Some(now_secs() + store.ttl_s() + 1.0))
        .await;
    assert!(!store.has_owner_intent(VICTIM));
}

#[tokio::test]
async fn test_sweep_never_mutates_intent_off_the_event_loop() {
    let (_tmp, store) = store("r110-syncsweep");
    let j = store.open(VICTIM, Some("kid-A")).await;
    j.append(1, b"data: a\n\n", false, None).await.unwrap();
    j.finish(1).await.unwrap();
    store.release(VICTIM);

    store.sweep(Some(now_secs() + store.ttl_s() + 1.0)); // sync entry point

    assert!(
        store.has_owner_intent(VICTIM),
        "sync sweep reclaimed an intent; the async path owns that mutation"
    );
    assert!(!gate(&store, VICTIM, "kid-B"));
}

#[tokio::test]
async fn test_sweep_async_reclaims_only_unlinked_intents() {
    let (_tmp, store) = store("r110-sweepasync");
    let live = "aaaaaaaaaaaaaaaa";
    let stale = "bbbbbbbbbbbbbbbb";
    let _live_j = store.open(live, Some("kid-A")).await;
    let old = store.open(stale, Some("kid-B")).await;
    old.append(1, b"data: b\n\n", false, None).await.unwrap();
    old.finish(1).await.unwrap();
    store.release(stale);

    // Age only the stale journal past the TTL.
    let p = store.path_for(stale);
    let old_ts = SystemTime::now() - Duration::from_secs(7200);
    let f = std::fs::File::open(&p).unwrap();
    f.set_times(
        std::fs::FileTimes::new()
            .set_accessed(old_ts)
            .set_modified(old_ts),
    )
    .unwrap();

    store.sweep_async(None).await;

    assert!(!store.has_owner_intent(stale));
    assert!(store.has_owner_intent(live));
    assert!(!gate(&store, live, "kid-B"));
}
