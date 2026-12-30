//! Port of tests/test_fix_round229.py — delta-stream contract terminals,
//! journal malformed-record tolerance, tape logprob sizing, and partial-JSON
//! trailing whitespace.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use serde_json::json;
use wiwi_streaming::{
    parse_partial, repair_to_object, validate_stream, Finish, IRStreamDelta, JournalStore,
    LogprobsDelta, PartialJSONParser, StreamError, StreamJournal, StreamStart, StreamTape,
    TextDelta,
};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("wiwi-streaming-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    fn join(&self, seg: &str) -> PathBuf {
        self.0.join(seg)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_lines(path: &Path, lines: &[Vec<u8>]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut out = Vec::new();
    for line in lines {
        out.extend_from_slice(line);
        if !line.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
    std::fs::write(path, out).unwrap();
}

// -- the delta-stream contract ------------------------------------------------

#[test]
fn test_stream_error_after_stream_end_is_a_violation() {
    let seq = vec![
        IRStreamDelta::StreamStart(StreamStart::default()),
        IRStreamDelta::Finish(Finish::default()),
        IRStreamDelta::StreamEnd,
        IRStreamDelta::StreamError(StreamError {
            message: "late".into(),
            ..Default::default()
        }),
    ];
    let problem = validate_stream(&seq).unwrap();
    assert!(problem.contains("already ended"), "problem: {problem}");
}

#[test]
fn test_second_stream_error_is_a_violation() {
    let seq = vec![
        IRStreamDelta::StreamStart(StreamStart::default()),
        IRStreamDelta::StreamError(StreamError {
            message: "first".into(),
            ..Default::default()
        }),
        IRStreamDelta::StreamError(StreamError {
            message: "second".into(),
            ..Default::default()
        }),
    ];
    let problem = validate_stream(&seq).unwrap();
    assert!(problem.contains("already ended"), "problem: {problem}");
}

#[test]
fn test_stream_error_before_terminal_remains_legal() {
    assert!(validate_stream(&[
        IRStreamDelta::StreamStart(StreamStart::default()),
        IRStreamDelta::Finish(Finish::default()),
        IRStreamDelta::StreamError(StreamError {
            message: "x".into(),
            ..Default::default()
        }),
    ])
    .is_none());
    assert!(validate_stream(&[
        IRStreamDelta::StreamStart(StreamStart::default()),
        IRStreamDelta::TextDelta(TextDelta { text: "x".into() }),
        IRStreamDelta::StreamError(StreamError {
            message: "x".into(),
            ..Default::default()
        }),
    ])
    .is_none());
}

// -- journal record parsing ---------------------------------------------------

#[tokio::test]
async fn test_journal_reader_skips_malformed_records() {
    let tmp = TempDir::new("r229-journal");
    let store = JournalStore::new(tmp.join("j"), 600.0, 1 << 20);
    let rid = "rid-corrupt";
    let good = serde_json::to_string(&json!({
        "seq": 1,
        "ts": 0.0,
        "data": base64::engine::general_purpose::STANDARD.encode(b"data: hi\n\n"),
        "done": false,
        "fs": 1
    }))
    .unwrap();
    let lines: Vec<Vec<u8>> = vec![
        StreamJournal::owner_record("kid"),
        b"123".to_vec(),
        b"[\"not\", \"a\", \"record\"]".to_vec(),
        b"{\"seq\": true, \"data\": \"\"}".to_vec(),
        b"{\"seq\": 2, \"data\": \"!!!not-base64!!!\"}".to_vec(),
        b"{\"seq\": 3, \"data\": 123}".to_vec(),
        good.into_bytes(),
    ];
    write_lines(&store.path_for(rid), &lines);

    assert_eq!(store.owner_of(rid).as_deref(), Some("kid"));
    assert_eq!(
        store.read_after(rid, 0),
        vec![(1, b"data: hi\n\n".to_vec())]
    );
    let state = store.replay_state(rid, 0).await;
    assert_eq!(state.owner.as_deref(), Some("kid"));
    assert_eq!(state.frames, vec![(1, b"data: hi\n\n".to_vec())]);
    assert!(!state.complete);
    let mut tail = store.tail_reader(rid, 0);
    assert_eq!(tail.read_next(), vec![(1, b"data: hi\n\n".to_vec(), false)]);
}

#[tokio::test]
async fn test_journal_overflow_still_writes_done_marker() {
    let tmp = TempDir::new("r229-overflow");
    let store = JournalStore::new(tmp.join("j"), 600.0, 1024);
    let j = store.open("rid-overflow", Some("kid")).await;
    j.append(1, b"data: ok\n\n", false, None).await.unwrap();
    j.flush().await.unwrap();
    let mut big = b"data: ".to_vec();
    big.extend(std::iter::repeat_n(b'x', 2000));
    big.extend_from_slice(b"\n\n");
    j.append(2, &big, false, None).await.unwrap();
    j.finish(2).await.unwrap();
    assert_eq!(j.last_seq(), 2);
    assert!(store.is_complete("rid-overflow"));
    // The over-cap chunk did not land; the earlier one still replays.
    assert_eq!(
        store.read_after("rid-overflow", 0),
        vec![(1, b"data: ok\n\n".to_vec())]
    );
}

// -- tape sizing --------------------------------------------------------------

#[test]
fn test_tape_sizes_unserializable_logprobs_without_raising() {
    // The Python case also appends a lone-surrogate logprobs map and asserts
    // it replays intact. A Rust String cannot hold a lone surrogate, so that
    // half has no analogue; the serializable sizing invariant is kept.
    let mut tape = StreamTape::default();
    let good = LogprobsDelta {
        logprobs: Some(
            json!({"content": [{"token": "hi"}]})
                .as_object()
                .unwrap()
                .clone(),
        ),
    };
    assert_eq!(tape.append(IRStreamDelta::LogprobsDelta(good)), 1);
    let before = tape.bytes();
    assert!(before > 0);
    // A None logprobs frame contributes no size.
    assert_eq!(
        tape.append(IRStreamDelta::LogprobsDelta(LogprobsDelta::default())),
        2
    );
    assert_eq!(tape.bytes(), before);
}

// -- partial JSON trailing whitespace ----------------------------------------

#[test]
fn test_partial_json_preserves_trailing_spaces_in_open_string() {
    assert_eq!(
        parse_partial("{\"a\": \"hello  ", None),
        (json!({"a": "hello  "}), false)
    );
    assert_eq!(
        repair_to_object("{\"a\": \"hello  "),
        Some(json!({"a": "hello  "}).as_object().unwrap().clone())
    );

    let mut parser = PartialJSONParser::new();
    assert_eq!(parser.feed("{\"a\": \"hello  "), json!({"a": "hello  "}));
    assert_eq!(parser.feed("world\"}"), json!({"a": "hello  world"}));
    assert_eq!(parser.finalize(), json!({"a": "hello  world"}));
}

#[test]
fn test_partial_json_trailing_whitespace_outside_string_is_handled() {
    assert_eq!(
        parse_partial("{\"a\": 1}   \n", None),
        (json!({"a": 1}), true)
    );
    assert_eq!(parse_partial("{\"a\": 1,   ", None).0, json!({"a": 1}));
    assert_eq!(parse_partial("  ", None).0, json!({}));
}
