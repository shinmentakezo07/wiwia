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

// ---------------------------------------------------------------------------
// Typed passthrough
// ---------------------------------------------------------------------------
// Predicates for wire fields a surface knows and forwards without modelling.
// Every one is total: any value yields a boolean, never an exception. Each
// states the OUTER type its wire defines and nothing more — a stricter inner
// shape is a guess about a provider's schema, and a wrong guess drops a
// legitimate value silently (AUDIT #629).

/// A wire string (`user`, `service_tier`, `truncation`, ...).
pub fn wire_str(value: &Value) -> bool {
    matches!(value, Value::String(_))
}

/// A wire integer by the house rule (`ir::coerce_int`): `5.0` is one and
/// `5.5` is not. A bool never is — `top_logprobs: true` is a client bug, not
/// `1`.
pub fn wire_int(value: &Value) -> bool {
    crate::types::coerce_int(value).is_some()
}

/// A finite wire number (the penalties).
pub fn wire_number(value: &Value) -> bool {
    match value {
        Value::Bool(_) => false,
        Value::Number(n) => n.as_f64().is_some_and(f64::is_finite),
        _ => false,
    }
}

/// A wire boolean: a real `bool`, or the integer `0`/`1`.
pub fn wire_bool_ok(value: &Value) -> bool {
    wire_bool_opt(value).is_some()
}

/// An object whose values are all strings (`metadata`). JSON object keys are
/// always strings, so only the values need checking.
pub fn wire_str_map(value: &Value) -> bool {
    match value {
        Value::Object(m) => m.values().all(Value::is_string),
        _ => false,
    }
}

/// An object whose values are all finite numbers (`logit_bias`).
pub fn wire_number_map(value: &Value) -> bool {
    match value {
        Value::Object(m) => m.values().all(wire_number),
        _ => false,
    }
}

/// An array of strings (`modalities`).
pub fn wire_str_list(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().all(Value::is_string),
        _ => false,
    }
}

/// An object whose inner shape this gateway does not model (`prediction`,
/// `cache_control`, ...).
pub fn wire_object(value: &Value) -> bool {
    matches!(value, Value::Object(_))
}

/// An array whose element shape this gateway does not model (`mcp_servers`).
pub fn wire_array(value: &Value) -> bool {
    matches!(value, Value::Array(_))
}

/// An id, or an object of parameters (Anthropic's `container`).
pub fn wire_str_or_object(value: &Value) -> bool {
    matches!(value, Value::String(_) | Value::Object(_))
}

/// An array, or the one string the wire also defines for the field:
/// Anthropic's `fallbacks` takes a list of request objects *or* the literal
/// `"default"`.
pub fn wire_array_or_str(value: &Value) -> bool {
    matches!(value, Value::Array(_) | Value::String(_))
}

/// A typed-passthrough predicate table: `(field name, predicate)`.
pub type TypedPredicate = fn(&Value) -> bool;
pub type TypedPassthroughTable = &'static [(&'static str, TypedPredicate)];

/// Port of `drop_malformed` — drop entries of `extras` whose value fails its
/// type predicate.
///
/// `typed` names fields a surface knows but does not model and carries
/// verbatim. Forwarded as sent, a typed-wrong value either 400s upstream
/// naming nothing the caller can find, or a lenient server ignores it
/// silently: the defect AUDIT #83 closed for the modelled sampling params.
/// It gets the same treatment — None-drop, never forwarded (AUDIT #629). A
/// well-typed value is carried exactly as before; a key with no predicate is
/// not touched.
pub fn drop_malformed(
    extras: Map<String, Value>,
    typed: TypedPassthroughTable,
) -> Map<String, Value> {
    let mut kept = Map::new();
    let mut dropped: Vec<String> = Vec::new();
    for (k, v) in extras {
        let check = typed
            .iter()
            .find(|(name, _)| *name == k.as_str())
            .map(|(_, check)| check);
        if let Some(check) = check {
            if !check(&v) {
                dropped.push(k);
                continue;
            }
        }
        kept.insert(k, v);
    }
    if !dropped.is_empty() {
        dropped.sort();
        tracing::debug!(keys = ?dropped, "passthrough_dropped");
    }
    kept
}

