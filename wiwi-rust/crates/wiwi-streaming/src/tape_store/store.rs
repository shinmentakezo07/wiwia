//! Registry of active journals and the sweep/replay operations over the
//! journal directory.

use super::journal::StreamJournal;
use super::records::{
    frames_after, is_conforming_id, parse_records, path_is_expired, read_records_file,
    unlink_expired,
};
use super::*;

/// Port of `ReplayState` — one journal read's answer to every question the
/// reconnect gate asks.
///
/// Value type: `replay_state` builds it on a worker thread and hands it back
/// to the event loop, so it must carry no references to mutable store state
/// (AUDIT #237).
#[derive(Debug, Clone)]
pub struct ReplayState {
    pub owner: Option<String>,
    pub frames: Vec<(i64, Vec<u8>)>,
    pub complete: bool,
    pub active: bool,
}

/// Port of `JournalStore` — registry of active journals + sweep/replay
/// operations on the journal dir.
pub struct JournalStore {
    pub(super) dir: PathBuf,
    ttl_s: f64,
    max_bytes: i64,
    /// Sync-locked registry (the Python's plain dicts, read/mutated from both
    /// the event loop and worker threads). The Python could lean on the
    /// single-threaded loop; Rust cannot, so every access takes the lock.
    inner: Mutex<StoreInner>,
    /// Serializes `open`'s create+touch+owner-write section (the Python's
    /// asyncio.Lock — a std lock cannot be held across awaits).
    open_lock: AsyncMutex<()>,
    pub(super) sweeper: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[derive(Default)]
struct StoreInner {
    active: HashMap<String, Arc<StreamJournal>>,
    /// request_id -> (the key id `open` tried to record as this journal's
    /// owner, that journal's path). Bounded by the journals on disk: `sweep`
    /// drops an entry exactly when it unlinks the file, and the entry
    /// deliberately outlives `release` because a finished stream stays
    /// replayable for its whole TTL. It exists only to disambiguate two
    /// states that are identical on disk — a journal that never had an owner
    /// (pre-#67, legacy, readable by anyone) and one whose owner write was
    /// LOST (must be denied). See `owner_of` and AUDIT #317.
    owner_intent: HashMap<String, (String, PathBuf)>,
    /// Journals whose owner line was made DURABLE (fsync'd) in THIS process —
    /// see `StreamJournal::persist_owner` and AUDIT #320. The plain
    /// owner_intent map records intent regardless of outcome (#317); this
    /// set records the stronger fact that the line is on disk to stay, so the
    /// caller that needs to PROMISE durability (before the first data frame)
    /// can skip a redundant fsync without weakening it.
    durable_intent: HashSet<String>,
}

impl JournalStore {
    pub fn new(directory: impl Into<PathBuf>, ttl_s: f64, max_bytes: i64) -> Self {
        JournalStore {
            dir: directory.into(),
            ttl_s: ttl_s.max(1.0),
            max_bytes,
            inner: Mutex::new(StoreInner::default()),
            open_lock: AsyncMutex::new(()),
            sweeper: Mutex::new(None),
        }
    }

    /// Journal file for `request_id`. Injective (AUDIT #191).
    ///
    /// Stripping disallowed characters mapped `a/b`, `a.b`, `a b` and `a!b`
    /// all onto `ab.jsonl`, so appending one stripped character to the
    /// request id every client sees in its `x-wiwi-request-id` header aliased
    /// the victim's exact journal — satisfying the #67 owner gate by varying
    /// only the stripped characters. A conforming id keeps the historical
    /// `<id>.jsonl` name; anything else is hashed, so distinct ids never
    /// share a file and no crafted id can name a real journal. The `h` prefix
    /// pushes the hashed name (65 chars) outside the conforming alphabet, so
    /// the hashed and plain spaces cannot collide either.
    ///
    /// (The Python encodes with `surrogatepass` so the digest stays injective
    /// over every str; a Rust `&str` is always valid UTF-8, so `as_bytes` is
    /// already the identity on the encode.)
    pub fn path_for(&self, request_id: &str) -> PathBuf {
        if is_conforming_id(request_id) {
            return self.dir.join(format!("{request_id}.jsonl"));
        }
        let digest = Sha256::digest(request_id.as_bytes());
        self.dir.join(format!("h{}.jsonl", hex::encode(digest)))
    }

    /// True when a journal for `request_id` is open in THIS process.
    ///
    /// The replay gate's missing half (AUDIT #66): an empty-but-active
    /// journal means the original stream is still running here, so a
    /// reconnect must tail it, never re-dispatch (double billing).
    pub fn is_active(&self, request_id: &str) -> bool {
        self.inner.lock().active.contains_key(request_id)
    }

