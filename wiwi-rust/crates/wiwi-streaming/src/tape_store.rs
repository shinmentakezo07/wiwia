//! Port of `wiwi/streaming/tape_store.py` — durable stream journal:
//! per-request JSONL of encoded SSE chunks.
//!
//! Closes the restart-durability gap: StreamTape is in-process, so a wiwi kill
//! mid-stream left a reconnecting client with no memory of prior content.
//! With the journal, the stream pump appends every encoded SSE chunk (post
//! id-injection, base64) to `<dir>/<request_id>.jsonl`; a reconnecting client
//! sends `x-wiwi-stream-id: <request_id>` + `Last-Event-ID: <chunk seq>` and
//! the same surface replays chunks > last_event_id from the journal, then
//! tails the file if the original request is still streaming. `path_for`
//! owns that id → file mapping and is injective: the id every client reads
//! back in its `x-wiwi-request-id` header must never name another stream's
//! journal, or the per-key scoping below would be defeatable by a crafted id
//! (AUDIT #191).
//!
//! Line schema (one JSON object per line):
//! `{"seq": <int>, "ts": <unix seconds>, "data": "<base64 SSE chunk>", "done": <bool>, "fs": <int>}`
//! — `seq` is the sequence number of the LAST frame in the chunk; `fs` is the
//! number of its FIRST frame. A chunk may carry several SSE frames (chat's
//! `final_frame()` is the finish chunk plus the usage chunk), and the client
//! names a single FRAME in its `Last-Event-ID` — so the two are reconciled by
//! slicing the chunk at frame granularity against the cursor (see
//! [`frames_after`]). `fs` is absent on records written before that field
//! existed, where it defaults to `seq` (a single-frame chunk).
//!
//! The `done` line is written once with `data: ""` when the original stream
//! terminates. Journals expire after `stream_journal_ttl_s` and are swept on
//! a periodic background timer ([`JournalStore::start`]); `release()` does
//! not sweep.
//!
//! Ownership: [`open`](JournalStore::open) records the virtual key that
//! originated the request in the journal file itself (an `owner` line written
//! before the first chunk record), so replay can be scoped to that key across
//! restarts — not just while the journal is held in memory. `owner_of()`
//! reads it back; `is_active()` reports same-process liveness (the half of
//! the #66 replay gate that `read_after` + `is_complete` cannot see: an
//! active-but-empty journal).

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::Mutex as AsyncMutex;

use crate::sse::split_frames;
use crate::validation::json_truthy;

/// `time.time()` — unix seconds as f64 (the journal's `ts` field unit).
fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// File mtime in unix seconds; None when the stat fails.
fn mtime_secs(meta: &std::fs::Metadata) -> Option<f64> {
    meta.modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}

