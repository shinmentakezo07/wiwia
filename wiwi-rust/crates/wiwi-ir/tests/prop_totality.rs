//! Property-based totality tests for the canonical IR.
//!
//! Every wiwi-ir helper is documented "total by construction": wire decoders
//! forward whatever a client sent, so a helper that panics on hostile input
//! becomes a 500 inside an adapter's encode_request with a healthy upstream
//! blamed for it. The guards behind AUDIT #351/#388/#562/#563/#564/#591/#593/
//! #681/#682/#683 exist for exactly that, and this file is what proves they
//! hold over shapes nobody hand-picked.
//!
//! The Python twin is tests/test_property_roundtrip.py (hypothesis); the
//! golden-vector twin is tests/conformance.rs.

use proptest::prelude::*;
use serde_json::{Map, Number, Value};
use wiwi_ir::*;

/// A serde_json::Value strategy that reaches every variant, including the
/// awkward ones (Null, arbitrary numbers, nested containers) rather than the
/// tidy subset a hand-written table would use.
fn any_json(depth: u32) -> BoxedStrategy<Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(|i| Value::Number(Number::from(i))),
        any::<u64>().prop_map(|u| Value::Number(Number::from(u))),
        // JSON cannot carry inf/NaN, but it can carry huge/denormal
        // magnitudes, so non-finite f64s degrade to Null here.
        any::<f64>().prop_map(|f| match Number::from_f64(f) {
            Some(n) => Value::Number(n),
            None => Value::Null,
        }),
        ".*".prop_map(Value::String),
        prop::collection::vec(any::<char>(), 0..8)
            .prop_map(|v| Value::String(v.into_iter().collect())),
    ];

    if depth == 0 {
        return leaf.boxed();
    }
    prop_oneof![
        leaf,
        prop::collection::vec(any_json(depth - 1), 0..4).prop_map(Value::Array),
        prop::collection::btree_map(".*", any_json(depth - 1), 0..4)
            .prop_map(|m| Value::Object(m.into_iter().collect::<Map<String, Value>>())),
    ]
    .boxed()
}

fn any_json_value() -> impl Strategy<Value = Value> {
    any_json(3)
}

/// Arbitrary text, including empty and non-ASCII (the effort/level helpers are
/// string-keyed lookups; a String can hold anything).
fn any_text() -> impl Strategy<Value = String> {
    prop::collection::vec(any::<char>(), 0..12).prop_map(|v| v.into_iter().collect())
}

