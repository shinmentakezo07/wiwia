//! Incremental reconnect reader over one journal file.

use super::records::frames_after;
use super::*;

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
