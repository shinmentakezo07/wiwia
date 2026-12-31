//! The streaming encoder for the Anthropic Messages dialect.

use std::collections::{BTreeMap, VecDeque};

use serde_json::{json, Map, Value};

use wiwi_ir::translation as tr;
use wiwi_streaming::deltas as dl;
use wiwi_streaming::{explain_encoder, sse_frame};

use super::encode::stop_reason_out;
use super::error::stream_error_type;
use super::helpers::tail_chars;

/// Cap on text/thinking buffered while a tool_use block is open (see
/// [`AnthropicStreamEncoder::deferred`]). Anthropic content blocks are
/// strictly sequential, so interleaved text cannot be emitted inline and must
/// be held — but a stream that interleaves unboundedly behind one long-open
/// tool block would grow the buffer without limit. Same unbounded-growth
/// class that `MAX_TOOL_ARGS_BYTES` (streaming/validation.py) and the
/// coalescer's `max_bytes` already guard. On overflow the OLDEST entries are
/// dropped, keeping the most recent content — what the model is saying now is
/// what the client still needs.
///
/// Counted in chars (`len()`), matching the Python's `_deferred_chars`.
pub const MAX_DEFERRED_CHARS: usize = 256 * 1024;

// ---------------------------------------------------------------------------
// AnthropicStreamEncoder
// ---------------------------------------------------------------------------

/// A provider-hosted call buffered on [`AnthropicStreamEncoder`] awaiting its
/// result block (the Python's `_server_calls` dict values).
#[derive(Debug, Clone)]
pub(super) struct ServerCall {
    id: String,
    name: String,
    block_type: String,
    /// Raw argument fragments, concatenated once on emit (the same
    /// list-join shape the gateway pump uses — linear, not quadratic).
    args: Vec<String>,
}

/// The kind of an entry in the deferred-interleaved-content buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeferredKind {
    Text,
    Thinking,
    RedactedThinking,
}

impl DeferredKind {
    fn as_str(self) -> &'static str {
        match self {
            DeferredKind::Text => "text",
            DeferredKind::Thinking => "thinking",
            DeferredKind::RedactedThinking => "redacted_thinking",
        }
    }
}

/// One buffered interleaved-content record (the Python's
/// `("text"|"thinking"|"redacted_thinking", text, signature)` tuples).
#[derive(Debug, Clone)]
pub(super) struct DeferredEntry {
    kind: DeferredKind,
    pub(super) text: String,
    sig: Option<String>,
}

/// Port of `AnthropicStreamEncoder` — IR deltas → Anthropic SSE events
/// (docs/CORE.md §7.2 fsm_anthropic).
///
/// Streaming contract (binding): this encoder NEVER defends against an
/// illegal delta sequence — the adapters guarantee legality. `UsageFinal`
/// may repeat and may precede the last content delta: it is buffered
/// last-write-wins and emitted once from [`AnthropicStreamEncoder::final_frame`].
/// Parallel tool calls are siblings: several indices may be open at once
/// and the block-index bookkeeping routes each fragment to its own block.
#[derive(Debug)]
pub struct AnthropicStreamEncoder {
    pub model: String,
    pub req_id: String,
    block_idx: i64,
    /// "text" | "thinking" | "tool" — the currently open content block kind.
    pub(super) open_block: Option<&'static str>,
    /// Map from IR tool index to Anthropic content block index, so
    /// interleaved parallel tool calls route args to the right block.
    tool_blocks: BTreeMap<i64, i64>,
    /// Insertion order of keys currently in `tool_blocks` — Python's dict
    /// iteration order for `next(iter(self._tool_blocks))` (`_open_tool`).
    tool_order: Vec<i64>,
    pub(super) open_tool: Option<i64>,
    /// Tool-turn validity: tracks what this turn actually emitted, so the
    /// Finish arm can ask `tool_call_finish_is_valid` whether a `tool_use`
    /// stop_reason has anything behind it. Both counts are needed —
    /// Anthropic's own upstream reports `tool_use` for a turn made of
    /// provider-hosted calls, and `emit_server_call` is the only place those
    /// reach the client, so a flag set solely in the client-dispatched path
    /// (the old `_saw_tool_use`) downgraded a complete server-tool turn to
    /// `end_turn`.
    saw_tool_use: bool,
    saw_server_call: bool,
    /// Provider-executed calls awaiting their result block, keyed by IR
    /// index. Held rather than emitted so a call whose result never arrives
    /// is dropped (unpaired `server_tool_use` is rejected on replay) while
    /// a complete search turn is passed through with its results.
    pub(super) server_calls: BTreeMap<i64, ServerCall>,
    /// Signature seen while no thinking block is open (cross-provider
    /// quirk); flushed into the next thinking block right before it closes.
    pending_sig: Option<String>,
    /// True while the OPEN thinking block has already received its
    /// signature. Anthropic signs a block at its end, so this is the block
    /// boundary the encoder can see: the adapter forwards no
    /// `content_block_stop` for thinking blocks, and without this flag a
    /// second signed block was appended to the first.
    signed_open_think: bool,
    /// Block index of the most recent thinking block, so a late pending
    /// signature stamps the RIGHT block — never a later thinking block.
    last_think_idx: Option<i64>,
    usage: Option<dl::UsageFinal>,
    stop: &'static str,
    stop_seq: Option<String>,
    /// Usage-convention state for the re-base in message_start/message_delta:
    /// True when the upstream's prompt total INCLUDES cached tokens (the
    /// OpenAI convention). None = unknown; the re-base is a no-op then,
    /// matching the gateway's wire-shape fallback.
    cached_in_prompt: Option<bool>,
    /// Text/thinking that arrived while a tool_use block was open. Anthropic
    /// content blocks are strictly sequential, so such content cannot be
    /// emitted inline — but it must not be discarded either: it is part of
    /// the answer and the client replays it on the next turn. Buffer it and
    /// emit it as its own block as soon as the tool block closes (AUDIT
    /// #156). A VecDeque (not a Vec): eviction is from the FRONT, and a
    /// Vec's `remove(0)` is O(n) (AUDIT #335).
    pub(super) deferred: VecDeque<DeferredEntry>,
    /// Running total for `deferred`, tracked incrementally rather than
    /// re-summed: the cap bounds total size, and re-summing on every append
    /// made filling the buffer quadratic (AUDIT #335).
    pub(super) deferred_chars: usize,
}

