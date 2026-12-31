//! The streaming encoder for the OpenAI Responses dialect.

use std::collections::{BTreeMap, VecDeque};

use serde_json::{Map, Value};

use wiwi_ir as ir;
use wiwi_ir::translation as tr;
use wiwi_streaming::deltas as dl;
use wiwi_streaming::deltas::IRStreamDelta;
use wiwi_streaming::machine::explain_encoder;
use wiwi_streaming::sse;

use super::encode::{
    builtin_call_item, builtin_is_tool_search, builtin_query_for, function_call_item,
    incomplete_reason, message_item, message_item_id, reasoning_item, response_obj, usage_obj,
};
use super::helpers::{empty_arr, empty_obj, num, obj, s};

/// Cap on content buffered while a tool item is open (AUDIT #367). Matches the
/// Anthropic encoder's MAX_DEFERRED_CHARS: a model that narrates around a tool
/// call must not be able to grow this without bound, and the newest content is
/// the one worth keeping.
pub const MAX_DEFERRED_CHARS: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// the stream encoder
// ---------------------------------------------------------------------------

/// Per-tool-call state, keyed by the IR stream's tool index, so interleaved
/// parallel tool calls (Open(0) Open(1) Args(0) ...) don't corrupt each
/// other's item ids / argument buffers. `args` is a LIST of fragments joined
/// once at close (round 182: string `+=` per fragment made a large tool call
/// quadratic on the event loop).
#[derive(Debug, Clone)]
pub struct ToolCallState {
    pub index: i64,
    pub name: String,
    pub call_id: String,
    pub args: Vec<String>,
    pub output_index: i64,
    pub builtin: Option<String>,
    /// Insertion sequence. Python dicts iterate in insertion order and
    /// `_close_tool`'s "next open sibling" picks the first-inserted remaining
    /// key; a BTreeMap alone would pick the smallest index instead.
    pub order: u64,
}

/// One deferred content entry: `(kind, text, encrypted_content)`.
#[derive(Debug, Clone)]
pub struct DeferredEntry {
    pub kind: &'static str,
    pub text: String,
    pub blob: Option<String>,
}

/// Port of `ResponsesStreamEncoder` — IR deltas → Responses SSE events
/// (`docs/CORE.md` §7.2 fsm_responses). Field names mirror the Python
/// private fields (underscores dropped per Rust convention):
/// `_item_open`→`item_open`, `_open_out`→`open_out`, `_tools`→`tools`,
/// `_deferred`→`deferred`, and so on.
#[derive(Debug)]
pub struct ResponsesStreamEncoder {
    pub model: String,
    pub req_id: String,
    pub seq: i64,
    /// "message" | "thinking" | "tool".
    pub item_open: Option<&'static str>,
    /// output_index of the currently open item.
    pub open_out: i64,
    pub usage: Option<dl::UsageFinal>,
    pub stop: ir::StopReason,
    /// The matched stop sequence from Finish (AUDIT #497, streaming half);
    /// surfaced on the terminal response object.
    pub stop_seq: Option<String>,
    /// Piece lists rather than repeated `+=`: joining once at close is O(n)
    /// total instead of O(n^2) copying for a long stream.
    pub text_buf: Vec<String>,
    pub think_buf: Vec<String>,
    /// The opaque `encrypted_content` blob of the open reasoning item, if the
    /// delta carried one. Codex demands it back on the next turn, so it must
    /// ride on the emitted item (AUDIT #355).
    pub think_blob: Option<String>,
    pub tools: BTreeMap<i64, ToolCallState>,
    pub open_tool: Option<i64>,
    /// Text/thinking that arrived while a tool item was open. It cannot be
    /// emitted inline — a text delta must never close an open tool item, or
    /// close_tool POPS the entry and the tool's later args fragments are
    /// dropped mid-call — so it is buffered here and flushed as its own
    /// output item on ToolCallClose, exactly as the Anthropic encoder's
    /// defer/flush pair does (AUDIT #367). This buffer used to not exist: the
    /// encoder returned None and the content was silently discarded.
    pub deferred: VecDeque<DeferredEntry>,
    pub deferred_chars: usize,
    /// Streaming logprobs accumulator (AUDIT #326): LogprobsDelta has no
    /// Responses event, so the tokens collect here for the terminal object.
    pub logprobs: Option<Map<String, Value>>,
    /// Closed item payloads (the dicts emitted by output_item.done), so the
    /// terminal response.completed/response.incomplete event can carry the
    /// full output array as the spec (and Codex CLI) require.
    pub output: Vec<Map<String, Value>>,
    order_counter: u64,
}

