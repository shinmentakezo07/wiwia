//! Port of `wiwi/logging_core/retention.py` — the background retention/cap
//! sweeper for the request log.
//!
//! `request_logs` grows without bound on a busy gateway. Two knobs bound
//! it: `log_retention_days` (age) and `log_max_rows` (count). Both roll
//! the doomed rows into `request_rollups` before deleting them, so the
//! dashboard's totals, token counts, cost and percentiles stay complete —
//! only per-request detail is dropped.
//!
//! The sweep used to run once, at startup, which meant a long-running
//! server never pruned at all. This runs it on an interval instead.
//!
//! One instance per process. [`LogRetention::start`] is idempotent and
//! [`LogRetention::stop`] is safe to call when never started, matching the
//! other `*_auto_refresh` helpers.
//!
//! The Python takes the whole `AppState`; the crate graph forbids this
//! crate depending on wiwi-server (the server depends on this crate), so
//! the port takes exactly the two things the Python reads off it: the
//! [`LoggingSubsystem`] (for the live `db_sink`, which can be unset) and a
//! settings getter closure (the knobs are re-read on every pass, so admin
//! edits at runtime take effect on the next tick, like the Python).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::task::JoinHandle;

use crate::db_sink::STALE_LOCK_S;
use crate::subsystem::LoggingSubsystem;

/// The first sweep waits a little so startup is not competing with the DB
/// for the initial burst of dashboard queries.
pub const FIRST_SWEEP_DELAY_S: f64 = 30.0;

/// Every Nth pass is forced even when this process wrote nothing: a sibling
/// on a shared database never touches our sink's dirty flag, and its rows
/// must still be pruned eventually (AUDIT #604).
pub const FORCE_EVERY_N_TICKS: u64 = 24;

/// The cross-process lock's row key in `sweep_locks`.
const LOCK_NAME: &str = "log_retention";

/// The three knobs the sweeper reads from the live config on every pass.
/// The Python reads `state.config.wiwi_settings` inside both `sweep` and
/// `_run`; the Rust server supplies a closure over its own config handle.
#[derive(Debug, Clone, Copy)]
pub struct RetentionSettings {
    pub log_retention_days: i64,
    pub log_max_rows: i64,
    pub log_prune_interval_s: f64,
}

/// Live-config accessor: called on every sweep and every interval wait.
pub type SettingsFn = Arc<dyn Fn() -> RetentionSettings + Send + Sync>;

/// Python parity: `force = self._ticks % 24 == 0` reads the counter BEFORE
/// incrementing it, so the very first pass is forced (a restart may inherit
/// rows an out-of-band writer left behind — AUDIT #604).
fn force_for_tick(tick: u64) -> bool {
    tick.is_multiple_of(FORCE_EVERY_N_TICKS)
}

/// Port of `LogRetention` — periodic rollup+prune of `request_logs`.
pub struct LogRetention {
    logs: Arc<LoggingSubsystem>,
    settings: SettingsFn,
    ticks: AtomicU64,
    task: Mutex<Option<JoinHandle<()>>>,
    /// The initial delay before the first sweep. The Python's
    /// `FIRST_SWEEP_DELAY_S` module constant is monkeypatched by the
    /// round-209 test; this field is that seam — start from
    /// [`FIRST_SWEEP_DELAY_S`].
    pub first_sweep_delay_s: f64,
}

impl LogRetention {
    pub fn new(logs: Arc<LoggingSubsystem>, settings: SettingsFn) -> Self {
        LogRetention {
            logs,
            settings,
            ticks: AtomicU64::new(0),
            task: Mutex::new(None),
            first_sweep_delay_s: FIRST_SWEEP_DELAY_S,
        }
    }

    /// Port of `start` — idempotent: a live task is left alone. (Python's
    /// `asyncio.create_task(self._run(), name="log-retention")` — tokio
    /// tasks are unnamed.)
    pub fn start(self: &Arc<Self>) {
        let mut slot = self.task.lock();
        if let Some(handle) = slot.as_ref() {
            if !handle.is_finished() {
                return;
            }
        }
        let me = Arc::clone(self);
        *slot = Some(tokio::spawn(async move { me.run().await }));
    }

    /// Port of `stop` — safe to call when never started. The task is
    /// cancelled wherever it happens to be (mid-sweep included: a crashed
    /// holder leaves a stale lock row, reclaimed by its TTL).
    pub async fn stop(&self) {
        let Some(handle) = self.task.lock().take() else {
            return;
        };
        handle.abort();
        match handle.await {
            Ok(()) => {}
            // expected: we just cancelled it
            Err(e) if e.is_cancelled() => {}
            // teardown must not raise (noqa BLE001 in the Python)
            Err(e) => tracing::warn!(error = %e, "log_retention_stop_failed"),
        }
    }