/// Request ids the journal directory may name directly. `RequestContext`
/// generates `uuid4().hex[:16]`; a client-supplied `x-wiwi-stream-id` is
/// adopted verbatim when a reconnect misses the replay gate (AUDIT #117), so
/// this alphabet — `[A-Za-z0-9_-]{1,64}` — is the gate that keeps a crafted
/// id out of another stream's file (AUDIT #191).
fn is_conforming_id(request_id: &str) -> bool {
    let len = request_id.len();
    if len == 0 || len > 64 {
        return false;
    }
    request_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Directory-fsync support, probed once rather than catching per write, so
/// the durable path stays a straight line (the Python's `_DIR_FSYNC`).
static DIR_FSYNC: LazyLock<bool> =
    LazyLock::new(|| std::fs::File::open(".").and_then(|f| f.sync_all()).is_ok());

/// Port of `_frames_after` — the frames of `chunk` whose sequence number is
/// greater than `cursor`.
///
/// A journal record holds one CHUNK, and a chunk may carry several SSE
/// frames: the encoders' terminal frames do (chat's `final_frame()` is the
/// finish chunk plus the usage chunk, Anthropic's is `content_block_stop`
/// plus `message_delta`). The frames inside a chunk are numbered
/// consecutively from `first_seq`, so a cursor that lands INSIDE the chunk
/// must skip the frames the client already has — otherwise the replay hands
/// back frames the client has already applied (AUDIT #493).
///
/// The frames are returned with their blank-line terminator, so a replay can
/// write them straight to the client.
pub fn frames_after(chunk: &[u8], first_seq: i64, cursor: i64) -> Vec<(i64, Vec<u8>)> {
    let mut out = Vec::new();
    for (i, frame) in split_frames(chunk).into_iter().enumerate() {
        let seq = first_seq + i as i64;
        if seq > cursor {
            let mut framed = frame.to_vec();
            framed.extend_from_slice(b"\n\n");
            out.push((seq, framed));
        }
    }
    out
}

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

/// Port of `JournalTail` — byte-offset cursor over one journal file, for
/// reconnect tailing.
///
/// `JournalStore::read_after` re-reads and re-parses the whole file on every
/// call. The reconnect tail loop polls every 50 ms per client, so with a
/// 1 MiB journal that is a sustained full re-parse of the file — megabytes
/// per second of event-loop time, used only to discover that nothing new was
/// appended. This cursor keeps the offset already consumed and reads
/// strictly forward, so an idle poll costs one `stat` and one empty `read`.
///
/// Only appends are supported (the journal is append-only by construction).
/// A partial trailing line left by a concurrent append is not consumed: the
/// offset is advanced only past complete lines, so the next poll re-reads it
/// whole. `truncated()` reports the one case that would silently corrupt the
/// cursor's assumption — the file shrinking (a sweep unlinking it, or the
/// path being reused) — so the caller can fall back to a full read.
#[derive(Debug)]
pub struct JournalTail {
    path: PathBuf,
    offset: usize,
    last_seq: i64,
}

impl JournalTail {
    pub fn new(path: PathBuf, last_seq: i64) -> Self {
        JournalTail {
            path,
            offset: 0,
            last_seq,
        }
    }

    /// The highest seq consumed so far.
    pub fn last_seq(&self) -> i64 {
        self.last_seq
    }

    /// True when the file is smaller than what has been consumed.
    pub fn truncated(&self) -> bool {
        match std::fs::metadata(&self.path) {
            Ok(m) => (m.len() as usize) < self.offset,
            Err(_) => false,
        }
    }

    /// Consume complete lines appended since the last call.
    ///
    /// Returns `(seq, frame, done)` triples in order. Ownership records
    /// (`seq == 0`, no payload) are skipped, matching `read_after`.
    ///
    /// A record holds a CHUNK that may carry several frames; like
    /// `read_after` the tail slices it at frame granularity, so a cursor that
    /// lands inside a chunk does not re-deliver the frames before it
    /// (AUDIT #493).
    pub fn read_next(&mut self) -> Vec<(i64, Vec<u8>, bool)> {
        tail_read_next(&self.path, &mut self.offset, &mut self.last_seq)
    }

    /// `read_next` off the event loop (AUDIT #237).
    ///
    /// The reconnect tail loop runs every 50 ms per client for the life of
    /// the journal; even an incremental read must not spend its syscall and
    /// parse time on the loop.
    pub async fn read_next_async(&mut self) -> Vec<(i64, Vec<u8>, bool)> {
        let path = self.path.clone();
        let mut offset = self.offset;
        let mut last_seq = self.last_seq;
        let out =
            tokio::task::spawn_blocking(move || tail_read_next(&path, &mut offset, &mut last_seq))
                .await
                .unwrap_or_default();
        self.offset = offset;
        self.last_seq = last_seq;
        out
    }

    /// `truncated` off the event loop (AUDIT #237).
    pub async fn truncated_async(&self) -> bool {
        let path = self.path.clone();
        let offset = self.offset;
        tokio::task::spawn_blocking(move || match std::fs::metadata(&path) {
            Ok(m) => (m.len() as usize) < offset,
            Err(_) => false,
        })
        .await
        .unwrap_or(false)
    }
}

/// The blocking body of [`JournalTail::read_next`].
fn tail_read_next(
    path: &Path,
    offset: &mut usize,
    last_seq: &mut i64,
) -> Vec<(i64, Vec<u8>, bool)> {
    let raw = {
        let Ok(mut fh) = std::fs::File::open(path) else {
            return Vec::new();
        };
        if fh.seek(SeekFrom::Start(*offset as u64)).is_err() {
            return Vec::new();
        }
        let mut raw = Vec::new();
        if fh.read_to_end(&mut raw).is_err() {
            return Vec::new();
        }
        raw
    };
    if raw.is_empty() {
        return Vec::new();
    }
    // Only consume up to the last complete line; a torn tail is re-read.
    let Some(cut) = raw.iter().rposition(|&b| b == b'\n') else {
        return Vec::new();
    };
    let consumed = raw[..=cut].to_vec();
    *offset += consumed.len();
    let mut out: Vec<(i64, Vec<u8>, bool)> = Vec::new();
    for line in consumed.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let Some(seq) = rec.get("seq").and_then(Value::as_i64) else {
            continue;
        };
        let done = rec.get("done").map(json_truthy).unwrap_or(false);
        if seq == 0 && !done {
            continue; // ownership record: no client-visible payload
        }
        // A done record is NEVER filtered by the sequence cursor:
        // `StreamJournal::finish(seq)` writes it with the SAME seq as the
        // last data record, so by the time it is reached `last_seq` already
        // equals it and a plain `seq <= last_seq` test dropped it — leaving
        // the tail loop running until the journal TTL expired instead of
        // terminating on the done record (AUDIT #282). `read_after` never
        // hit this because it filters against the caller's fixed `last_seq`
        // rather than an advancing cursor.
        if !done && seq <= *last_seq {
            continue;
        }
        let chunk = match rec.get("data").and_then(Value::as_str) {
            Some(s) => match B64.decode(s) {
                Ok(c) => c,
                // Our own writes are always valid base64; a line that fails
                // to decode is not one of ours — treat it like a torn tail.
                Err(_) => continue,
            },
            None => Vec::new(),
        };
        if done {
            *last_seq = (*last_seq).max(seq);
            out.push((seq, chunk, true));
            continue;
        }
        // A record written before the `fs` field existed: a single frame.
        let first = rec.get("fs").and_then(Value::as_i64).unwrap_or(seq);
        let frames = frames_after(&chunk, first, *last_seq);
        if frames.is_empty() {
            continue;
        }
        *last_seq = (*last_seq).max(seq);
        for (fseq, frame) in frames {
            out.push((fseq, frame, false));
        }
    }
    out
}

/// One parsed journal line (the Python's `(seq, chunk, done, first, owner)`
/// tuple). Records with `seq <= last_seq` are dropped at parse time.
struct ParsedRecord {
    seq: i64,
    chunk: Vec<u8>,
    done: bool,
    first: i64,
    owner: Option<String>,
}

