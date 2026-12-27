//! Port of `wiwi/streaming/resume.py` — StreamTape: bounded ring-buffer of
//! emitted deltas for mid-stream failover and client-side SSE resumption.
//!
//! Two roles:
//! 1. **Mid-stream failover**: on upstream death after content has flowed,
//!    the tape holds the text deltas already emitted so a retry can prepend
//!    them as an assistant-prefix continuation request (Anthropic
//!    capture-and-resume pattern).
//! 2. **Last-Event-ID replay**: when a client reconnects with
//!    `Last-Event-ID`, the tape replays missed deltas.
//!
//! The tape is bounded by `max_bytes` (default 256 KiB). When full, oldest
//! deltas are evicted — this means only the most recent ~256 KiB of streamed
//! content is available for resume/replay, which is sufficient for
//! continuation requests.

use std::collections::{HashMap, VecDeque};

use serde_json::{Map, Value};
use wiwi_ir::{
    Message, Part, Role, TextPart, ThinkingBlockType, ThinkingPart, ToolResultPart, ToolUsePart,
};

use crate::deltas::IRStreamDelta;
use crate::partial_json::parse_repaired_json;

/// One delta + the monotonic event id assigned at emission time.
#[derive(Debug, Clone)]
pub struct TapeEntry {
    pub seq: i64,
    pub delta: IRStreamDelta,
}

/// Port of `fold_thinking_parts` — fold a delta sequence into structured
/// ThinkingParts.
///
/// THE thinking-block fold, shared by the resume tape
/// ([`StreamTape::replay_thinking_parts`]) and the force-stream turn (the
/// gateway's `_complete_via_stream`): consecutive ThinkingDeltas form one
/// block, a delta carrying a signature ENDS it (Anthropic signs at block end,
/// so two signed blocks must not fuse into one part whose signature is the
/// second one's), a `redacted_thinking` delta is its own opaque block, and any
/// other delta ends the run. (The Python also accepts an explicit `None` a
/// caller feeds as a boundary; in Rust every non-ThinkingDelta item has the
/// same effect, so the gateway port feeds any non-thinking sentinel.) A
/// bare-text part drops signatures, and a signed thinking block replayed
/// without its signature 400s upstream (AUDIT #118).
pub fn fold_thinking_parts<'a, I>(deltas: I) -> Vec<ThinkingPart>
where
    I: IntoIterator<Item = &'a IRStreamDelta>,
{
    let mut parts: Vec<ThinkingPart> = Vec::new();
    let mut text_bits: Vec<String> = Vec::new();
    let mut signature: Option<String> = None;
    let mut encrypted: Option<String> = None;

    fn flush(
        parts: &mut Vec<ThinkingPart>,
        text_bits: &mut Vec<String>,
        signature: &mut Option<String>,
        encrypted: &mut Option<String>,
    ) {
        let joined = text_bits.concat();
        let blob = encrypted.take();
        if !joined.is_empty() || blob.is_some() {
            parts.push(ThinkingPart {
                text: joined,
                signature: signature.take(),
                block_type: ThinkingBlockType::Thinking,
                data: None,
                encrypted_content: blob,
            });
        }
        text_bits.clear();
        *signature = None;
    }

    for d in deltas {
        let IRStreamDelta::ThinkingDelta(d) = d else {
            // A content delta ends the thinking run: the next thinking delta
            // opens a NEW block whose signature must not be glued onto the
            // previous run's text.
            flush(&mut parts, &mut text_bits, &mut signature, &mut encrypted);
            continue;
        };
        if d.block_type.as_deref() == Some("redacted_thinking") {
            flush(&mut parts, &mut text_bits, &mut signature, &mut encrypted);
            parts.push(ThinkingPart {
                text: String::new(),
                signature: None,
                block_type: ThinkingBlockType::RedactedThinking,
                data: d.data.clone(),
                encrypted_content: None,
            });
            continue;
        }
        if !d.text.is_empty() {
            text_bits.push(d.text.clone());
        }
        if let Some(blob) = &d.encrypted_content {
            if !blob.is_empty() {
                encrypted = Some(blob.clone());
            }
        }
        if let Some(sig) = d.signature.as_ref().filter(|s| !s.is_empty()) {
            signature = Some(sig.clone());
            // The signature is the block's END marker: this run is complete,
            // so the next thinking text opens a new part. Without the flush
            // two signed blocks fused and the first block's text went
            // upstream unsigned on replay.
            flush(&mut parts, &mut text_bits, &mut signature, &mut encrypted);
        }
    }
    flush(&mut parts, &mut text_bits, &mut signature, &mut encrypted);
    parts
}

