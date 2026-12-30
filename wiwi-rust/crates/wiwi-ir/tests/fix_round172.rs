//! Round 172 (IR half) — GenParams thinking_type propagation and the dead
//! metadata field removal. Rust twin of the IR-accessor tests in
//! tests/test_fix_round172.py.

use wiwi_ir::types as ir;

#[test]
fn thinking_type_enabled_derives_effort_and_budget() {
    let g = ir::GenParams {
        thinking_type: Some("enabled".into()),
        ..Default::default()
    };
    assert_eq!(g.effective_reasoning_effort().as_deref(), Some("medium"));
    assert_eq!(g.effective_thinking_budget(), Some(8000));
}

#[test]
fn thinking_type_adaptive_and_disabled() {
    let adaptive = ir::GenParams {
        thinking_type: Some("adaptive".into()),
        ..Default::default()
    };
    assert_eq!(adaptive.effective_reasoning_effort(), None);
    let disabled = ir::GenParams {
        thinking_type: Some("disabled".into()),
        ..Default::default()
    };
    assert_eq!(
        disabled.effective_reasoning_effort().as_deref(),
        Some("none")
    );
}

#[test]
fn genparams_has_no_metadata_field() {
    let value = serde_json::to_value(ir::GenParams::default()).expect("serialize");
    assert!(value.get("metadata").is_none());
}