/// Port of `JournalStore._parse_records`. Tolerant of torn tails from a
/// concurrent append.
fn parse_records(raw: &[u8], last_seq: i64) -> Vec<ParsedRecord> {
    let mut out = Vec::new();
    for line in raw.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_slice::<Value>(line) else {
            continue; // torn tail from a concurrent append
        };
        let Some(seq) = rec.get("seq").and_then(Value::as_i64) else {
            continue;
        };
        if seq <= last_seq {
            continue;
        }
        let owner = rec.get("owner").and_then(Value::as_str).map(String::from);
        // A record written before the `fs` field existed: a single frame.
        let first = rec.get("fs").and_then(Value::as_i64).unwrap_or(seq);
        let chunk = match rec.get("data").and_then(Value::as_str) {
            Some(s) => match B64.decode(s) {
                Ok(c) => c,
                // Our own writes are always valid base64; skip anything
                // else rather than crash the reader on a line we never
                // wrote.
                Err(_) => continue,
            },
            None => Vec::new(),
        };
        let done = rec.get("done").map(json_truthy).unwrap_or(false);
        out.push(ParsedRecord {
            seq,
            chunk,
            done,
            first,
            owner,
        });
    }
    out
}

/// Port of `JournalStore._read_records`: read one journal file and parse it
/// at the `last_seq` cursor (pass -1 to keep every record, including the
/// seq-0 owner line and a zero-frame done record).
fn read_records_file(path: &Path, last_seq: i64) -> Vec<ParsedRecord> {
    match std::fs::read(path) {
        Ok(raw) => parse_records(&raw, last_seq),
        Err(_) => Vec::new(),
    }
}

/// Port of `StreamJournal` — append-only journal for one request's encoded
/// SSE chunks.
#[derive(Debug)]
pub struct StreamJournal {
    /// Journal file path (the `path` attribute the Python exposes).
    pub path: PathBuf,
    max_bytes: i64,
    flush_bytes: usize,
    flush_ms: f64,
    state: AsyncMutex<JournalState>,
    /// Last data-record seq (the Python's `last_seq` property). Atomic so
    /// the property-shaped read stays cheap and lock-free.
    last_seq: AtomicI64,
}

#[derive(Debug, Default)]
struct JournalState {
    /// Per-journal byte cap tripped: stop appending DATA for the rest of the
    /// stream. Replay degrades to the chunks already on disk; the terminal
    /// done marker still lands past the cap so tail-followers terminate.
    overflow: bool,
    fh: Option<tokio::fs::File>,
    /// Buffered append path: a per-chunk write was the streaming hot path.
    buf: Vec<u8>,
    buf_since: Option<Instant>,
    /// Bytes already written by this process; None means "stat the file on
    /// the first write" (the owner line may predate us).
    size: Option<i64>,
}

impl StreamJournal {
    pub fn new(path: PathBuf, max_bytes: i64) -> Self {
        StreamJournal {
            path,
            max_bytes: max_bytes.max(1024),
            flush_bytes: 64 * 1024,
            flush_ms: 50.0,
            state: AsyncMutex::new(JournalState::default()),
            last_seq: AtomicI64::new(0),
        }
    }

    /// The seq-0 ownership line for `key_id` (schema: see the module docs).
    pub fn owner_record(key_id: &str) -> Vec<u8> {
        let mut rec = serde_json::to_vec(&json!({
            "seq": 0,
            "ts": now_secs(),
            "owner": key_id,
        }))
        .unwrap_or_default();
        rec.push(b'\n');
        rec
    }

