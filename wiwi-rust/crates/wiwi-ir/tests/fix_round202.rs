//! Round 202 — IR reasoning accessors and extras-helper totality
//! (AUDIT #591-#593).
//!
//! Skipped Python cases: typed-wrong reasoning_effort/effort values (list,
//! dict, int, float, bool, tuple, set), fractional thinking_budget and
//! non-container known in carry_extras cannot be constructed in Rust typed
//! GenParams / carry_extras(&Map<String, Value>, &[&str]) APIs; all provider
//! adapters likewise cannot receive a non-string effort. The documented
//! precedence and coercion rules are pinned below.

use serde_json::{json, Map, Value};
use wiwi_ir::{coerce_int, translation as tr, GenParams};

#[test]
fn well_typed_effort_still_wins() {
    let g = GenParams {
        reasoning_effort: Some("high".into()),
        ..GenParams::default()
    };
    assert_eq!(g.effective_reasoning_effort().as_deref(), Some("high"));
    let g = GenParams {
        effort: Some("low".into()),
        ..GenParams::default()
    };
    assert_eq!(g.effective_reasoning_effort().as_deref(), Some("low"));
    let g = GenParams {
        thinking_type: Some("disabled".into()),
        effort: Some("high".into()),
        ..GenParams::default()
    };
    assert_eq!(g.effective_reasoning_effort().as_deref(), Some("none"));
    let g = GenParams {
        thinking_budget: Some(4096),
        ..GenParams::default()
    };
    assert_eq!(g.effective_reasoning_effort().as_deref(), Some("medium"));
    assert_eq!(g.effective_thinking_budget(), Some(4096));
}

#[test]
fn empty_effort_string_is_still_absent() {
    let g = GenParams {
        reasoning_effort: Some(String::new()),
        effort: Some("high".into()),
        ..GenParams::default()
    };
    assert_eq!(g.effective_reasoning_effort().as_deref(), Some("high"));
}

#[test]
fn fractional_budget_is_not_forwarded_but_integral_float_passes() {
    assert_eq!(coerce_int(&json!(2048.5)), None);
    assert_eq!(coerce_int(&json!(1024.9)), None);
    assert_eq!(coerce_int(&json!(0.5)), None);
    assert_eq!(coerce_int(&json!(8000.0)), Some(8000));
    let g = GenParams {
        thinking_budget: Some(8000),
        ..GenParams::default()
    };
    assert_eq!(g.effective_thinking_budget(), Some(8000));
}

#[test]
fn carry_extras_denylist_still_applies() {
    let src: Map<String, Value> =
        serde_json::from_value(json!({"model": "m", "top_k": 3})).unwrap();
    let expected: Map<String, Value> = serde_json::from_value(json!({"top_k": 3})).unwrap();
    assert_eq!(tr::carry_extras(&src, &["model"]), expected);
}
