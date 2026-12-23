//! Port of 'wiwi/logging_core/subsystem.py' — the logging subsystem:
//! in-memory queues + background workers + sinks.
//!
//! Three streams never mix (docs/CORE.md section 4):
//!   request -> DBSink (batched) + SSE broadcast
//!   proxy   -> stdout JSON (tracing here) + SSE broadcast
//!   audit   -> synchronous DB write
//! Nothing here ever blocks a response; the DB sink degrades to
//! drop+count when slow.
//!
//! Lock/queue mapping from the Python: asyncio.Queue(maxsize=N) becomes
//! tokio mpsc channels; the pumps drain up to 200 per emit like the
//! Python; the None sentinel terminates a pump exactly as put_nowait(None)
//! does; structlog's level dispatch becomes tracing.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::db_sink::DBSink;
use crate::events::{now_epoch_s, LogEvent, LogStream, ProxyLevel};

pub const REQUEST_QUEUE_SIZE: usize = 50_000;
pub const PROXY_QUEUE_SIZE: usize = 10_000;

/// Fields that hold full prompt/response text when
/// store_prompts_in_spend_logs is enabled. They are stripped from the
/// in-memory ring buffer + SSE broadcast copy to prevent RAM bloat (up to
/// 500 full LLM responses held in the ring), while still being persisted
/// to the DB by the DBSink which receives the original unstripped event
/// from the batch.
/// Port of _lightweight_copy — a copy with heavy prompt/response bodies
/// set to None. The DB write path receives the ORIGINAL event from the
/// batch, so prompt logging still works when enabled; this copy is only
/// used for the in-memory ring and live SSE fan-out.
fn lightweight_copy(evt: &LogEvent) -> LogEvent {
    if evt.request_body.is_none() && evt.response_body.is_none() {
        return evt.clone(); // already lightweight
    }
    let mut e = evt.clone();
    e.request_body = None;
    e.response_body = None;
    e
}

/// One broadcast frame, encoded ONCE per published event (the frame is
/// identical for every subscriber; encoding inside each client's render
/// loop did the same work N times for N connected consoles).
pub struct BroadcastItem {
    pub seq: u64,
    pub stream: LogStream,
    pub frame: Arc<Vec<u8>>,
}

/// A live subscription handle; unsubscribe by id.
pub struct Subscription {
    pub id: u64,
    pub rx: mpsc::Receiver<BroadcastItem>,
}

struct SseInner {
    seq: u64,
    next_id: u64,
    subs: HashMap<LogStream, Vec<(u64, mpsc::Sender<BroadcastItem>)>>,
    rings: HashMap<LogStream, VecDeque<(u64, LogEvent)>>,
}

/// Port of SSEBroadcastSink — fan-out to admin SSE clients, with a ring
/// buffer per stream for Last-Event-ID replay.
pub struct SSEBroadcastSink {
    ring_size: usize,
    inner: parking_lot::Mutex<SseInner>,
}

impl Default for SSEBroadcastSink {
    fn default() -> Self {
        Self::new(500)
    }
}

impl SSEBroadcastSink {
    pub fn new(ring_size: usize) -> Self {
        SSEBroadcastSink {
            ring_size,
            inner: parking_lot::Mutex::new(SseInner {
                seq: 0,
                next_id: 1,
                subs: HashMap::new(),
                rings: HashMap::new(),
            }),
        }
    }

    /// Port of subscribe — a bounded (1000) queue per admin console.
    pub async fn subscribe(&self, stream: LogStream) -> Subscription {
        let (tx, rx) = mpsc::channel(1000);
        let mut inner = self.inner.lock();
        let id = inner.next_id;
        inner.next_id += 1;
        inner.subs.entry(stream).or_default().push((id, tx));
        Subscription { id, rx }
    }

    /// Port of unsubscribe — remove one console's queue.
    pub async fn unsubscribe(&self, stream: LogStream, id: u64) {
        let mut inner = self.inner.lock();
        if let Some(list) = inner.subs.get_mut(&stream) {
            list.retain(|(sid, _)| *sid != id);
        }
    }

