//! Port of `wiwi/streaming/sse.py` — incremental SSE parsing (upstream) and
//! frame writing helpers.

use async_stream::stream;
use futures::{Stream, StreamExt};

/// Port of `SSEEvent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SSEEvent {
    /// Event name ("" when absent, e.g. OpenAI data-only frames).
    pub event: String,
    /// Joined data payload.
    pub data: String,
}

/// Port of `SSELineSplitter` — split a decoded SSE body into lines on the
/// wire's own terminators (CRLF, lone CR, LF — WHATWG HTML §9.2.6; nothing
/// else ends a line).
///
/// **Not** `str.splitlines`. The Unicode newline family (`\x0b \x0c \x1c
/// \x1d \x1e \x85 \u{2028} \u{2029}`) is legal *unescaped* inside a JSON
/// string; splitting on it tears any frame whose JSON payload carries
/// U+2028/U+2029/U+0085 into half-lines and the client silently loses that
/// delta (AUDIT #566).
#[derive(Debug, Default)]
pub struct SSELineSplitter {
    // Current (unterminated) line as fragments. Appending a fragment is O(1);
    // joining happens once when the terminator arrives, so a very long line
    // split across many chunks is linear rather than O(n^2) in both copying
    // and terminator scanning.
    parts: Vec<String>,
    pending_cr: bool,
}

impl SSELineSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    fn take_line(&mut self) -> String {
        std::mem::take(&mut self.parts).concat()
    }

    /// Return every line completed by the text so far, holding back a
    /// trailing CR that may be the first half of a CRLF whose LF is still
    /// in flight.
    pub fn feed(&mut self, text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut text = text;
        if self.pending_cr {
            if text.is_empty() {
                return out;
            }
            // A CR at the end of the previous chunk is half of a CRLF only
            // when this chunk starts with LF.
            out.push(self.take_line());
            self.pending_cr = false;
            if let Some(rest) = text.strip_prefix('\n') {
                text = rest;
            }
        }
        let bytes = text.as_bytes();
        let mut start = 0usize;
        let mut i = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'\r' => {
                    if i + 1 == bytes.len() {
                        // A CR at the very end may be half of a CRLF split
                        // across chunks; wait for the next feed rather than
                        // inventing a line boundary.
                        if i > start {
                            self.parts.push(text[start..i].to_string());
                        }
                        self.pending_cr = true;
                        start = bytes.len();
                        break;
                    }
                    if i > start {
                        self.parts.push(text[start..i].to_string());
                    }
                    // CRLF is one terminator.
                    let end = if bytes[i + 1] == b'\n' { i + 2 } else { i + 1 };
                    out.push(self.take_line());
                    i = end;
                    start = end;
                }
                b'\n' => {
                    if i > start {
                        self.parts.push(text[start..i].to_string());
                    }
                    out.push(self.take_line());
                    i += 1;
                    start = i;
                }
                _ => i += 1,
            }
        }
        if start < bytes.len() {
            self.parts.push(text[start..].to_string());
        }
        out
    }

    /// Emit the final line, terminated or not (a body may end on its last
    /// `data:` line — DeepSeek/B.A.I close with `"data: [DONE]\n"`). A
    /// trailing CR is a terminator once the body is over; it emits the line
    /// before it, even an empty one.
    pub fn flush(&mut self) -> Vec<String> {
        let had_pending_cr = self.pending_cr;
        let parts = std::mem::take(&mut self.parts);
        self.pending_cr = false;
        if parts.is_empty() && !had_pending_cr {
            return Vec::new();
        }
        vec![parts.concat()]
    }
}

/// Port of `split_sse_lines` — the whole-body counterpart of
/// `iter_sse_lines`.
pub fn split_sse_lines(text: &str) -> Vec<String> {
    let mut splitter = SSELineSplitter::new();
    let mut out = splitter.feed(text);
    out.extend(splitter.flush());
    out
}

/// Incremental UTF-8 decoder with `errors="replace"` semantics — reassembles
/// a multi-byte character split across two chunks instead of mangling it
/// (the Rust std `from_utf8_lossy` has no cross-chunk state; Python's
/// `codecs.getincrementaldecoder` is what this mirrors).
#[derive(Debug, Default)]
pub struct IncrementalUtf8 {
    pending: Vec<u8>,
}

impl IncrementalUtf8 {
    pub fn new() -> Self {
        Self::default()
    }

