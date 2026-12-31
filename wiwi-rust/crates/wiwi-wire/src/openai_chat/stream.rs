//! The streaming encoder for the Chat Completions dialect.

use std::collections::{BTreeSet, HashSet, VecDeque};

use serde_json::{json, Map, Value};

use wiwi_ir::translation as tr;
use wiwi_streaming::deltas as dl;
use wiwi_streaming::{explain_encoder, sse_frame};

use super::helpers::now_unix;

/// Cap on prose buffered while a tool call is open (AUDIT #594). Same bound
/// and same overflow policy as the sibling encoders: a model that narrates
/// around a call must not grow this without limit, and the newest content is
/// the one worth keeping.
pub const MAX_DEFERRED_CHARS: usize = 256 * 1024;

// ---------------------------------------------------------------------------
// ChatStreamEncoder
// ---------------------------------------------------------------------------

/// IR deltas → `chat.completion.chunk` frames (docs/CORE.md §7.2 fsm_chat).
pub struct ChatStreamEncoder {
    pub model: String,
    pub req_id: String,
    created: i64,
    /// OpenAI semantics: usage rides only in a final chunk with an EMPTY
    /// choices array, and only when the client asked for it.
    include_usage: bool,
    /// The matched stop sequence from Finish (AUDIT #497).
    stop_seq: Option<String>,
    usage: Option<dl::UsageFinal>,
    stop: String,
    /// Any real (non-builtin) tool_calls frame emitted?
    saw_tool_calls: bool,
    /// Tool indices that emitted a real Open (so an ArgsDelta can be routed).
    pub tool_indices: HashSet<i64>,
    /// Indices whose Open was a suppressed builtin — their args/close are
    /// dropped by intent, not by accident.
    pub suppressed_indices: HashSet<i64>,
    /// Real client-visible calls that are OPEN. Parallel siblings open
    /// together and may close out of order, so a single "current tool" field
    /// is not enough (AUDIT #594).
    pub open_calls: BTreeSet<i64>,
    /// Prose held while a sibling call is still open.
    pub deferred: VecDeque<(String, String)>,
    pub deferred_chars: usize,
    /// `choices[0]` skeleton fields (index/delta/finish_reason).
    choice: Map<String, Value>,
}

impl ChatStreamEncoder {
    pub fn new(model: &str, req_id: &str, include_usage: bool) -> Self {
        let mut choice = Map::new();
        choice.insert("index".to_string(), json!(0));
        choice.insert("delta".to_string(), Value::Null);
        choice.insert("finish_reason".to_string(), Value::Null);
        ChatStreamEncoder {
            model: model.to_string(),
            req_id: req_id.to_string(),
            created: now_unix(),
            include_usage,
            stop_seq: None,
            usage: None,
            stop: "stop".to_string(),
            saw_tool_calls: false,
            tool_indices: HashSet::new(),
            suppressed_indices: HashSet::new(),
            open_calls: BTreeSet::new(),
            deferred: VecDeque::new(),
            deferred_chars: 0,
            choice,
        }
    }

    /// Render a chunk body with the given `choices` value.
    fn render(&self, choices: Value) -> Vec<u8> {
        let mut chunk = Map::new();
        chunk.insert("id".to_string(), json!(format!("chatcmpl-{}", self.req_id)));
        chunk.insert("object".to_string(), json!("chat.completion.chunk"));
        chunk.insert("created".to_string(), json!(self.created));
        chunk.insert("model".to_string(), json!(self.model));
        chunk.insert("choices".to_string(), choices);
        sse_frame(
            "",
            &serde_json::to_vec(&Value::Object(chunk)).unwrap_or_default(),
            None,
        )
    }

    fn render_choice(&self) -> Vec<u8> {
        self.render(Value::Array(vec![Value::Object(self.choice.clone())]))
    }

    /// Port of `_shell` — set delta/finish_reason, drop a stale logprobs key,
    /// and frame the chunk.
    fn shell(&mut self, delta: Value, finish: Option<&str>) -> Vec<u8> {
        self.choice.insert("delta".to_string(), delta);
        self.choice.insert(
            "finish_reason".to_string(),
            finish.map(|f| json!(f)).unwrap_or(Value::Null),
        );
        // The choice is reused across frames, so a logprobs key set by the
        // LogprobsDelta arm would ride along on every later frame.
        self.choice.remove("logprobs");
        self.render_choice()
    }

