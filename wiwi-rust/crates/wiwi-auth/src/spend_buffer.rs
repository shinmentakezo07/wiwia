//! Port of `wiwi/auth/spend_buffer.py` — batched spend settlement for
//! virtual keys.
//!
//! Every virtual-key request used to issue two DB writes on its success path:
//! `release_budget_reservation` (give back the admission-time reservation)
//! and `update_spend` (record the real charge). At any real request rate that
//! is two writes per request against a single SQLite file, or a constant
//! write load on Postgres.
//!
//! The admission gate does not need either write to be synchronous: the cap
//! is enforced by the reservation taken in `reserve_budget` at admission, and
//! the cached `AuthInfo` carries the live total for this process. So the two
//! writes are aggregated per key and flushed on a bounded interval.
//!
//! Crash safety is the reason the reservation is *not* released here. The
//! flush issues one combined statement (`settle_spend`): if the process dies
//! before a flush, the reservation is still in the database, so headroom
//! shrinks (fails closed) until the next startup reclaims it. The buffered
//! charge itself is lost in that window: the flush interval, the per-key
//! dollar cap and the pending-request cap bound the exposure, and a key near
//! its budget is flushed synchronously. A deployment that cannot accept that
//! bounded loss should leave batching off.
//!
//! Multi-replica note: each process buffers independently, so unflushed spend
//! is invisible to a sibling for up to one flush interval. The reservation
//! remains synchronous and DB-visible, so the hard gate still holds; the
//! residual window is `interval * aggregate spend rate`. Keys close to their
//! cap are flushed synchronously to keep that window small.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::service::{AuthInfo, AuthService};

/// Port of `_Pending` — one key's aggregated charges awaiting a flush.
#[derive(Debug, Clone)]
struct Pending {
    cost: f64,
    reserved: f64,
    requests: i64,
    /// Python parity (`field(default_factory=time.monotonic)`): recorded per
    /// instance, never read by the class itself.
    #[allow(dead_code)]
    first_at: Instant,
}

impl Pending {
    fn new() -> Self {
        Pending {
            cost: 0.0,
            reserved: 0.0,
            requests: 0,
            first_at: Instant::now(),
        }
    }
}

/// Port of `SpendBuffer` — aggregate virtual-key charges and flush them in
/// one statement per key.
///
/// Lock mapping from the Python: `_flush_lock` is an asyncio.Lock held
/// across the per-key settle awaits → `tokio::sync::Mutex`; the `_pending`
/// map and the counters are touched synchronously → `std::sync::Mutex` /
/// atomics. The background task is a spawned tokio task stopped through a
/// `Notify` (the Python uses an asyncio.Event + wait_for timeout).
///
/// `charge` takes `&mut AuthInfo`: in Python the same object is shared with
/// the admission gate, so the in-place mutation updates both views at once;
/// in Rust the caller hands its owned/`Arc`-shared copy here and stores it
/// back wherever the gate reads it.
pub struct SpendBuffer {
    pub auth: Arc<AuthService>,
    pub enabled: bool,
    pub interval_s: f64,
    pub max_pending: i64,
    pub max_dollars_per_key: f64,
    pub sync_near_cap: bool,
    pending: Mutex<HashMap<String, Pending>>,
    pending_requests: AtomicI64,
    flush_lock: tokio::sync::Mutex<()>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    stop: Notify,
    stopped: AtomicBool,
    pub flushes: AtomicI64,
    pub flush_failures: AtomicI64,
    pub charges: AtomicI64,
}

impl SpendBuffer {
    /// Python defaults: `interval_s=0.25`, `max_pending=1000`,
    /// `max_dollars_per_key=1.0`, `sync_near_cap=true`.
    pub fn with_defaults(auth: Arc<AuthService>) -> Self {
        Self::new(auth, 0.25, 1000, 1.0, true)
    }

    pub fn new(
        auth: Arc<AuthService>,
        interval_s: f64,
        max_pending: i64,
        max_dollars_per_key: f64,
        sync_near_cap: bool,
    ) -> Self {
        SpendBuffer {
            auth,
            enabled: true,
            interval_s: interval_s.max(0.01),
            max_pending: max_pending.max(1),
            max_dollars_per_key: max_dollars_per_key.max(0.0),
            sync_near_cap,
            pending: Mutex::new(HashMap::new()),
            pending_requests: AtomicI64::new(0),
            flush_lock: tokio::sync::Mutex::new(()),
            task: Mutex::new(None),
            stop: Notify::new(),
            stopped: AtomicBool::new(false),
            flushes: AtomicI64::new(0),
            flush_failures: AtomicI64::new(0),
            charges: AtomicI64::new(0),
        }
    }

