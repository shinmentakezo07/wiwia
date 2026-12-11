//! Port of `wiwi/ir/translation.py` — shared canonical translation helpers.
//!
//! These live in `wiwi-ir` — not in `wiwi-wire` — because both the inbound
//! codecs and the outbound adapters need the same mappings, and the layering
//! rule forbids `wiwi-providers` from importing anything in `wiwi-wire`.
//! `wiwi-ir` is the one crate both layers may import from, so the shared
//! vocabulary lives here and the two sides cannot drift apart.

use parking_lot::Mutex;
use std::collections::HashSet;

use serde_json::{Map, Value};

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

/// IR → OpenAI `finish_reason`. Deliberately narrower than the IR vocabulary:
/// Anthropic-only reasons (pause_turn, compaction) have no OpenAI spelling
/// and are handled by the fallback. `context_window_exceeded` is OpenAI's own
/// `length` (AUDIT #358's Chat/Completions twin).
fn ir_to_openai_map(stop_reason: &str) -> Option<&'static str> {
    match stop_reason {
        "stop" => Some("stop"),
        "length" => Some("length"),
        "tool_call" => Some("tool_calls"),
        "content_filter" => Some("content_filter"),
        "context_window_exceeded" => Some("length"),
        _ => None,
    }
}

/// Terminal reason an OpenAI client is guaranteed to understand.
const OPENAI_FALLBACK_FINISH: &str = "stop";

/// Distinct unmapped values already logged, so a hot stream loop cannot flood
/// the log. Bounded (a slow leak guard, not a correctness one).
static UNMAPPED_LOGGED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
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
    ir_to_openai_map(stop_reason).unwrap_or(OPENAI_FALLBACK_FINISH)
}

/// Port of `ir_to_openai_finish` over the typed enum.
pub fn ir_to_openai_finish_typed(stop_reason: StopReason) -> &'static str {
    ir_to_openai_finish(stop_reason.as_str())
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

/// Port of `carry_extras` — return the sub-dict of `source` whose keys are
/// NOT in `known`. The denylist shape `wire/openai_chat.py` uses: every key
/// the codec did not model is carried through to the provider untouched.
pub fn carry_extras(source: &Map<String, Value>, known: &[&str]) -> Map<String, Value> {
    let mut extras = Map::new();
    for (k, v) in source {
        if !known.contains(&k.as_str()) {
            extras.insert(k.clone(), v.clone());
        }
    }
    if !extras.is_empty() {
        tracing::debug!(
            carried = ?extras.keys().collect::<Vec<_>>(),
            known_count = known.len(),
            "extras_carried"
        );
    }
    extras
}

/// Port of `merge_extras` — merge extras layers left-to-right; later layers
/// win. Skips non-dict layers so a None (the common case: an optional
/// upstream field that was absent) cannot poison the outgoing body.
pub fn merge_extras(layers: &[Option<&Map<String, Value>>]) -> Map<String, Value> {
    let mut merged = Map::new();
    for layer in layers.iter().flatten() {
        for (k, v) in *layer {
            merged.insert(k.clone(), v.clone());
        }
    }
    merged
}

