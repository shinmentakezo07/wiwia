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
mod tests;