    // -- accounting ----------------------------------------------------------

    /// Port of `charge` — record `cost` for `info`'s key, returning the cap
    /// decision.
    ///
    /// `false` means the charge crossed `max_budget` — the caller still
    /// answers 402 for this request, exactly as the synchronous
    /// `update_spend` conditional did. The money is recorded either way: the
    /// upstream already billed it.
    pub fn charge(&self, info: &mut AuthInfo, cost: f64, reserved: f64) -> bool {
        if info.key_id == "master" {
            return true;
        }
        // A zero-cost settle can still carry a reservation to release (an
        // unpriced model, a fully cached prompt). Do not drop it.
        if cost <= 0.0 && reserved <= 0.0 {
            return true;
        }
        let recorded = info
            .max_budget
            .is_none_or(|cap| info.spend_to_date + cost <= cap);
        // Keep this process's gate exact with zero lag: admission reads
        // spend_to_date + budget_reserved from the cached object.
        info.spend_to_date += cost;
        if reserved > 0.0 {
            info.budget_reserved = (info.budget_reserved - reserved).max(0.0);
        }
        let mut pending = self.pending.lock();
        let p = pending
            .entry(info.key_id.clone())
            .or_insert_with(Pending::new);
        p.cost += cost;
        p.reserved += reserved.max(0.0);
        p.requests += 1;
        drop(pending);
        self.pending_requests.fetch_add(1, Ordering::Relaxed);
        self.charges.fetch_add(1, Ordering::Relaxed);
        // A key near its cap must not accumulate a cross-replica blind spot;
        // flush it synchronously. `record_spend` is async, so the caller
        // schedules this through [`Self::maybe_flush_near_cap`] instead of
        // blocking here.
        recorded
    }

    /// Port of `should_flush_now`.
    pub fn should_flush_now(&self, info: &AuthInfo, cost: f64) -> bool {
        // Near the cap: bound the cross-replica blind spot for a key that is
        // about to be refused anyway.
        if let Some(max_budget) = info.max_budget.filter(|_| self.sync_near_cap) {
            let remaining = max_budget - info.spend_to_date;
            if remaining <= cost.max(0.0) * 2.0 {
                return true;
            }
        }
        // Memory/staleness safety valves: a single key's batch or the total
        // number of buffered charges must not grow without bound.
        if self.max_dollars_per_key > 0.0 {
            let pending = self.pending.lock();
            if let Some(p) = pending.get(&info.key_id) {
                if p.cost >= self.max_dollars_per_key {
                    return true;
                }
            }
        }
        self.pending_requests.load(Ordering::Relaxed) >= self.max_pending
    }

    /// Port of `flush` — flush pending charges; a failure keeps them for the
    /// next attempt. `key_id = Some(k)` flushes only that key.
    pub async fn flush(&self, key_id: Option<&str>) {
        let _guard = self.flush_lock.lock().await;
        let batch: Vec<(String, Pending)> = {
            let mut pending = self.pending.lock();
            match key_id {
                Some(k) => pending
                    .remove(k)
                    .map(|p| vec![(k.to_string(), p)])
                    .unwrap_or_default(),
                None => pending.drain().collect(),
            }
        };
        if batch.is_empty() {
            return;
        }
        let mut failed: Vec<(String, Pending)> = Vec::new();
        for (kid, p) in batch {
            if let Err(e) = self.auth.settle_spend(&kid, p.cost, p.reserved).await {
                self.flush_failures.fetch_add(1, Ordering::Relaxed);
                // Python logs error=type(e).__name__; the variant name is the
                // closest equivalent here.
                let kind = match &e {
                    crate::AuthError::Invalid(_) => "Invalid",
                    crate::AuthError::Db(_) => "Db",
                };
                tracing::error!(
                    key_id = %kid,
                    cost = p.cost,
                    error = kind,
                    detail = %e,
                    "spend_flush_failed"
                );
                failed.push((kid, p));
            }
        }
        {
            let mut pending = self.pending.lock();
            if failed.is_empty() {
                self.flushes.fetch_add(1, Ordering::Relaxed);
            } else {
                // Merge back rather than overwrite: charges that arrived
                // during the await must survive.
                for (kid, p) in failed {
                    match pending.get_mut(&kid) {
                        Some(cur) => {
                            cur.cost += p.cost;
                            cur.reserved += p.reserved;
                            cur.requests += p.requests;
                        }
                        None => {
                            pending.insert(kid, p);
                        }
                    }
                }
            }
            // Charges that arrived during the awaits are already counted;
            // recomputing here is O(active keys) once per flush.
            let sum: i64 = pending.values().map(|p| p.requests).sum();
            self.pending_requests.store(sum, Ordering::Relaxed);
        }
    }

