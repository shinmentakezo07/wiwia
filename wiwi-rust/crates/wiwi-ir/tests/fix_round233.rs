//! Round 233 — AUDIT #681-#683: exported translation helpers must be total
//! and never raise on malformed input.
//!
//! Skipped Python cases: junk typed as native Python objects (object(), bool
//! dict keys, non-container known/typed tables) is Python-interpreter-
//! specific; Rust i64 counters and static TypedPassthroughTable rule those
//! shapes out at compile time. The equivalent totality and re-base contracts
//! are pinned below.

use serde_json::{json, Map, Value};
use wiwi_ir::translation as tr;

#[test]
fn check_output_cap_passes_unset_zero_and_ints() {
    assert_eq!(tr::check_output_cap(None, "max_tokens"), Ok(None));
    assert_eq!(tr::check_output_cap(Some(0), "max_tokens"), Ok(Some(0)));
    assert_eq!(tr::check_output_cap(Some(16), "max_tokens"), Ok(Some(16)));
}

#[test]
fn check_output_cap_rejects_out_of_range_naming_the_field() {
    for cap in [-1, -100, tr::MAX_OUTPUT_TOKENS + 1] {
        let err = tr::check_output_cap(Some(cap), "max_tokens").unwrap_err();
        assert!(err.contains("'max_tokens'"), "{err}");
    }
}

#[test]
fn check_output_cap_widens_an_integral_float() {
    assert_eq!(
        tr::wire_output_cap(&json!(16.0), "max_tokens"),
        Ok(Some(16))
    );
    assert_eq!(tr::wire_output_cap(&json!(1.5), "max_tokens"), Ok(None));
    let err = tr::check_output_cap(Some(tr::MAX_OUTPUT_TOKENS + 1), "max_tokens").unwrap_err();
    assert!(err.contains("'max_tokens'"), "{err}");
}

#[test]
fn wire_output_cap_still_none_drops_malformed_input() {
    for value in [
        json!(null),
        json!([]),
        json!([1]),
        json!({}),
        json!({"a": 1}),
        json!(true),
        json!(false),
        json!(1.5),
        json!("s"),
        json!("50"),
    ] {
        assert_eq!(
            tr::wire_output_cap(&value, "max_tokens"),
            Ok(None),
            "{value}"
        );
    }
}

#[test]
fn usage_rebase_math_is_unchanged_for_real_counts() {
    assert_eq!(tr::inclusive_prompt(120, 100, Some(true)), 120);
    assert_eq!(tr::inclusive_prompt(120, 100, Some(false)), 220);
    assert_eq!(tr::inclusive_prompt(120, 100, None), 120);
    assert_eq!(tr::exclusive_prompt(120, 100, Some(true)), 20);
    assert_eq!(tr::exclusive_prompt(120, 100, Some(false)), 120);
    assert_eq!(tr::exclusive_prompt(120, 100, None), 120);
}

#[test]
fn drop_malformed_is_total_on_hostile_arguments() {
    let _ = tr::drop_malformed(Map::new(), &[]);
    let empty: Map<String, Value> = Map::new();
    assert_eq!(
        tr::drop_malformed(empty.clone(), &[("user", tr::wire_str)]),
        empty
    );
}

#[test]
fn drop_malformed_unlisted_field_is_kept() {
    let extras: Map<String, Value> = serde_json::from_value(json!({"user": 7})).unwrap();
    assert_eq!(tr::drop_malformed(extras.clone(), &[]), extras);
    assert_eq!(
        tr::drop_malformed(extras, &[("user", tr::wire_str)]),
        Map::new()
    );
}

#[test]
fn drop_malformed_ignores_non_string_keys_and_unlisted_fields() {
    let extras: Map<String, Value> = serde_json::from_value(json!({
        "1": "x", "user": 7, "zz_future": {"a": [1]}
    }))
    .unwrap();
    let out = tr::drop_malformed(extras, &[("user", tr::wire_str)]);
    let expected: Map<String, Value> = serde_json::from_value(json!({
        "1": "x", "zz_future": {"a": [1]}
    }))
    .unwrap();
    assert_eq!(out, expected);
}

#[test]
fn drop_malformed_contract_is_unchanged() {
    let extras: Map<String, Value> = serde_json::from_value(json!({
        "user": "u-1",
        "frequency_penalty": "zzqx",
        "logit_bias": {"50256": -100},
        "zz_future": {"a": [1]},
    }))
    .unwrap();
    let out = tr::drop_malformed(
        extras,
        &[
            ("user", tr::wire_str),
            ("frequency_penalty", tr::wire_number),
            ("logit_bias", tr::wire_number_map),
        ],
    );
    let expected: Map<String, Value> = serde_json::from_value(json!({
        "user": "u-1",
        "logit_bias": {"50256": -100},
        "zz_future": {"a": [1]},
    }))
    .unwrap();
    assert_eq!(out, expected);
}