    /// Push an active journal's buffered records before a replay read.
    ///
    /// Appends are buffered (see `StreamJournal::append`); a reconnect that
    /// arrived while the original stream was mid-buffer must still see every
    /// emitted frame. A no-op for journals this process does not hold.
    async fn flush_active(&self, request_id: &str) {
        let j = self.inner.lock().active.get(request_id).cloned();
        if let Some(j) = j {
            let _ = j.flush().await;
        }
    }

    /// Open (or return the existing) journal for `request_id`.
    ///
    /// `key_id` records the originating virtual key so replay can be scoped
    /// (AUDIT #67): a journal must only be readable by the key that created
    /// it. It is written as the FIRST record (an internal ownership line
    /// with `owner` set and no client-visible payload); `read_after` ignores
    /// it like a done-marker. `owner_of` reads it back.
    ///
    /// The intent is recorded in memory *before* the write and independently
    /// of its outcome (AUDIT #317). A lost write used to leave the journal
    /// ownerless on disk, which the replay gate cannot distinguish from a
    /// pre-#67 legacy file — so it failed OPEN and any key could replay any
    /// other key's response. `owner_of` now consults the intent map, so a
    /// lost write denies replay instead of granting it.
    pub async fn open(&self, request_id: &str, key_id: Option<&str>) -> Arc<StreamJournal> {
        let _guard = self.open_lock.lock().await;
        if let Some(j) = self.inner.lock().active.get(request_id) {
            return Arc::clone(j);
        }
        let j = Arc::new(StreamJournal::new(
            self.path_for(request_id),
            self.max_bytes,
        ));
        // Touch eagerly: a reconnect arriving before the first chunk must
        // find the file rather than fall through to a duplicate upstream
        // dispatch. Off-loop (AUDIT #237): mkdir/touch are
        // directory-metadata syscalls, and this runs on the request path of
        // every streamed request.
        let touch_path = j.path.clone();
        let touch: std::io::Result<()> = tokio::task::spawn_blocking(move || {
            if let Some(parent) = touch_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&touch_path)?;
            Ok(())
        })
        .await
        .map_err(std::io::Error::other)
        .and_then(|r| r);
        if let Err(e) = touch {
            tracing::error!(request_id = request_id, error = %e, "journal_touch_failed");
        }
        if let Some(key_id) = key_id {
            // Recorded first, and unconditionally: this is what makes a lost
            // write distinguishable from a legacy journal.
            self.inner
                .lock()
                .owner_intent
                .insert(request_id.to_string(), (key_id.to_string(), j.path.clone()));
            // Ownership record: seq=0 keeps it out of every data replay
            // (`read_after` filters seq > last_seq with last_seq >= 0, and
            // data records start at seq 1).
            let rec = StreamJournal::owner_record(key_id);
            let owner_path = j.path.clone();
            let owner_write: std::io::Result<()> = tokio::task::spawn_blocking(move || {
                let mut fh = std::fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(&owner_path)?;
                fh.write_all(&rec)?;
                Ok(())
            })
            .await
            .map_err(std::io::Error::other)
            .and_then(|r| r);
            if let Err(e) = owner_write {
                // No longer silent: the operator had no signal that replay
                // scoping had degraded on a live stream. The gate still
                // fails closed via owner_intent, and the durable re-persist
                // before the first data frame (AUDIT #320) writes the line
                // again with fsync.
                tracing::error!(
                    request_id = request_id,
                    key_id = key_id,
                    error = %e,
                    "journal_owner_write_failed"
                );
            }
        }
        self.inner
            .lock()
            .active
            .insert(request_id.to_string(), Arc::clone(&j));
        j
    }

    /// True when `open`'s owner write for `request_id` is known to have been
    /// accepted by the OS. Callers use this to skip a redundant durable
    /// re-persist.
    pub fn owner_intent_durable(&self, request_id: &str) -> bool {
        self.inner.lock().durable_intent.contains(request_id)
    }

    /// Record that the owner line for `request_id` was made durable by an
    /// explicit fsync (see `StreamJournal::persist_owner`).
    pub fn note_owner_durable(&self, request_id: &str) {
        self.inner
            .lock()
            .durable_intent
            .insert(request_id.to_string());
    }

    /// True when THIS process recorded ownership work for `request_id`.
    ///
    /// After a restart this is unknowable from disk alone — a lineless file
    /// is equally consistent with "pre-#67 legacy" and "the line never
    /// landed" — which is precisely why the durable owner write is made
    /// PRIMARY before any data frame (see `persist_owner`): a journal that
    /// carries data always carries its owner, so `owner_of` scopes it and
    /// the gate never has to guess.
    pub fn has_owner_intent(&self, request_id: &str) -> bool {
        self.inner.lock().owner_intent.contains_key(request_id)
    }