impl ResponsesStreamEncoder {
    pub fn new(model: impl Into<String>, req_id: impl Into<String>) -> Self {
        ResponsesStreamEncoder {
            model: model.into(),
            req_id: req_id.into(),
            seq: 0,
            item_open: None,
            open_out: -1,
            usage: None,
            stop: ir::StopReason::Stop,
            stop_seq: None,
            text_buf: Vec::new(),
            think_buf: Vec::new(),
            think_blob: None,
            tools: BTreeMap::new(),
            open_tool: None,
            deferred: VecDeque::new(),
            deferred_chars: 0,
            logprobs: None,
            output: Vec::new(),
            order_counter: 0,
        }
    }

    fn next_output_index(&mut self) -> i64 {
        self.open_out += 1;
        self.open_out
    }

    /// Port of `_evt` — one SSE data frame with the sequence number.
    pub fn evt(&mut self, etype: &str, payload: Map<String, Value>) -> Vec<u8> {
        let mut frame = Map::new();
        frame.insert("type".to_string(), s(etype));
        frame.insert("sequence_number".to_string(), num(self.seq));
        self.seq += 1;
        for (k, v) in payload {
            frame.insert(k, v);
        }
        let bytes = serde_json::to_vec(&Value::Object(frame)).unwrap_or_default();
        sse::sse_frame("", &bytes, None)
    }

    /// Port of `_item_done` — output_item.done, the one event every closed
    /// item has in common. The item is inserted at its `output_index`, not
    /// appended: the delta contract permits batch closes in ANY order, so
    /// the CLOSE order is not the display order. Appending put the terminal
    /// `response.completed.output` array in close order while the per-item
    /// events were in output_index order (AUDIT #357).
    pub fn item_done(&mut self, idx: i64, item: Map<String, Value>) -> Vec<u8> {
        while self.output.len() < idx as usize {
            self.output.push(Map::new());
        }
        if (idx as usize) < self.output.len() {
            self.output[idx as usize] = item.clone();
        } else {
            self.output.push(item.clone());
        }
        self.evt(
            "response.output_item.done",
            obj(vec![
                ("output_index", num(idx)),
                ("item", Value::Object(item)),
            ]),
        )
    }

    /// Port of `_hosted_item_id` — one id per hosted item, shared by its
    /// `added` and `done` frames. `ts_` for a tool search, `ws_` for any other
    /// hosted call. The two sites used to derive this independently, and the
    /// `done` half always minted `ws_` — a tool_search with no upstream call
    /// id was added as `ts_<req>_<n>` and completed as `ws_<req>_<n>`, so a
    /// client keying on the item id saw two items where the server had one.
    pub fn hosted_item_id(&self, n: i64, call_id: &str, builtin: Option<&str>) -> String {
        let prefix = if builtin_is_tool_search(builtin) {
            "ts"
        } else {
            "ws"
        };
        if !call_id.is_empty() {
            call_id.to_string()
        } else {
            format!("{prefix}_{}_{n}", self.req_id)
        }
    }

    /// Port of `_close_tool` — close a specific tool item by IR index
    /// (parallel-safe).
    pub fn close_tool(&mut self, index: i64) -> Vec<u8> {
        if self.item_open == Some("tool") && self.open_tool == Some(index) {
            // Keep text/thinking deferred while another sibling is open.
            // open_tool must name that sibling: StreamEnd calls close_item
            // before the final sweep, and None would leave the item
            // unfinished.
            self.item_open = if self.tools.len() > 1 {
                Some("tool")
            } else {
                None
            };
            self.open_tool = self.first_sibling(index);
        }
        let t = match self.tools.remove(&index) {
            Some(t) => t,
            None => return Vec::new(),
        };
        let idx = t.output_index;
        let n = t.index;
        // Fragments accumulate in a list and are joined once here: `+=` on
        // the accumulated string made a large tool call quadratic. The
        // gateway pump and the Anthropic encoder already use this shape.
        let args = t.args.concat();
        let mut out = Vec::new();
        if t.builtin.as_deref().is_some_and(|b| !b.is_empty()) {
            // Stream path has only the accumulated raw argument string.
            let item = builtin_call_item(
                &self.hosted_item_id(n, &t.call_id, t.builtin.as_deref()),
                &builtin_query_for(&args, builtin_is_tool_search(t.builtin.as_deref())),
                t.builtin.as_deref(),
            );
            out.extend_from_slice(&self.item_done(idx, item));
        } else {
            // The item id keys on the OUTPUT INDEX, not the IR tool index:
            // encode_response (the non-streaming twin) mints
            // `fc_{req_id}_{out_id}` from a counter over every output item —
            // thinking, message and tool alike. The stream used the IR tool
            // index instead, so the same turn carried TWO different ids for
            // the same call, and the gap grew with every preceding item
            // (AUDIT #356).
            let item_id = format!("fc_{}_{idx}", self.req_id);
            let item = function_call_item(&item_id, &t.call_id, &t.name, &args);
            out.extend_from_slice(&self.evt(
                "response.function_call_arguments.done",
                obj(vec![
                    ("item_id", s(item_id.clone())),
                    ("output_index", num(idx)),
                    ("arguments", s(args)),
                ]),
            ));
            out.extend_from_slice(&self.item_done(idx, item));
        }
        // Once the LAST open tool is closed the buffer is safe to emit (AUDIT
        // #367). It goes after the tool's own done event, preserving the
        // order the client saw the content in. With a parallel sibling still
        // open the flush waits for it: a message item emitted between the two
        // tools' done events would interleave output items mid-call. This
        // runs for a hosted (builtin) close too — that branch used to return
        // early, so narrative text written around a `web_search_call` was
        // buffered and never emitted (AUDIT #374).
        if self.tools.is_empty() {
            out.extend_from_slice(&self.flush_deferred());
        }
        out
    }