/// Port of `StreamTape` — bounded ring-buffer of emitted deltas.
///
/// Stores content-bearing deltas (TextDelta, ThinkingDelta, ToolCallOpen,
/// ToolCallArgsDelta, ToolCallClose, UsageFinal, Finish) with monotonic
/// sequence numbers. Control deltas (StreamStart/End/Error) are not stored.
#[derive(Debug)]
pub struct StreamTape {
    entries: VecDeque<TapeEntry>,
    seq: i64,
    bytes: i64,
    max_bytes: i64,
}

impl Default for StreamTape {
    fn default() -> Self {
        Self::new(256 * 1024)
    }
}

impl StreamTape {
    pub fn new(max_bytes: i64) -> Self {
        StreamTape {
            entries: VecDeque::new(),
            seq: 0,
            bytes: 0,
            max_bytes,
        }
    }

    /// Next sequence number to assign.
    pub fn seq(&self) -> i64 {
        self.seq
    }

    pub fn bytes(&self) -> i64 {
        self.bytes
    }

    /// Record `delta` and return its assigned sequence number.
    pub fn append(&mut self, delta: IRStreamDelta) -> i64 {
        // Control-only deltas (StreamStart/End/Error) are not stored.
        if matches!(
            delta,
            IRStreamDelta::StreamStart(_)
                | IRStreamDelta::StreamEnd
                | IRStreamDelta::StreamError(_)
        ) {
            return self.seq;
        }
        let size = delta_size(&delta);
        self.seq += 1;
        let entry = TapeEntry {
            seq: self.seq,
            delta,
        };
        self.entries.push_back(entry);
        self.bytes += size;
        self.evict();
        self.seq
    }

    /// Return all deltas with seq > `last_seq` in order (cloned out of the
    /// tape; the Python hands back references).
    ///
    /// Returns the tape **verbatim**: hosted (builtin) tool deltas are
    /// recorded and replayed like any other. They are charged 0 bytes by
    /// `delta_size` so they cannot evict the client-dispatched deltas a
    /// continuation needs, and [`build_continuation_messages`] is what keeps
    /// them out of the continuation prefix (`tc.builtin.is_none()`). Callers
    /// that need the client-visible subset must filter; this method does not.
    pub fn replay(&self, last_seq: i64) -> Vec<IRStreamDelta> {
        self.entries
            .iter()
            .filter(|e| e.seq > last_seq)
            .map(|e| e.delta.clone())
            .collect()
    }

    /// True when eviction removed entries the continuation needs.
    ///
    /// AUDIT #68: a continuation request replays `last_seq`-plus-survivors as
    /// the assistant prefix. If entries between `last_seq` and the first
    /// survivor were evicted, the prefix is silently partial (e.g. a tool
    /// call whose Open was evicted while its Args/Close survive — the model
    /// would re-invoke a tool the client already saw). Only provable when the
    /// first surviving seq is not exactly `last_seq + 1` AND the tape still
    /// has a head below it; an empty replay is vacuously fine (the client saw
    /// nothing it needs continued).
    pub fn head_evicted(&self, last_seq: i64) -> bool {
        match self.entries.front() {
            None => false,
            Some(first) => first.seq > last_seq + 1,
        }
    }