    /// The originating key id recorded at `open()`, or None.
    ///
    /// None means "no owner" and is NOT the same as "any key may read this":
    /// the replay gate treats None as legacy-and-open, so a journal whose
    /// owner write was lost must not report None. When `open` recorded an
    /// intent for this id but no owner line made it to disk, the intent is
    /// returned instead — the read is then scoped to the real owner and
    /// denied to everyone else (AUDIT #317).
    ///
    /// A journal with neither an intent nor an owner line is a pre-#67 file
    /// (or one written by a version predating the intent map) and genuinely
    /// reports None, preserving the documented restart-replay compat.
    pub fn owner_of(&self, request_id: &str) -> Option<String> {
        for rec in read_records_file(&self.path_for(request_id), -1) {
            if rec.seq == 0 && rec.owner.is_some() {
                return rec.owner;
            }
        }
        let inner = self.inner.lock();
        inner.owner_intent.get(request_id).map(|(k, _)| k.clone())
    }

    /// `owner_of` off the event loop (AUDIT #237) — see the sync method.
    pub async fn owner_of_async(&self, request_id: &str) -> Option<String> {
        self.flush_active(request_id).await;
        let path = self.path_for(request_id);
        let records = tokio::task::spawn_blocking(move || read_records_file(&path, -1))
            .await
            .unwrap_or_default();
        for rec in records {
            if rec.seq == 0 && rec.owner.is_some() {
                return rec.owner;
            }
        }
        let inner = self.inner.lock();
        inner.owner_intent.get(request_id).map(|(k, _)| k.clone())
    }

    /// Drop `request_id` from the active set (the stream finished or the
    /// process-local journal holder is gone). The file stays on disk for
    /// reconnect replay until the TTL sweep removes it. Ownership survives —
    /// it is recorded in the file, not memory.
    ///
    /// The in-memory *intent* deliberately OUTLIVES the active entry. This is
    /// called on every normal stream completion, and the file stays
    /// replayable for its whole TTL, so dropping the intent here would
    /// re-open the #175 hole for the entire replay window — the common
    /// case, not the edge case. It is reclaimed by `sweep` instead, which
    /// removes it exactly when the file it describes is unlinked, so the map
    /// is bounded by the journals on disk.
    pub fn release(&self, request_id: &str) {
        self.inner.lock().active.remove(request_id);
    }

    /// Drop `request_id`'s ownership bookkeeping entirely.
    ///
    /// For journals that are being DISCARDED, not merely finished — the
    /// server's journal-drop path, the AUDIT #320 path where the owner line
    /// could not be made durable and the file must not survive at all.
    ///
    /// `release` deliberately keeps the intent (the file stays replayable for
    /// its whole TTL, so the intent still has a job), and `reclaim_intent`
    /// only reclaims intents whose path the sweep itself unlinked. A
    /// *dropped* journal's file is already gone, so it is never in that set
    /// and its intent was never reclaimed — the map grew by one entry per
    /// streamed request for the process lifetime in the degraded-journal
    /// state (unwritable journal dir, permission error, full disk),
    /// violating the "bounded by the journals on disk" invariant
    /// (AUDIT #395).
    ///
    /// Safe to call for a request with no intent: the removals are no-ops.
    /// Does not touch the filesystem.
    pub fn forget_owner(&self, request_id: &str) {
        let mut inner = self.inner.lock();
        inner.owner_intent.remove(request_id);
        inner.durable_intent.remove(request_id);
    }