    /// Port of replay — the ring entries past last_event_id (a snapshot
    /// under the lock, so a concurrent publish cannot mutate the deque
    /// while we iterate it).
    pub async fn replay(&self, stream: LogStream, last_event_id: u64) -> Vec<(u64, LogEvent)> {
        self.inner
            .lock()
            .rings
            .entry(stream)
            .or_default()
            .iter()
            .filter(|(i, _)| *i > last_event_id)
            .cloned()
            .collect()
    }

    /// Port of replay_cursor — resolve a client `Last-Event-ID` against THIS
    /// process's sequence counter. `seq` restarts from 0 on every restart, so
    /// a cursor ahead of `seq` (stale pre-restart cursor or bogus header)
    /// resets to 0 rather than muting all future live frames (AUDIT #686).
    pub async fn replay_cursor(
        &self,
        stream: LogStream,
        last_event_id: u64,
    ) -> (u64, Vec<(u64, LogEvent)>) {
        let inner = self.inner.lock();
        let cursor = if last_event_id <= inner.seq {
            last_event_id
        } else {
            0
        };
        let items = inner
            .rings
            .get(&stream)
            .into_iter()
            .flatten()
            .filter(|(i, _)| *i > cursor)
            .cloned()
            .collect();
        (cursor, items)
    }

    /// Port of publish — store a lightweight copy (request stream) in the
    /// ring, then fan the encoded frame out to subscribers. A slow admin
    /// client (full queue) is dropped, not backpressured.
    pub async fn publish(&self, stream: LogStream, event: &LogEvent) {
        let ring_evt = if stream == LogStream::Request {
            lightweight_copy(event)
        } else {
            event.clone()
        };
        let (seq, subs) = {
            let mut inner = self.inner.lock();
            inner.seq += 1;
            let seq = inner.seq;
            let ring = inner.rings.entry(stream).or_default();
            ring.push_back((seq, ring_evt.clone()));
            while ring.len() > self.ring_size {
                ring.pop_front();
            }
            (seq, inner.subs.entry(stream).or_default().clone())
        };
        let frame = Arc::new(encode_sse(seq, &ring_evt));
        for (id, tx) in subs {
            let _ = tx.try_send(BroadcastItem {
                seq,
                stream,
                frame: Arc::clone(&frame),
            });
            let _ = id;
        }
    }
}

/// Port of RequestTotals — process-lifetime monotonic totals over the
/// request stream.
///
/// Prometheus counters must not be derived from the 500-event ring: every
/// eviction would read as a counter reset, so rate()/increase() returned
/// negative or wildly wrong values (AUDIT #180). These totals are
/// accumulated as each request event is accepted; the per-scrape-only
/// families stay window-derived and are declared gauge/summary, which is
/// what the ring can honestly serve.
#[derive(Debug, Default, Clone)]
pub struct RequestTotals {
    pub requests: i64,
    pub tok_in: i64,
    pub tok_out: i64,
    pub tok_cached: i64,
    pub tok_cache_creation: i64,
    pub tok_reasoning: i64,
    pub cost: f64,
    pub cache_hits: i64,
    pub response_cache_hits: i64,
    pub usage_estimated: i64,
    pub stream_errors: i64,
}

impl RequestTotals {
    /// Fold one served request event into the lifetime totals.
    pub fn add(&mut self, evt: &LogEvent) {
        self.requests += 1;
        self.tok_in += evt.tok_in;
        self.tok_out += evt.tok_out;
        self.tok_cached += evt.tok_cached;
        self.tok_cache_creation += evt.tok_cache_creation;
        self.tok_reasoning += evt.tok_reasoning;
        self.cost += evt.cost;
        if evt.cache_hit || evt.tok_cached > 0 {
            self.cache_hits += 1;
        }
        if evt.response_cache_hit {
            self.response_cache_hits += 1;
        }
        if evt.usage_estimated {
            self.usage_estimated += 1;
        }
        if evt.status >= 500 && evt.was_stream {
            self.stream_errors += 1;
        }
    }
}