    /// Port of `persist_owner_sync` — write the ownership line, waiting until
    /// the OS has it durably.
    ///
    /// Distinct from the fire-and-forget write in `JournalStore::open`:
    /// `flush` only moves the bytes to the OS and `open`'s write runs on a
    /// worker thread whose failure is survivable (the in-memory intent still
    /// scopes the journal). This method is for the opposite situation — the
    /// caller must KNOW the owner line survived, because it is about to
    /// promise durability (AUDIT #320): fsync on both the file handle and,
    /// where the platform supports it, the directory entry. A crash between
    /// "OS acked the write" and "the disk committed it" otherwise loses
    /// exactly the line the replay gate reads after restart.
    ///
    /// Returns the error on failure — the caller decides what failing to
    /// persist means. Any bytes written before the failure are fine: the
    /// line is idempotent (same shape, fresh ts) and `owner_of` reads the
    /// first seq-0 line.
    ///
    /// (The Python method is sync and every caller reached it through
    /// `asyncio.to_thread`; the Rust port internalizes that hop — the
    /// blocking open+write+fsync run on the blocking pool.)
    pub async fn persist_owner(&self, key_id: &str) -> std::io::Result<()> {
        let record = Self::owner_record(key_id);
        let path = self.path.clone();
        // The directory entry itself must be durable, or a crash can lose the
        // FILE CREATION while keeping the data blocks (POSIX). Windows
        // cannot fsync a directory handle; there the create is already
        // metadata-committed by the close, which is the best the platform
        // offers.
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut fh = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&path)?;
            fh.write_all(&record)?;
            fh.flush()?;
            fh.sync_all()?;
            if *DIR_FSYNC {
                if let Some(parent) = path.parent() {
                    std::fs::File::open(parent)?.sync_all()?;
                }
            }
            Ok(())
        })
        .await
        .map_err(std::io::Error::other)??;
        // The cached size no longer describes the file; re-stat on next write.
        let mut st = self.state.lock().await;
        st.size = None;
        Ok(())
    }

    /// Last data-record sequence number appended (the Python property).
    pub fn last_seq(&self) -> i64 {
        self.last_seq.load(Ordering::Acquire)
    }

    /// The Python's `_encode_record`.
    fn encode_record(seq: i64, chunk: &[u8], done: bool, first_seq: Option<i64>) -> Vec<u8> {
        let rec = json!({
            "seq": seq,
            "ts": now_secs(),
            "data": B64.encode(chunk),
            "done": done,
            // The chunk's FIRST frame. A chunk can hold several frames, and
            // the client names a single frame in its `Last-Event-ID`, so the
            // reader needs both ends of the range to slice at frame
            // granularity. Absent on records written before the field
            // existed, where it defaults to `seq` (a single-frame chunk).
            "fs": first_seq.unwrap_or(seq),
        });
        let mut out = serde_json::to_vec(&rec).unwrap_or_default();
        out.push(b'\n');
        out
    }

    /// Port of `append` — append one chunk to the journal.
    ///
    /// `seq` is the sequence number of the chunk's LAST frame and `first_seq`
    /// that of its FIRST frame; the two differ when the chunk carries several
    /// SSE frames (the encoders' terminal frames do). A reader that must
    /// answer "the frames after this cursor" needs both.
    ///
    /// Writes are buffered: a per-chunk blocking-pool hop plus a `stat` and a
    /// write syscall was the hot path for every streamed token. Records now
    /// accumulate in the buffer and reach disk when it crosses
    /// `flush_bytes`, when `flush_ms` elapses, or on the terminal record.
    /// Replay readers flush the active journal first, so a reconnect never
    /// misses a record that is still in memory.
    pub async fn append(
        &self,
        seq: i64,
        chunk: &[u8],
        done: bool,
        first_seq: Option<i64>,
    ) -> std::io::Result<()> {
        let record = Self::encode_record(seq, chunk, done, first_seq);
        let mut st = self.state.lock().await;
        if done {
            // Terminal: everything before it must land first, then the done
            // marker is written directly (it must never sit behind a full
            // buffer when the reader checks completion). It also bypasses the
            // byte cap (see `write_locked`).
            self.flush_locked(&mut st).await?;
            self.write_locked(&mut st, &record, true).await?;
            self.last_seq.store(seq, Ordering::Release);
            return Ok(());
        }
        st.buf.extend_from_slice(&record);
        let now = Instant::now();
        if st.buf_since.is_none() {
            st.buf_since = Some(now);
        }
        let deadline_due = st
            .buf_since
            .map(|s| now.duration_since(s).as_secs_f64() * 1000.0 >= self.flush_ms)
            .unwrap_or(false);
        if st.buf.len() >= self.flush_bytes || deadline_due {
            self.flush_locked(&mut st).await?;
        }
        self.last_seq.store(seq, Ordering::Release);
        Ok(())
    }

    /// Push buffered records to disk (no-op when empty).
    pub async fn flush(&self) -> std::io::Result<()> {
        let mut st = self.state.lock().await;
        self.flush_locked(&mut st).await
    }

    async fn flush_locked(&self, st: &mut JournalState) -> std::io::Result<()> {
        if st.buf.is_empty() {
            st.buf_since = None;
            return Ok(());
        }
        let payload = std::mem::take(&mut st.buf);
        st.buf_since = None;
        self.write_locked(st, &payload, false).await
    }

    async fn write_locked(
        &self,
        st: &mut JournalState,
        payload: &[u8],
        terminal: bool,
    ) -> std::io::Result<()> {
        if st.overflow && !terminal {
            return Ok(());
        }
        if st.fh.is_none() {
            // The Python's `_open_sync`: mkdir parents, open append.
            if let Some(parent) = self.path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let fh = tokio::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&self.path)
                .await?;
            st.fh = Some(fh);
        }
        let mut size = match st.size {
            Some(s) => s,
            // None means "stat the file on the first write" — the owner line
            // may predate us. A stat failure reads as 0, like the Python.
            None => std::fs::metadata(&self.path)
                .map(|m| m.len() as i64)
                .unwrap_or(0),
        };
        if size + payload.len() as i64 > self.max_bytes && !terminal {
            // Python `_write_locked`: when a batch crosses the byte cap, latch
            // `_overflow` and drop the ENTIRE batch (no partial prefix write),
            // leaving `_size` unchanged. Later non-terminal writes short-circuit
            // above; only the terminal done marker bypasses the cap.
            st.overflow = true;
            return Ok(());
        }
        // tokio::fs::File is unbuffered — each write is its own syscall on
        // the blocking pool, like the Python's `fh.write`. The explicit
        // `flush` matches the Python's `fh.flush`: without it the runtime may
        // still be holding the bytes when a sync reader opens the file, so a
        // replay right after `finish` sees nothing.
        let fh = st.fh.as_mut().expect("fh opened above");
        fh.write_all(payload).await?;
        fh.flush().await?;
        size += payload.len() as i64;
        st.size = Some(size);
        Ok(())
    }

    /// Write the done marker at `seq` and close the journal.
    pub async fn finish(&self, seq: i64) -> std::io::Result<()> {
        self.append(seq, b"", true, None).await?;
        self.aclose().await
    }

    /// Flush and close the file handle. The buffered records land first.
    pub async fn aclose(&self) -> std::io::Result<()> {
        let mut st = self.state.lock().await;
        self.flush_locked(&mut st).await?;
        if let Some(mut fh) = st.fh.take() {
            // Drain whatever the runtime still holds for this handle before
            // dropping it; a bare drop schedules a background flush that a
            // reader can outrace.
            fh.flush().await?;
        }
        Ok(())
    }
}

/// Port of `JournalStore` — registry of active journals + sweep/replay
/// operations on the journal dir.
pub struct JournalStore {
    dir: PathBuf,
    ttl_s: f64,
    max_bytes: i64,
    /// Sync-locked registry (the Python's plain dicts, read/mutated from both
    /// the event loop and worker threads). The Python could lean on the
    /// single-threaded loop; Rust cannot, so every access takes the lock.
    inner: Mutex<StoreInner>,
    /// Serializes `open`'s create+touch+owner-write section (the Python's
    /// asyncio.Lock — a std lock cannot be held across awaits).
    open_lock: AsyncMutex<()>,
    sweeper: Mutex<Option<tokio::task::JoinHandle<()>>>,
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

/// `is_expired`'s body: True when the file is missing, unstatable, or its
/// mtime is older than the TTL.
fn path_is_expired(path: &Path, ttl_s: f64, now: Option<f64>) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return true;
    };
    let now = now.unwrap_or_else(now_secs);
    match mtime_secs(&meta) {
        Some(mtime) => now - mtime > ttl_s,
        None => true,
    }
}