    /// Port of `maybe_flush_near_cap`.
    pub async fn maybe_flush_near_cap(&self, info: &AuthInfo, cost: f64) {
        if self.should_flush_now(info, cost) {
            self.flush(Some(&info.key_id.clone())).await;
        }
    }

    /// Port of the `pending_dollars` property.
    pub fn pending_dollars(&self) -> f64 {
        self.pending.lock().values().map(|p| p.cost).sum()
    }

    // -- lifecycle -----------------------------------------------------------

    /// Port of `start` — spawn the background flush task (no-op if running).
    pub fn start(self: &Arc<Self>) {
        let mut task = self.task.lock();
        if task.is_some() {
            return;
        }
        self.stopped.store(false, Ordering::Relaxed);
        let this = Arc::clone(self);
        *task = Some(tokio::spawn(async move {
            this.run().await;
        }));
    }

    /// Port of `_run` — flush on the interval until stopped.
    async fn run(&self) {
        let interval = Duration::from_secs_f64(self.interval_s);
        while !self.stopped.load(Ordering::Relaxed) {
            let notified = self.stop.notified();
            tokio::pin!(notified);
            tokio::select! {
                _ = tokio::time::sleep(interval) => {}
                _ = &mut notified => {
                    // the Python flushes once more inside the loop body
                    // before the while-condition re-check exits
                    let _ = self.flush(None).await;
                    break;
                }
            }
            let _ = self.flush(None).await;
        }
    }

    /// Port of `stop` — signal the task, join it (5s budget), then a final
    /// best-effort flush before the engine is disposed.
    pub async fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.stop.notify_waiters();
        let task = self.task.lock().take();
        if let Some(handle) = task {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), self.flush(None)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{AuthService, CreateKeyParams};
    use serde_json::json;

    const MASTER: &str = "master-key-test";

    async fn mem_db() -> crate::Db {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        crate::Db::Sqlite(pool)
    }

    async fn svc() -> Arc<AuthService> {
        let s = AuthService::with_defaults(mem_db().await, MASTER);
        s.startup().await.unwrap();
        Arc::new(s)
    }

    #[tokio::test]
    async fn charge_crossing_the_cap_is_still_recorded() {
        let auth = svc().await;
        let buf = SpendBuffer::with_defaults(auth);
        let mut info = crate::AuthInfo {
            key_id: "k".to_string(),
            max_budget: Some(1.0),
            spend_to_date: 0.9,
            ..Default::default()
        };
        assert!(
            !buf.charge(&mut info, 0.2, 0.0),
            "0.9 + 0.2 crosses the cap"
        );
        assert_eq!(info.spend_to_date, 1.1, "the money is recorded either way");
        assert_eq!(buf.pending_dollars(), 0.2);
    }

    #[tokio::test]
    async fn charge_for_master_is_a_noop() {
        let auth = svc().await;
        let buf = SpendBuffer::with_defaults(auth);
        let mut info = crate::AuthInfo {
            key_id: "master".to_string(),
            ..Default::default()
        };
        assert!(buf.charge(&mut info, 5.0, 0.0));
        assert_eq!(buf.pending_dollars(), 0.0);
        assert_eq!(info.spend_to_date, 0.0);
    }