/// Port of LoggingSubsystem.
///
/// The counters are one per stream and per loss mode, kept apart because
/// the causes (and the operator's remedy) differ: a queue-full drop means
/// the log pipeline is saturated, while a failed write means the DB is
/// unavailable while the requests themselves succeeded.
/// dropped_log_events() sums them for one "is anything being lost?" alert.
pub struct LoggingSubsystem {
    pub sse: SSEBroadcastSink,
    request_tx: mpsc::Sender<Option<LogEvent>>,
    request_rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Option<LogEvent>>>>,
    proxy_tx: mpsc::Sender<Option<LogEvent>>,
    proxy_rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Option<LogEvent>>>>,
    pub dropped_request_logs: AtomicI64,
    pub failed_request_log_writes: AtomicI64,
    pub dropped_proxy_logs: AtomicI64,
    pub failed_audit_log_writes: AtomicI64,
    pub totals: Mutex<RequestTotals>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    db_sink: RwLock<Option<Arc<DBSink>>>,
}

impl Default for LoggingSubsystem {
    fn default() -> Self {
        Self::new()
    }
}

impl LoggingSubsystem {
    pub fn new() -> Self {
        let (rtx, rrx) = mpsc::channel(REQUEST_QUEUE_SIZE);
        let (ptx, prx) = mpsc::channel(PROXY_QUEUE_SIZE);
        LoggingSubsystem {
            sse: SSEBroadcastSink::default(),
            request_tx: rtx,
            request_rx: Arc::new(tokio::sync::Mutex::new(rrx)),
            proxy_tx: ptx,
            proxy_rx: Arc::new(tokio::sync::Mutex::new(prx)),
            dropped_request_logs: AtomicI64::new(0),
            failed_request_log_writes: AtomicI64::new(0),
            dropped_proxy_logs: AtomicI64::new(0),
            failed_audit_log_writes: AtomicI64::new(0),
            totals: Mutex::new(RequestTotals::default()),
            tasks: Mutex::new(Vec::new()),
            db_sink: RwLock::new(None),
        }
    }

    /// Every log event lost on any stream, by any loss mode.
    pub fn dropped_log_events(&self) -> i64 {
        self.dropped_request_logs.load(Ordering::Relaxed)
            + self.failed_request_log_writes.load(Ordering::Relaxed)
            + self.dropped_proxy_logs.load(Ordering::Relaxed)
            + self.failed_audit_log_writes.load(Ordering::Relaxed)
    }

    pub fn set_db_sink(&self, sink: Option<Arc<DBSink>>) {
        *self.db_sink.write() = sink;
    }

    pub fn db_sink(&self) -> Option<Arc<DBSink>> {
        self.db_sink.read().clone()
    }

    // -- producers (called from the request path; never block) ----------------