/// Port of `_unlink_expired` — delete expired journal files on a worker
/// thread. Returns their paths.
///
/// Reclaim of each intent happens exactly when the journal it describes is
/// unlinked, so the map is bounded by the journals still on disk. An intent
/// whose file is merely *not active* is kept: a finished stream stays
/// replayable for its TTL and still needs its owner to gate it.
fn unlink_expired(dir: &Path, ttl_s: f64, now: Option<f64>) -> HashSet<PathBuf> {
    let now = now.unwrap_or_else(now_secs);
    if std::fs::create_dir_all(dir).is_err() {
        return HashSet::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return HashSet::new();
    };
    let mut unlinked = HashSet::new();
    for entry in entries.flatten() {
        let p = entry.path();
        let is_journal = p
            .file_name()
            .is_some_and(|n| n.to_string_lossy().ends_with(".jsonl"));
        if !is_journal {
            continue;
        }
        let expired = std::fs::metadata(&p)
            .ok()
            .and_then(|m| mtime_secs(&m))
            .map(|mtime| now - mtime > ttl_s)
            .unwrap_or(false);
        if expired && std::fs::remove_file(&p).is_ok() {
            unlinked.insert(p);
        }
    }
    unlinked
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// Per-test scratch directory (the Python tests use pytest's tmp_path).
    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            // A per-run timestamp, not just pid+counter: a recycled pid would
            // otherwise collide with a leftover dir from a killed earlier run
            // and silently poison the journal tests with stale files.
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let p = std::env::temp_dir().join(format!(
                "wiwi-streaming-tape-store-{}-{stamp}-{n}",
                std::process::id()
            ));
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn store(dir: &TempDir) -> JournalStore {
        JournalStore::new(dir.0.join("journals"), 600.0, 1 << 20)
    }

    // -- the core journal lifecycle (test_cache_and_journal.py) --------------

    #[tokio::test]
    async fn journal_append_read_finish() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("req1", None).await;
        j.append(1, b"id: 1\ndata: a\n\n", false, None)
            .await
            .unwrap();
        j.append(2, b"id: 2\ndata: b\n\n", false, None)
            .await
            .unwrap();
        assert_eq!(j.last_seq(), 2);
        assert!(!s.is_complete("req1"));
        j.finish(2).await.unwrap();
        assert!(s.is_complete("req1"));

        let recs = s.read_after("req1", 0);
        assert_eq!(recs.iter().map(|r| r.0).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(recs[0].1, b"id: 1\ndata: a\n\n".to_vec());
        assert_eq!(s.read_after("req1", 1)[0].0, 2);
        assert!(s.read_after("nope", 0).is_empty());
        assert!(!s.is_expired("req1", None));
    }

    #[tokio::test]
    async fn journal_overflow_still_writes_done_marker() {
        let tmp = TempDir::new();
        let s = JournalStore::new(tmp.0.join("journals"), 600.0, 1024);
        let j = s.open("overflow", Some("kid")).await;
        j.append(1, b"data: ok\n\n", false, None).await.unwrap();
        j.flush().await.unwrap();
        j.append(2, &[b'x'; 2000], false, None).await.unwrap();
        j.finish(2).await.unwrap();
        assert_eq!(j.last_seq(), 2);
        assert!(s.is_complete("overflow"));
        let recs = s.read_after("overflow", 0);
        assert_eq!(recs.iter().map(|r| r.0).collect::<Vec<_>>(), vec![1]);
    }

    #[tokio::test]
    async fn journal_tolerates_torn_line() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("req2", None).await;
        j.append(1, b"data: a\n\n", false, None).await.unwrap();
        j.aclose().await.unwrap();
        let path = s.path_for("req2");
        // Simulate a torn write from a crash mid-record.
        {
            use std::io::Write;
            let mut fh = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            fh.write_all(br#"{"seq":2,"ts":"#).unwrap();
        }
        let recs = s.read_after("req2", 0);
        assert_eq!(recs.iter().map(|r| r.0).collect::<Vec<_>>(), vec![1]);
    }

    #[tokio::test]
    async fn journal_skips_non_record_and_bad_base64_lines() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let rid = "corrupt";
        let path = s.path_for(rid);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut raw = Vec::new();
        raw.extend_from_slice(&StreamJournal::owner_record("kid"));
        raw.extend_from_slice(b"123\n");
        raw.extend_from_slice(b"{\"seq\": true, \"data\": \"\"}\n");
        raw.extend_from_slice(b"{\"seq\": 2, \"data\": \"!!!not-base64!!!\"}\n");
        raw.extend_from_slice(&StreamJournal::encode_record(
            1,
            b"data: hi\n\n",
            false,
            Some(1),
        ));
        std::fs::write(&path, raw).unwrap();
        assert_eq!(s.owner_of(rid), Some("kid".to_string()));
        let recs = s.read_after(rid, 0);
        assert_eq!(recs.iter().map(|r| r.0).collect::<Vec<_>>(), vec![1]);
    }

    #[tokio::test]
    async fn journal_sweep_removes_expired_only() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("old", None).await;
        j.append(1, b"data: x\n\n", false, None).await.unwrap();
        j.aclose().await.unwrap();
        let old_path = s.path_for("old");
        // Age the file past the 600 s TTL.
        let t = SystemTime::now() - Duration::from_secs(7200);
        let fh = std::fs::File::open(&old_path).unwrap();
        fh.set_times(std::fs::FileTimes::new().set_accessed(t).set_modified(t))
            .unwrap();
        drop(fh);

        s.open("fresh", None).await;
        assert_eq!(s.sweep(None), 1);
        assert!(!old_path.exists());
        assert!(s.path_for("fresh").exists());
    }

    #[test]
    fn journal_path_sanitized() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let p = s.path_for("../evil/../id");
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        assert!(!p.to_str().unwrap().contains(".."), "path: {}", p.display());
        assert!(!name.contains('/'), "name: {name}");
        // Non-conforming ids hash to an `h`-prefixed name (AUDIT #191) that
        // cannot collide with the conforming space.
        assert!(name.starts_with('h') && name.ends_with(".jsonl"));
        // Conforming ids keep the historical <id>.jsonl name.
        let plain = s.path_for("0d76f7149cb048dc");
        assert!(plain.ends_with("0d76f7149cb048dc.jsonl"));
        // Injective: two distinct crafted ids never share a file.
        assert_ne!(s.path_for("a/b"), s.path_for("a.b"));
        assert_ne!(s.path_for("a b"), s.path_for("a!b"));
    }

    // -- ownership (#67 / #110 / #112 / #126) --------------------------------

    #[tokio::test]
    async fn owner_write_failure_fails_closed_via_intent() {
        // The #110 defect: a lost owner write must not make A's journal
        // readable by B. Simulated by removing the owner line from the file
        // after open() recorded its intent — the exact on-disk state a lost
        // write leaves.
        let tmp = TempDir::new();
        let s = store(&tmp);
        let rid = "0d76f7149cb048dc";
        s.open(rid, Some("kid-A")).await;
        // Simulate the lost write: strip the owner line, keep nothing else.
        let path = s.path_for(rid);
        std::fs::write(&path, b"").unwrap();
        assert_eq!(s.owner_of(rid), Some("kid-A".to_string()));
        assert!(s.has_owner_intent(rid));
    }

    #[tokio::test]
    async fn healthy_owner_write_is_unchanged() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let rid = "0d76f7149cb048dc";
        let j = s.open(rid, Some("kid-A")).await;
        j.append(1, b"data: a\n\n", false, None).await.unwrap();
        j.finish(1).await.unwrap();

        assert_eq!(s.owner_of(rid), Some("kid-A".to_string()));
        // Ownership must survive release (it is read from the journal, not
        // memory).
        s.release(rid);
        assert_eq!(s.owner_of(rid), Some("kid-A".to_string()));
    }

    #[tokio::test]
    async fn legacy_journal_with_no_intent_stays_readable() {
        // A pre-#67 journal has neither an intent entry nor an owner record;
        // the documented restart-replay compat must survive.
        let tmp = TempDir::new();
        let s = store(&tmp);
        let rid = "0d76f7149cb048dc";
        let j = s.open(rid, None).await; // no key_id — the pre-#67 shape
        j.append(1, b"data: legacy\n\n", false, None).await.unwrap();
        j.finish(1).await.unwrap();
        s.release(rid);

        assert_eq!(s.owner_of(rid), None);
        assert!(!s.has_owner_intent(rid));
    }

    #[tokio::test]
    async fn forget_owner_drops_a_dropped_journals_intent() {
        // AUDIT #395: release keeps the intent on purpose; the #320 drop path
        // must forget it entirely.
        let tmp = TempDir::new();
        let s = store(&tmp);
        let rid = "0d76f7149cb048dc";
        let j = s.open(rid, Some("kid-A")).await;
        assert_eq!(s.owner_of(rid), Some("kid-A".to_string()));
        s.release(rid);
        // Still owned after release alone: the replayable file needs its
        // gate.
        assert_eq!(s.owner_of(rid), Some("kid-A".to_string()));

        let _ = std::fs::remove_file(&j.path); // the file is gone
        s.forget_owner(rid);
        assert_eq!(s.owner_of(rid), None);
        assert!(!s.has_owner_intent(rid));
    }

    #[tokio::test]
    async fn forget_owner_is_a_noop_for_an_unknown_request() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        s.forget_owner("never-opened");
        s.forget_owner(""); // the empty-id edge
        assert_eq!(s.owner_of("never-opened"), None);
    }

    #[tokio::test]
    async fn forgetting_one_journal_does_not_disturb_another() {
        // The map is shared; a cleanup that dropped more than it was asked
        // to would re-open #175 for every concurrent stream.
        let tmp = TempDir::new();
        let s = store(&tmp);
        let keep = "0d76f7149cb048dc";
        let drop_rid = "1a2b3c4d5e6f7081";
        let jd = s.open(drop_rid, Some("kid-B")).await;
        s.open(keep, Some("kid-A")).await;

        let _ = std::fs::remove_file(&jd.path);
        s.release(drop_rid);
        s.forget_owner(drop_rid);

        assert_eq!(s.owner_of(drop_rid), None);
        assert_eq!(s.owner_of(keep), Some("kid-A".to_string()));
    }

    #[tokio::test]
    async fn persist_owner_survives_restart() {
        // AUDIT #320: the durable owner write is PRIMARY before any data
        // frame; a fresh store (same file) reads the owner back.
        let tmp = TempDir::new();
        let s = store(&tmp);
        let rid = "0d76f7149cb048dc";
        let j = s.open(rid, Some("kid-A")).await;
        j.persist_owner("kid-A").await.unwrap();
        s.note_owner_durable(rid);
        assert!(s.owner_intent_durable(rid));

        // A "restart": a new store over the same directory.
        let s2 = JournalStore::new(&s.dir, 600.0, 1 << 20);
        assert_eq!(s2.owner_of(rid), Some("kid-A".to_string()));
    }

    // -- replay_state (test_fix_round173) ------------------------------------

    #[tokio::test]
    async fn replay_state_answers_the_whole_gate_from_one_read() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("s1", Some("kid-A")).await;
        j.append(1, b"data: a\n\n", false, Some(1)).await.unwrap();
        j.finish(1).await.unwrap();
        s.release("s1");

        let st = s.replay_state("s1", 0).await;
        assert_eq!(st.owner.as_deref(), Some("kid-A"));
        assert_eq!(st.frames.iter().map(|f| f.0).collect::<Vec<_>>(), vec![1]);
        assert!(st.complete);
        assert!(!st.active);

        let j2 = s.open("s2", Some("kid-B")).await;
        j2.append(1, b"data: b\n\n", false, Some(1)).await.unwrap();
        let st2 = s.replay_state("s2", 0).await;
        assert_eq!(st2.owner.as_deref(), Some("kid-B"));
        assert!(!st2.complete);
        assert!(st2.active);

        let st3 = s.replay_state("nope", 0).await;
        assert_eq!(st3.owner, None);
        assert!(st3.frames.is_empty());
        assert!(!st3.complete);
        assert!(!st3.active);
    }

    #[tokio::test]
    async fn replay_state_slices_frames_at_the_cursor() {
        // The frame-granularity cursor (#493) survives the consolidated
        // read.
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("s1", Some("kid-A")).await;
        // One chunk carrying two frames, numbered 1..2 (first_seq=1).
        j.append(2, b"data: a\n\ndata: b\n\n", false, Some(1))
            .await
            .unwrap();
        j.finish(2).await.unwrap();
        s.release("s1");

        let seqs = |frames: &[(i64, Vec<u8>)]| frames.iter().map(|f| f.0).collect::<Vec<_>>();
        let st = s.replay_state("s1", 0).await;
        assert_eq!(seqs(&st.frames), vec![1, 2]);
        assert_eq!(st.frames[1].1, b"data: b\n\n".to_vec());
        let st = s.replay_state("s1", 1).await;
        assert_eq!(seqs(&st.frames), vec![2]);
        let st = s.replay_state("s1", 2).await;
        assert!(st.frames.is_empty());
    }

    #[tokio::test]
    async fn zero_frame_stream_is_complete() {
        // finish(0) writes the done record at seq 0; the -1 cursor must not
        // filter it out.
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("z", None).await;
        j.finish(0).await.unwrap();
        assert!(s.is_complete("z"));
        assert!(s.is_complete_async("z").await);
        assert!(s.read_after("z", 0).is_empty());
    }

    #[tokio::test]
    async fn buffered_records_are_visible_to_a_sync_read() {
        // append() buffers; a sync read_after must see the buffered records
        // without a flush.
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("b", None).await;
        j.append(1, b"data: buffered\n\n", false, None)
            .await
            .unwrap();
        let recs = s.read_after("b", 0);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].1, b"data: buffered\n\n".to_vec());
    }

    #[tokio::test]
    async fn done_record_lands_even_behind_a_full_buffer() {
        // The terminal record is written directly, never buffered behind
        // the cap.
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("d", None).await;
        j.append(1, b"data: a\n\n", false, None).await.unwrap(); // still buffered
        assert!(!s.is_complete("d"));
        j.finish(1).await.unwrap();
        assert!(s.is_complete("d"));
    }

    // -- the reconnect tail (JournalTail) -----------------------------------

    #[tokio::test]
    async fn tail_reader_consumes_incrementally() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("t", None).await;
        j.append(1, b"data: a\n\n", false, Some(1)).await.unwrap();
        j.aclose().await.unwrap();

        let mut tail = s.tail_reader("t", 0);
        assert_eq!(tail.last_seq(), 0);
        let got = tail.read_next();
        assert_eq!(got, vec![(1, b"data: a\n\n".to_vec(), false)]);
        assert_eq!(tail.last_seq(), 1);
        // Nothing new: an idle poll reads nothing.
        assert!(tail.read_next().is_empty());
    }

    #[tokio::test]
    async fn tail_done_record_terminates_the_loop() {
        // AUDIT #282: the done record carries the SAME seq as the last data
        // record; the advancing-cursor filter must not drop it.
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("t2", None).await;
        j.append(3, b"data: c\n\n", false, Some(3)).await.unwrap();
        j.finish(3).await.unwrap();

        let mut tail = s.tail_reader("t2", 0);
        let mut saw_data = false;
        let mut saw_done = false;
        for (seq, chunk, done) in tail.read_next() {
            if done {
                saw_done = true;
                assert_eq!(seq, 3);
                assert!(chunk.is_empty());
            } else {
                saw_data = true;
                assert_eq!(chunk, b"data: c\n\n".to_vec());
            }
        }
        assert!(saw_data);
        assert!(saw_done, "the done record must terminate the tail loop");
    }

    #[tokio::test]
    async fn tail_does_not_consume_a_torn_line() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("t3", None).await;
        j.append(1, b"data: a\n\n", false, None).await.unwrap();
        j.aclose().await.unwrap();
        let path = s.path_for("t3");
        {
            use std::io::Write;
            let mut fh = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            // Torn mid-record: no newline, so the tail must leave it pending.
            fh.write_all(br#"{"seq":2,"done":false,"data":"ZGF0YTogYgoK""#)
                .unwrap();
        }
        let mut tail = s.tail_reader("t3", 0);
        let got = tail.read_next();
        assert_eq!(got.len(), 1); // only the whole record
                                  // The torn line is still pending: complete it and read it next poll.
        {
            use std::io::Write;
            let mut fh = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            fh.write_all(b"}\n").unwrap();
        }
        let got2 = tail.read_next();
        assert_eq!(got2, vec![(2, b"data: b\n\n".to_vec(), false)]);
        // Recomposed: nothing left.
        assert!(tail.read_next().is_empty());
        assert!(!tail.truncated());
    }

    #[tokio::test]
    async fn tail_reports_truncation() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("t4", None).await;
        j.append(1, b"data: a\n\n", false, None).await.unwrap();
        j.aclose().await.unwrap();
        let path = s.path_for("t4");
        let mut tail = s.tail_reader("t4", 0);
        tail.read_next();
        assert!(!tail.truncated());
        // Missing file: Python's `truncated()` swallows the OSError and
        // returns False — a vanished journal reads as "no new data", and the
        // caller's empty read drives the fallback, not this flag.
        let _ = std::fs::remove_file(&path);
        assert!(!tail.truncated());
        assert!(!tail.truncated_async().await);
    }

    #[tokio::test]
    async fn tail_read_next_async_matches_sync() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("t5", None).await;
        j.append(1, b"data: a\n\n", false, None).await.unwrap();
        j.append(2, b"data: b\n\n", false, None).await.unwrap();
        j.finish(2).await.unwrap();

        let mut tail = s.tail_reader("t5", 0);
        let got = tail.read_next_async().await;
        assert_eq!(got.len(), 3); // two data frames + done
        assert_eq!(got[0].0, 1);
        assert_eq!(got[1].0, 2);
        assert!(got[2].2);
    }

    // -- TTL ------------------------------------------------------------------

    #[tokio::test]
    async fn is_expired_uses_the_ttl() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = s.open("e", None).await;
        j.aclose().await.unwrap();
        let path = s.path_for("e");
        assert!(!s.is_expired("e", None));
        // Missing file reads as expired.
        let _ = std::fs::remove_file(&path);
        assert!(s.is_expired("e", None));
        assert!(s.is_expired_async("e", None).await);
    }

    // -- the per-journal byte cap ---------------------------------------------

    #[tokio::test]
    async fn overflow_stops_appending() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = Arc::new(StreamJournal::new(s.path_for("cap"), 1024));
        // One encoded record for a 400-byte chunk is ~600 bytes, so the first
        // record fits under the cap and the second crosses it.
        let big = vec![b'x'; 400];
        j.append(1, &big, false, None).await.unwrap();
        // Flush record 1 first so the cap-crossing append lands in its own
        // batch (Python drops the whole crossing batch, not a prefix).
        j.flush().await.unwrap();
        j.append(2, &big, false, None).await.unwrap(); // pushes past 1 KiB
        j.finish(2).await.unwrap();
        // Replay degrades to the data records that fit, but the tiny terminal
        // done marker still lands past the cap so a reconnecting tail loop
        // terminates instead of waiting for the TTL (round 229).
        assert!(s.is_complete("cap"));
        assert_eq!(s.read_after("cap", 0).len(), 1);
    }

    #[tokio::test]
    async fn overflow_drops_whole_crossing_batch_and_all_later_data() {
        let tmp = TempDir::new();
        let s = store(&tmp);
        let j = StreamJournal::new(s.path_for("batchcap"), 1024);
        // First flush lands comfortably under the cap.
        j.append(1, b"data: one\n\n", false, None).await.unwrap();
        j.flush().await.unwrap();
        let first = s.read_after("batchcap", 0);
        assert_eq!(first.len(), 1);

        // Two records in ONE flush whose combined size crosses the cap (the
        // first record alone still fits in the remaining room): Python drops
        // the whole payload, not the record prefix that fits.
        j.append(2, &[b'a'; 300], false, None).await.unwrap();
        j.append(3, &[b'c'; 600], false, None).await.unwrap();
        j.flush().await.unwrap();
        assert_eq!(s.read_after("batchcap", 0).len(), 1);

        // Once latched, even a tiny subsequent batch is skipped...
        j.append(4, b"x", false, None).await.unwrap();
        j.flush().await.unwrap();
        assert_eq!(s.read_after("batchcap", 0).len(), 1);

        // ...but the terminal done marker still lands and completes the journal.
        j.finish(4).await.unwrap();
        assert!(s.is_complete("batchcap"));
        let recs = s.read_after("batchcap", 0);
        assert_eq!(recs.iter().map(|r| r.0).collect::<Vec<_>>(), vec![1]);
    }

    // -- the sweeper lifecycle -------------------------------------------------

    #[tokio::test]
    async fn start_stop_sweeper_is_idempotent() {
        let tmp = TempDir::new();
        let s = Arc::new(store(&tmp));
        s.start(0.05);
        s.start(0.05); // idempotent while running
        tokio::time::sleep(Duration::from_millis(150)).await;
        s.stop().await;
        // Stopped: the handle is gone and stop is a no-op.
        assert!(s.sweeper.lock().is_none());
        s.stop().await;
    }

    #[tokio::test]
    async fn sweep_reclaims_the_intent_of_an_unlinked_journal() {
        // The intent map is bounded by the journals on disk: sweep drops an
        // intent exactly when it unlinks its file.
        let tmp = TempDir::new();
        let s = store(&tmp);
        let rid = "0d76f7149cb048dc";
        s.open(rid, Some("kid-A")).await;
        s.release(rid);
        assert!(s.has_owner_intent(rid));
        // Age the file past the TTL, then sweep.
        let path = s.path_for(rid);
        let t = SystemTime::now() - Duration::from_secs(7200);
        let fh = std::fs::File::open(&path).unwrap();
        fh.set_times(std::fs::FileTimes::new().set_accessed(t).set_modified(t))
            .unwrap();
        drop(fh);
        assert_eq!(s.sweep_async(None).await, 1);
        assert!(!s.has_owner_intent(rid));
    }
}