    /// Everything the reconnect gate asks about one journal, from ONE
    /// off-loop read of the file (AUDIT #237).
    ///
    /// The gate used to answer four questions with four separate calls,
    /// three of which (`owner_of`/`read_after`/`is_complete`) each ran a
    /// whole-file read synchronously on the event loop — three whole-file
    /// reads per reconnect on a feature that is on by default. This method
    /// reads the records once on a worker thread and answers owner, frames,
    /// complete and active from that single parse; `active` is purely
    /// in-memory and costs no I/O.
    ///
    /// Same semantics as the underlying methods: frames are sliced at frame
    /// granularity against `last_seq` (#493), the done-marker and ownership
    /// records are excluded from `frames`, and `owner` falls back to the
    /// in-process intent when no owner line made it to disk (#317).
    pub async fn replay_state(&self, request_id: &str, last_seq: i64) -> ReplayState {
        // Buffered appends must be visible to the gate before it reads.
        self.flush_active(request_id).await;
        // The owner record is `seq == 0` and `parse_records` drops every
        // record with `seq <= last_seq`, so the frames pass must not be
        // reused for the owner scan: a cursor of 0 filtered the owner line
        // out and the gate read "no owner" — the legacy-and-open state the
        // #320/#317 gating exists to distinguish. Read the file once for
        // owner+complete (unfiltered) and once for frames (at the cursor);
        // both reads are off-loop, and this is still two reads replacing
        // the gate's former three.
        let path = self.path_for(request_id);
        let records = tokio::task::spawn_blocking(move || read_records_file(&path, -1))
            .await
            .unwrap_or_default();
        let mut owner: Option<String> = None;
        let mut complete = false;
        for rec in &records {
            if rec.seq == 0 && rec.owner.is_some() && owner.is_none() {
                owner = rec.owner.clone();
            }
            if rec.done {
                complete = true;
            }
        }
        let path = self.path_for(request_id);
        let frame_records = tokio::task::spawn_blocking(move || read_records_file(&path, last_seq))
            .await
            .unwrap_or_default();
        let mut frames: Vec<(i64, Vec<u8>)> = Vec::new();
        for rec in frame_records {
            if !rec.done {
                frames.extend(frames_after(&rec.chunk, rec.first, last_seq));
            }
        }
        if owner.is_none() {
            let inner = self.inner.lock();
            owner = inner.owner_intent.get(request_id).map(|(k, _)| k.clone());
        }
        ReplayState {
            owner,
            frames,
            complete,
            active: self.is_active(request_id),
        }
    }

    /// `read_after` off the event loop (AUDIT #237) — see the sync method.
    pub async fn read_after_async(&self, request_id: &str, last_seq: i64) -> Vec<(i64, Vec<u8>)> {
        self.flush_active(request_id).await;
        let path = self.path_for(request_id);
        let records = tokio::task::spawn_blocking(move || read_records_file(&path, last_seq))
            .await
            .unwrap_or_default();
        let mut out = Vec::new();
        for rec in records {
            if !rec.done {
                out.extend(frames_after(&rec.chunk, rec.first, last_seq));
            }
        }
        out
    }

    /// `is_complete` off the event loop (AUDIT #237).
    ///
    /// Cursor -1, not 0: `parse_records` drops `seq <= last_seq`, so a
    /// cursor of 0 skipped the done record of a stream that emitted ZERO
    /// frames (`finish(0)` writes it at seq 0) and the journal read as
    /// incomplete forever. `replay_state`/`owner_of_async` already use -1
    /// for exactly this reason.
    pub async fn is_complete_async(&self, request_id: &str) -> bool {
        self.flush_active(request_id).await;
        let path = self.path_for(request_id);
        let records = tokio::task::spawn_blocking(move || read_records_file(&path, -1))
            .await
            .unwrap_or_default();
        records.iter().any(|r| r.done)
    }

    /// Read the client-visible FRAMES with seq > last_seq, in order.
    ///
    /// The cursor the client sends (`Last-Event-ID`) names a single FRAME,
    /// but a journal record holds a whole CHUNK that may carry several
    /// frames — so the answer is sliced at frame granularity: a chunk
    /// straddling the cursor contributes only the frames the client has not
    /// seen (AUDIT #493).
    ///
    /// Done-marker and ownership records are internal (empty payload, not
    /// client-visible SSE) and are excluded — use `is_complete` for
    /// termination and `owner_of` for scoping. Tolerant of concurrent
    /// appends: partial trailing lines are ignored.
    pub fn read_after(&self, request_id: &str, last_seq: i64) -> Vec<(i64, Vec<u8>)> {
        let mut records = read_records_file(&self.path_for(request_id), last_seq);
        // A sync reader cannot await the flush that the async replay paths
        // do, so include records still sitting in the active journal's
        // buffer. Without this, an `append` followed by a sync `read_after`
        // (the server's cheap ownership/completion probes) sees a stale
        // file. (The Python reads `_buf` directly off its single-threaded
        // loop; Rust takes the journal lock non-blockingly, so a write in
        // flight postpones those records to the next read.)
        let j = self.inner.lock().active.get(request_id).cloned();
        if let Some(j) = j {
            if let Ok(st) = j.state.try_lock() {
                if !st.buf.is_empty() {
                    records.extend(parse_records(&st.buf, last_seq));
                }
            }
        }
        let mut out = Vec::new();
        for rec in records {
            if !rec.done {
                out.extend(frames_after(&rec.chunk, rec.first, last_seq));
            }
        }
        out
    }