    /// Port of log_request — accumulate the process-lifetime totals at
    /// accept time, BEFORE the queue can drop the event: a Prometheus
    /// counter must count what the gateway served, not what survived the
    /// ring buffer (AUDIT #180).
    pub fn log_request(&self, event: LogEvent) {
        self.totals.lock().add(&event);
        if self.request_tx.try_send(Some(event)).is_err() {
            self.dropped_request_logs.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Port of log_proxy — enqueue a proxy event, then emit to the logger
    /// at the event's own level (structlog's getattr dispatch).
    pub fn log_proxy(
        &self,
        level: ProxyLevel,
        message: impl Into<String>,
        request_id: impl Into<String>,
    ) {
        let message = message.into();
        let request_id = request_id.into();
        let mut evt = LogEvent::new(LogStream::Proxy, now_epoch_s());
        evt.level = level;
        evt.message = message.clone();
        evt.request_id = request_id.clone();
        if self.proxy_tx.try_send(Some(evt)).is_err() {
            // A saturated proxy queue silently lost the event; count it so
            // /health and /metrics can report the loss (AUDIT #173).
            self.dropped_proxy_logs.fetch_add(1, Ordering::Relaxed);
        }
        match level {
            ProxyLevel::Debug => tracing::debug!(request_id = %request_id, "{}", message),
            ProxyLevel::Info => tracing::info!(request_id = %request_id, "{}", message),
            ProxyLevel::Warn => tracing::warn!(request_id = %request_id, "{}", message),
            ProxyLevel::Error => tracing::error!(request_id = %request_id, "{}", message),
        }
    }

    /// Port of log_audit — always record to the audit ring first, so the
    /// event survives even when there is no DB sink (or the write fails):
    /// admin audit trails must not vanish silently on a database outage.
    pub async fn log_audit(
        &self,
        actor: &str,
        action: &str,
        target: &str,
        diff: Map<String, Value>,
    ) {
        let mut evt = LogEvent::new(LogStream::Audit, now_epoch_s());
        evt.actor = actor.to_string();
        evt.action = action.to_string();
        evt.target = target.to_string();
        evt.diff = diff;
        self.sse.publish(LogStream::Audit, &evt).await;
        if let Some(sink) = self.db_sink() {
            match sink.write_audit(&evt).await {
                Ok(()) => return,
                Err(e) => {
                    // The mutation this audit row describes has already
                    // been applied, so losing the durable row is
                    // unrecoverable: the capped ring copy is the only
                    // remaining trace. Count it (AUDIT #173).
                    self.failed_audit_log_writes.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(error = %e, actor = actor, action = action, target = target, "audit_write_failed");
                    return;
                }
            }
        }
        tracing::warn!(
            actor = actor,
            action = action,
            target = target,
            "audit_no_db_sink"
        );
    }

    /// Port of read_audit — the newest-first audit rows from the in-memory
    /// ring. The fallback half of the audit trail: DBSink.read_audit
    /// serves the durable copy, this serves the ring when no DB sink is
    /// configured (or the write failed). Same row shape and ordering
    /// contract as the DB accessor so the caller renders one format either
    /// way — including diff, which public_dict strips (it is noise on the
    /// request and proxy streams, but it is the entire payload of an
    /// audit row).
    pub async fn read_audit(&self, limit: usize) -> Vec<Map<String, Value>> {
        let ring = self.sse.replay(LogStream::Audit, 0).await;
        let mut out = Vec::new();
        for (_, e) in ring.iter().rev().take(limit) {
            let mut d = public_dict(e);
            d.insert("diff".to_string(), Value::Object(e.diff.clone()));
            out.push(d);
        }
        out
    }

    // -- lifecycle ------------------------------------------------------------

    /// Port of start — spawn the two pumps. Like the Python, this REPLACES
    /// the task list (a second start leaks the old pumps, which keep
    /// draining); stop() aborts whatever is in the list.
    pub fn start(self: &Arc<Self>) {
        let mut tasks = self.tasks.lock();
        tasks.clear();
        {
            let this = Arc::clone(self);
            let rx = Arc::clone(&self.request_rx);
            tasks.push(tokio::spawn(async move {
                this.pump(rx, LogStream::Request).await;
            }));
        }
        {
            let this = Arc::clone(self);
            let rx = Arc::clone(&self.proxy_rx);
            tasks.push(tokio::spawn(async move {
                this.pump(rx, LogStream::Proxy).await;
            }));
        }
    }

    /// Port of stop — send the None terminator (never block shutdown on a
    /// full log queue), then wait 5s per task and abort on timeout.
    pub async fn stop(&self) {
        let _ = self.request_tx.try_send(None);
        let _ = self.proxy_tx.try_send(None);
        let tasks: Vec<JoinHandle<()>> = self.tasks.lock().drain(..).collect();
        for t in tasks {
            tokio::pin!(t);
            if tokio::time::timeout(Duration::from_secs(5), &mut t)
                .await
                .is_err()
            {
                t.abort();
            }
        }
    }

    /// Port of _pump — drain up to 200 events per emit; the None sentinel
    /// (sent by stop) terminates the loop after the current batch.
    async fn pump(
        self: Arc<Self>,
        rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Option<LogEvent>>>>,
        stream: LogStream,
    ) {
        loop {
            let item = rx.lock().await.recv().await;
            // channel closed (all senders dropped): nothing more can arrive
            let Some(evt) = item else { break };
            // the None stop-sentinel from stop(): terminate this pump
            let Some(first) = evt else { break };
            let mut batch: Vec<LogEvent> = vec![first];
            let mut sentinel = false;
            while batch.len() < 200 {
                match rx.lock().await.try_recv() {
                    Ok(Some(e)) => batch.push(e),
                    Ok(None) => {
                        sentinel = true;
                        break;
                    }
                    Err(_) => break,
                }
            }
            self.emit(stream, batch).await;
            if sentinel {
                break;
            }
        }
    }

    /// Port of _emit — SSE-publish each event, then hand the batch to the
    /// DB sink. A DB write failure counts every lost row: without this the
    /// drop counter stayed at 0 and a DB outage reported itself as healthy
    /// (AUDIT #171).
    async fn emit(&self, stream: LogStream, batch: Vec<LogEvent>) {
        for evt in &batch {
            self.sse.publish(stream, evt).await;
        }
        if stream == LogStream::Request {
            if let Some(sink) = self.db_sink() {
                if let Err(e) = sink.write_requests(&batch).await {
                    let count = batch.len() as i64;
                    self.failed_request_log_writes
                        .fetch_add(count, Ordering::Relaxed);
                    tracing::error!(error = %e, count = count, "request_log_db_write_failed");
                }
            }
        }
    }
}

/// Port of public_dict — asdict(evt) minus diff.
pub fn public_dict(evt: &LogEvent) -> Map<String, Value> {
    let v = serde_json::to_value(evt).expect("LogEvent serializes");
    let mut m = v
        .as_object()
        .expect("LogEvent serializes to an object")
        .clone();
    m.remove("diff");
    m
}

/// Port of encode_sse — one SSE frame: 'id: <seq>', the event name
/// (log.created for the request stream, proxy.log for everything else,
/// audit included — the Python's else branch), and the public_dict JSON.
pub fn encode_sse(seq: u64, evt: &LogEvent) -> Vec<u8> {
    let name = if evt.stream == LogStream::Request {
        "log.created"
    } else {
        "proxy.log"
    };
    let payload = serde_json::to_vec(&public_dict(evt)).expect("LogEvent serializes");
    let mut out = Vec::with_capacity(payload.len() + 32);
    out.extend_from_slice(format!("id: {seq}\nevent: {name}\ndata: ").as_bytes());
    out.extend_from_slice(&payload);
    out.extend_from_slice(b"\n\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lightweight_copy_strips_heavy_bodies() {
        let mut e = LogEvent::new(LogStream::Request, 1.0);
        e.request_body = Some(json!({"prompt": "x"}));
        e.response_body = Some(json!({"text": "y"}));
        let light = lightweight_copy(&e);
        assert!(light.request_body.is_none());
        assert!(light.response_body.is_none());
        // already-lightweight events skip the copy work
        let light2 = lightweight_copy(&LogEvent::new(LogStream::Proxy, 2.0));
        assert!(light2.request_body.is_none());
    }

    #[test]
    fn encode_sse_names_and_payload() {
        let mut e = LogEvent::new(LogStream::Request, 1.5);
        e.request_id = "r1".into();
        let frame = encode_sse(7, &e);
        let s = String::from_utf8(frame).unwrap();
        assert!(s.starts_with("id: 7\nevent: log.created\ndata: {"));
        assert!(s.ends_with("\n\n"));
        assert!(!s.contains("\"diff\""), "public_dict strips diff");
        // proxy + audit streams both emit proxy.log (the Python else branch)
        let p = String::from_utf8(encode_sse(1, &LogEvent::new(LogStream::Proxy, 1.0))).unwrap();
        assert!(p.contains("event: proxy.log"));
        let a = String::from_utf8(encode_sse(2, &LogEvent::new(LogStream::Audit, 1.0))).unwrap();
        assert!(a.contains("event: proxy.log"));
    }

    #[test]
    fn totals_fold_events() {
        let mut t = RequestTotals::default();
        let mut e = LogEvent::new(LogStream::Request, 1.0);
        e.tok_in = 10;
        e.tok_out = 5;
        e.tok_cached = 2;
        e.tok_cache_creation = 3;
        e.tok_reasoning = 1;
        e.cost = 0.5;
        e.cache_hit = true;
        e.response_cache_hit = true;
        e.usage_estimated = true;
        e.status = 500;
        e.was_stream = true;
        t.add(&e);
        assert_eq!(t.requests, 1);
        assert_eq!(t.tok_in, 10);
        assert_eq!(t.cost, 0.5);
        assert_eq!(t.cache_hits, 1);
        assert_eq!(t.response_cache_hits, 1);
        assert_eq!(t.usage_estimated, 1);
        assert_eq!(t.stream_errors, 1);
        // tok_cached > 0 alone counts as a cache hit
        let mut e2 = LogEvent::new(LogStream::Request, 2.0);
        e2.tok_cached = 4;
        t.add(&e2);
        assert_eq!(t.cache_hits, 2);
        assert_eq!(t.requests, 2);
    }

    #[tokio::test]
    async fn publish_replays_and_broadcasts() {
        let sse = SSEBroadcastSink::new(3);
        let mut sub = sse.subscribe(LogStream::Request).await;
        let mut heavy = LogEvent::new(LogStream::Request, 1.0);
        heavy.request_id = "r1".into();
        heavy.request_body = Some(json!({"prompt": "x"}));
        sse.publish(LogStream::Request, &heavy).await;
        sse.publish(LogStream::Request, &LogEvent::new(LogStream::Request, 2.0))
            .await;
        sse.publish(LogStream::Proxy, &LogEvent::new(LogStream::Proxy, 3.0))
            .await;
        // ring replay is filtered by last-event-id and per-stream
        let req = sse.replay(LogStream::Request, 0).await;
        assert_eq!(req.len(), 2);
        assert_eq!(sse.replay(LogStream::Request, 1).await.len(), 1);
        assert_eq!(sse.replay(LogStream::Proxy, 0).await.len(), 1);
        assert!(
            req[0].1.request_body.is_none(),
            "the ring copy is lightweight"
        );
        // the broadcast frame matches encode_sse for the ring event
        let item = tokio::time::timeout(Duration::from_millis(500), sub.rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item.seq, 1);
        assert_eq!(item.frame.as_slice(), encode_sse(1, &req[0].1));
        // the ring evicts past ring_size
        sse.publish(LogStream::Request, &LogEvent::new(LogStream::Request, 4.0))
            .await;
        sse.publish(LogStream::Request, &LogEvent::new(LogStream::Request, 5.0))
            .await;
        assert_eq!(sse.replay(LogStream::Request, 0).await.len(), 3);
        sse.unsubscribe(LogStream::Request, sub.id).await;
    }

    #[tokio::test]
    async fn audit_ring_fallback_without_db() {
        let logs = LoggingSubsystem::new();
        logs.log_audit("admin", "create", "k1", Map::new()).await;
        let mut diff = Map::new();
        diff.insert("max".into(), json!(5));
        logs.log_audit("admin", "update", "k2", diff).await;
        let rows = logs.read_audit(10).await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["target"], "k2", "newest first");
        assert_eq!(rows[0]["diff"], json!({"max": 5}));
        assert_eq!(rows[1]["actor"], "admin");
        assert_eq!(logs.dropped_log_events(), 0);
    }

    #[tokio::test]
    async fn request_events_flow_to_the_db_sink() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let sink = Arc::new(DBSink::new(crate::db_sink::LogDb::sqlite(pool)));
        sink.startup().await.unwrap();
        let logs = Arc::new(LoggingSubsystem::new());
        logs.set_db_sink(Some(Arc::clone(&sink)));
        logs.start();
        let mut e = LogEvent::new(LogStream::Request, now_epoch_s());
        e.request_id = "pumped".into();
        e.key_id = "k".into();
        logs.log_request(e);
        let mut found = false;
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if sink.read_requests(10, None, 0, 0).await.unwrap().len() == 1 {
                found = true;
                break;
            }
        }
        assert!(found, "the pump wrote the request log row");
        assert_eq!(logs.totals.lock().requests, 1);
        assert_eq!(logs.dropped_request_logs.load(Ordering::Relaxed), 0);
        assert_eq!(logs.failed_request_log_writes.load(Ordering::Relaxed), 0);
        logs.stop().await;
    }

    #[tokio::test]
    async fn replay_cursor_resets_a_cursor_ahead_of_process_seq() {
        let sink = SSEBroadcastSink::new(10);
        for _ in 0..3 {
            sink.publish(
                LogStream::Request,
                &LogEvent::new(LogStream::Request, now_epoch_s()),
            )
            .await;
        }
        let (cursor, items) = sink.replay_cursor(LogStream::Request, 1).await;
        assert_eq!(cursor, 1);
        assert_eq!(items.len(), 2);

        // Ahead of seq (e.g. after a restart): resets to 0 instead of muting.
        let (cursor, items) = sink.replay_cursor(LogStream::Request, 999).await;
        assert_eq!(cursor, 0);
        assert_eq!(items.len(), 3);
    }
}