    /// Port of `_defer` — buffer prose that arrived while a tool call was
    /// open, evicting from the front so the newest content survives.
    fn defer(&mut self, kind: &str, text: &str) {
        self.deferred
            .push_back((kind.to_string(), text.to_string()));
        let mut total = self.deferred_chars + text.chars().count();
        while total > MAX_DEFERRED_CHARS && !self.deferred.is_empty() {
            let (k, t) = self.deferred.pop_front().expect("checked non-empty");
            total -= t.chars().count();
            if total < MAX_DEFERRED_CHARS {
                let keep = MAX_DEFERRED_CHARS - total;
                if keep > 0 && !t.is_empty() {
                    let trimmed: String = t
                        .chars()
                        .skip(t.chars().count().saturating_sub(keep))
                        .collect();
                    self.deferred.push_front((k, trimmed));
                    total += keep;
                }
                break;
            }
        }
        self.deferred_chars = total;
    }

    /// Port of `_flush_deferred` — emit the buffered prose, oldest first.
    fn flush_deferred(&mut self) -> Vec<u8> {
        if self.deferred.is_empty() {
            return Vec::new();
        }
        let entries: Vec<(String, String)> = self.deferred.drain(..).collect();
        let mut out = Vec::new();
        for (kind, text) in entries {
            let key = if kind == "thinking" {
                "reasoning_content"
            } else {
                "content"
            };
            out.extend(self.shell(json!({ key: text }), None));
        }
        self.deferred_chars = 0;
        out
    }

    /// Feed one IR delta; returns the SSE bytes it produced (if any).
    pub fn feed(&mut self, d: &dl::IRStreamDelta) -> Option<Vec<u8>> {
        match d {
            dl::IRStreamDelta::StreamStart(_) => {
                Some(self.shell(json!({"role": "assistant", "content": ""}), None))
            }
            dl::IRStreamDelta::LogprobsDelta(l) => {
                // Per-token logprobs ride the CHOICE, not the delta (AUDIT
                // #326); the delta is an empty object so the frame stays a
                // well-formed chunk.
                let lp = l.logprobs.as_ref()?;
                if lp.is_empty() {
                    return None;
                }
                self.choice.insert("delta".to_string(), json!({}));
                self.choice.insert("finish_reason".to_string(), Value::Null);
                self.choice
                    .insert("logprobs".to_string(), Value::Object(lp.clone()));
                Some(self.render_choice())
            }
            dl::IRStreamDelta::TextDelta(t) => {
                if !self.open_calls.is_empty() {
                    self.defer("text", &t.text);
                    return None;
                }
                Some(self.shell(json!({"content": t.text}), None))
            }
            dl::IRStreamDelta::ThinkingDelta(t) => {
                if t.text.is_empty() {
                    return None; // signature-only delta: no content to emit
                }
                if !self.open_calls.is_empty() {
                    self.defer("thinking", &t.text);
                    return None;
                }
                Some(self.shell(json!({"reasoning_content": t.text}), None))
            }
            dl::IRStreamDelta::ToolCallOpen(t) => {
                // A1: provider-hosted builtin calls are suppressed — a
                // function tool_calls frame would invite the client to execute
                // a phantom function. Record the index EXPLICITLY rather than
                // relying on its absence from `tool_indices` (AUDIT #156).
                if t.builtin.is_some() {
                    self.suppressed_indices.insert(t.index);
                    return None;
                }
                self.tool_indices.insert(t.index);
                self.open_calls.insert(t.index);
                self.saw_tool_calls = true;
                Some(self.shell(
                    json!({"tool_calls": [{
                        "index": t.index, "id": t.id, "type": "function",
                        "function": {"name": t.name, "arguments": ""}}]}),
                    None,
                ))
            }
            dl::IRStreamDelta::ToolCallArgsDelta(t) => {
                if self.suppressed_indices.contains(&t.index) {
                    return None; // a hosted call's args never reach the client
                }
                if !self.tool_indices.contains(&t.index) {
                    // ArgsDelta with no preceding Open: contract-illegal; drop
                    // rather than emit a phantom args-only frame.
                    return None;
                }
                Some(self.shell(
                    json!({"tool_calls": [{
                        "index": t.index,
                        "function": {"arguments": t.args_fragment}}]}),
                    None,
                ))
            }
            dl::IRStreamDelta::ToolCallClose(t) => {
                self.suppressed_indices.remove(&t.index);
                if self.open_calls.remove(&t.index) {
                    // Deferred prose is safe only once NO sibling is still
                    // open: emitting it between two calls leaves one call
                    // half-delivered.
                    if self.open_calls.is_empty() {
                        return Some(self.flush_deferred());
                    }
                }
                None
            }
            dl::IRStreamDelta::UsageFinal(u) => {
                self.usage = Some(u.clone());
                None // emitted with the Finish frame
            }
            dl::IRStreamDelta::Finish(f) => {
                self.stop = f.stop_reason_or_default().as_str().to_string();
                // The matched stop sequence rides the IR Finish (AUDIT #497).
                self.stop_seq = f.stop_sequence.clone();
                // A tool_call finish is legal only when a function tool_calls
                // frame reached the client (AUDIT #271).
                if !tr::tool_call_finish_is_valid(&self.stop, usize::from(self.saw_tool_calls), 0) {
                    self.stop = "stop".to_string();
                    // Null the sequence now, or final_frame's re-check sees an
                    // already-"stop" reason and forwards the stale sequence.
                    self.stop_seq = None;
                }
                None // final_frame() emits finish_reason + usage together
            }
            dl::IRStreamDelta::StreamEnd => None, // [DONE] is the caller's job
            // No Chat representation for a provider-hosted result block: the
            // Python's `feed` falls through to `None` for it.
            dl::IRStreamDelta::ServerToolResultDelta(_) => None,
            dl::IRStreamDelta::StreamError(e) => {
                // Error frame only: connection close terminates the stream.
                // The type is NOT a constant — it keeps the classification the
                // caller retries on (AUDIT #478).
                let etype = dl::stream_error_type(e);
                let err = json!({
                    "error": {"message": e.message, "type": etype, "code": etype}
                });
                Some(sse_frame(
                    "",
                    &serde_json::to_vec(&err).unwrap_or_default(),
                    None,
                ))
            }
        }
    }