    #[tokio::test]
    async fn charge_with_only_a_reservation_releases_it() {
        // A zero-cost settle can still carry a reservation to release — the
        // buffered charge is empty but the reservation must not be dropped.
        let auth = svc().await;
        let buf = SpendBuffer::with_defaults(auth);
        let mut info = crate::AuthInfo {
            key_id: "k".to_string(),
            budget_reserved: 0.5,
            ..Default::default()
        };
        assert!(buf.charge(&mut info, 0.0, 0.5));
        assert_eq!(info.budget_reserved, 0.0);
        assert_eq!(buf.pending_dollars(), 0.0);
        let (cost, reserved) = {
            let pending = buf.pending.lock();
            let p = pending.get("k").unwrap();
            (p.cost, p.reserved)
        };
        assert_eq!((cost, reserved), (0.0, 0.5));
    }

    #[tokio::test]
    async fn aggregates_and_releases_the_reservation() {
        // round 192: the DB still holds the reservation until the flush
        // (crash-safe), and one flush settles both columns.
        let auth = svc().await;
        let (plaintext, kid) = auth
            .create_key(CreateKeyParams {
                alias: "k".into(),
                max_budget: Some(json!(10.0)),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(auth.reserve_budget(&kid, 1.0).await.unwrap());
        let mut info = auth.authenticate(&plaintext).await.unwrap().unwrap();
        assert_eq!(info.budget_reserved, 1.0);

        let buf = SpendBuffer::with_defaults(auth.clone());
        assert!(buf.charge(&mut info, 2.0, 1.0));
        // The process-local gate is exact immediately.
        assert_eq!(info.spend_to_date, 2.0);
        assert_eq!(info.budget_reserved, 0.0);
        // The DB still holds the reservation until the flush (crash-safe).
        let row = auth
            .list_keys()
            .await
            .unwrap()
            .into_iter()
            .find(|k| k.id == kid)
            .unwrap();
        assert_eq!(row.budget_reserved, 1.0);
        assert_eq!(row.spend_to_date, 0.0);

        buf.flush(None).await;
        let row = auth
            .list_keys()
            .await
            .unwrap()
            .into_iter()
            .find(|k| k.id == kid)
            .unwrap();
        assert_eq!(row.budget_reserved, 0.0);
        assert_eq!(row.spend_to_date, 2.0);
        assert_eq!(buf.flushes.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn flushes_at_the_pending_limit() {
        let auth = svc().await;
        let (plaintext, kid) = auth
            .create_key(CreateKeyParams {
                alias: "k".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let buf = SpendBuffer::new(auth.clone(), 60.0, 2, 100.0, true);
        let mut info = auth.authenticate(&plaintext).await.unwrap().unwrap();
        buf.charge(&mut info, 0.01, 0.0);
        assert!(!buf.should_flush_now(&info, 0.01));
        buf.charge(&mut info, 0.01, 0.0);
        assert!(buf.should_flush_now(&info, 0.01));
        buf.maybe_flush_near_cap(&info, 0.01).await;
        assert_eq!(buf.pending_dollars(), 0.0);
        let row = auth
            .list_keys()
            .await
            .unwrap()
            .into_iter()
            .find(|k| k.id == kid)
            .unwrap();
        assert_eq!(row.spend_to_date, 0.02);
    }

    #[tokio::test]
    async fn flushes_at_the_dollar_limit() {
        let auth = svc().await;
        let (plaintext, kid) = auth
            .create_key(CreateKeyParams {
                alias: "k".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let buf = SpendBuffer::new(auth.clone(), 60.0, 1000, 1.0, true);
        let mut info = auth.authenticate(&plaintext).await.unwrap().unwrap();
        buf.charge(&mut info, 0.6, 0.0);
        assert!(!buf.should_flush_now(&info, 0.6));
        buf.charge(&mut info, 0.6, 0.0);
        assert!(buf.should_flush_now(&info, 0.6));
        buf.maybe_flush_near_cap(&info, 0.6).await;
        let row = auth
            .list_keys()
            .await
            .unwrap()
            .into_iter()
            .find(|k| k.id == kid)
            .unwrap();
        assert_eq!(row.spend_to_date, 1.2);
    }

    #[tokio::test]
    async fn near_cap_keys_flush_synchronously() {
        // sync_near_cap: remaining <= 2*cost → flush now, bounding the
        // cross-replica blind spot for a key about to be refused anyway.
        let auth = svc().await;
        let buf = SpendBuffer::with_defaults(auth);
        let info = crate::AuthInfo {
            key_id: "k".to_string(),
            max_budget: Some(1.0),
            spend_to_date: 0.9,
            ..Default::default()
        };
        assert!(buf.should_flush_now(&info, 0.2), "0.1 remaining <= 2*0.2");
        let far = crate::AuthInfo {
            key_id: "k".to_string(),
            max_budget: Some(1.0),
            spend_to_date: 0.1,
            ..Default::default()
        };
        assert!(!buf.should_flush_now(&far, 0.2));
    }

    #[tokio::test]
    async fn a_failed_flush_keeps_the_charges_for_the_next_attempt() {
        // The Python monkeypatches settle_spend to raise; the port closes the
        // underlying pool, which fails the settle the same way.
        let path = std::env::temp_dir().join(format!(
            "wiwi-auth-buff-{}.db",
            uuid::Uuid::new_v4().simple()
        ));
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .unwrap();
        // auth_svc, not svc: a local named svc would shadow the
        // module-level svc() test helper used further down.
        let auth_svc = AuthService::with_defaults(crate::Db::Sqlite(pool), MASTER);
        auth_svc.startup().await.unwrap();
        let auth = Arc::new(auth_svc);
        let (_plaintext, _kid) = auth
            .create_key(CreateKeyParams {
                alias: "k".into(),
                max_budget: Some(json!(10.0)),
                ..Default::default()
            })
            .await
            .unwrap();
        let buf = SpendBuffer::with_defaults(auth.clone());
        let mut info = auth.authenticate(&_plaintext).await.unwrap().unwrap();
        assert!(buf.charge(&mut info, 1.5, 0.0));

        // kill the database
        if let crate::Db::Sqlite(p) = &auth.db {
            p.close().await;
        }
        buf.flush(None).await;
        assert_eq!(buf.flush_failures.load(Ordering::Relaxed), 1);
        assert_eq!(buf.pending_dollars(), 1.5, "failed charges stay buffered");

        // a fresh service on a fresh DB proves the success path writes
        // through and clears the buffer
        let auth2 = svc().await;
        let (_p2, kid2) = auth2
            .create_key(CreateKeyParams {
                alias: "k".into(),
                max_budget: Some(json!(10.0)),
                ..Default::default()
            })
            .await
            .unwrap();
        let buf2 = SpendBuffer::with_defaults(auth2.clone());
        let mut info2 = auth2.authenticate(&_p2).await.unwrap().unwrap();
        assert!(buf2.charge(&mut info2, 1.5, 0.0));
        buf2.flush(None).await;
        assert_eq!(buf2.pending_dollars(), 0.0);
        let row = auth2
            .list_keys()
            .await
            .unwrap()
            .into_iter()
            .find(|k| k.id == kid2)
            .unwrap();
        assert_eq!(row.spend_to_date, 1.5);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn the_background_task_flushes_on_the_interval() {
        let auth = svc().await;
        let (plaintext, kid) = auth
            .create_key(CreateKeyParams {
                alias: "k".into(),
                max_budget: Some(json!(10.0)),
                ..Default::default()
            })
            .await
            .unwrap();
        let buf = Arc::new(SpendBuffer::new(
            auth.clone(),
            0.05,
            1000,
            1_000_000.0,
            false,
        ));
        let mut info = auth.authenticate(&plaintext).await.unwrap().unwrap();
        assert!(buf.charge(&mut info, 0.7, 0.0));
        buf.start();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let row = auth
            .list_keys()
            .await
            .unwrap()
            .into_iter()
            .find(|k| k.id == kid)
            .unwrap();
        assert_eq!(row.spend_to_date, 0.7, "the interval task flushed");
        buf.stop().await;
        // start/stop is restartable and stop is idempotent
        buf.start();
        buf.stop().await;
        buf.stop().await;
    }

    #[tokio::test]
    async fn flush_targets_one_key_when_given_an_id() {
        let auth = svc().await;
        let buf = SpendBuffer::with_defaults(auth.clone());
        let mut a = crate::AuthInfo {
            key_id: "k1".to_string(),
            ..Default::default()
        };
        let mut b = crate::AuthInfo {
            key_id: "k2".to_string(),
            ..Default::default()
        };
        buf.charge(&mut a, 1.0, 0.0);
        buf.charge(&mut b, 2.0, 0.0);
        buf.flush(Some("k1")).await;
        assert_eq!(buf.pending_dollars(), 2.0, "only k1 was flushed");
    }
}