/// Text that is guaranteed non-empty. An empty string is treated as ABSENT by
/// both implementations (`if !e.is_empty()` here, a truthiness test in
/// Python), so it is not an "explicit level" and must not be used where the
/// property is about an explicit signal outranking another.
fn any_nonempty_text() -> impl Strategy<Value = String> {
    prop::collection::vec(any::<char>(), 1..12).prop_map(|v| v.into_iter().collect())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, .. ProptestConfig::default() })]

    /// The Any-typed decoders: coerce_int/coerce_float and every wire_*
    /// predicate must return, never panic, for any JSON at all. This is the
    /// contract AUDIT #83/#351/#629/#681 established.
    #[test]
    fn json_typed_decoders_are_total(value in any_json_value()) {
        let _ = coerce_int(&value);
        let _ = coerce_float(&value);
        let _ = wire_bool(&value);
        let _ = wire_bool_opt(&value);
        let _ = wire_int(&value);
        let _ = wire_number(&value);
        let _ = wire_bool_ok(&value);
        let _ = wire_str(&value);
        let _ = wire_str_map(&value);
        let _ = wire_number_map(&value);
        let _ = wire_str_list(&value);
        let _ = wire_object(&value);
        let _ = wire_array(&value);
        let _ = wire_str_or_object(&value);
        let _ = wire_array_or_str(&value);
    }

    /// check_output_cap/wire_output_cap must terminate in Ok or Err for any
    /// input -- never a panic from the range comparison, which is what a
    /// TypeError out of the Python twin used to be (AUDIT #681).
    #[test]
    fn output_cap_is_total(value in any_json_value()) {
        let _ = wire_output_cap(&value, "max_tokens");
        let _ = check_output_cap(value.as_i64(), "max_tokens");
        let _ = check_output_cap(Some(i64::MIN), "max_tokens");
        let _ = check_output_cap(Some(i64::MAX), "max_tokens");
    }

    /// The effort/budget ladders are total lookups: an unknown or hostile
    /// string leaves thinking OFF (None) rather than guessing a budget.
    #[test]
    fn effort_ladders_are_total(level in any_text()) {
        if let Some(b) = effort_to_thinking_budget(&level) {
            prop_assert!(b > 0, "effort {:?} mapped to non-positive budget {}", level, b);
        }
        let _ = thinking_budget_to_effort(i64::MIN);
        let _ = thinking_budget_to_effort(i64::MAX);
        prop_assert_eq!(thinking_budget_to_effort(0), "none".to_string());
    }

    /// effective_reasoning_effort/effective_thinking_budget are the two
    /// accessors six adapters call inside encode_request; they must be total
    /// over arbitrary knob combinations (AUDIT #591/#592).
    #[test]
    fn effective_knobs_are_total(
        reasoning_effort in prop::option::of(any_text()),
        thinking_type in prop::option::of(any_text()),
        effort in prop::option::of(any_text()),
        thinking_budget in prop::option::of(any::<i64>()),
    ) {
        let params = GenParams {
            reasoning_effort,
            thinking_type,
            effort,
            thinking_budget,
            ..GenParams::default()
        };
        let _ = params.effective_reasoning_effort();
        let _ = params.effective_thinking_budget();
    }

    /// An explicit off-switch wins over every "how hard should it think" knob —
    /// but NOT over an explicit `reasoning_effort`, which is the most specific
    /// signal and sits above it in the documented precedence (round 178:
    /// "the order above is the code's order ... 'off' must not be re-enabled
    /// by a separate effort knob"). So the rung is asserted with
    /// `reasoning_effort` ABSENT, which is the case the invariant governs.
    #[test]
    fn disabled_always_wins(
        effort in prop::option::of(any_text()),
        thinking_budget in prop::option::of(any::<i64>()),
    ) {
        let params = GenParams {
            reasoning_effort: None,
            thinking_type: Some("disabled".to_string()),
            effort,
            thinking_budget,
            ..GenParams::default()
        };
        let effort = params.effective_reasoning_effort();
        prop_assert_eq!(effort.as_deref(), Some("none"));
        prop_assert_eq!(params.effective_thinking_budget(), None);
    }

    /// The complement: an explicit `reasoning_effort` outranks the disabled
    /// switch, which is the documented precedence and the round-178 decision
    /// (the docstring was reconciled to the code, not the reverse).
    #[test]
    fn explicit_effort_outranks_disabled(level in any_nonempty_text()) {
        let params = GenParams {
            reasoning_effort: Some(level.clone()),
            thinking_type: Some("disabled".to_string()),
            ..GenParams::default()
        };
        let effort = params.effective_reasoning_effort();
        prop_assert_eq!(effort.as_deref(), Some(level.as_str()));
    }

    /// The finish-reason normalizers are total and closed: the IR value always
    /// maps back to a spelling an OpenAI client accepts.
    #[test]
    fn finish_reason_normalizers_are_total(value in any_json_value(), text in any_text()) {
        let ir_reason = normalize_finish_reason(&value);
        let openai = ir_to_openai_finish(ir_reason.as_str());
        prop_assert!(
            ["stop", "length", "tool_calls", "content_filter"].contains(&openai),
            "ir_to_openai_finish({:?}) returned {:?}",
            ir_reason.as_str(),
            openai
        );
        let _ = normalize_finish_reason_str(Some(&text));
        let _ = ir_to_openai_finish(&text);
    }

    /// A tool_call finish is legal only when a call reached the client; every
    /// other reason is vacuously legal (AUDIT #271/#272).
    #[test]
    fn tool_call_validity_is_total(
        reason in any_text(),
        emitted in 0usize..4,
        server in 0usize..4,
    ) {
        let valid = tool_call_finish_is_valid(&reason, emitted, server);
        if reason != "tool_call" {
            prop_assert!(valid, "non-tool_call reason {:?} must be vacuously valid", reason);
        } else {
            prop_assert_eq!(valid, emitted + server > 0);
        }
    }

    /// The prompt re-base never panics and preserves the documented
    /// relationship between the two conventions.
    #[test]
    fn prompt_rebase_is_total(
        prompt in any::<i64>(),
        cached in any::<i64>(),
        convention in prop::option::of(any::<bool>()),
    ) {
        let inclusive = inclusive_prompt(prompt, cached, convention);
        let exclusive = exclusive_prompt(prompt, cached, convention);
        // Total arithmetic: a synthetic i64::MIN/MAX pair saturates rather
        // than panicking, which is what makes the helper match its
        // "total by construction" contract in debug builds.
        let _ = (inclusive, exclusive);
        // A recorded convention of None emits the prompt verbatim on both
        // sides -- the round-213 invariant ("never shift the total on a guess").
        if convention.is_none() {
            prop_assert_eq!(inclusive, prompt);
            prop_assert_eq!(exclusive, prompt);
        }
    }

    /// The builtin registry lookups are total over arbitrary surface /
    /// wire-type / canonical text (AUDIT #126/#562/#563).
    #[test]
    fn builtin_registry_is_total(
        surface in any_text(),
        wire_type in any_text(),
        canonical in any_text(),
    ) {
        let _ = canonical_for(&surface, &wire_type);
        let _ = wire_type_for(&surface, &canonical);
        let _ = is_builtin_name(&canonical);
        // passthrough_wire_type must tolerate any builtin_config shape.
        let mut cfg = Map::new();
        cfg.insert(WIRE_TYPE_KEY.to_string(), Value::String(wire_type));
        cfg.insert(WIRE_SURFACE_KEY.to_string(), Value::String(surface.clone()));
        let _ = passthrough_wire_type(&surface, Some(&cfg));
        let _ = passthrough_wire_type(&surface, None);
    }

    /// A decoded part's wire spelling can only ever be one the encoders can
    /// re-emit: the enum degraders never produce an illegal value.
    #[test]
    fn block_type_degraders_are_closed(spelling in any_text()) {
        let tool_use = ToolUseBlockType::parse_or_default(&spelling);
        prop_assert!(
            ["tool_use", "server_tool_use", "mcp_tool_use"].contains(&tool_use.as_str())
        );
        let thinking = ThinkingBlockType::parse_or_default(&spelling);
        prop_assert!(["thinking", "redacted_thinking"].contains(&thinking.as_str()));
        let reason = StopReason::parse(&spelling);
        prop_assert!([
            "stop", "length", "tool_call", "content_filter", "pause_turn",
            "stop_sequence", "context_window_exceeded", "compaction",
        ]
        .contains(&reason.as_str()));
    }

    /// The open *_tool_result family normalizer accepts exactly the family and
    /// degrades everything else to "tool_result" (AUDIT #619).
    #[test]
    fn tool_result_block_type_normalizes_to_a_legal_spelling(spelling in any_text()) {
        let mut part = ToolResultPart::new("id", "content");
        part.block_type = spelling.clone();
        part.normalize_block_type();
        prop_assert!(
            part.block_type == "tool_result" || part.block_type.ends_with("_tool_result"),
            "block_type {:?} normalized to illegal {:?}",
            spelling,
            part.block_type
        );
    }
}
