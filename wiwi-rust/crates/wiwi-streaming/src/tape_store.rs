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
//!
//! The implementation is split across focused submodules under
//! `tape_store/`; this module is the facade that re-exports the public
//! surface, so `wiwi_streaming::tape_store::*` paths are unchanged.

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

mod journal;
mod records;
mod store;
mod tail;

pub use journal::StreamJournal;
pub use records::frames_after;
pub use store::{JournalStore, ReplayState};
pub use tail::JournalTail;

#[cfg(test)]
mod tests;