    /// `final_` marks end-of-input: no more bytes can complete a partial
    /// sequence, so anything still pending is replaced.
    pub fn decode(&mut self, chunk: &[u8], final_: bool) -> String {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(chunk);
        let mut out = String::new();
        let mut rest: &[u8] = &bytes;
        // Python's incremental decoder (errors="replace") replaces each
        // maximal ill-formed subpart with ONE U+FFFD and holds a valid but
        // incomplete tail sequence until the next chunk (or EOF, where the
        // whole incomplete sequence yields a single U+FFFD). std's
        // `Utf8Error` (`valid_up_to` / `error_len`) implements exactly that
        // maximal-subpart segmentation.
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    out.push_str(s);
                    rest = &[];
                    break;
                }
                Err(e) => {
                    let valid_up_to = e.valid_up_to();
                    if let Ok(valid) = std::str::from_utf8(&rest[..valid_up_to]) {
                        out.push_str(valid);
                    }
                    match e.error_len() {
                        Some(error_len) => {
                            out.push('\u{FFFD}');
                            rest = &rest[valid_up_to + error_len..];
                        }
                        None => {
                            // Incomplete valid prefix of a multi-byte char.
                            rest = &rest[valid_up_to..];
                            break;
                        }
                    }
                }
            }
        }
        if final_ {
            if !rest.is_empty() {
                out.push('\u{FFFD}');
            }
        } else {
            self.pending = rest.to_vec();
        }
        out
    }
}

/// Port of `iter_sse_lines` — turn raw upstream body chunks into SSE lines.
/// Use this instead of a generic line-splitting helper, which splits on the
/// Unicode newline family and tears any frame whose JSON payload carries
/// U+2028/U+2029/U+0085 (AUDIT #566).
pub fn iter_sse_lines<S, E>(chunks: S) -> impl Stream<Item = Result<String, E>> + Send
where
    S: Stream<Item = Result<bytes::Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    stream! {
        let mut decoder = IncrementalUtf8::new();
        let mut splitter = SSELineSplitter::new();
        let mut chunks = Box::pin(chunks);
        while let Some(item) = chunks.next().await {
            match item {
                Ok(chunk) => {
                    for line in splitter.feed(&decoder.decode(&chunk, false)) {
                        yield Ok(line);
                    }
                }
                Err(e) => yield Err(e),
            }
        }
        for line in splitter.feed(&decoder.decode(&[], true)) {
            yield Ok(line);
        }
        for line in splitter.flush() {
            yield Ok(line);
        }
    }
}

/// Python `str.isspace()` — Unicode White_Space plus the four ASCII
/// information separators (`0x1c..=0x1f`).
pub(crate) fn py_isspace(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\u{1c}'..='\u{1f}')
}

/// Port of `_looks_like_payload` — True when a line is a self-contained
/// payload rather than an SSE field (the unframed mode for envelope
/// providers; AUDIT #502).
fn looks_like_payload(line: &str) -> bool {
    // Python `line.lstrip()` strips all Unicode whitespace (including NBSP,
    // form-feed and file separators), not just space and tab.
    let stripped = line.trim_start_matches(py_isspace);
    stripped.starts_with('{') || stripped.starts_with('[')
}

/// Port of `LineSSEParser` — feed lines from `iter_sse_lines`; yields
/// `SSEEvent` at blank-line boundaries.
///
/// `allow_unframed` handles providers that answer a "streaming" request with
/// one whole JSON object per line instead of framed SSE (OpenCode does this).
/// Off by default: a strict caller keeps the old behaviour.
#[derive(Debug)]
pub struct LineSSEParser {
    event: String,
    data: Vec<String>,
    allow_unframed: bool,
    pending: Option<SSEEvent>,
}

impl LineSSEParser {
    pub fn new(allow_unframed: bool) -> Self {
        LineSSEParser {
            event: String::new(),
            data: Vec::new(),
            allow_unframed,
            pending: None,
        }
    }

    /// Advance by one line; return the completed event, if any.
    pub fn feed_line(&mut self, line: &str) -> Option<SSEEvent> {
        if let Some(pending) = self.pending.take() {
            // The queued event is the result of THIS call, but the line that
            // triggered it still needs parsing; its own result is queued.
            if let Some(nxt) = self.feed_line(line) {
                self.pending = Some(nxt);
            }
            return Some(pending);
        }
        let line = line.strip_prefix('\u{feff}').unwrap_or(line);
        if line.is_empty() {
            if !self.data.is_empty() {
                let evt = SSEEvent {
                    event: std::mem::take(&mut self.event),
                    data: self.data.join("\n"),
                };
                self.data.clear();
                return Some(evt);
            }
            self.event.clear();
            return None;
        }
        if line.starts_with(':') {
            return None; // comment/heartbeat
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.event = rest.strip_prefix(' ').unwrap_or(rest).to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            self.data
                .push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        } else if line.starts_with("id:") || line.starts_with("retry:") {
            // A FIELD of the frame, not a payload (AUDIT #502). The upstream
            // id is its own frame cursor, not wiwi's: wiwi re-numbers every
            // frame it emits, so the upstream id is dropped. `retry:` is a
            // reconnection hint the gateway does not act on.
            return None;
        } else if self.allow_unframed && looks_like_payload(line) {
            // One self-contained JSON object on its own line; it terminates
            // itself, so emit immediately rather than buffering for a blank
            // line that an envelope body never sends.
            if !self.data.is_empty() {
                self.pending = Some(SSEEvent {
                    event: String::new(),
                    data: line.to_string(),
                });
                return self.flush();
            }
            // A bare payload terminates itself and is not an SSE field, so an
            // `event:` line left over from an unfinished frame must not ride
            // along onto the next framed event.
            self.event.clear();
            return Some(SSEEvent {
                event: String::new(),
                data: line.to_string(),
            });
        }
        None
    }