// ---------------------------------------------------------------------------
// Output-token cap
// ---------------------------------------------------------------------------

/// The largest output-token cap any wire can carry. The JSON type is only
/// "integer", but the lowest common denominator across providers is a 32-bit
/// one, and no model's context comes within three orders of magnitude.
pub const MAX_OUTPUT_TOKENS: i64 = (i32::MAX) as i64;

/// Port of `check_output_cap` — range-check an already-resolved output-token
/// cap.
///
/// `None` (unset) passes unchanged. An integer out of range returns an error
/// message — the surfaces turn it into a dialect-correct 400 — rather than
/// being None-dropped: dropping a cap silently uncaps the completion, and
/// forwarding one no backend can represent only moved the rejection upstream
/// (AUDIT #629). `0` is in range on purpose: an explicit zero cap must
/// survive provider encoding (UPDATE.md Round 198, AUDIT #584).
pub fn check_output_cap(cap: Option<i64>, field: &str) -> Result<Option<i64>, String> {
    let Some(cap) = cap else { return Ok(None) };
    if cap < 0 {
        return Err(format!("'{field}' must not be negative (got {cap})"));
    }
    if cap > MAX_OUTPUT_TOKENS {
        return Err(format!(
            "'{field}' must be no greater than {MAX_OUTPUT_TOKENS} (got {cap})"
        ));
    }
    Ok(Some(cap))
}

/// Port of `wire_output_cap` — the output-token cap: `ir::coerce_int`
/// (None-drop when malformed), then [`check_output_cap`].
pub fn wire_output_cap(value: &Value, field: &str) -> Result<Option<i64>, String> {
    check_output_cap(crate::types::coerce_int(value), field)
}

/// Port of `inclusive_prompt` — prompt count in the OpenAI convention: cache
/// reads INCLUDED in the total. `cached_in_prompt=false` (an Anthropic-shaped
/// upstream) means prompt excludes them, so the cached count is added. None —
/// emit verbatim rather than shift the total on a guess.
pub fn inclusive_prompt(prompt: i64, cached: i64, cached_in_prompt: Option<bool>) -> i64 {
    match cached_in_prompt {
        None => prompt,
        Some(true) => prompt,
        // Saturating, not `+`: Python's ints are arbitrary-precision so the
        // twin cannot overflow, but `i64` does — and a debug build PANICS
        // ("attempt to add with overflow") instead of returning. That
        // contradicts the totality contract AUDIT #682 established for this
        // helper ("junk degrades ... rather than raising mid-encode"), so the
        // arithmetic is made total here. Saturation is unreachable with real
        // token counts (they are bounded by a context window) and only
        // triggers on a synthetic `i64::MIN/MAX` pair, where clamping is a
        // strictly better outcome than aborting the request.
        Some(false) => prompt.saturating_add(cached),
    }
}