/// Port of `coerce_float` — coerce a JSON number to `f64`, or None when it is
/// not one. The sampling-param sibling of `ir::coerce_int` (AUDIT #83): wire
/// decoders must not forward a malformed `temperature`/`top_p` upstream. A
/// genuine bool is rejected; NaN/inf are rejected.
pub fn coerce_float(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(_) => None,
        Value::Number(n) => {
            let f = n
                .as_f64()
                .or_else(|| n.as_i64().map(|i| i as f64))
                .or_else(|| n.as_u64().map(|u| u as f64))?;
            if f.is_finite() {
                Some(f)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Port of `wire_bool` — True only for the two spellings the wire protocols
/// define: a real boolean, or the integer `1`. A string or container is a
/// client bug, not a request to stream (round 213).
pub fn wire_bool(value: &Value) -> bool {
    match value {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64() == Some(1),
        _ => false,
    }
}

/// Port of `wire_bool_opt` — `wire_bool` for optional wire fields: None when
/// absent or malformed, else the strict boolean. None means "not set" — the
/// adapters omit the key — while false is a real, forwarded `false`.
pub fn wire_bool_opt(value: &Value) -> Option<bool> {
    match value {
        Value::Null => None,
        Value::Bool(_) | Value::Number(_) if is_strict_bool(value) => Some(wire_bool(value)),
        _ => None,
    }
}

fn is_strict_bool(value: &Value) -> bool {
    match value {
        Value::Bool(_) => true,
        Value::Number(n) => matches!(n.as_i64(), Some(0) | Some(1)),
        _ => false,
    }
}

/// Port of `inclusive_prompt` — prompt count in the OpenAI convention: cache
/// reads INCLUDED in the total. `cached_in_prompt=false` (an Anthropic-shaped
/// upstream) means prompt excludes them, so the cached count is added. None —
/// emit verbatim rather than shift the total on a guess.
pub fn inclusive_prompt(prompt: i64, cached: i64, cached_in_prompt: Option<bool>) -> i64 {
    match cached_in_prompt {
        None => prompt,
        Some(true) => prompt,
        Some(false) => prompt + cached,
    }
}

/// Port of `exclusive_prompt` — prompt count in the Anthropic convention:
/// cache reads EXCLUDED. `cached_in_prompt=true` (an OpenAI-shaped upstream)
/// means prompt includes them, so the cached count is subtracted. None —
/// verbatim, for the same reason as `inclusive_prompt`.
pub fn exclusive_prompt(prompt: i64, cached: i64, cached_in_prompt: Option<bool>) -> i64 {
    match cached_in_prompt {
        None => prompt,
        Some(true) => prompt - cached,
        Some(false) => prompt,
    }
}

/// Port of `_log_unmapped` — log an unmapped finish reason once per distinct
/// value, up to the cap.
fn log_unmapped(raw: &str) {
    let mut guard = UNMAPPED_LOGGED.lock();
    let set = guard.get_or_insert_with(HashSet::new);
    if set.contains(raw) {
        return;
    }
    if set.len() < UNMAPPED_LOGGED_CAP {
        set.insert(raw.to_string());
    }
    tracing::debug!(raw = raw, "finish_reason_unmapped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize_finish_totality() {
        assert_eq!(normalize_finish_reason(&json!("stop")), StopReason::Stop);
        assert_eq!(
            normalize_finish_reason(&json!("tool_calls")),
            StopReason::ToolCall
        );
        assert_eq!(
            normalize_finish_reason(&json!("tool_use")),
            StopReason::ToolCall
        );
        assert_eq!(
            normalize_finish_reason(&json!("max_tokens")),
            StopReason::Length
        );
        assert_eq!(
            normalize_finish_reason(&json!("end_turn")),
            StopReason::Stop
        );
        assert_eq!(
            normalize_finish_reason(&json!("stop_sequence")),
            StopReason::StopSequence
        );
        // Non-string and unknown both degrade to Stop without raising.
        assert_eq!(normalize_finish_reason(&json!(42)), StopReason::Stop);
        assert_eq!(normalize_finish_reason(&json!(null)), StopReason::Stop);
        assert_eq!(
            normalize_finish_reason(&json!("weird_new_reason")),
            StopReason::Stop
        );
    }

    #[test]
    fn ir_to_openai_fallbacks() {
        assert_eq!(ir_to_openai_finish("tool_call"), "tool_calls");
        assert_eq!(ir_to_openai_finish("context_window_exceeded"), "length");
        // Anthropic-only reasons degrade to the OpenAI fallback.
        assert_eq!(ir_to_openai_finish("pause_turn"), "stop");
        assert_eq!(ir_to_openai_finish("compaction"), "stop");
        assert_eq!(ir_to_openai_finish("junk"), "stop");
    }

    #[test]
    fn tool_call_validity() {
        assert!(tool_call_finish_is_valid("stop", 0, 0));
        assert!(!tool_call_finish_is_valid("tool_call", 0, 0));
        assert!(tool_call_finish_is_valid("tool_call", 1, 0));
        assert!(tool_call_finish_is_valid("tool_call", 0, 1));
    }

    #[test]
    fn extras_ops() {
        let src = serde_json::from_value::<Map<String, Value>>(
            json!({"model": "gpt-4o", "temperature": 0.7, "user": "u1"}),
        )
        .unwrap();
        let extras = carry_extras(&src, &["model"]);
        assert!(extras.contains_key("temperature"));
        assert!(!extras.contains_key("model"));

        let a = serde_json::from_value::<Map<String, Value>>(json!({"x": 1})).unwrap();
        let b = serde_json::from_value::<Map<String, Value>>(json!({"x": 2, "y": 3})).unwrap();
        let merged = merge_extras(&[Some(&a), None, Some(&b)]);
        assert_eq!(merged.get("x"), Some(&json!(2)));
        assert_eq!(merged.get("y"), Some(&json!(3)));
    }

    #[test]
    fn coercions() {
        assert_eq!(coerce_float(&json!(0.5)), Some(0.5));
        assert_eq!(coerce_float(&json!(1)), Some(1.0));
        assert_eq!(coerce_float(&json!(true)), None);
        assert_eq!(coerce_float(&json!("0.5")), None);
        assert_eq!(coerce_float(&json!([1])), None);

        assert!(wire_bool(&json!(true)));
        assert!(wire_bool(&json!(1)));
        assert!(!wire_bool(&json!("false")));
        assert!(!wire_bool(&json!(0)));
        assert!(!wire_bool(&json!([1])));

        assert_eq!(wire_bool_opt(&json!(null)), None);
        assert_eq!(wire_bool_opt(&json!("yes")), None);
        assert_eq!(wire_bool_opt(&json!(true)), Some(true));
        assert_eq!(wire_bool_opt(&json!(1)), Some(true));
        assert_eq!(wire_bool_opt(&json!(0)), Some(false));
    }

    #[test]
    fn prompt_conventions() {
        // OpenAI convention: inclusive.
        assert_eq!(inclusive_prompt(100, 20, Some(true)), 100);
        assert_eq!(inclusive_prompt(100, 20, Some(false)), 120);
        assert_eq!(inclusive_prompt(100, 20, None), 100);
        // Anthropic convention: exclusive.
        assert_eq!(exclusive_prompt(80, 20, Some(true)), 60);
        assert_eq!(exclusive_prompt(80, 20, Some(false)), 80);
        assert_eq!(exclusive_prompt(80, 20, None), 80);
    }
}
