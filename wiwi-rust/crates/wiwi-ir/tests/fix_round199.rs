//! Round 199 — non-finite numeric parameters are rejected at the IR boundary.
//!
//! Skipped Python cases: coerce_float(NaN/Inf) and
//! thinking_budget_to_effort(NaN/Inf) are Python-interpreter-specific —
//! serde_json::Number::from_f64 returns None for non-finite values (so no
//! JSON Value can carry NaN/Inf), and thinking_budget_to_effort takes i64.
//! The equivalent totality invariant (bad numeric shapes never enable
//! reasoning, non-positive budget maps to none) is pinned below.

use serde_json::{json, Value};
use wiwi_ir::{coerce_int, translation as tr, types as ir, GenParams};

#[test]
fn non_finite_and_malformed_sampling_values_are_dropped() {
    for value in [
        json!(null),
        json!(true),
        json!("nan"),
        json!("inf"),
        json!([1]),
        json!({"a": 1}),
    ] {
        assert_eq!(tr::coerce_float(&value), None, "{value}");
    }
    assert_eq!(coerce_int(&json!(null)), None);
}

#[test]
fn non_positive_thinking_budget_does_not_enable_reasoning() {
    assert_eq!(ir::thinking_budget_to_effort(0), "none");
    assert_eq!(ir::thinking_budget_to_effort(-10), "none");
}

#[test]
fn zero_budget_genparams_effective_reasoning_effort_is_none() {
    let g = GenParams {
        thinking_budget: Some(0),
        ..GenParams::default()
    };
    assert_eq!(g.effective_reasoning_effort().as_deref(), Some("none"));
    assert_eq!(g.effective_thinking_budget(), Some(0));
}

#[test]
fn non_finite_json_number_cannot_be_constructed() {
    assert!(serde_json::Number::from_f64(f64::NAN).is_none());
    assert!(serde_json::Number::from_f64(f64::INFINITY).is_none());
    assert!(serde_json::Number::from_f64(f64::NEG_INFINITY).is_none());
    assert_eq!(tr::coerce_float(&Value::Null), None);
}