/// Port of `exclusive_prompt` — prompt count in the Anthropic convention:
/// cache reads EXCLUDED. `cached_in_prompt=true` (an OpenAI-shaped upstream)
/// means prompt includes them, so the cached count is subtracted. None —
/// verbatim, for the same reason as `inclusive_prompt`.
pub fn exclusive_prompt(prompt: i64, cached: i64, cached_in_prompt: Option<bool>) -> i64 {
    match cached_in_prompt {
        None => prompt,
        // Saturating for the same reason as `inclusive_prompt` above.
        Some(true) => prompt.saturating_sub(cached),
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
    fn typed_passthrough_predicates() {
        assert!(wire_str(&json!("x")));
        assert!(!wire_str(&json!(1)));
        assert!(wire_int(&json!(5)));
        assert!(wire_int(&json!(5.0)));
        assert!(!wire_int(&json!(5.5)));
        assert!(!wire_int(&json!(true)));
        assert!(wire_number(&json!(0.5)));
        assert!(wire_number(&json!(2)));
        assert!(!wire_number(&json!(true)));
        assert!(!wire_number(&json!("0.5")));
        assert!(wire_bool_ok(&json!(true)));
        assert!(wire_bool_ok(&json!(0)));
        assert!(wire_bool_ok(&json!(1)));
        assert!(!wire_bool_ok(&json!(2)));
        assert!(!wire_bool_ok(&json!("true")));
        assert!(wire_str_map(&json!({"a": "b"})));
        assert!(!wire_str_map(&json!({"a": 1})));
        assert!(!wire_str_map(&json!(["a"])));
        assert!(wire_number_map(&json!({"k": 1, "j": -2.5})));
        assert!(!wire_number_map(&json!({"k": "x"})));
        assert!(!wire_number_map(&json!({"k": true})));
        assert!(wire_str_list(&json!(["text", "audio"])));
        assert!(!wire_str_list(&json!(["text", 1])));
        assert!(wire_object(&json!({})));
        assert!(!wire_object(&json!([])));
        assert!(wire_array(&json!([])));
        assert!(!wire_array(&json!({})));
        assert!(wire_str_or_object(&json!("c1")));
        assert!(wire_str_or_object(&json!({})));
        assert!(!wire_str_or_object(&json!(1)));
        assert!(wire_array_or_str(&json!([])));
        assert!(wire_array_or_str(&json!("default")));
        assert!(!wire_array_or_str(&json!({})));
    }

    #[test]
    fn drop_malformed_filters_only_bad_typed_keys() {
        let src = serde_json::from_value::<Map<String, Value>>(json!({
            "user": 7,
            "store": false,
            "extra": 3,
            "metadata": {"a": "b"},
        }))
        .unwrap();
        let table: TypedPassthroughTable = &[
            ("user", wire_str),
            ("store", wire_bool_ok),
            ("metadata", wire_str_map),
        ];
        let out = drop_malformed(src, table);
        assert!(!out.contains_key("user"));
        assert_eq!(out.get("store"), Some(&json!(false)));
        assert_eq!(out.get("extra"), Some(&json!(3)));
        assert_eq!(out.get("metadata"), Some(&json!({"a": "b"})));
    }

    #[test]
    fn output_cap_range() {
        assert_eq!(check_output_cap(None, "max_tokens"), Ok(None));
        assert_eq!(check_output_cap(Some(0), "max_tokens"), Ok(Some(0)));
        assert_eq!(
            check_output_cap(Some(MAX_OUTPUT_TOKENS), "max_tokens"),
            Ok(Some(MAX_OUTPUT_TOKENS))
        );
        let err = check_output_cap(Some(-1), "max_tokens").unwrap_err();
        assert!(err.contains("must not be negative"), "{err}");
        let err = check_output_cap(Some(MAX_OUTPUT_TOKENS + 1), "max_tokens").unwrap_err();
        assert!(err.contains("must be no greater than"), "{err}");
        assert_eq!(
            wire_output_cap(&json!(128), "max_output_tokens"),
            Ok(Some(128))
        );
        // Malformed cap is None-dropped, not an error.
        assert_eq!(
            wire_output_cap(&json!("junk"), "max_output_tokens"),
            Ok(None)
        );
        // Out of range is an error.
        assert!(wire_output_cap(&json!(1e18), "max_output_tokens").is_err());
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
    #[test]
    fn wire_output_cap_round233_junk_sweep() {
        // Round 233 / AUDIT #681 parity: every JSON-representable malformed
        // shape None-drops rather than raising or silently uncapping.
        for junk in [
            json!(null),
            json!([1]),
            json!({"a": 1}),
            json!(true),
            json!(false),
            json!(1.5),
            json!("50"),
            json!("junk"),
        ] {
            assert_eq!(
                wire_output_cap(&junk, "max_output_tokens"),
                Ok(None),
                "{junk:?}"
            );
        }
        // An integral float widens exactly like Python's `wire_int` rule.
        assert_eq!(
            wire_output_cap(&json!(16.0), "max_output_tokens"),
            Ok(Some(16))
        );
        assert_eq!(
            wire_output_cap(&json!(0.0), "max_output_tokens"),
            Ok(Some(0))
        );
    }
}