    /// Emit a pending frame at end of stream. `feed_line` only emits at a
    /// blank-line boundary, so a stream that ends on the last `data:` line
    /// with no trailing blank line would drop the final frame (AUDIT #565).
    /// Idempotent.
    pub fn flush(&mut self) -> Option<SSEEvent> {
        if !self.data.is_empty() {
            let evt = SSEEvent {
                event: std::mem::take(&mut self.event),
                data: self.data.join("\n"),
            };
            self.data.clear();
            return Some(evt);
        }
        self.event.clear();
        self.pending.take()
    }
}

/// Port of `split_frames` — split one chunk of SSE bytes into its individual
/// frames (blank-line boundaries; empty segments dropped). Exact for the
/// frames this codebase produces (wiwi writes single-line `data:` payloads).
pub fn split_frames(chunk: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let bytes = chunk;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            if i > start {
                out.push(&bytes[start..i]);
            }
            i += 2;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        out.push(&bytes[start..]);
    }
    out.retain(|f| !f.is_empty());
    out
}

/// Strip CR/LF so a caller-controlled value cannot inject extra SSE lines
/// (or a full forged frame) into the output stream.
fn sse_sanitize(value: &str) -> String {
    value.replace(['\r', '\n'], "")
}

/// Port of `sse_frame` — build a single SSE frame. When `event_id` is
/// provided, an `id:` line is included so clients can reconnect with
/// `Last-Event-ID` to resume from where they left off. Every line of a
/// multiline payload gets its own `data:` prefix, so a raw payload cannot
/// terminate the frame early or forge an event line.
pub fn sse_frame(event: &str, payload: &[u8], event_id: Option<&str>) -> Vec<u8> {
    let mut parts: Vec<u8> = Vec::new();
    if let Some(id) = event_id {
        parts.extend_from_slice(format!("id: {}\n", sse_sanitize(id)).as_bytes());
    }
    if !event.is_empty() {
        parts.extend_from_slice(format!("event: {}\n", sse_sanitize(event)).as_bytes());
    }
    if !payload.contains(&b'\n') && !payload.contains(&b'\r') {
        parts.extend_from_slice(b"data: ");
        parts.extend_from_slice(payload);
        parts.extend_from_slice(b"\n\n");
    } else {
        // Normalize the wire's terminators so CRLF/CR cannot leave a line
        // unprefixed. An empty line still becomes `data: ` — never the blank
        // line that ends a frame.
        let mut normalized: Vec<u8> = Vec::with_capacity(payload.len());
        let mut i = 0usize;
        while i < payload.len() {
            if payload[i] == b'\r' {
                normalized.push(b'\n');
                i += if i + 1 < payload.len() && payload[i + 1] == b'\n' {
                    2
                } else {
                    1
                };
            } else {
                normalized.push(payload[i]);
                i += 1;
            }
        }
        for line in normalized.split(|&b| b == b'\n') {
            parts.extend_from_slice(b"data: ");
            parts.extend_from_slice(line);
            parts.push(b'\n');
        }
        parts.push(b'\n');
    }
    parts
}

/// `sse_frame` with a string payload (the common case).
pub fn sse_frame_str(event: &str, payload: &str, event_id: Option<&str>) -> Vec<u8> {
    sse_frame(event, payload.as_bytes(), event_id)
}

/// Port of `iter_sse_events` — convenience: wrap a line stream into
/// (event, data) tuples. Yields the ("done", "[DONE]") sentinels too. The
/// parser is flushed once the line feed ends (AUDIT #565).
pub fn iter_sse_events<S, E>(lines: S) -> impl Stream<Item = Result<(String, String), E>> + Send
where
    S: Stream<Item = Result<String, E>> + Send + 'static,
    E: Send + 'static,
{
    stream! {
        let mut parser = LineSSEParser::new(false);
        let mut lines = Box::pin(lines);
        while let Some(item) = lines.next().await {
            match item {
                Ok(line) => {
                    if let Some(evt) = parser.feed_line(&line) {
                        yield Ok((evt.event, evt.data));
                    }
                }
                Err(e) => yield Err(e),
            }
        }
        if let Some(evt) = parser.flush() {
            yield Ok((evt.event, evt.data));
        }
    }
}

#[cfg(test)]
mod tests {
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
}