    /// Python's `next((i for i in self._tools if i != index), None)` — the
    /// first-inserted remaining sibling (Python dict iteration order).
    fn first_sibling(&self, index: i64) -> Option<i64> {
        self.tools
            .iter()
            .filter(|(k, _)| **k != index)
            .min_by_key(|(_, t)| t.order)
            .map(|(k, _)| *k)
    }

    /// Port of `_defer` — buffer content that arrived while a tool item was
    /// open. Capped like the Anthropic encoder's MAX_DEFERRED_CHARS: evict
    /// from the front so the newest content survives, and trim the boundary
    /// entry from its head rather than dropping it whole, so the buffer
    /// always ends up within the cap even when one delta is itself larger
    /// than it (AUDIT #376). A blob-only thinking delta (no text) still
    /// buffers an entry: the `encrypted_content` is what Codex must replay
    /// next turn (AUDIT #355), and the old `if not text: return` dropped it.
    pub fn defer(&mut self, kind: &'static str, text: &str, encrypted_content: Option<&str>) {
        if text.is_empty() && encrypted_content.is_none_or(|b| b.is_empty()) {
            return;
        }
        self.deferred.push_back(DeferredEntry {
            kind,
            text: text.to_string(),
            blob: encrypted_content.map(String::from),
        });
        // Charge the encrypted blob too: it is the largest part of a reasoning
        // entry and was excluded from the cap, so a stream of blob-only
        // thinking deltas behind an open tool could grow unbounded.
        let blob_len = encrypted_content.map_or(0, |b| b.chars().count());
        let mut total = self.deferred_chars + text.chars().count() + blob_len;
        while total > MAX_DEFERRED_CHARS && !self.deferred.is_empty() {
            let entry = self.deferred.pop_front().expect("checked non-empty");
            let entry_blob_len = entry.blob.as_deref().map_or(0, |b| b.chars().count());
            total -= entry.text.chars().count() + entry_blob_len;
            if total < MAX_DEFERRED_CHARS {
                let mut room = MAX_DEFERRED_CHARS - total;
                let mut blob = entry.blob;
                if let Some(b) = &blob {
                    let blen = b.chars().count();
                    if blen > room {
                        blob = None;
                    } else {
                        room -= blen;
                    }
                }
                let trimmed: String = if room > 0 && !entry.text.is_empty() {
                    entry
                        .text
                        .chars()
                        .rev()
                        .take(room)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect()
                } else {
                    String::new()
                };
                let kept_blob_len = blob.as_deref().map_or(0, |b| b.chars().count());
                if !trimmed.is_empty() || blob.is_some() {
                    total += trimmed.chars().count() + kept_blob_len;
                    self.deferred.push_front(DeferredEntry {
                        kind: entry.kind,
                        text: trimmed,
                        blob,
                    });
                }
                break;
            }
        }
        self.deferred_chars = total;
    }