    /// Concatenate all TextDelta text from the tape (for continuation).
    pub fn replay_text(&self) -> String {
        self.entries
            .iter()
            .filter_map(|e| match &e.delta {
                IRStreamDelta::TextDelta(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Concatenate all ThinkingDelta text from the tape (for continuation).
    pub fn replay_thinking(&self) -> String {
        self.entries
            .iter()
            .filter_map(|e| match &e.delta {
                IRStreamDelta::ThinkingDelta(t) if !t.text.is_empty() => Some(t.text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Reconstruct structured ThinkingParts from taped ThinkingDeltas.
    ///
    /// Continuation requests replay the partial assistant turn upstream, so
    /// the thinking blocks must survive with the fidelity the wire carried
    /// (AUDIT #118). The fold itself is [`fold_thinking_parts`] — the same
    /// function the force-stream turn uses, so the two cannot drift.
    pub fn replay_thinking_parts(&self) -> Vec<ThinkingPart> {
        fold_thinking_parts(self.entries.iter().map(|e| &e.delta))
    }

    /// Reconstruct partial ToolUseParts from taped tool-call deltas.
    ///
    /// Folds ToolCallOpen/ArgsDelta/Close into ToolUsePart objects with
    /// accumulated (and auto-repaired) args, preserving order. Used by
    /// [`build_continuation_messages`] so a resumed stream does not re-emit
    /// tool calls the client already received.
    pub fn replay_tool_calls(&self) -> Vec<ToolUsePart> {
        let mut out: Vec<ToolUsePart> = Vec::new();
        let mut open_calls: HashMap<i64, ToolUsePart> = HashMap::new();
        // List buffers joined once per close (AUDIT #104: repeated string
        // concatenation is O(n^2) on long argument streams).
        let mut arg_bufs: HashMap<i64, Vec<String>> = HashMap::new();
        for e in &self.entries {
            match &e.delta {
                IRStreamDelta::ToolCallOpen(d) => {
                    open_calls.insert(
                        d.index,
                        ToolUsePart {
                            id: d.id.clone(),
                            name: d.name.clone(),
                            args: Map::new(),
                            raw_args: None,
                            builtin: d.builtin.clone(),
                            block_type: d.block_type,
                            cache_control: None,
                        },
                    );
                    arg_bufs.insert(d.index, Vec::new());
                }
                IRStreamDelta::ToolCallArgsDelta(d) => {
                    if let Some(buf) = arg_bufs.get_mut(&d.index) {
                        buf.push(d.args_fragment.clone());
                    }
                }
                IRStreamDelta::ToolCallClose(d) => {
                    let tc = open_calls.remove(&d.index);
                    let raw: String = arg_bufs
                        .remove(&d.index)
                        .map(|b| b.concat())
                        .unwrap_or_default();
                    if let Some(mut tc) = tc {
                        finalize_tool_args(&mut tc, &raw);
                        out.push(tc);
                    }
                }
                _ => {}
            }
        }
        // Flush any still-open tool calls (stream died mid-tool-call).
        let mut still_open: Vec<i64> = open_calls.keys().copied().collect();
        still_open.sort_unstable();
        for idx in still_open {
            let mut tc = open_calls.remove(&idx).expect("key just collected");
            let raw: String = arg_bufs.get(&idx).map(|b| b.concat()).unwrap_or_default();
            finalize_tool_args(&mut tc, &raw);
            out.push(tc);
        }
        out
    }

    fn evict(&mut self) {
        // Never evict the last entry. A single delta larger than the whole
        // budget used to be popped immediately after being appended, leaving
        // the tape EMPTY: `bytes == 0` and `head_evicted` returning false for
        // the vacuous empty case even though the client had already received
        // that content. The gateway's AUDIT #68 continuation guard reads
        // exactly that predicate, so a one-delta oversized stream turned a
        // refused resume into a silently partial one — the fallback rebuilt
        // the assistant prefix from an empty tape and replayed nothing,
        // while the client already had the content. Keeping the oversized
        // newest entry costs nothing (it is in memory regardless) and keeps
        // the tape's answer to "did anything get dropped?" honest
        // (AUDIT #483).
        while self.bytes > self.max_bytes && self.entries.len() > 1 {
            if let Some(evicted) = self.entries.pop_front() {
                self.bytes -= delta_size(&evicted.delta);
            }
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

/// Parse the accumulated raw args into `tc.args`, repairing truncated JSON;
/// unrepairable input or a non-object value falls back to `raw_args`, matching
/// the Python `repair_to_object` semantics.
fn finalize_tool_args(tc: &mut ToolUsePart, raw: &str) {
    if !raw.is_empty() {
        match parse_repaired_json(raw) {
            Some(Value::Object(m)) => tc.args = m,
            _ => tc.raw_args = Some(raw.to_string()),
        }
    } else {
        tc.raw_args = Some(raw.to_string());
    }
}

/// Port of `_delta_size` — approximate byte size of a delta for tape
/// accounting.
///
/// Provider-hosted (builtin) tool deltas account as zero. They ARE kept on
/// the tape and returned by [`StreamTape::replay`], but they are excluded
/// from the continuation prefix ([`build_continuation_messages`] filters
/// `tc.builtin.is_none()`), so charging them against the 256 KiB budget let a
/// server-tool-heavy stream — long `web_search` result bodies especially —
/// evict the CLIENT-dispatched tool deltas the continuation actually needs.
/// Accounting now matches what the continuation consumes; eviction and replay
/// both still see every entry.
///
/// (Python `len(str)` counts characters; Rust `str::len()` counts bytes —
/// for the byte-named budget the byte count is the honest unit.)
fn delta_size(delta: &IRStreamDelta) -> i64 {
    match delta {
        IRStreamDelta::TextDelta(d) => d.text.len() as i64,
        IRStreamDelta::ThinkingDelta(d) => {
            d.text.len() as i64
                + d.signature.as_ref().map_or(0, |s| s.len()) as i64
                + d.data.as_ref().map_or(0, |s| s.len()) as i64
        }
        IRStreamDelta::ToolCallOpen(d) => {
            // A hosted call never re-enters the continuation; see the
            // docstring.
            if d.builtin.is_some() {
                0
            } else {
                d.id.len() as i64 + d.name.len() as i64 + 8
            }
        }
        IRStreamDelta::ToolCallArgsDelta(d) => d.args_fragment.len() as i64,
        IRStreamDelta::ToolCallClose(_) => 4,
        // A hosted call's result: same exclusion, same reason.
        IRStreamDelta::ServerToolResultDelta(_) => 0,
        IRStreamDelta::LogprobsDelta(d) => {
            // Per-token logprobs are large (a top-5 frame is ~270 bytes) and
            // arrive once per token. They never enter the continuation (only
            // text and tool calls do), but they ARE recorded on the tape, so
            // charging 0 let them accumulate past the budget without ever
            // triggering eviction — a 20k-token response with logprobs
            // retained ~5 MB against a `bytes == 0` accounting. Charge their
            // real size so the bound holds.
            match &d.logprobs {
                None => 0,
                Some(m) if m.is_empty() => 0,
                Some(m) => serde_json::to_vec(m).map(|v| v.len() as i64).unwrap_or(0),
            }
        }
        IRStreamDelta::UsageFinal(_) => 32,
        IRStreamDelta::Finish(_) => 8,
        _ => 0,
    }
}

/// Port of `build_continuation_messages` — build messages for a continuation
/// request after mid-stream failure.
///
/// Appends the partial assistant response (text, thinking, and any partial
/// tool calls) as an assistant message, so the upstream continues from where
/// the previous attempt left off. Without the partial tool calls, the model
/// would re-emit them on resume, duplicating tool calls the client already
/// received.
///
/// `original_messages` is a slice of `ir::Message`; the returned vector is a
/// new list with the assistant continuation appended.
pub fn build_continuation_messages(
    tape: &StreamTape,
    original_messages: &[Message],
) -> Vec<Message> {
    let text = tape.replay_text();
    let thinking_parts = tape.replay_thinking_parts();
    // Reconstruct partial tool calls from the tape deltas.
    let tool_calls = tape.replay_tool_calls();
    // Provider-executed calls (server_tool_use / mcp_tool_use) are dropped
    // from the continuation: the resume may land on a different backend that
    // cannot host them, and their results came from the provider that just
    // died. Only client-dispatched calls are replayed — those are the ones
    // the model must not re-emit, because the client already received them.
    let client_calls: Vec<ToolUsePart> = tool_calls
        .into_iter()
        .filter(|tc| tc.builtin.is_none())
        .collect();
    let mut msgs = original_messages.to_vec();
    let mut parts: Vec<Part> = Vec::new();
    parts.extend(thinking_parts.into_iter().map(Part::Thinking));
    if !text.is_empty() {
        parts.push(Part::Text(TextPart {
            text,
            cache_control: None,
        }));
    }
    parts.extend(client_calls.iter().cloned().map(Part::ToolUse));
    if !parts.is_empty() {
        msgs.push(Message {
            role: Role::Assistant,
            parts,
        });
        // A continuation user turn must answer any tool_use in the partial
        // assistant message: Anthropic rejects an assistant turn whose
        // tool_use blocks have no matching tool_result in the following user
        // turn (AUDIT #107). Synthesize a placeholder result — the real
        // execution happens client-side, but the resume only needs a
        // well-formed history so the model can continue.
        let mut follow_up: Vec<Part> = Vec::new();
        for tc in &client_calls {
            follow_up.push(Part::ToolResult(ToolResultPart::new(
                tc.id.clone(),
                "(continuing)",
            )));
        }
        follow_up.push(Part::Text(TextPart {
            text: "Continue from where you left off.".to_string(),
            cache_control: None,
        }));
        msgs.push(Message {
            role: Role::User,
            parts: follow_up,
        });
    }
    msgs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deltas::{
        Finish, StreamStart, TextDelta, ThinkingDelta, ToolCallArgsDelta, ToolCallClose,
        ToolCallOpen,
    };
    use wiwi_ir::StopReason;

    fn text(s: &str) -> IRStreamDelta {
        IRStreamDelta::TextDelta(TextDelta { text: s.into() })
    }

    fn thinking(s: &str) -> IRStreamDelta {
        IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: s.into(),
            ..Default::default()
        })
    }

    fn tool_open(index: i64, id: &str, name: &str) -> IRStreamDelta {
        IRStreamDelta::ToolCallOpen(ToolCallOpen {
            index,
            id: id.into(),
            name: name.into(),
            builtin: None,
            block_type: Default::default(),
        })
    }

    fn user_msg(s: &str) -> Message {
        Message {
            role: Role::User,
            parts: vec![Part::Text(TextPart {
                text: s.into(),
                cache_control: None,
            })],
        }
    }

    fn asst_text_of(m: &Message) -> String {
        m.parts
            .iter()
            .filter_map(|p| match p {
                Part::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect()
    }

    // -- TestStreamTape (test_streaming_improvements.py) --------------------

    #[test]
    fn append_and_replay() {
        let mut tape = StreamTape::default();
        tape.append(text("hello "));
        tape.append(text("world"));
        tape.append(IRStreamDelta::StreamEnd);
        let replayed = tape.replay(0);
        assert_eq!(replayed.len(), 2); // StreamEnd not stored
        assert!(replayed
            .iter()
            .all(|d| matches!(d, IRStreamDelta::TextDelta(_))));
    }

    #[test]
    fn replay_text() {
        let mut tape = StreamTape::default();
        tape.append(text("hello "));
        tape.append(text("world"));
        assert_eq!(tape.replay_text(), "hello world");
    }

    #[test]
    fn replay_thinking() {
        let mut tape = StreamTape::default();
        tape.append(thinking("thinking..."));
        tape.append(text("text"));
        assert_eq!(tape.replay_thinking(), "thinking...");
    }

    #[test]
    fn skip_control_deltas() {
        let mut tape = StreamTape::default();
        tape.append(IRStreamDelta::StreamStart(StreamStart {
            model: "gpt-4".into(),
            ..Default::default()
        }));
        tape.append(IRStreamDelta::StreamEnd);
        assert!(tape.replay(0).is_empty());
        assert_eq!(tape.replay_text(), "");
    }

    #[test]
    fn eviction() {
        // When max_bytes is exceeded, oldest entries are evicted.
        let mut tape = StreamTape::new(20);
        tape.append(text("0123456789")); // 10 bytes, seq 1
        tape.append(text("0123456789")); // 10 bytes, seq 2, total 20
        tape.append(text("X")); // 1 byte, total 21 > 20: evict first
        let replayed = tape.replay(0);
        // First entry evicted, second and third remain.
        let texts: Vec<&str> = replayed
            .iter()
            .filter_map(|d| match d {
                IRStreamDelta::TextDelta(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["0123456789", "X"]);
    }

    #[test]
    fn seq_increments() {
        let mut tape = StreamTape::default();
        assert_eq!(tape.seq(), 0);
        tape.append(text("a"));
        assert_eq!(tape.seq(), 1);
        tape.append(text("b"));
        assert_eq!(tape.seq(), 2);
    }

    #[test]
    fn replay_from_seq() {
        let mut tape = StreamTape::default();
        tape.append(text("a")); // seq 1
        tape.append(text("b")); // seq 2
        tape.append(text("c")); // seq 3
        let replayed = tape.replay(1);
        // seq > 1: entries with seq 2 and 3.
        assert_eq!(replayed.len(), 2);
        assert!(matches!(&replayed[0], IRStreamDelta::TextDelta(t) if t.text == "b"));
        assert!(matches!(&replayed[1], IRStreamDelta::TextDelta(t) if t.text == "c"));
    }

    #[test]
    fn clear() {
        let mut tape = StreamTape::default();
        tape.append(text("hello"));
        tape.clear();
        assert!(tape.replay(0).is_empty());
        assert_eq!(tape.bytes(), 0);
    }

    // -- head_evicted (#68) and the never-evict-last rule (#483) ------------

    #[test]
    fn head_evicted_detected_when_replay_starts_past_evicted_range() {
        // Small tape: the two big text deltas evict everything appended
        // before them, and the first of the two evicts the second's own
        // predecessor — so by the end the tape head starts well past seq 2.
        let mut tape = StreamTape::new(96);
        tape.append(IRStreamDelta::StreamStart(StreamStart {
            model: "m".into(),
            ..Default::default()
        }));
        let seq1 = tape.append(text("keep")); // seq 1, evicted by the big ones
        tape.append(text(&"y".repeat(4096))); // evicted
        tape.append(text(&"z".repeat(4096))); // evicted
        tape.append(tool_open(0, "c0", "f0"));
        tape.append(IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
            index: 0,
            args_fragment: r#"{"a":1}"#.into(),
        }));
        tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
        tape.append(IRStreamDelta::Finish(Finish {
            stop_reason: Some(StopReason::ToolCall),
            stop_sequence: None,
        }));
        tape.append(IRStreamDelta::StreamEnd);
        // Replaying from seq1: the first surviving entry is NOT seq1+1, so
        // the continuation's head (everything the client saw up to seq1) is
        // gone.
        assert_eq!(seq1, 1);
        assert!(tape.head_evicted(seq1));
    }

    #[test]
    fn head_evicted_false_when_contiguous() {
        let mut tape = StreamTape::new(1 << 20); // no eviction
        let seq1 = tape.append(text("hi"));
        let seq2 = tape.append(text("there"));
        tape.append(IRStreamDelta::StreamEnd);
        assert!(!tape.head_evicted(seq1));
        assert!(!tape.head_evicted(seq2));
        // replay from beyond the tape (nothing left) is not a gap — it's
        // empty.
        assert!(!tape.head_evicted(tape.seq()));
    }

    #[test]
    fn an_oversized_single_entry_is_never_evicted_to_empty() {
        // AUDIT #483: a single delta larger than the whole budget must not
        // leave the tape claiming "nothing was ever emitted".
        let mut tape = StreamTape::new(8);
        tape.append(text(&"x".repeat(100)));
        assert_eq!(tape.replay_text(), "x".repeat(100));
        assert!(tape.bytes() > 0);
    }

    #[test]
    fn a_tape_that_dropped_an_entry_still_proves_the_gap() {
        // head_evicted is the only signal that a continuation is partial.
        let mut tape = StreamTape::new(8);
        tape.append(text("aaa")); // seq 1, evicted by the next
        tape.append(text(&"b".repeat(100))); // seq 2, overshoots on its own
        assert!(
            tape.head_evicted(0),
            "the tape dropped seq 1 and must not claim the prefix is complete"
        );
        let replayed = tape.replay(0);
        assert_eq!(replayed.len(), 1);
        assert!(matches!(&replayed[0], IRStreamDelta::TextDelta(t) if t.text == "b".repeat(100)));
    }

    // -- builtin deltas: charged 0, still replayed ---------------------------

    #[test]
    fn builtin_tool_deltas_are_taped_but_free() {
        let mut tape = StreamTape::new(16);
        tape.append(IRStreamDelta::ToolCallOpen(ToolCallOpen {
            index: 0,
            id: "c0".into(),
            name: "web_search".into(),
            builtin: Some("web_search".into()),
            block_type: Default::default(),
        }));
        tape.append(IRStreamDelta::ServerToolResultDelta(
            crate::deltas::ServerToolResultDelta {
                index: 0,
                block: serde_json::Map::new(),
                builtin: Some("web_search".into()),
            },
        ));
        assert_eq!(tape.bytes(), 0); // builtin deltas are free
        assert_eq!(tape.replay(0).len(), 2); // but still replayed verbatim
    }

    // -- TestBuildContinuationMessages ---------------------------------------

    #[test]
    fn appends_assistant_text() {
        let mut tape = StreamTape::default();
        tape.append(text("Hello, "));
        tape.append(text("world!"));
        let original = vec![user_msg("Hi")];
        let result = build_continuation_messages(&tape, &original);
        assert_eq!(result.len(), 3); // original + assistant + continuation prompt
        assert_eq!(result[1].role, Role::Assistant);
        assert_eq!(asst_text_of(&result[1]), "Hello, world!");
    }

    #[test]
    fn includes_thinking() {
        let mut tape = StreamTape::default();
        tape.append(thinking("Let me think..."));
        tape.append(text("Answer"));
        let original = vec![user_msg("Q")];
        let result = build_continuation_messages(&tape, &original);
        let assistant = &result[1];
        assert!(assistant
            .parts
            .iter()
            .any(|p| matches!(p, Part::Thinking(_))));
    }

    #[test]
    fn empty_tape_no_continuation() {
        let tape = StreamTape::default();
        let original = vec![user_msg("Hi")];
        let result = build_continuation_messages(&tape, &original);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].role, Role::User);
    }

    #[test]
    fn includes_partial_tool_calls() {
        // Partial tool calls must be preserved on resume so the model does
        // not re-emit them (duplicating tool calls the client already saw).
        let mut tape = StreamTape::default();
        tape.append(text("partial"));
        tape.append(tool_open(0, "call_1", "search"));
        tape.append(IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
            index: 0,
            args_fragment: r#"{"q":"#.into(),
        }));
        tape.append(IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
            index: 0,
            args_fragment: r#""x"}"#.into(),
        }));
        tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
        let original = vec![user_msg("Q")];
        let result = build_continuation_messages(&tape, &original);
        let assistant = &result[1];
        let tool_parts: Vec<&ToolUsePart> = assistant
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::ToolUse(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(tool_parts.len(), 1);
        assert_eq!(tool_parts[0].id, "call_1");
        assert_eq!(tool_parts[0].name, "search");
        assert_eq!(tool_parts[0].args.get("q"), Some(&serde_json::json!("x")));
    }

    #[test]
    fn truncated_tool_args_repaired() {
        // Truncated tool-call args (stream died mid-args) are auto-repaired.
        let mut tape = StreamTape::default();
        tape.append(tool_open(0, "call_1", "write"));
        tape.append(IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
            index: 0,
            args_fragment: r#"{"path": "/tmp/f"#.into(),
        }));
        let original = vec![user_msg("Q")];
        let result = build_continuation_messages(&tape, &original);
        let tool_parts: Vec<&ToolUsePart> = result[1]
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::ToolUse(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(tool_parts.len(), 1);
        assert_eq!(tool_parts[0].name, "write");
        // Truncated JSON was auto-repaired (unterminated string closed).
        assert_eq!(
            tool_parts[0].args.get("path"),
            Some(&serde_json::json!("/tmp/f"))
        );
    }

    #[test]
    fn parallel_tool_calls_preserved() {
        // Parallel tool calls in the tape are all reconstructed in order.
        let mut tape = StreamTape::default();
        tape.append(tool_open(0, "c0", "get"));
        tape.append(tool_open(1, "c1", "set"));
        tape.append(IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
            index: 0,
            args_fragment: r#"{"a":1}"#.into(),
        }));
        tape.append(IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
            index: 1,
            args_fragment: r#"{"b":2}"#.into(),
        }));
        tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
        tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 1 }));
        let original = vec![user_msg("Q")];
        let result = build_continuation_messages(&tape, &original);
        let tool_parts: Vec<&ToolUsePart> = result[1]
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::ToolUse(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(tool_parts.len(), 2);
        assert_eq!(tool_parts[0].name, "get");
        assert_eq!(tool_parts[0].args.get("a"), Some(&serde_json::json!(1)));
        assert_eq!(tool_parts[1].name, "set");
        assert_eq!(tool_parts[1].args.get("b"), Some(&serde_json::json!(2)));
    }

    #[test]
    fn builtin_calls_are_dropped_from_the_continuation_but_answered() {
        // Only client-dispatched calls are replayed; provider-hosted ones are
        // dropped from the continuation (their results came from the
        // provider that just died).
        let mut tape = StreamTape::default();
        tape.append(text("partial"));
        tape.append(IRStreamDelta::ToolCallOpen(ToolCallOpen {
            index: 0,
            id: "c0".into(),
            name: "web_search".into(),
            builtin: Some("web_search".into()),
            block_type: Default::default(),
        }));
        tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
        let original = vec![user_msg("Q")];
        let result = build_continuation_messages(&tape, &original);
        let assistant = &result[1];
        assert!(!assistant
            .parts
            .iter()
            .any(|p| matches!(p, Part::ToolUse(t) if t.builtin.is_some())));
        // The synthesized follow-up carries the continuation prompt.
        let follow_up = &result[2];
        assert_eq!(follow_up.role, Role::User);
        assert_eq!(asst_text_of(follow_up), "Continue from where you left off.");
    }

    #[test]
    fn client_tool_calls_get_placeholder_results() {
        // AUDIT #107: the continuation user turn must answer every tool_use.
        let mut tape = StreamTape::default();
        tape.append(text("partial"));
        tape.append(tool_open(0, "call_1", "search"));
        tape.append(IRStreamDelta::ToolCallClose(ToolCallClose { index: 0 }));
        let original = vec![user_msg("Q")];
        let result = build_continuation_messages(&tape, &original);
        let follow_up = &result[2];
        let results: Vec<&ToolResultPart> = follow_up
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::ToolResult(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].tool_use_id, "call_1");
        assert_eq!(results[0].content, "(continuing)");
    }

    // -- fold_thinking_parts (AUDIT #118) -------------------------------------

    #[test]
    fn fold_signed_blocks_do_not_fuse() {
        let deltas = vec![
            thinking("block one"),
            IRStreamDelta::ThinkingDelta(ThinkingDelta {
                text: String::new(),
                signature: Some("sig1".into()),
                ..Default::default()
            }),
            thinking("block two"),
            IRStreamDelta::ThinkingDelta(ThinkingDelta {
                text: String::new(),
                signature: Some("sig2".into()),
                ..Default::default()
            }),
        ];
        let parts = fold_thinking_parts(&deltas);
        assert_eq!(parts.len(), 2, "two signed blocks must not fuse");
        assert_eq!(parts[0].text, "block one");
        assert_eq!(parts[0].signature.as_deref(), Some("sig1"));
        assert_eq!(parts[1].text, "block two");
        assert_eq!(parts[1].signature.as_deref(), Some("sig2"));
    }

    #[test]
    fn fold_redacted_thinking_is_its_own_block() {
        let deltas = vec![
            thinking("before"),
            IRStreamDelta::ThinkingDelta(ThinkingDelta {
                text: String::new(),
                block_type: Some("redacted_thinking".into()),
                data: Some("blob".into()),
                ..Default::default()
            }),
            thinking("after"),
        ];
        let parts = fold_thinking_parts(&deltas);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].text, "before");
        assert!(matches!(
            parts[1].block_type,
            ThinkingBlockType::RedactedThinking
        ));
        assert_eq!(parts[1].data.as_deref(), Some("blob"));
        assert_eq!(parts[2].text, "after");
    }

    #[test]
    fn fold_content_ends_the_run() {
        let deltas = vec![thinking("a"), text("hi"), thinking("b")];
        let parts = fold_thinking_parts(&deltas);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].text, "a");
        assert_eq!(parts[1].text, "b");
    }

    #[test]
    fn fold_preserves_encrypted_content() {
        let deltas = vec![IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: "plan".into(),
            encrypted_content: Some("BLOB".into()),
            ..Default::default()
        })];
        let parts = fold_thinking_parts(&deltas);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].text, "plan");
        assert_eq!(parts[0].encrypted_content.as_deref(), Some("BLOB"));

        // A blob-only run is still a part — dropping it loses the replay token.
        let blob_only = vec![IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: String::new(),
            encrypted_content: Some("BLOB2".into()),
            ..Default::default()
        })];
        let parts = fold_thinking_parts(&blob_only);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].text, "");
        assert_eq!(parts[0].encrypted_content.as_deref(), Some("BLOB2"));
    }

    #[test]
    fn empty_signature_neither_signs_nor_flushes_thinking_run() {
        let deltas = vec![
            IRStreamDelta::ThinkingDelta(ThinkingDelta {
                text: "a".into(),
                signature: Some(String::new()),
                ..Default::default()
            }),
            thinking("b"),
        ];
        let parts = fold_thinking_parts(&deltas);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].text, "ab");
        assert_eq!(parts[0].signature, None);

        // A later non-empty signature still closes and signs the run.
        let signed = vec![
            deltas[0].clone(),
            thinking("b"),
            IRStreamDelta::ThinkingDelta(ThinkingDelta {
                text: String::new(),
                signature: Some("sig".into()),
                ..Default::default()
            }),
            thinking("c"),
        ];
        let parts = fold_thinking_parts(&signed);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].text, "ab");
        assert_eq!(parts[0].signature.as_deref(), Some("sig"));
        assert_eq!(parts[1].text, "c");
        assert_eq!(parts[1].signature, None);
    }
}
