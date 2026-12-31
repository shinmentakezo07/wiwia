//! Append-only journal for one request's encoded SSE chunks.

use super::records::{now_secs, DIR_FSYNC};
use super::*;

/// Port of `StreamJournal` — append-only journal for one request's encoded
/// SSE chunks.
#[derive(Debug)]
pub struct StreamJournal {
    /// Journal file path (the `path` attribute the Python exposes).
    pub path: PathBuf,
    max_bytes: i64,
    flush_bytes: usize,
    flush_ms: f64,
    pub(super) state: AsyncMutex<JournalState>,
    /// Last data-record seq (the Python's `last_seq` property). Atomic so
    /// the property-shaped read stays cheap and lock-free.
    last_seq: AtomicI64,
}

#[derive(Debug, Default)]
pub(super) struct JournalState {
    /// Per-journal byte cap tripped: stop appending DATA for the rest of the
    /// stream. Replay degrades to the chunks already on disk; the terminal
    /// done marker still lands past the cap so tail-followers terminate.
    overflow: bool,
    fh: Option<tokio::fs::File>,
    /// Buffered append path: a per-chunk write was the streaming hot path.
    pub(super) buf: Vec<u8>,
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
    pub(super) fn encode_record(
        seq: i64,
        chunk: &[u8],
        done: bool,
        first_seq: Option<i64>,
    ) -> Vec<u8> {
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
