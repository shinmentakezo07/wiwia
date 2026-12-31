use super::*;

#[test]
fn splitter_handles_all_three_terminators() {
    let mut s = SSELineSplitter::new();
    assert_eq!(s.feed("a\r\nb\rc\nd"), vec!["a", "b", "c"]);
    assert_eq!(s.flush(), vec!["d"]);
}

#[test]
fn splitter_holds_back_trailing_cr() {
    let mut s = SSELineSplitter::new();
    assert_eq!(s.feed("abc\r"), Vec::<String>::new()); // CR held back
    assert_eq!(s.feed("\ndef"), vec!["abc"]);
    assert_eq!(s.flush(), vec!["def"]);
}

#[test]
fn splitter_does_not_split_on_unicode_newlines() {
    // U+2028 is legal unescaped inside a JSON string and must NOT end a
    // line (AUDIT #566).
    let mut s = SSELineSplitter::new();
    let text = format!("data: {{\"a\": \"x{}y\"}}\n\n", '\u{2028}');
    let fed = s.feed(&text);
    assert_eq!(fed.len(), 2);
    assert_eq!(fed[0], format!("data: {{\"a\": \"x{}y\"}}", '\u{2028}'));
    assert_eq!(fed[1], "");
    assert_eq!(s.flush(), Vec::<String>::new());
}

#[test]
fn incremental_utf8_reassembles_split_chars() {
    let mut d = IncrementalUtf8::new();
    let full = "héllo→🎉";
    let bytes = full.as_bytes();
    let (a, b) = bytes.split_at(5); // mid "é"
    let s1 = d.decode(a, false);
    let s2 = d.decode(b, false);
    assert_eq!(format!("{}{}", s1, s2), full);
    // Invalid bytes become U+FFFD, not a panic.
    let mut d2 = IncrementalUtf8::new();
    assert_eq!(d2.decode(&[0xFF, 0xFE], true), "\u{FFFD}\u{FFFD}");
}

#[test]
fn parser_frames_and_flushes() {
    let mut p = LineSSEParser::new(false);
    assert_eq!(p.feed_line("event: message"), None);
    assert_eq!(p.feed_line("data: hello"), None);
    assert_eq!(
        p.feed_line(""),
        Some(SSEEvent {
            event: "message".into(),
            data: "hello".into()
        })
    );
    // DeepSeek-style body ending on the last data line: flush recovers it.
    let mut p2 = LineSSEParser::new(false);
    p2.feed_line("data: [DONE]");
    assert_eq!(p2.flush().map(|e| e.data), Some("[DONE]".to_string()));
    assert_eq!(p2.flush(), None); // idempotent
}

#[test]
fn parser_unframed_mode() {
    let mut p = LineSSEParser::new(true);
    let evt = p.feed_line(r#"{"delta":"x"}"#);
    assert_eq!(
        evt,
        Some(SSEEvent {
            event: String::new(),
            data: r#"{"delta":"x"}"#.into()
        })
    );
    // Field lines are NOT payloads even in unframed mode (AUDIT #502).
    let mut p2 = LineSSEParser::new(true);
    assert_eq!(p2.feed_line("id: 42"), None);
    assert_eq!(p2.feed_line("retry: 1000"), None);
    // A stale event name must not leak onto the next framed event.
    let mut p3 = LineSSEParser::new(true);
    assert_eq!(p3.feed_line("event: ping"), None);
    assert_eq!(
        p3.feed_line(r#"{"a":1}"#),
        Some(SSEEvent {
            event: String::new(),
            data: r#"{"a":1}"#.into()
        })
    );
    assert_eq!(p3.feed_line("data: x"), None);
    assert_eq!(
        p3.feed_line(""),
        Some(SSEEvent {
            event: String::new(),
            data: "x".into()
        })
    );
}

#[test]
fn frames_split_on_blank_lines() {
    let chunk = b"data: a\n\ndata: b\n\ndata: [DONE]\n\n";
    let frames = split_frames(chunk);
    assert_eq!(
        frames,
        vec![&b"data: a"[..], &b"data: b"[..], &b"data: [DONE]"[..]]
    );
}

#[test]
fn sse_frame_building() {
    let f = sse_frame_str("done", "[DONE]", Some("17"));
    assert_eq!(f, b"id: 17\nevent: done\ndata: [DONE]\n\n".to_vec());
    // CRLF injection is sanitized.
    let evil = sse_frame_str("done\r\nevil: x", "[DONE]", None);
    assert_eq!(evil, b"event: doneevil: x\ndata: [DONE]\n\n".to_vec());
    // A multiline payload cannot terminate the frame or forge a field.
    let multi = sse_frame_str("", "a\n\nevent: x\r\nb", None);
    assert_eq!(
        multi,
        b"data: a\ndata: \ndata: event: x\ndata: b\n\n".to_vec()
    );
}

#[test]
fn splitter_long_line_is_linear_and_correct() {
    let mut s = SSELineSplitter::new();
    let mut lines = Vec::new();
    for _ in 0..1000 {
        lines.extend(s.feed("x"));
    }
    lines.extend(s.feed("\n"));
    assert_eq!(lines, vec!["x".repeat(1000)]);
}

#[test]
fn incremental_utf8_replaces_maximal_subparts_like_python() {
    // Verified against codecs.getincrementaldecoder("utf-8")(errors="replace").
    let mut d = IncrementalUtf8::new();
    assert_eq!(d.decode(&[0xE2, 0x82], true), "\u{FFFD}"); // 1 FFFD, not 2

    let mut d = IncrementalUtf8::new();
    assert_eq!(d.decode(&[0xF0, 0x9F, 0x92], true), "\u{FFFD}"); // 1 FFFD

    let mut d = IncrementalUtf8::new();
    assert_eq!(d.decode(&[0xEF, 0x80], false), ""); // held incomplete prefix
    assert_eq!(d.decode(&[0x00], false), "\u{FFFD}\0"); // 1 FFFD for 2-byte prefix

    let mut d = IncrementalUtf8::new();
    assert_eq!(
        d.decode(&[0xED, 0xA0, 0x80], false),
        "\u{FFFD}\u{FFFD}\u{FFFD}"
    );

    // Valid multi-byte split across chunks still reassembles.
    let mut d = IncrementalUtf8::new();
    let euro = "\u{20ac}".as_bytes();
    assert_eq!(d.decode(&euro[..1], false), "");
    assert_eq!(d.decode(&euro[1..], false), "\u{20ac}");
}

#[test]
fn unframed_payload_check_uses_python_lstrip() {
    // Python `_looks_like_payload` calls `line.lstrip()` (all Unicode
    // whitespace, including NBSP, vertical tab and U+001C); the emitted
    // event data is the ORIGINAL line.
    for prefix in ["\u{a0}", "\u{b}", "\u{1c}", "\u{c}", "\u{2028}"] {
        let mut p = LineSSEParser::new(true);
        let line = format!("{prefix}{{\"a\":1}}");
        assert_eq!(
            p.feed_line(&line),
            Some(SSEEvent {
                event: String::new(),
                data: line.clone(),
            }),
            "prefix {prefix:?} must still look like a payload"
        );
    }
}
