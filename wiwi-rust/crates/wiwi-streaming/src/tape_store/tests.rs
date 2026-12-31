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