    /// Port of `_run` — the tick loop. A sweep failure is logged, never
    /// fatal; `log_prune_interval_s <= 0` disables the sweeper (it returns
    /// after one final pass).
    async fn run(self: Arc<Self>) {
        // Python waits for stop-or-timeout so a stop during the initial
        // delay exits without sweeping; here the abort in `stop()` kills
        // the sleep directly — same observable.
        tokio::time::sleep(Duration::from_secs_f64(self.first_sweep_delay_s)).await;
        loop {
            let force = force_for_tick(self.ticks.fetch_add(1, Ordering::Relaxed));
            if let Err(e) = self.sweep(force).await {
                // a sweep must never kill the task
                tracing::warn!(error = %e, "log_retention_sweep_failed");
            }
            let interval = (self.settings)().log_prune_interval_s;
            // A NaN (which pydantic rejects upstream anyway) stops the
            // sweeper instead of panicking `from_secs_f64`.
            if interval.is_nan() || interval <= 0.0 {
                return;
            }
            tokio::time::sleep(Duration::from_secs_f64(interval)).await;
        }
    }

    /// Port of `sweep` — run one retention pass: age prune, then the row cap.
    ///
    /// Order matters. Age first removes rows that are old regardless of
    /// count; the cap then trims to the newest `log_max_rows` of whatever
    /// remains. Running the cap first would roll up and delete rows the age
    /// pass was about to remove anyway — same result, but the cap's OFFSET
    /// scan would be over a larger table.
    ///
    /// The `audit_logs` table is swept too, and with a cap of its own: it
    /// was written on every admin mutation and never pruned at all, so it
    /// grew without bound (AUDIT #353).
    ///
    /// The whole pass runs under a **cross-process** lock. Two gateway
    /// processes pointed at the same database both swept it, and each
    /// rolled the same rows up — so the rollup counted every request twice
    /// and the dashboard's totals were inflated (AUDIT #354). The lock is
    /// taken on the DATABASE, not in this process, so it is effective
    /// across processes; a process that cannot take it skips the sweep
    /// rather than double-counting.
    pub async fn sweep(&self, force: bool) -> Result<(), sqlx::Error> {
        let Some(sink) = self.logs.db_sink() else {
            return Ok(());
        };
        if !force && !sink.dirty() {
            // No writes since the last successful pass: skip the whole
            // sweep, lock included. On a scale-to-zero Postgres (Neon) even
            // the lock INSERT/DELETE is a query that resets the suspend
            // timer, so an idle gateway must issue nothing at all (AUDIT
            // #604). `force` (startup pass, every 24th tick, manual call)
            // still sweeps for out-of-band writers on a shared database.
            return Ok(());
        }
        let ws = (self.settings)();

        let t0 = std::time::Instant::now();

        // `_sweep_lock`: a row in a tiny `sweep_locks` table — a Postgres
        // `pg_advisory_lock` has no SQLite equivalent, and a file lock
        // does not work for a Postgres-backed deployment with several
        // hosts. One mechanism that works on both databases is worth the
        // extra table. The lock is released by DELETING the row, so a
        // crashed process leaves a stale row rather than a held lock; the
        // stale row is reclaimed by its age (`DBSink::STALE_LOCK_S`).
        let taken = match sink.acquire_sweep_lock(LOCK_NAME, STALE_LOCK_S).await {
            Ok(taken) => taken,
            Err(e) => {
                // a lock failure must not kill the task
                let msg = format!("{e}");
                let msg: String = msg.chars().take(200).collect();
                tracing::warn!(error = %msg, "log_retention_lock_failed");
                return Ok(());
            }
        };
        if !taken {
            // A live sibling holds the row (AUDIT #354). Keep dirty and
            // retry next tick — releasing here would delete the sibling's
            // lock.
            return Ok(());
        }

        let outcome = async {
            let by_age = sink.prune_old_requests(ws.log_retention_days).await?;
            let by_cap = sink.enforce_log_cap(ws.log_max_rows).await?;
            let audit_age = sink.prune_old_audit(ws.log_retention_days).await?;
            let audit_cap = sink.enforce_audit_cap(ws.log_max_rows).await?;
            sink.set_dirty(false);
            Ok::<_, sqlx::Error>((by_age, by_cap, audit_age, audit_cap))
        }
        .await;

        // `finally:` — release is suppressed, exactly like the Python's
        // `contextlib.suppress(Exception)`.
        let _ = sink.release_sweep_lock(LOCK_NAME).await;

        let (by_age, by_cap, audit_age, audit_cap) = outcome?;
        if by_age > 0 || by_cap > 0 || audit_age > 0 || audit_cap > 0 {
            tracing::info!(
                by_age,
                by_cap,
                audit_by_age = audit_age,
                audit_by_cap = audit_cap,
                took_ms = t0.elapsed().as_millis() as i64,
                "request_logs_pruned"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_sink::{DBSink, LogDb};
    use crate::events::{now_epoch_s, LogEvent, LogStream};
    use serde_json::json;
    use sqlx::Row;

    /// The round-209 fixture shape: a subsystem wired to a fresh in-memory
    /// sink, plus the raw pool for out-of-band writes (a sibling process).
    struct Fixture {
        logs: Arc<LoggingSubsystem>,
        pool: sqlx::sqlite::SqlitePool,
    }

    async fn fixture() -> Fixture {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        let sink = DBSink::new(LogDb::sqlite(pool.clone()));
        sink.startup().await.expect("startup");
        let logs = Arc::new(LoggingSubsystem::new());
        logs.set_db_sink(Some(Arc::new(sink)));
        Fixture { logs, pool }
    }

    fn settings(retention_days: i64, max_rows: i64, interval_s: f64) -> SettingsFn {
        Arc::new(move || RetentionSettings {
            log_retention_days: retention_days,
            log_max_rows: max_rows,
            log_prune_interval_s: interval_s,
        })
    }

    fn evt(ts: f64) -> LogEvent {
        let mut e = LogEvent::new(LogStream::Request, ts);
        e.request_id = format!("r-{ts}");
        e.key_id = "k1".into();
        e.model_group = "g".into();
        e.provider = "openai".into();
        e.attempts = vec![json!({
            "status": "ok", "deployment": "g/retro-gpt",
            "model_id": "retro-gpt", "provider": "openai"
        })
        .as_object()
        .unwrap()
        .clone()];
        e
    }

    async fn count(pool: &sqlx::sqlite::SqlitePool, table: &str) -> i64 {
        let sql = format!("SELECT COUNT(*) AS n FROM {table}");
        let row = sqlx::query(&sql).fetch_one(pool).await.expect("count");
        row.get::<i64, _>("n")
    }

    #[test]
    fn every_24th_tick_is_forced() {
        assert!(force_for_tick(0), "the very first pass is forced");
        assert!(!force_for_tick(1));
        assert!(!force_for_tick(23));
        assert!(force_for_tick(24));
    }

    #[tokio::test]
    async fn first_pass_after_startup_always_sweeps_and_clears_dirty() {
        let f = fixture().await;
        let ret = Arc::new(LogRetention::new(
            Arc::clone(&f.logs),
            settings(30, 10, 0.0),
        ));
        let sink = f.logs.db_sink().expect("sink");
        assert!(sink.dirty(), "startup leaves the sink dirty");
        ret.sweep(false).await.expect("sweep");
        assert!(!sink.dirty(), "a successful pass clears the dirty flag");
    }

    /// AUDIT #604's two halves, mirroring the round-209 pair: an idle sink
    /// skips the whole sweep (a row a sibling wrote behind our back
    /// survives a non-forced pass), and a forced pass picks it up.
    #[tokio::test]
    async fn idle_sweep_skips_a_forced_pass_picks_up_out_of_band_writes() {
        let f = fixture().await;
        let ret = Arc::new(LogRetention::new(
            Arc::clone(&f.logs),
            settings(30, 10, 0.0),
        ));
        let sink = f.logs.db_sink().expect("sink");
        ret.sweep(false).await.expect("startup pass"); // the sink is now idle

        // A sibling process wrote this row: OUR dirty flag never moved.
        let old = now_epoch_s() - 100.0 * 86400.0;
        sink.write_requests(&[evt(old)]).await.expect("write");
        sink.set_dirty(false);

        ret.sweep(false).await.expect("idle sweep");
        assert_eq!(
            count(&f.pool, "request_logs").await,
            1,
            "an idle pass must not prune"
        );

        ret.sweep(true).await.expect("forced sweep");
        assert_eq!(
            count(&f.pool, "request_logs").await,
            0,
            "a forced pass prunes an out-of-band writer's rows"
        );
    }

    #[tokio::test]
    async fn sweep_after_writes_prunes_by_age_cap_and_audit() {
        let f = fixture().await;
        let ret = Arc::new(LogRetention::new(Arc::clone(&f.logs), settings(30, 2, 0.0)));
        let sink = f.logs.db_sink().expect("sink");

        let old = now_epoch_s() - 100.0 * 86400.0;
        sink.write_requests(&[evt(old), evt(old + 1.0)])
            .await
            .expect("write");
        let audit = LogEvent::new(LogStream::Audit, old);
        sink.write_audit(&audit).await.expect("audit write");

        ret.sweep(false).await.expect("sweep");
        assert_eq!(
            count(&f.pool, "request_logs").await,
            0,
            "aged rows rolled up and pruned"
        );
        assert_eq!(
            count(&f.pool, "audit_logs").await,
            0,
            "audit_logs is swept too (AUDIT #353)"
        );
        assert!(!sink.dirty());
    }

    #[tokio::test]
    async fn the_cap_trims_to_log_max_rows() {
        let f = fixture().await;
        // retention_days <= 0 keeps everything, so only the cap acts.
        let ret = Arc::new(LogRetention::new(Arc::clone(&f.logs), settings(-1, 2, 0.0)));
        let sink = f.logs.db_sink().expect("sink");

        let now = now_epoch_s();
        sink.write_requests(&[evt(now - 3.0), evt(now - 2.0), evt(now - 1.0)])
            .await
            .expect("write");

        ret.sweep(false).await.expect("sweep");
        assert_eq!(
            count(&f.pool, "request_logs").await,
            2,
            "the cap trims to log_max_rows"
        );
    }

    /// AUDIT #354: a live sibling's lock row skips the pass WITHOUT
    /// releasing (deleting the row would delete the sibling's lock) and
    /// keeps the dirty flag armed for the next tick.
    #[tokio::test]
    async fn a_sibling_holding_the_lock_skips_the_pass_and_keeps_dirty() {
        let f = fixture().await;
        let ret = Arc::new(LogRetention::new(
            Arc::clone(&f.logs),
            settings(30, 10, 0.0),
        ));
        let sink = f.logs.db_sink().expect("sink");

        let old = now_epoch_s() - 100.0 * 86400.0;
        sink.write_requests(&[evt(old)]).await.expect("write");
        assert!(sink.dirty());

        sqlx::query("INSERT INTO sweep_locks (name, ts) VALUES (?, ?)")
            .bind(LOCK_NAME)
            .bind(now_epoch_s())
            .execute(&f.pool)
            .await
            .expect("sibling lock");

        ret.sweep(false).await.expect("skipped sweep");
        assert!(sink.dirty(), "a skipped pass keeps dirty for the next tick");
        assert_eq!(
            count(&f.pool, "request_logs").await,
            1,
            "nothing was pruned"
        );
        assert_eq!(
            count(&f.pool, "sweep_locks").await,
            1,
            "a skipped pass must not release the sibling's lock"
        );

        // The sibling releases; the next pass sweeps.
        sqlx::query("DELETE FROM sweep_locks WHERE name = ?")
            .bind(LOCK_NAME)
            .execute(&f.pool)
            .await
            .expect("release");
        ret.sweep(false).await.expect("sweep");
        assert_eq!(count(&f.pool, "request_logs").await, 0);
        assert!(!sink.dirty());
    }

    /// `stop` is safe when never started; `start`+`run` do a forced first
    /// pass (tick 0) that prunes even a CLEAN sink. The round-209 test
    /// monkeypatches `FIRST_SWEEP_DELAY_S` to make the loop testable; the
    /// pub field is that seam.
    #[tokio::test]
    async fn stop_is_safe_when_never_started_and_the_first_run_pass_is_forced() {
        let f = fixture().await;
        let mut r = LogRetention::new(Arc::clone(&f.logs), settings(30, 10, 0.0));
        r.first_sweep_delay_s = 0.001;
        let ret = Arc::new(r);
        ret.stop().await; // never started: a no-op

        let sink = f.logs.db_sink().expect("sink");
        let old = now_epoch_s() - 100.0 * 86400.0;
        sink.write_requests(&[evt(old)]).await.expect("write");
        sink.set_dirty(false); // only a FORCED pass can prune this now

        ret.start();
        // interval 0 -> the loop exits after the single forced pass.
        tokio::time::sleep(Duration::from_millis(100)).await;
        ret.stop().await;
        assert_eq!(
            count(&f.pool, "request_logs").await,
            0,
            "the tick-0 pass is forced, so it sweeps even a clean sink"
        );
    }

    #[tokio::test]
    async fn start_is_idempotent_while_running() {
        let f = fixture().await;
        let ret = Arc::new(LogRetention::new(
            Arc::clone(&f.logs),
            settings(30, 10, 1.0),
        ));
        ret.start();
        ret.start(); // a live task is left alone
        ret.stop().await;
    }
}
