//! Scalar coercions and the typed-passthrough predicates.

use serde_json::{Map, Value};

use crate::types::coerce_int;

/// Port of `coerce_float` — coerce a JSON number to `f64`, or None when it is
/// not one. The sampling-param sibling of `ir::coerce_int` (AUDIT #83): wire
/// decoders must not forward a malformed `temperature`/`top_p` upstream. A
/// genuine bool is rejected; NaN/inf are rejected.
pub fn coerce_float(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(_) => None,
        // serde_json widens integers in `as_f64`, so the float check covers
        // every numeric representation (an oversized int still stays finite).
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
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
        Value::Bool(b) => Some(*b),
        Value::Number(n) => match n.as_i64() {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        },
        _ => None,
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
    coerce_int(value).is_some()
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
    mut extras: Map<String, Value>,
    typed: TypedPassthroughTable,
) -> Map<String, Value> {
    if typed.is_empty() || extras.is_empty() {
        return extras;
    }
    let mut dropped: Vec<String> = Vec::new();
    extras.retain(|k, v| {
        let check = typed
            .iter()
            .find_map(|&(name, check)| (name == k.as_str()).then_some(check));
        match check {
            Some(check) if !check(v) => {
                dropped.push(k.clone());
                false
            }
            _ => true,
        }
    });
    if !dropped.is_empty() {
        dropped.sort();
        tracing::debug!(keys = ?dropped, "passthrough_dropped");
    }
    extras
}