    /// An incremental reader for the reconnect tail loop (AUDIT #282).
    ///
    /// `read_after` re-reads and re-parses the ENTIRE journal on every call,
    /// and the tail loop calls it every 50 ms per reconnecting client — with
    /// a 1 MiB per-journal cap that is ~20 full megabyte-scale parses per
    /// second, growing with the journal. The tail cursor instead remembers
    /// the byte offset it has consumed, so each poll reads only the bytes
    /// appended since the previous one.
    ///
    /// A partial trailing line (a concurrent append caught mid-write) is
    /// left unconsumed and re-read next poll, which is the same tolerance
    /// `read_after` documents.
    pub fn tail_reader(&self, request_id: &str, last_seq: i64) -> JournalTail {
        JournalTail::new(self.path_for(request_id), last_seq)
    }

    /// True when the journal carries the original stream's done record.
    ///
    /// Reads from cursor `-1` so the done record of a zero-frame stream
    /// (written at seq 0) counts — see `is_complete_async`.
    pub fn is_complete(&self, request_id: &str) -> bool {
        read_records_file(&self.path_for(request_id), -1)
            .iter()
            .any(|r| r.done)
    }

    /// True when the journal file is older than the TTL (or missing).
    pub fn is_expired(&self, request_id: &str, now: Option<f64>) -> bool {
        path_is_expired(&self.path_for(request_id), self.ttl_s, now)
    }

    /// `is_expired` off the event loop (AUDIT #237) — the reconnect tail
    /// loop consults it every 50 ms.
    pub async fn is_expired_async(&self, request_id: &str, now: Option<f64>) -> bool {
        let path = self.path_for(request_id);
        let ttl = self.ttl_s;
        tokio::task::spawn_blocking(move || path_is_expired(&path, ttl, now))
            .await
            .unwrap_or(true)
    }

    /// Delete expired journals. Returns count removed.
    pub fn sweep(&self, now: Option<f64>) -> usize {
        unlink_expired(&self.dir, self.ttl_s, now).len()
    }

    /// Drop intents whose journal was just unlinked. Event-loop only.
    fn reclaim_intent(&self, unlinked: &HashSet<PathBuf>) {
        if unlinked.is_empty() {
            return;
        }
        let mut inner = self.inner.lock();
        inner
            .owner_intent
            .retain(|_rid, (_k, p)| !unlinked.contains(p));
        inner
            .durable_intent
            .retain(|rid| !unlinked.contains(&self.path_for(rid)));
    }

    /// Sweep, reclaiming intents back on the event loop.
    pub async fn sweep_async(&self, now: Option<f64>) -> usize {
        let dir = self.dir.clone();
        let ttl = self.ttl_s;
        let unlinked = tokio::task::spawn_blocking(move || unlink_expired(&dir, ttl, now))
            .await
            .unwrap_or_default();
        self.reclaim_intent(&unlinked);
        unlinked.len()
    }

    /// Background sweeper body: run `sweep` every `interval_s`.
    ///
    /// The startup sweep in the server's lifespan only clears journals left
    /// by previous processes; a long-lived server would otherwise never
    /// expire its own journals until restart. Prefer `start`/`stop` for
    /// lifecycle management.
    ///
    /// (The Python wraps each pass in `try/except Exception` because "the
    /// sweeper must never die"; the Rust sweep is infallible — I/O errors
    /// degrade to an empty unlinked-set inside — so the catch is subsumed.)
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn ttl_s(&self) -> f64 {
        self.ttl_s
    }

    pub async fn sweep_forever(&self, interval_s: f64) {
        loop {
            tokio::time::sleep(Duration::from_secs_f64(interval_s)).await;
            let removed = self.sweep_async(None).await;
            if removed > 0 {
                tracing::info!(removed = removed, "swept_stale_stream_journals");
            }
        }
    }

    /// Start the background TTL sweeper task (idempotent).
    ///
    /// Same start/stop worker convention as the auto-refresh workers in the
    /// server port; driven by the server's lifespan.
    pub fn start(self: &Arc<Self>, interval_s: f64) {
        let mut guard = self.sweeper.lock();
        let should_start = guard.as_ref().is_none_or(|h| h.is_finished());
        if should_start {
            let store = Arc::clone(self);
            *guard = Some(tokio::spawn(async move {
                store.sweep_forever(interval_s).await;
            }));
        }
    }

    /// Cancel the background sweeper started by `start`.
    pub async fn stop(&self) {
        let task = self.sweeper.lock().take();
        if let Some(handle) = task {
            handle.abort();
            let _ = handle.await; // CancelledError suppressed
        }
    }
}
