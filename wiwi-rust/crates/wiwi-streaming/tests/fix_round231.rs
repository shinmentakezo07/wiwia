//! Port of tests/test_fix_round231.py — SSE splitter scaling and multiline
//! frame payloads (a raw multiline payload can neither end a frame early nor
//! forge an event line).

use bytes::Bytes;
use futures::StreamExt;
use wiwi_streaming::{
    iter_sse_lines, split_frames, split_sse_lines, sse_frame, LineSSEParser, SSELineSplitter,
};

#[test]
fn test_long_line_split_across_many_chunks_is_reassembled() {
    let mut splitter = SSELineSplitter::new();
    let mut out: Vec<String> = Vec::new();
    for _ in 0..5000 {
        out.extend(splitter.feed("x"));
    }
    out.extend(splitter.feed("\n"));
    out.extend(splitter.flush());
    assert_eq!(out, vec!["x".repeat(5000)]);
}

#[test]
fn test_splitter_terminator_semantics_are_unchanged() {
    assert_eq!(split_sse_lines("a\r\nb\rc\nd"), vec!["a", "b", "c", "d"]);
    assert_eq!(split_sse_lines("abc\r"), vec!["abc"]);
    assert_eq!(split_sse_lines("\r"), vec![""]);
    assert_eq!(split_sse_lines("abc\r\r"), vec!["abc", ""]);
}

#[test]
fn test_splitter_holds_trailing_cr_across_chunks() {
    let mut splitter = SSELineSplitter::new();
    assert!(splitter.feed("abc\r").is_empty());
    assert!(splitter.feed("").is_empty());
    assert_eq!(splitter.feed("\ndef"), vec!["abc"]);
    assert_eq!(splitter.flush(), vec!["def"]);
}

#[test]
fn test_sse_frame_multiline_payload_cannot_forge_a_frame() {
    let frame = sse_frame("", b"a\n\nevent: x\r\nb", None);
    assert_eq!(
        frame,
        b"data: a\ndata: \ndata: event: x\ndata: b\n\n".to_vec()
    );
    // One frame, not three: no payload line left unprefixed.
    let expected: &[u8] = b"data: a\ndata: \ndata: event: x\ndata: b";
    assert_eq!(split_frames(&frame), vec![expected]);
}

#[tokio::test]
async fn test_multiline_payload_roundtrips_through_parser() {
    let frame = sse_frame("message", b"a\n\nevent: x\r\nb", None);
    let src = futures::stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from(frame))]);
    let mut lines = Box::pin(iter_sse_lines(src));
    let mut parser = LineSSEParser::new(false);
    let mut events = Vec::new();
    while let Some(line) = lines.next().await {
        let line = line.unwrap();
        if let Some(evt) = parser.feed_line(&line) {
            events.push(evt);
        }
    }
    if let Some(evt) = parser.flush() {
        events.push(evt);
    }
    let pairs: Vec<(String, String)> = events.into_iter().map(|e| (e.event, e.data)).collect();
    assert_eq!(
        pairs,
        vec![("message".to_string(), "a\n\nevent: x\nb".to_string())]
    );
}