    /// Port of `_flush_deferred` — emit buffered content as its own output
    /// item(s). Only safe when no tool item is open — the buffer exists
    /// precisely because one was. Consecutive same-kind entries coalesce
    /// into one item (AUDIT #375); the LAST blob in a thinking run wins —
    /// adapters send one blob per reasoning block, and a run is one block
    /// (AUDIT #355).
    pub fn flush_deferred(&mut self) -> Vec<u8> {
        if self.deferred.is_empty() {
            return Vec::new();
        }
        let mut runs: Vec<(&'static str, String, Option<String>)> = Vec::new();
        for entry in self.deferred.drain(..) {
            match runs.last_mut() {
                Some(last) if last.0 == entry.kind => {
                    last.1.push_str(&entry.text);
                    if entry.blob.as_deref().is_some_and(|b| !b.is_empty()) {
                        last.2 = entry.blob;
                    }
                }
                _ => runs.push((entry.kind, entry.text, entry.blob)),
            }
        }
        let mut out = Vec::new();
        for (kind, text, blob) in runs {
            if kind == "thinking" {
                out.extend_from_slice(&self.reasoning_item_events(&text, blob.as_deref()));
            } else {
                out.extend_from_slice(&self.message_item_events(&text));
            }
        }
        self.deferred.clear();
        self.deferred_chars = 0;
        out
    }

    /// Port of `_reasoning_item_events` — add → summary delta → summary done
    /// → item.done for a reasoning item. `encrypted_content` is the AUDIT
    /// #355 blob: when the reasoning was buffered behind an open tool item,
    /// the flush path used to drop it, so a Codex turn whose thinking
    /// interleaved with a tool call replayed WITHOUT its blob and the next
    /// request was rejected with "'encrypted_content' is required".
    fn reasoning_item_events(&mut self, text: &str, encrypted_content: Option<&str>) -> Vec<u8> {
        let oi = self.next_output_index();
        let item_id = format!("rs_{}_{oi}", self.req_id);
        let mut out = Vec::new();
        out.extend_from_slice(&self.evt(
            "response.output_item.added",
            obj(vec![
                ("output_index", num(oi)),
                (
                    "item",
                    Value::Object(obj(vec![
                        ("type", s("reasoning")),
                        ("id", s(item_id.clone())),
                        ("summary", empty_arr()),
                    ])),
                ),
            ]),
        ));
        if !text.is_empty() {
            out.extend_from_slice(&self.evt(
                "response.reasoning_summary_text.delta",
                obj(vec![
                    ("item_id", s(item_id.clone())),
                    ("output_index", num(oi)),
                    ("delta", s(text)),
                ]),
            ));
            out.extend_from_slice(&self.evt(
                "response.reasoning_summary_text.done",
                obj(vec![
                    ("item_id", s(item_id)),
                    ("output_index", num(oi)),
                    ("text", s(text)),
                ]),
            ));
        }
        // item_done, not a bare event: it records the item so the terminal
        // response.completed output array carries it too.
        out.extend_from_slice(&self.item_done(
            oi,
            reasoning_item(text, &self.req_id, oi, encrypted_content),
        ));
        out
    }

    /// Port of `_message_item_events` — add → content_part.added →
    /// text.done → content_part.done → item.done. Clients (Codex CLI) build
    /// the visible text from the delta events; the .done frames alone are not
    /// enough to render it.
    fn message_item_events(&mut self, text: &str) -> Vec<u8> {
        let oi = self.next_output_index();
        let item_id = message_item_id(&self.req_id, oi);
        let mut out = Vec::new();
        out.extend_from_slice(&self.evt(
            "response.output_item.added",
            obj(vec![
                ("output_index", num(oi)),
                (
                    "item",
                    Value::Object(obj(vec![
                        ("type", s("message")),
                        ("id", s(item_id.clone())),
                        ("status", s("in_progress")),
                        ("role", s("assistant")),
                        ("content", empty_arr()),
                    ])),
                ),
            ]),
        ));
        out.extend_from_slice(&self.evt(
            "response.content_part.added",
            obj(vec![
                ("item_id", s(item_id.clone())),
                ("output_index", num(oi)),
                ("content_index", num(0)),
                (
                    "part",
                    Value::Object(obj(vec![
                        ("type", s("output_text")),
                        ("text", s("")),
                        ("annotations", empty_arr()),
                    ])),
                ),
            ]),
        ));
        out.extend_from_slice(&self.evt(
            "response.output_text.delta",
            obj(vec![
                ("item_id", s(item_id.clone())),
                ("output_index", num(oi)),
                ("content_index", num(0)),
                ("delta", s(text)),
            ]),
        ));
        out.extend_from_slice(&self.evt(
            "response.output_text.done",
            obj(vec![
                ("item_id", s(item_id.clone())),
                ("output_index", num(oi)),
                ("content_index", num(0)),
                ("text", s(text)),
            ]),
        ));
        out.extend_from_slice(&self.evt(
            "response.content_part.done",
            obj(vec![
                ("item_id", s(item_id.clone())),
                ("output_index", num(oi)),
                ("content_index", num(0)),
                (
                    "part",
                    Value::Object(obj(vec![
                        ("type", s("output_text")),
                        ("text", s(text)),
                        ("annotations", empty_arr()),
                    ])),
                ),
            ]),
        ));
        out.extend_from_slice(&self.item_done(oi, message_item(text, &self.req_id, Some(oi))));
        out
    }

    /// Port of `_close_item` — close the currently open output item (if any).
    pub fn close_item(&mut self) -> Vec<u8> {
        let kind = match self.item_open {
            Some(kind) => kind,
            None => return Vec::new(),
        };
        let idx = self.open_out;
        self.item_open = None;
        match kind {
            "message" => {
                let text = self.text_buf.concat();
                let item_id = message_item_id(&self.req_id, idx);
                let mut out = Vec::new();
                out.extend_from_slice(&self.evt(
                    "response.output_text.done",
                    obj(vec![
                        ("item_id", s(item_id.clone())),
                        ("output_index", num(idx)),
                        ("content_index", num(0)),
                        ("text", s(text.clone())),
                    ]),
                ));
                out.extend_from_slice(&self.evt(
                    "response.content_part.done",
                    obj(vec![
                        ("item_id", s(item_id)),
                        ("output_index", num(idx)),
                        ("content_index", num(0)),
                        (
                            "part",
                            Value::Object(obj(vec![
                                ("type", s("output_text")),
                                ("text", s(text.clone())),
                                ("annotations", empty_arr()),
                            ])),
                        ),
                    ]),
                ));
                out.extend_from_slice(
                    &self.item_done(idx, message_item(&text, &self.req_id, Some(idx))),
                );
                out
            }
            "thinking" => {
                let think = self.think_buf.concat();
                // The blob rides on the emitted item: Codex must replay it
                // on the next turn (AUDIT #355).
                let item = reasoning_item(&think, &self.req_id, idx, self.think_blob.as_deref());
                self.think_blob = None;
                let mut out = Vec::new();
                if !think.is_empty() {
                    let item_id = item.get("id").cloned().unwrap_or(Value::Null);
                    out.extend_from_slice(&self.evt(
                        "response.reasoning_summary_text.done",
                        obj(vec![
                            ("item_id", item_id),
                            ("output_index", num(idx)),
                            ("text", s(think)),
                        ]),
                    ));
                }
                out.extend_from_slice(&self.item_done(idx, item));
                out
            }
            // kind == "tool": delegate to close_tool, which POPS the entry
            // from self.tools: reading it in place would leave the tool
            // recorded as open, so the tool's own ToolCallClose later
            // re-emits a second output_item.done at the same output_index —
            // Codex CLI then counts a phantom tool call.
            _ => self
                .open_tool
                .map(|i| self.close_tool(i))
                .unwrap_or_default(),
        }
    }

    /// Port of `explain` — stable one-line state summary (round 204; see
    /// `streaming.machine.explain_encoder`).
    pub fn explain(&self) -> String {
        explain_encoder(
            self.item_open,
            &self.tools.keys().copied().collect::<Vec<i64>>(),
            self.deferred.len(),
            self.deferred_chars,
            self.tools.len(),
            self.usage.is_some(),
        )
    }

    /// Port of `feed` — one IR delta in, SSE frame bytes out (an EMPTY vec
    /// is the Python `None` return).
    pub fn feed(&mut self, d: &IRStreamDelta) -> Vec<u8> {
        match d {
            IRStreamDelta::StreamStart(_) => self.evt(
                "response.created",
                obj(vec![(
                    "response",
                    Value::Object(obj(vec![
                        ("id", s(format!("resp_{}", self.req_id))),
                        ("object", s("response")),
                        ("status", s("in_progress")),
                        ("model", s(self.model.clone())),
                        ("output", empty_arr()),
                    ])),
                )]),
            ),
            IRStreamDelta::TextDelta(t) => {
                // A text delta must never close an open tool item: close_item
                // POPS the tool, so its later args fragments would be dropped
                // and output_item.done would fire mid-stream (Codex CLI
                // counts a half-finished call). Buffer it instead and flush
                // it as its own item when the tool closes (AUDIT #367).
                if self.item_open == Some("tool") {
                    self.defer("text", &t.text, None);
                    return Vec::new();
                }
                let mut out = Vec::new();
                if self.item_open != Some("message") {
                    out.extend_from_slice(&self.close_item());
                    let oi = self.next_output_index();
                    let item_id = message_item_id(&self.req_id, oi);
                    out.extend_from_slice(&self.evt(
                        "response.output_item.added",
                        obj(vec![
                            ("output_index", num(oi)),
                            (
                                "item",
                                Value::Object(obj(vec![
                                    ("type", s("message")),
                                    ("id", s(item_id.clone())),
                                    ("status", s("in_progress")),
                                    ("role", s("assistant")),
                                    ("content", empty_arr()),
                                ])),
                            ),
                        ]),
                    ));
                    out.extend_from_slice(&self.evt(
                        "response.content_part.added",
                        obj(vec![
                            ("item_id", s(item_id)),
                            ("output_index", num(oi)),
                            ("content_index", num(0)),
                            (
                                "part",
                                Value::Object(obj(vec![
                                    ("type", s("output_text")),
                                    ("text", s("")),
                                    ("annotations", empty_arr()),
                                ])),
                            ),
                        ]),
                    ));
                    self.item_open = Some("message");
                    self.text_buf = Vec::new();
                }
                self.text_buf.push(t.text.clone());
                let item_id = message_item_id(&self.req_id, self.open_out);
                out.extend_from_slice(&self.evt(
                    "response.output_text.delta",
                    obj(vec![
                        ("item_id", s(item_id)),
                        ("output_index", num(self.open_out)),
                        ("content_index", num(0)),
                        ("delta", s(t.text.clone())),
                    ]),
                ));
                out
            }
            IRStreamDelta::ThinkingDelta(t) => {
                // A blob-only delta carries no summary text but DOES carry
                // the opaque encrypted_content the next turn must replay, so
                // it must not be dropped (AUDIT #355). The blob alone is
                // enough to open a reasoning item.
                if t.text.is_empty() && t.encrypted_content.as_deref().is_none_or(|b| b.is_empty())
                {
                    return Vec::new(); // signature-only delta: no Responses representation
                }
                // Same interleave policy as TextDelta: never close an open
                // tool item from a thinking delta; buffer rather than drop
                // (AUDIT #367). The blob rides the deferred entry itself:
                // think_blob is consumed by close_item, which the flush
                // bypasses (AUDIT #355's interleave hole).
                if self.item_open == Some("tool") {
                    self.defer("thinking", &t.text, t.encrypted_content.as_deref());
                    return Vec::new();
                }
                let mut out = Vec::new();
                if self.item_open != Some("thinking") {
                    out.extend_from_slice(&self.close_item());
                    let oi = self.next_output_index();
                    let item_id = format!("rs_{}_{oi}", self.req_id);
                    out.extend_from_slice(&self.evt(
                        "response.output_item.added",
                        obj(vec![
                            ("output_index", num(oi)),
                            (
                                "item",
                                Value::Object(obj(vec![
                                    ("type", s("reasoning")),
                                    ("id", s(item_id)),
                                    ("summary", empty_arr()),
                                ])),
                            ),
                        ]),
                    ));
                    self.item_open = Some("thinking");
                    self.think_buf = Vec::new();
                    self.think_blob = None;
                }
                self.think_buf.push(t.text.clone());
                if let Some(blob) = t.encrypted_content.as_deref() {
                    if !blob.is_empty() {
                        self.think_blob = Some(blob.to_string());
                    }
                }
                if t.text.is_empty() {
                    // Blob-only: the item is opened, nothing to stream yet.
                    return out;
                }
                let item_id = format!("rs_{}_{oi}", self.req_id, oi = self.open_out);
                out.extend_from_slice(&self.evt(
                    "response.reasoning_summary_text.delta",
                    obj(vec![
                        ("item_id", s(item_id)),
                        ("output_index", num(self.open_out)),
                        ("delta", s(t.text.clone())),
                    ]),
                ));
                out
            }
            IRStreamDelta::LogprobsDelta(lp) => {
                // Per-token logprobs (streaming half of AUDIT #326): no
                // per-token event exists on this surface, so the frames MERGE
                // here for the terminal response.completed payload — keeping
                // only the last handed the caller logprobs for the final
                // token alone (round 213).
                if let Some(new) = lp.logprobs.as_ref() {
                    if !new.is_empty() {
                        // The crate's merge_logprobs is None-in/None-out; the
                        // Python twin initializes the accumulator on the
                        // first frame (`if not acc: return new`), so seed an
                        // empty map for the first frame.
                        let base = self.logprobs.clone().unwrap_or_default();
                        self.logprobs = dl::merge_logprobs(Some(base), Some(new));
                    }
                }
                Vec::new()
            }
            IRStreamDelta::ToolCallOpen(d) => {
                let mut out = Vec::new();
                // Only close the open item if it's a message/thinking —
                // parallel tool calls are siblings, not sequential; don't
                // prematurely close an already-open tool.
                if self.item_open.is_some() && self.item_open != Some("tool") {
                    out.extend_from_slice(&self.close_item());
                }
                let n = d.index;
                // A repeat Open on an index that is STILL open supersedes it,
                // and the insert below is about to overwrite `tools[n]` — so
                // the superseded item could never be output_item.done, and
                // the client saw an item that was added and never completed
                // while the output index ran on. Close it first (round 176,
                // the encoder half).
                out.extend_from_slice(&self.close_tool(n));
                let oi = self.next_output_index();
                self.order_counter += 1;
                self.tools.insert(
                    n,
                    ToolCallState {
                        index: n,
                        name: d.name.clone(),
                        call_id: d.id.clone(),
                        args: Vec::new(),
                        output_index: oi,
                        builtin: d.builtin.clone(),
                        order: self.order_counter,
                    },
                );
                self.open_tool = Some(n);
                // A1 carve-out: hosted builtin calls open as self-contained
                // items (replay-safe: no separate result item exists in this
                // protocol). A tool search opens as its own item type, not a
                // web search.
                let item = if d.builtin.is_some() {
                    let item_id = self.hosted_item_id(n, &d.id, d.builtin.as_deref());
                    if builtin_is_tool_search(d.builtin.as_deref()) {
                        obj(vec![
                            ("type", s("tool_search_call")),
                            ("id", s(item_id)),
                            ("status", s("in_progress")),
                            ("execution", s("server")),
                            ("call_id", Value::Null),
                            ("arguments", empty_obj()),
                        ])
                    } else {
                        obj(vec![
                            ("type", s("web_search_call")),
                            ("id", s(item_id)),
                            ("status", s("in_progress")),
                            (
                                "action",
                                Value::Object(obj(vec![("type", s("search")), ("query", s(""))])),
                            ),
                        ])
                    }
                } else {
                    // Keyed on the OUTPUT INDEX so the streamed id matches
                    // the non-streaming twin's (AUDIT #356).
                    function_call_item(&format!("fc_{}_{oi}", self.req_id), &d.id, &d.name, "")
                };
                out.extend_from_slice(&self.evt(
                    "response.output_item.added",
                    obj(vec![
                        ("output_index", num(oi)),
                        ("item", Value::Object(item)),
                    ]),
                ));
                self.item_open = Some("tool");
                out
            }
            IRStreamDelta::ToolCallArgsDelta(d) => {
                let builtin_open = match self.tools.get(&d.index) {
                    None => {
                        // No Open preceded this ArgsDelta: the IR contract
                        // forbids it, and synthesizing an entry would collide
                        // with the currently open item's output_index. Drop
                        // the fragment (mirrors the Anthropic encoder's
                        // defensive drop).
                        return Vec::new();
                    }
                    Some(t) => t.builtin.as_deref().is_some_and(|b| !b.is_empty()),
                };
                // Accumulate even for builtins — the close-time
                // builtin_query read needs the buffer — but emit no frame:
                // the item opened as a self-contained web_search_call, so a
                // function_call_arguments frame would reference a phantom
                // fc_<req>_<n> id that never had an output_item.added.
                if let Some(t) = self.tools.get_mut(&d.index) {
                    t.args.push(d.args_fragment.clone());
                }
                if builtin_open {
                    return Vec::new();
                }
                self.open_tool = Some(d.index);
                let output_index = self
                    .tools
                    .get(&d.index)
                    .map(|t| t.output_index)
                    .unwrap_or(0);
                self.evt(
                    "response.function_call_arguments.delta",
                    obj(vec![
                        ("item_id", s(format!("fc_{}_{output_index}", self.req_id))),
                        ("output_index", num(output_index)),
                        ("delta", s(d.args_fragment.clone())),
                    ]),
                )
            }
            IRStreamDelta::ToolCallClose(d) => self.close_tool(d.index),
            IRStreamDelta::UsageFinal(u) => {
                // May repeat and may precede the last content delta —
                // buffered last-write-wins (the streaming contract).
                self.usage = Some(u.clone());
                Vec::new()
            }
            IRStreamDelta::Finish(f) => {
                self.stop = f.stop_reason_or_default();
                // AUDIT #497, streaming half: the sequence must reach the
                // client, not just the reason that something matched.
                self.stop_seq = f.stop_sequence.clone();
                Vec::new()
            }
            IRStreamDelta::StreamEnd => {
                // The caller emits response.completed via completed() after
                // the loop.
                self.close_item()
            }
            IRStreamDelta::StreamError(e) => {
                // Close every open output item before the failure, exactly as
                // the success path does in completed() (AUDIT #111). Without
                // this a client that already saw output_item.added never gets
                // the matching output_item.done and the item stays
                // in_progress forever (the Anthropic encoder closes its blocks
                // on the same path, AUDIT #212's sibling asymmetry).
                let mut closing = self.close_item();
                for idx in self.tools.keys().copied().collect::<Vec<i64>>() {
                    closing.extend_from_slice(&self.close_tool(idx));
                }
                let resp = obj(vec![
                    ("id", s(format!("resp_{}", self.req_id))),
                    ("status", s("failed")),
                    (
                        "error",
                        Value::Object(obj(vec![
                            // Same classification as the sync path's
                            // error_body, not a hardcoded api_error: a
                            // mid-stream 429/529/timeout says what it is
                            // (AUDIT #478).
                            ("code", s(dl::stream_error_type(e))),
                            ("message", s(e.message.clone())),
                        ])),
                    ),
                ]);
                closing.extend_from_slice(&self.evt(
                    "response.failed",
                    obj(vec![("response", Value::Object(resp))]),
                ));
                closing
            }
            // ServerToolResultDelta has no Responses representation.
            _ => Vec::new(),
        }
    }

    /// Port of `_terminal_response` — the terminal response object (dict form
    /// of the completed frame), extracted so the store path can persist
    /// exactly what the client saw on the wire without re-deriving it from
    /// accumulators (round 195: the old rebuild collapsed interleaved text
    /// into one message item, minted `msg_<req>` instead of the `msg_<req>_N`
    /// the stream used, and dropped the encrypted reasoning blob).
    pub fn terminal_response(&self) -> Map<String, Value> {
        let u = self.usage.clone().unwrap_or_default();
        // Usage convention re-base (the sync twin's rule): OpenAI totals the
        // prompt INCLUDING cached tokens; an Anthropic-shaped upstream reports
        // input_tokens EXCLUSIVE of cache reads.
        let prompt_incl = tr::inclusive_prompt(u.prompt, u.cached, u.cached_in_prompt);
        let mut resp = response_obj(
            &self.model,
            &self.req_id,
            self.stop.as_str(),
            self.output.clone(),
            Value::Object(usage_obj(prompt_incl, u.output, u.cached, u.reasoning)),
            None,
        );
        // The matched stop sequence (AUDIT #497): the terminal object is
        // where a Responses client reads it.
        if let Some(seq) = self.stop_seq.as_deref() {
            if !seq.is_empty() {
                resp.insert("stop_sequence".to_string(), s(seq));
            }
        }
        // Streaming logprobs (AUDIT #326): no per-token event exists on this
        // surface, so the collected tokens ride the terminal object — the same
        // key the sync path emits.
        if let Some(logprobs) = &self.logprobs {
            resp.insert("logprobs".to_string(), Value::Object(logprobs.clone()));
        }
        resp
    }

    /// Port of `rebuild_stored_payload` — rebuild the terminal response object
    /// from the IR deltas of one turn. Runs the deltas through a fresh
    /// encoder, so the stored copy is byte-identical to the live stream's
    /// terminal object — same item ids, same interleaving (tool-bracketed
    /// text stays split), same encrypted reasoning blob.
    pub fn rebuild_stored_payload(
        model: impl Into<String>,
        req_id: impl Into<String>,
        deltas: &[IRStreamDelta],
    ) -> Map<String, Value> {
        let mut enc = ResponsesStreamEncoder::new(model, req_id);
        for d in deltas {
            enc.feed(d);
        }
        // Close any item the delta sequence left open, mirroring completed().
        enc.close_item();
        for idx in enc.tools.keys().copied().collect::<Vec<i64>>() {
            enc.close_tool(idx);
        }
        enc.terminal_response()
    }

    /// Port of `_completed` — the terminal frame (`response.completed` or
    /// `response.incomplete`). A legal stream always closes the currently
    /// open output item before the terminal event, even when the last delta
    /// left one open. Parallel tool calls are siblings, not sequential: an
    /// adapter may end the stream with several function_call items still
    /// open; close_tool POPS its entry, so every remaining index needs an
    /// explicit close or the client never sees that call's output_item.done
    /// and it is missing from the terminal payload (AUDIT #111).
    ///
    /// Truncation is a DISTINCT terminal event (response.incomplete) with
    /// status "incomplete" + incomplete_details. The test must be the SAME
    /// table response_obj keys the payload's status off: `length` is not the
    /// only incomplete stop, and keying the event type on it alone emitted
    /// response.completed wrapping a payload that said "status":
    /// "incomplete" for a content-filtered turn (AUDIT #477).
    pub fn completed(&mut self) -> Vec<u8> {
        let mut closing = self.close_item();
        for idx in self.tools.keys().copied().collect::<Vec<i64>>() {
            closing.extend_from_slice(&self.close_tool(idx));
        }
        let incomplete = incomplete_reason(self.stop.as_str()).is_some();
        let etype = if incomplete {
            "response.incomplete"
        } else {
            "response.completed"
        };
        closing.extend_from_slice(&self.evt(
            etype,
            obj(vec![("response", Value::Object(self.terminal_response()))]),
        ));
        closing
    }
}