impl AnthropicStreamEncoder {
    pub fn new(model: impl Into<String>, req_id: impl Into<String>) -> Self {
        AnthropicStreamEncoder {
            model: model.into(),
            req_id: req_id.into(),
            block_idx: 0,
            open_block: None,
            tool_blocks: BTreeMap::new(),
            tool_order: Vec::new(),
            open_tool: None,
            saw_tool_use: false,
            saw_server_call: false,
            server_calls: BTreeMap::new(),
            pending_sig: None,
            signed_open_think: false,
            last_think_idx: None,
            usage: None,
            stop: "end_turn",
            stop_seq: None,
            cached_in_prompt: None,
            deferred: VecDeque::new(),
            deferred_chars: 0,
        }
    }

    fn evt(&self, event: &str, payload: Value) -> Vec<u8> {
        sse_frame(
            event,
            &serde_json::to_vec(&payload).unwrap_or_default(),
            None,
        )
    }

    /// Close the currently open block (the Python's no-argument
    /// `_close_block`).
    fn close_block(&mut self) -> Vec<u8> {
        let Some(kind) = self.open_block else {
            return Vec::new();
        };
        let mut idx = self.block_idx - 1;
        if kind == "tool" {
            if let Some(ot) = self.open_tool {
                idx = self
                    .tool_blocks
                    .get(&ot)
                    .copied()
                    .unwrap_or(self.block_idx - 1);
                self.tool_blocks.remove(&ot);
                self.tool_order.retain(|k| *k != ot);
                self.open_tool = None;
            }
        }
        self.open_block = None;
        let mut out = Vec::new();
        if kind == "thinking" {
            self.last_think_idx = Some(idx);
            if let Some(sig) = self.pending_sig.take().filter(|s| !s.is_empty()) {
                out.extend(self.evt(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta", "index": idx,
                        "delta": {"type": "signature_delta", "signature": sig}
                    }),
                ));
            }
            self.signed_open_think = false;
        }
        out.extend(self.evt(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": idx}),
        ));
        out
    }

    /// Close a specific tool's content block by IR index (parallel-safe) —
    /// the Python's `_close_block(tool_index=...)`.
    fn close_tool_block(&mut self, tool_index: i64) -> Vec<u8> {
        let Some(idx) = self.tool_blocks.remove(&tool_index) else {
            return Vec::new();
        };
        self.tool_order.retain(|k| *k != tool_index);
        if self.open_tool == Some(tool_index) {
            // A sibling may still be open. Keep the shared state in tool
            // mode so text/thinking defers until the LAST tool closes
            // (AUDIT #589). The remaining index identifies the tool whose
            // block the no-argument close must close next (Python dict
            // insertion order: `next(iter(self._tool_blocks), None)`).
            self.open_block = if self.tool_blocks.is_empty() {
                None
            } else {
                Some("tool")
            };
            self.open_tool = self.tool_order.iter().copied().next();
        }
        self.evt(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": idx}),
        )
    }

    /// Emit buffered interleaved text/thinking as their own blocks.
    ///
    /// Only safe to call when no tool block is open: the buffer exists
    /// precisely because a tool block was in the way. Runs of the same kind
    /// coalesce into one block, so text-then-thinking yields two blocks and
    /// thinking-then-text yields two, matching how the real API interleaves
    /// content around a tool call.
    ///
    /// A thinking run additionally ends at each signature: the signature is
    /// the block's closing marker (Anthropic signs at block end), so two
    /// signed blocks buffered behind one tool call must come out as two
    /// blocks, each with its own signature — not one block whose first
    /// signature was overwritten by the second.
    fn flush_deferred(&mut self) -> Vec<u8> {
        if self.deferred.is_empty() {
            return Vec::new();
        }
        let entries: Vec<DeferredEntry> = self.deferred.drain(..).collect();
        let mut out = Vec::new();
        for e in entries {
            if e.kind == DeferredKind::RedactedThinking {
                // Self-contained: start + data + stop. Never left open, and
                // never coalesced with a neighbour — it defers only to keep
                // its arrival order behind the tool group that blocked it.
                out.extend(self.close_block());
                out.extend(self.evt(
                    "content_block_start",
                    json!({
                        "type": "content_block_start", "index": self.block_idx,
                        "content_block": {"type": "redacted_thinking", "data": e.text}
                    }),
                ));
                out.extend(self.evt(
                    "content_block_stop",
                    json!({"type": "content_block_stop", "index": self.block_idx}),
                ));
                self.block_idx += 1;
                continue;
            }
            let kind = e.kind.as_str();
            let opens_new = self.open_block != Some(kind)
                || (e.kind == DeferredKind::Thinking && self.signed_open_think);
            if opens_new {
                out.extend(self.close_block());
                let content_block = if e.kind == DeferredKind::Thinking {
                    json!({"type": "thinking", "thinking": ""})
                } else {
                    json!({"type": "text", "text": ""})
                };
                out.extend(self.evt(
                    "content_block_start",
                    json!({
                        "type": "content_block_start", "index": self.block_idx,
                        "content_block": content_block
                    }),
                ));
                self.open_block = Some(kind);
                self.signed_open_think = false;
                self.block_idx += 1;
            }
            if e.kind == DeferredKind::Thinking {
                out.extend(self.evt(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta", "index": self.block_idx - 1,
                        "delta": {"type": "thinking_delta", "thinking": e.text}
                    }),
                ));
                if let Some(sig) = e.sig.filter(|s| !s.is_empty()) {
                    self.pending_sig = Some(sig);
                    self.signed_open_think = true;
                }
            } else {
                out.extend(self.evt(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta", "index": self.block_idx - 1,
                        "delta": {"type": "text_delta", "text": e.text}
                    }),
                ));
            }
        }
        self.deferred_chars = 0;
        out
    }

    /// Pop the buffered provider call that `block` answers, if any.
    ///
    /// Matching is by `tool_use_id` first (authoritative), falling back to
    /// the single remaining buffered call when the result names an id the
    /// adapter never saw — an upstream that omitted the call's id still gets
    /// its result emitted rather than dropped.
    fn take_server_call(&mut self, block: &Map<String, Value>) -> Option<ServerCall> {
        let tid = block
            .get("tool_use_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        if let Some(tid) = tid {
            if let Some(k) = self
                .server_calls
                .iter()
                .find(|(_, c)| c.id == tid)
                .map(|(k, _)| *k)
            {
                return self.server_calls.remove(&k);
            }
        }
        // No buffered call matched. Fall back to the single remaining call
        // when EITHER the result names no id OR it names one the adapter
        // never saw: an upstream that rewrites/drops the id still needs its
        // call emitted, or the result ships UNPAIRED — the exact shape the
        // buffering exists to prevent, and one Anthropic rejects on replay.
        // (The previous form guarded only on `not tid`, so an id mismatch
        // emitted the result while silently dropping its call at
        // final_frame.) With several calls buffered there is no safe guess,
        // so the id MUST match.
        if self.server_calls.len() == 1 {
            return self.server_calls.pop_first().map(|(_, v)| v);
        }
        None
    }

    /// Buffer interleaved content, evicting the oldest past the cap.
    ///
    /// See [`MAX_DEFERRED_CHARS`]. Evicts from the front so the newest
    /// content survives, and trims the boundary entry from its head rather
    /// than dropping it whole — so the buffer always ends up within the cap,
    /// even when a single delta is itself larger than the cap.
    fn defer(&mut self, kind: DeferredKind, text: String, sig: Option<String>) {
        if text.is_empty() && sig.as_deref().unwrap_or("").is_empty() {
            return;
        }
        let text_len = text.chars().count();
        let sig_len = sig.as_ref().map_or(0, |s| s.chars().count());
        self.deferred.push_back(DeferredEntry { kind, text, sig });
        // Charge the signature too: it is carried in memory like the text and
        // an unbounded run of signature-only entries would otherwise bypass
        // the cap entirely (the AUDIT #219 growth class). Counted in chars
        // like Python's `len()`.
        let mut total = self.deferred_chars + text_len + sig_len;
        while total > MAX_DEFERRED_CHARS && !self.deferred.is_empty() {
            let Some(popped) = self.deferred.pop_front() else {
                break;
            };
            let popped_sig_len = popped.sig.as_ref().map_or(0, |s| s.chars().count());
            total -= popped.text.chars().count() + popped_sig_len;
            if total < MAX_DEFERRED_CHARS {
                // This pop overshot the cap: put back the entry's TAIL (the
                // newest part of it) so the buffer lands within the cap
                // instead of losing content it had room for. The signature is
                // opaque and cannot be trimmed; keep it only if it fits whole.
                let mut room = MAX_DEFERRED_CHARS - total;
                let mut keep_sig = popped.sig;
                if let Some(s) = &keep_sig {
                    let slen = s.chars().count();
                    if slen > room {
                        keep_sig = None;
                    } else {
                        room -= slen;
                    }
                }
                let tail = if room > 0 && !popped.text.is_empty() {
                    tail_chars(&popped.text, room)
                } else {
                    String::new()
                };
                let kept_sig_len = keep_sig.as_ref().map_or(0, |s| s.chars().count());
                if !tail.is_empty() || keep_sig.is_some() {
                    total += tail.chars().count() + kept_sig_len;
                    self.deferred.push_front(DeferredEntry {
                        kind: popped.kind,
                        text: tail,
                        sig: keep_sig,
                    });
                }
                break;
            }
        }
        self.deferred_chars = total;
    }

    /// Flush buffered interleaved content AND close the block it opened.
    ///
    /// `flush_deferred` deliberately leaves its last block open (a later
    /// text/thinking delta continues in it, and `final_frame` stops it). A
    /// caller about to emit a WHOLE block of its own must not inherit that
    /// state: the block would never be stopped, and the new block's start
    /// would reuse the open block's index — one index with two stops and one
    /// with none (AUDIT #178).
    fn drain_deferred(&mut self) -> Vec<u8> {
        if self.deferred.is_empty() {
            return Vec::new();
        }
        let mut out = self.flush_deferred();
        out.extend(self.close_block());
        out
    }

    /// Emit a buffered provider call as a complete content block.
    ///
    /// Delivered whole (the adapter buffers its args), so it opens, carries
    /// its input, and closes in one frame. Emitted as `server_tool_use` (or
    /// the original `mcp_tool_use` spelling) rather than `tool_use`: the
    /// client must not try to execute it, and the API requires the result
    /// that follows to be paired with the same type.
    fn emit_server_call(&mut self, call: ServerCall) -> Vec<u8> {
        let mut out = Vec::new();
        if self.open_block.is_some() {
            out.extend(self.close_block());
        }
        // Deferred content drains BEFORE the call's own block opens: draining
        // opens a text/thinking block and bumps `block_idx`, so leaving it
        // open made the start/stop below reuse that block's index and left
        // it unstopped (AUDIT #178).
        out.extend(self.drain_deferred());
        let raw = call.args.concat();
        // This call reached the client, so the turn is a tool turn even if no
        // client-dispatched tool_use ever opened: the Finish arm keys off this.
        self.saw_server_call = true;
        out.extend(self.evt(
            "content_block_start",
            json!({
                "type": "content_block_start", "index": self.block_idx,
                "content_block": {
                    "type": call.block_type, "id": call.id,
                    "name": call.name, "input": {}
                }
            }),
        ));
        if !raw.is_empty() {
            out.extend(self.evt(
                "content_block_delta",
                json!({
                    "type": "content_block_delta", "index": self.block_idx,
                    "delta": {"type": "input_json_delta", "partial_json": raw}
                }),
            ));
        }
        out.extend(self.evt(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": self.block_idx}),
        ));
        self.block_idx += 1;
        out
    }

    /// Emit a pending signature as a late delta against the last thinking
    /// block. Fires when a NEW thinking block opens while one is pending (the
    /// signature belongs to the earlier block) and at final_frame (otherwise
    /// it would be dropped). A late delta on a stopped block is tolerated by
    /// the Anthropic SDK and Claude Code — deltas dispatch by index — and
    /// beats dropping the signature, which hard-400s the next turn's
    /// thinking replay.
    fn flush_pending_sig(&mut self) -> Vec<u8> {
        if self.pending_sig.as_deref().is_none_or(str::is_empty) || self.last_think_idx.is_none() {
            return Vec::new();
        }
        let sig = self.pending_sig.take().expect("checked above");
        let idx = self.last_think_idx.expect("checked above");
        self.evt(
            "content_block_delta",
            json!({
                "type": "content_block_delta", "index": idx,
                "delta": {"type": "signature_delta", "signature": sig}
            }),
        )
    }

    /// Port of `feed` — one IR delta in, the SSE frames it produced (None
    /// when the delta emitted nothing).
    pub fn feed(&mut self, d: &dl::IRStreamDelta) -> Option<Vec<u8>> {
        match d {
            dl::IRStreamDelta::StreamStart(s) => {
                // Prompt/cache usage when the provider reports it up front
                // (Anthropic does). Claude Code reads this frame to size the
                // context window and decide when to auto-compact, so
                // emitting zeros left its meter pinned at 0% for the entire
                // session (AUDIT #156). Providers that report usage only at
                // the end leave these zero and the trailing message_delta
                // carries the totals.
                // Usage convention re-base (see the sync twin): the Messages
                // API's input_tokens EXCLUDES cache reads; an OpenAI-shaped
                // upstream's INCLUDES them. StreamStart carries no
                // convention flag (the Anthropic upstream is the only one
                // that reports here), so a known cached_in_prompt=True
                // re-bases; otherwise verbatim.
                let prompt0 = tr::exclusive_prompt(s.prompt, s.cached, self.cached_in_prompt);
                Some(self.evt(
                    "message_start",
                    json!({
                        "type": "message_start",
                        "message": {
                            "id": format!("msg_{}", self.req_id),
                            "type": "message",
                            "role": "assistant",
                            "model": self.model.clone(),
                            "content": [],
                            "stop_reason": null,
                            "stop_sequence": null,
                            "usage": {
                                "input_tokens": prompt0,
                                "output_tokens": 0,
                                "cache_read_input_tokens": s.cached,
                                "cache_creation_input_tokens": s.cache_creation
                            }
                        }
                    }),
                ))
            }
            dl::IRStreamDelta::TextDelta(t) => {
                // A text delta can never be emitted while a tool_use block is
                // open: Anthropic content blocks are strictly sequential, and
                // closing the tool block would lose its index mapping so a
                // later ToolCallArgsDelta would land on the text block
                // (Claude Code rejects "Content block is not a input_json
                // block"). Defer it instead of dropping it — the text is part
                // of the answer and the client replays it on the next turn,
                // so discarding it made the model's own prose invisible to
                // both the user and itself (AUDIT #156).
                if self.open_block == Some("tool") {
                    self.defer(DeferredKind::Text, t.text.clone(), None);
                    return None;
                }
                let mut out = Vec::new();
                if self.open_block != Some("text") {
                    out.extend(self.close_block());
                    out.extend(self.evt(
                        "content_block_start",
                        json!({
                            "type": "content_block_start", "index": self.block_idx,
                            "content_block": {"type": "text", "text": ""}
                        }),
                    ));
                    self.open_block = Some("text");
                    self.block_idx += 1;
                }
                out.extend(self.evt(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta", "index": self.block_idx - 1,
                        "delta": {"type": "text_delta", "text": t.text}
                    }),
                ));
                Some(out)
            }
            dl::IRStreamDelta::ThinkingDelta(t) => {
                if t.block_type.as_deref() == Some("redacted_thinking") {
                    // Anthropic redacted thinking: emit the opaque block
                    // verbatim so the client can replay it on the next turn.
                    // The blob must not be merged into a thinking/text block
                    // (AUDIT #103).
                    if self.open_block == Some("tool") {
                        // Behind an open tool group the redacted block defers
                        // like interleaved text: emitting it in place would
                        // close the tool's block mid-arguments, and its later
                        // fragments would land on no block at all. The flush
                        // emits it as its own self-contained block once the
                        // group closes.
                        self.defer(
                            DeferredKind::RedactedThinking,
                            t.data.clone().unwrap_or_default(),
                            None,
                        );
                        return None;
                    }
                    let mut out = Vec::new();
                    if self.open_block.is_some() {
                        out.extend(self.close_block());
                    }
                    let data = t.data.clone().unwrap_or_default();
                    out.extend(self.evt(
                        "content_block_start",
                        json!({
                            "type": "content_block_start", "index": self.block_idx,
                            "content_block": {"type": "redacted_thinking", "data": data}
                        }),
                    ));
                    self.block_idx += 1;
                    out.extend(self.evt(
                        "content_block_stop",
                        json!({"type": "content_block_stop", "index": self.block_idx - 1}),
                    ));
                    return Some(out);
                }
                if t.text.is_empty() && t.signature.as_deref().unwrap_or("").is_empty() {
                    // Empty thinking delta with no signature: do not open a
                    // thinking block (and emit an empty thinking_delta) for
                    // it; the Chat and Responses encoders already drop it.
                    return None;
                }
                // Anything else arriving behind an open tool block — thinking
                // text, or a signature on its own — belongs to the buffered
                // thinking run, not to a block the client has not seen open:
                // defer it with the run so the flush ends the run there,
                // exactly as the live path ends a signed block on the wire (a
                // signature-only delta never lands in `pending_sig` from
                // behind a tool group).
                if self.open_block == Some("tool") {
                    self.defer(DeferredKind::Thinking, t.text.clone(), t.signature.clone());
                    return None;
                }
                if t.text.is_empty() && t.signature.as_deref().is_some_and(|s| !s.is_empty()) {
                    let sig = t.signature.clone().expect("checked above");
                    if self.open_block == Some("thinking") {
                        let frame = self.evt(
                            "content_block_delta",
                            json!({
                                "type": "content_block_delta", "index": self.block_idx - 1,
                                "delta": {"type": "signature_delta", "signature": sig}
                            }),
                        );
                        // Anthropic sends `signature_delta` at a block's END,
                        // so the signature closes this thinking block: any
                        // further thinking text belongs to a NEW block.
                        // Recording it here is what the text arm below keys
                        // on — without it, two consecutive signed blocks
                        // fused into one and the second signature was
                        // stamped over text the first one signed, which
                        // Anthropic rejects on replay. `last_think_idx` is
                        // set for the same reason it is set in `close_block`:
                        // a later orphan signature must target this block.
                        self.signed_open_think = true;
                        self.last_think_idx = Some(self.block_idx - 1);
                        // The signature has now been emitted for this block:
                        // drop any one buffered by the text+signature shape,
                        // or the close would emit it a second time.
                        self.pending_sig = None;
                        return Some(frame);
                    }
                    // No thinking block open: buffer instead of stamping a
                    // signature onto a nonexistent (or wrong-type) block.
                    self.pending_sig = Some(sig);
                    return None;
                }
                let mut out = Vec::new();
                if self.open_block == Some("thinking") && self.signed_open_think {
                    // The open block already carries its signature (see
                    // above), so this text is a new block's. Close the signed
                    // one first — the same thing a `content_block_stop` would
                    // do, which the adapter deliberately does not forward
                    // for thinking blocks.
                    out.extend(self.close_block());
                }
                if self.open_block != Some("thinking") {
                    out.extend(self.close_block());
                    // A signature pending from a PREVIOUS thinking block
                    // belongs to that block, not this new one.
                    out.extend(self.flush_pending_sig());
                    out.extend(self.evt(
                        "content_block_start",
                        json!({
                            "type": "content_block_start", "index": self.block_idx,
                            "content_block": {"type": "thinking", "thinking": ""}
                        }),
                    ));
                    self.open_block = Some("thinking");
                    self.signed_open_think = false;
                    self.block_idx += 1;
                }
                out.extend(self.evt(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta", "index": self.block_idx - 1,
                        "delta": {"type": "thinking_delta", "thinking": t.text}
                    }),
                ));
                // Preserve signature if both text and signature arrived
                // together. A delta carrying both opens AND signs its block,
                // so the next thinking text starts a new one (OpenRouter's
                // per-part shape).
                // Python `if d.signature:` — truthiness, so `""` does not sign.
                if let Some(sig) = t.signature.as_deref().filter(|s| !s.is_empty()) {
                    self.pending_sig = Some(sig.to_string());
                    self.signed_open_think = true;
                }
                Some(out)
            }
            dl::IRStreamDelta::ToolCallOpen(t) => {
                // A provider-hosted call (web_search, tool_search, an MCP
                // tool) is BUFFERED, not suppressed: it is emitted only if
                // its result block arrives, because the API pairs them and
                // an unpaired `server_tool_use` in replayed history is
                // rejected. A stream that never delivers the result leaves
                // the buffer to be discarded at final_frame, which preserves
                // the old A1 behaviour for the half-trace case (AUDIT #156)
                // while no longer throwing away a complete search turn
                // (AUDIT #158).
                if t.builtin.is_some() {
                    self.server_calls.insert(
                        t.index,
                        ServerCall {
                            // `id` must be a string (the IR type already
                            // coerces; the Python did `str(d.id)` here for
                            // the non-str shape).
                            id: t.id.clone(),
                            name: t.name.clone(),
                            // `d.block_type or "server_tool_use"` — the IR
                            // enum is never falsy, so this is its spelling.
                            block_type: t.block_type.as_str().to_string(),
                            args: Vec::new(),
                        },
                    );
                    return None;
                }
                let mut out = Vec::new();
                // Only close the open block if it's text/thinking — parallel
                // tool calls are siblings, not sequential.
                if self.open_block.is_some() && self.open_block != Some("tool") {
                    out.extend(self.close_block());
                }
                // A repeat Open on an index that is STILL open supersedes it,
                // and the mapping below is about to be overwritten — so the
                // old `content_block_stop` could never be emitted, leaving a
                // `tool_use` block open for the rest of the message. The
                // adapters dispose of this case the same way upstream; close
                // the superseded block here first (round 176 fixed the
                // adapter half; this is the encoder half).
                out.extend(self.close_tool_block(t.index));
                // `id` must be a string (Claude Code rejects "string id"
                // style errors when a provider hands back an integer tool
                // id) — the IR type already guarantees it.
                out.extend(self.evt(
                    "content_block_start",
                    json!({
                        "type": "content_block_start", "index": self.block_idx,
                        "content_block": {
                            "type": "tool_use", "id": t.id, "name": t.name, "input": {}
                        }
                    }),
                ));
                self.saw_tool_use = true;
                self.tool_blocks.insert(t.index, self.block_idx);
                self.tool_order.retain(|k| *k != t.index);
                self.tool_order.push(t.index);
                self.open_tool = Some(t.index);
                self.open_block = Some("tool");
                self.block_idx += 1;
                Some(out)
            }
            dl::IRStreamDelta::ToolCallArgsDelta(t) => {
                if let Some(pending) = self.server_calls.get_mut(&t.index) {
                    pending.args.push(t.args_fragment.clone());
                    return None;
                }
                let Some(idx) = self.tool_blocks.get(&t.index).copied() else {
                    // No open tool_use block for this index. The IR contract
                    // guarantees ToolCallOpen precedes its ArgsDelta, so this
                    // only fires on a malformed stream. NEVER stamp
                    // input_json_delta onto a text/thinking block (Claude
                    // Code rejects that), so drop the fragment rather than
                    // corrupt the stream.
                    return None;
                };
                Some(self.evt(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta", "index": idx,
                        "delta": {"type": "input_json_delta", "partial_json": t.args_fragment}
                    }),
                ))
            }
            dl::IRStreamDelta::ToolCallClose(t) => {
                if self.server_calls.contains_key(&t.index) {
                    // Keep the buffered call: its result decides whether it
                    // is emitted at all.
                    return None;
                }
                let mut out = self.close_tool_block(t.index);
                // Interleaved text/thinking buffered while this tool was open
                // can now be emitted — but only once NO tool block is open, so
                // parallel siblings keep their consecutive indices and a
                // text block cannot land in the middle of the tool group
                // (AUDIT #156).
                //
                // The test is `tool_blocks` (the set of OPEN tool blocks),
                // not `open_block != "tool"`. `open_block` names only the
                // most RECENTLY opened block, so it reads None the moment
                // this close clears it — while a parallel sibling is still
                // registered in `tool_blocks`. The old guard therefore let
                // the buffer drain in the middle of the tool group, opening
                // a text block that a sibling tool block then had to wrap
                // (malformed: Anthropic content blocks are strictly
                // sequential). Mirrors the Responses encoder's
                // `if not self._tools` guard (AUDIT #367).
                if self.tool_blocks.is_empty() && !self.deferred.is_empty() {
                    out.extend(self.flush_deferred());
                }
                Some(out)
            }
            dl::IRStreamDelta::ServerToolResultDelta(t) => {
                // A provider-executed tool's result. Flush its buffered call
                // first so the pair is emitted in the order the API itself
                // produces, then the result as its own block. Both are
                // delivered whole, so each opens and closes in one frame —
                // but any text/thinking block must close first, and buffered
                // interleaved content must drain, because content blocks are
                // strictly sequential.
                let mut out = Vec::new();
                let taken = self.take_server_call(&t.block);
                let call_id = taken.as_ref().map(|c| c.id.clone());
                if let Some(call) = taken {
                    out.extend(self.emit_server_call(call));
                }
                if self.open_block.is_some() {
                    out.extend(self.close_block());
                }
                // Same hazard as `emit_server_call` (AUDIT #178): flushing
                // leaves the text/thinking block it opened still open, so the
                // result block below would reuse its index and leave it
                // unstopped.
                out.extend(self.drain_deferred());
                if let Some(call_id) = call_id {
                    // The single-call fallback above exists so a result naming
                    // an id the adapter never saw is still emitted *with* its
                    // call, rather than alone and unpaired. Shipping the two
                    // with DIFFERENT ids defeated that: the pair was
                    // internally inconsistent — the call's id on one block,
                    // the unrecognized id on its result — which is the
                    // unpaired-on-replay shape the buffering exists to
                    // prevent. Rewrite the result's id to the call it is
                    // actually paired with (AUDIT #479).
                    let mut block = t.block.clone();
                    if block.get("tool_use_id") != Some(&Value::String(call_id.clone())) {
                        block.insert("tool_use_id".to_string(), Value::String(call_id));
                    }
                    out.extend(self.evt(
                        "content_block_start",
                        json!({
                            "type": "content_block_start", "index": self.block_idx,
                            "content_block": block
                        }),
                    ));
                    out.extend(self.evt(
                        "content_block_stop",
                        json!({"type": "content_block_stop", "index": self.block_idx}),
                    ));
                    self.block_idx += 1;
                } else {
                    // No buffered call to pair this result with — either none
                    // was opened, or several are pending and the result's id
                    // names none of them (ambiguous). Emitting the result
                    // alone ships an UNPAIRED `*_tool_result` block, which is
                    // the exact shape the buffering exists to prevent and
                    // which Anthropic rejects when the client replays it on
                    // the next turn. Drop the RESULT BLOCK only; the
                    // block-sequencing bookkeeping above still ran, because
                    // the open text/thinking block must be closed and any
                    // deferred interleaved content drained exactly as it
                    // would be for a paired result (AUDIT #178) — the stream
                    // must stay well-formed even when a block is dropped.
                }
                Some(out)
            }
            dl::IRStreamDelta::UsageFinal(u) => {
                // Last-write-wins: the contract allows UsageFinal to repeat
                // and to precede the last content delta; the terminal frame
                // emits it once.
                self.usage = Some(u.clone());
                // Remember the convention so a LATER StreamStart on this same
                // encoder (a resumed/replayed attempt re-emits one) re-bases
                // too.
                if u.cached_in_prompt.is_some() {
                    self.cached_in_prompt = u.cached_in_prompt;
                }
                None
            }
            dl::IRStreamDelta::Finish(f) => {
                let sr_str = f.stop_reason_or_default().as_str();
                self.stop = stop_reason_out(sr_str);
                self.stop_seq = f.stop_sequence.clone();
                // Tool-turn validity (tr::tool_call_finish_is_valid): a
                // tool_use stop_reason is legal only when a tool block
                // actually reached the client. Both counts matter — a turn
                // made entirely of provider-hosted calls emits
                // `server_tool_use` blocks and the upstream reports tool_use
                // for it, so keying only on the client-dispatched flag
                // downgraded a complete search turn to end_turn and made
                // Claude Code treat a live tool turn as done.
                if !tr::tool_call_finish_is_valid(
                    sr_str,
                    self.saw_tool_use as usize,
                    self.saw_server_call as usize,
                ) {
                    self.stop = "end_turn";
                    // The matched sequence is only meaningful alongside
                    // stop_reason "stop_sequence"; leaving it set on a
                    // downgraded turn makes a client that branches on
                    // stop_sequence != null see a spurious match (AUDIT #156).
                    self.stop_seq = None;
                }
                None
            }
            dl::IRStreamDelta::StreamEnd => None, // caller emits message_delta (final_frame) then message_stop
            dl::IRStreamDelta::StreamError(e) => {
                // Close whatever is open BEFORE the error frame. A stream
                // that dies mid-text or mid-tool-args would otherwise leave a
                // content_block_start with no matching stop, so a client
                // that accumulates the SSE sees a tool_use block whose
                // `input` never finished parsing — the tool renders with
                // empty arguments (AUDIT #156). StreamError may terminate at
                // any point, so this is the last chance to make the emitted
                // stream well-formed.
                let mut out = self.close_block();
                let idxs: Vec<i64> = self.tool_blocks.keys().copied().collect();
                for idx in idxs {
                    out.extend(self.close_tool_block(idx));
                }
                // The error frame is TERMINAL: nothing content-bearing may
                // follow it. The caller still calls final_frame() on this path
                // to end the stream well-formed (message_delta +
                // message_stop), and that flush emitted the buffered
                // interleaved text/thinking as FRESH content blocks *after*
                // the error — the client saw blocks 1..n, then
                // `event: error`, then more blocks and their stops. Drop the
                // buffer (and any unflushed thinking signature, which would
                // ride the same late flush) — round 182.
                self.deferred.clear();
                self.deferred_chars = 0;
                self.pending_sig = None;
                out.extend(self.evt(
                    "error",
                    json!({
                        "type": "error",
                        "error": {"type": stream_error_type(e), "message": e.message}
                    }),
                ));
                Some(out)
            }
            // The Python's dispatch chain has no arm for LogprobsDelta on
            // this surface; it falls through to `return None`.
            dl::IRStreamDelta::LogprobsDelta(_) => None,
        }
    }

    /// Stable one-line state summary (see `wiwi_streaming::explain_encoder`).
    pub fn explain(&self) -> String {
        let tools: Vec<i64> = self.tool_blocks.keys().copied().collect();
        explain_encoder(
            self.open_block,
            &tools,
            self.deferred.len(),
            self.deferred_chars,
            self.tool_blocks.len(),
            self.usage.is_some(),
        )
    }

    /// Port of `final_frame` — the terminal `message_delta` (plus every
    /// structural close the last delta left pending). The caller emits
    /// `message_stop` after it.
    pub fn final_frame(&mut self) -> Vec<u8> {
        // A legal stream always closes the currently open content block
        // before the terminating message_delta, even when the last delta
        // left one open.
        let mut out = self.close_block();
        // Parallel tool calls are siblings: an adapter may end the message
        // with several tool_use blocks still open (the Anthropic upstream
        // omits their content_block_stop). close_block() only closes the
        // *current* one, so every remaining registered index needs its own
        // stop or the client is left with a tool_use block that never
        // finishes (AUDIT #111).
        let idxs: Vec<i64> = self.tool_blocks.keys().copied().collect();
        for idx in idxs {
            out.extend(self.close_tool_block(idx));
        }
        // Content buffered while a tool block was open is emitted as its own
        // block so it lands inside the message rather than being lost (AUDIT
        // #156) — but ONLY after the whole tool group above has closed. The
        // flush used to run first, on the reasoning that flush_deferred
        // closes whatever it needs; that is exactly what breaks, because a
        // text block opened before the remaining tools closed and one of
        // them then wrapped it. Order matters: tool group closed, then the
        // deferred content.
        out.extend(self.flush_deferred());
        out.extend(self.close_block());
        // A signature still pending here has no later thinking block to ride
        // on: flush it as a late delta against the last thinking block rather
        // than dropping it (a dropped signature hard-400s the next turn's
        // replay).
        out.extend(self.flush_pending_sig());
        let u = self.usage.clone().unwrap_or_default();
        // Usage convention re-base (see the sync twin): Messages
        // input_tokens EXCLUDES cache reads; an OpenAI-shaped upstream's
        // INCLUDES them.
        let input_excl = tr::exclusive_prompt(u.prompt, u.cached, u.cached_in_prompt);
        out.extend(self.evt(
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": self.stop, "stop_sequence": self.stop_seq},
                "usage": {
                    "output_tokens": u.output,
                    "input_tokens": input_excl,
                    "cache_read_input_tokens": u.cached,
                    "cache_creation_input_tokens": u.cache_creation,
                    // The sync twin emits this and the streaming path did
                    // not, so a client metering thinking tokens read zero on
                    // streamed turns and the real count on non-streamed ones
                    // for the same request (AUDIT #398). Same
                    // `if u.reasoning else {}` shape as `encode_response`: a
                    // zero must not become a phantom `thinking_tokens: 0`.
                    "output_tokens_details": if u.reasoning != 0 {
                        json!({"thinking_tokens": u.reasoning})
                    } else {
                        json!({})
                    }
                }
            }),
        ));
        out
    }
}