    /// Stable one-line state summary (streaming.machine.explain_encoder).
    pub fn explain(&self) -> String {
        let opens: Vec<i64> = self.open_calls.iter().copied().collect();
        explain_encoder(
            None,
            &opens,
            self.deferred.len(),
            self.deferred_chars,
            self.tool_indices.len(),
            self.usage.is_some(),
        )
    }

    /// Emit the terminal chunk(s): any buffered prose, the finish_reason
    /// chunk (with stop_sequence), then the usage chunk when requested.
    pub fn final_frame(&mut self, usage: Option<&dl::UsageFinal>, stop: Option<&str>) -> Vec<u8> {
        let mut out = self.flush_deferred();
        let mut stop = stop
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.stop.clone());
        // Authoritative tool-turn guard: `stop` may be supplied by the caller
        // (a failover/resume path), so the check cannot live only in feed
        // (AUDIT #271).
        if !tr::tool_call_finish_is_valid(&stop, usize::from(self.saw_tool_calls), 0) {
            stop = "stop".to_string();
            self.stop_seq = None;
        }
        let fr = tr::ir_to_openai_finish(&stop);
        let stop_seq = if fr == "stop" {
            self.stop_seq.clone()
        } else {
            None
        };
        out.extend(self.shell(json!({}), Some(fr)));
        if let Some(seq) = stop_seq.filter(|s| !s.is_empty()) {
            self.choice.insert("stop_sequence".to_string(), json!(seq));
            out.extend(self.render_choice());
        }
        if self.include_usage {
            let u = usage
                .cloned()
                .or_else(|| self.usage.clone())
                .unwrap_or_default();
            // Usage convention re-base (the sync twin's rule).
            let prompt_incl = tr::inclusive_prompt(u.prompt, u.cached, u.cached_in_prompt);
            let payload = json!({
                "prompt_tokens": prompt_incl,
                "completion_tokens": u.output,
                "total_tokens": prompt_incl + u.output,
                "prompt_tokens_details": {"cached_tokens": u.cached},
                "completion_tokens_details": {"reasoning_tokens": u.reasoning},
            });
            // OpenAI semantics: usage arrives in a final chunk carrying an
            // EMPTY choices array.
            out.extend(self.render_with_usage(payload));
        }
        out
    }

    /// The usage-only chunk: same skeleton, `choices: []`, plus `usage`.
    fn render_with_usage(&self, usage: Value) -> Vec<u8> {
        let mut chunk = Map::new();
        chunk.insert("id".to_string(), json!(format!("chatcmpl-{}", self.req_id)));
        chunk.insert("object".to_string(), json!("chat.completion.chunk"));
        chunk.insert("created".to_string(), json!(self.created));
        chunk.insert("model".to_string(), json!(self.model));
        chunk.insert("choices".to_string(), Value::Array(Vec::new()));
        chunk.insert("usage".to_string(), usage);
        sse_frame(
            "",
            &serde_json::to_vec(&Value::Object(chunk)).unwrap_or_default(),
            None,
        )
    }
}
