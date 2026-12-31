//! Finish-reason mapping and tool-turn validity.

use parking_lot::Mutex;
use std::collections::HashSet;
use std::sync::LazyLock;

use serde_json::Value;

use crate::types::StopReason;

/// The single OpenAI `finish_reason` → IR map. Covers the documented OpenAI
/// values plus the non-standard spellings seen from OpenAI-compatible servers
/// (vLLM, llama.cpp, some Gemini/Anthropic shims) which otherwise silently
/// landed on "stop" and cut a tool turn short.
fn openai_finish_to_ir(raw: &str) -> Option<StopReason> {
    match raw {
        "stop" => Some(StopReason::Stop),
        "length" => Some(StopReason::Length),
        "tool_calls" | "function_call" | "tool_use" => Some(StopReason::ToolCall),
        "content_filter" => Some(StopReason::ContentFilter),
        "max_tokens" => Some(StopReason::Length),
        "end_turn" | "error" => Some(StopReason::Stop),
        "stop_sequence" => Some(StopReason::StopSequence),
        _ => None,
    }
}

/// Distinct unmapped values already logged, so a hot stream loop cannot flood
/// the log. Bounded (a slow leak guard, not a correctness one).
static UNMAPPED_LOGGED: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
const UNMAPPED_LOGGED_CAP: usize = 1000;

/// Port of `normalize_finish_reason` — map an upstream OpenAI
/// `finish_reason` onto an IR `StopReason`. Total by construction: non-string
/// input and unknown spellings both yield `Stop` and log
/// `finish_reason_unmapped` once per distinct value per process. Never
/// raises — this runs inside stream decoders.
pub fn normalize_finish_reason(raw: &Value) -> StopReason {
    let s = match raw {
        Value::String(s) => s.as_str(),
        _ => {
            log_unmapped(&raw.to_string());
            return StopReason::Stop;
        }
    };
    match openai_finish_to_ir(s) {
        Some(mapped) => mapped,
        None => {
            log_unmapped(s);
            StopReason::Stop
        }
    }
}

/// `normalize_finish_reason` for an already-typed optional string.
pub fn normalize_finish_reason_str(raw: Option<&str>) -> StopReason {
    match raw {
        None => StopReason::Stop,
        Some(s) => openai_finish_to_ir(s).unwrap_or_else(|| {
            log_unmapped(s);
            StopReason::Stop
        }),
    }
}

/// Port of `ir_to_openai_finish` — map an IR `StopReason` onto the OpenAI
/// `finish_reason` vocabulary. Total: an Anthropic-only or otherwise unknown
/// reason falls back to "stop".
pub fn ir_to_openai_finish(stop_reason: &str) -> &'static str {
    ir_to_openai_finish_typed(StopReason::parse(stop_reason))
}

/// Port of `ir_to_openai_finish` over the typed enum. Deliberately narrower
/// than the IR vocabulary: Anthropic-only reasons (pause_turn, compaction)
/// have no OpenAI spelling and fall back to "stop"; `context_window_exceeded`
/// is OpenAI's own `length` (AUDIT #358's Chat/Completions twin).
pub fn ir_to_openai_finish_typed(stop_reason: StopReason) -> &'static str {
    match stop_reason {
        StopReason::Stop => "stop",
        StopReason::Length | StopReason::ContextWindowExceeded => "length",
        StopReason::ToolCall => "tool_calls",
        StopReason::ContentFilter => "content_filter",
        StopReason::PauseTurn | StopReason::StopSequence | StopReason::Compaction => "stop",
    }
}

// ---------------------------------------------------------------------------
// Tool-turn validity
// ---------------------------------------------------------------------------
// Every surface encodes an IR `tool_call` stop reason into its own spelling,
// and every one of them is invalid if the turn carries no tool call the
// CLIENT can act on. Clients branch on that reason to decide whether to
// dispatch tools, so emitting it with an empty tool set either stalls the
// agent or ends a tool turn early. One predicate, consulted by all three
// encoders, is the fix for the class (AUDIT #271/#272).

/// Port of `tool_call_finish_is_valid` — is `stop_reason` a legal stop for a
/// turn that emitted these calls? A `tool_call` reason is valid only when at
/// least one tool call reached the client (client-dispatched or
/// provider-hosted). Every non-`tool_call` reason is vacuously valid.
pub fn tool_call_finish_is_valid(
    stop_reason: &str,
    emitted_calls: usize,
    emitted_server_calls: usize,
) -> bool {
    if stop_reason != "tool_call" {
        return true;
    }
    (emitted_calls + emitted_server_calls) > 0
}

/// Port of `_log_unmapped` — log an unmapped finish reason once per distinct
/// value, up to the cap.
fn log_unmapped(raw: &str) {
    let mut set = UNMAPPED_LOGGED.lock();
    if set.contains(raw) {
        return;
    }
    if set.len() < UNMAPPED_LOGGED_CAP {
        set.insert(raw.to_string());
    }
    tracing::debug!(raw = raw, "finish_reason_unmapped");
}
