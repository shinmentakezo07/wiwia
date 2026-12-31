//! Journal record helpers: time, id conformance, frame slicing, parsing and
//! expiry bookkeeping shared by the journal, tail reader and store.

use super::*;

/// `time.time()` — unix seconds as f64 (the journal's `ts` field unit).
pub(super) fn now_secs() -> f64 {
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
pub(super) fn is_conforming_id(request_id: &str) -> bool {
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
pub(super) static DIR_FSYNC: LazyLock<bool> =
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

/// One parsed journal line (the Python's `(seq, chunk, done, first, owner)`
/// tuple). Records with `seq <= last_seq` are dropped at parse time.
pub(super) struct ParsedRecord {
    pub(super) seq: i64,
    pub(super) chunk: Vec<u8>,
    pub(super) done: bool,
    pub(super) first: i64,
    pub(super) owner: Option<String>,
}

/// Port of `JournalStore._parse_records`. Tolerant of torn tails from a
/// concurrent append.
pub(super) fn parse_records(raw: &[u8], last_seq: i64) -> Vec<ParsedRecord> {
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
pub(super) fn read_records_file(path: &Path, last_seq: i64) -> Vec<ParsedRecord> {
    match std::fs::read(path) {
        Ok(raw) => parse_records(&raw, last_seq),
        Err(_) => Vec::new(),
    }
}

/// `is_expired`'s body: True when the file is missing, unstatable, or its
/// mtime is older than the TTL.
pub(super) fn path_is_expired(path: &Path, ttl_s: f64, now: Option<f64>) -> bool {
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
pub(super) fn unlink_expired(dir: &Path, ttl_s: f64, now: Option<f64>) -> HashSet<PathBuf> {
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
