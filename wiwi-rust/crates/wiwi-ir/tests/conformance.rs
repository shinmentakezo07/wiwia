//! Cross-language IR conformance: the Rust half.
//!
//! Reads the SAME golden-vector table as the Python suite
//! (`tests/fixtures/ir_conformance.json`, generated from the Python
//! implementation by `scripts/gen_ir_conformance.py`) and asserts this crate's
//! helpers reproduce every recorded expectation. That file is the only
//! mechanical check that `wiwi-ir` and `wiwi/ir/` have not drifted apart -- the
//! gap `rs.md` section 5 lists as the port's biggest open risk.
//!
//! Failure here means one of two things, and the message says which:
//! * a Rust helper changed behaviour vs Python (fix the Rust code), or
//! * Python changed and the fixture was not regenerated (rerun the generator,
//!   then read the diff -- it is a behaviour change on the Python side).

use serde_json::Value;
use wiwi_ir::*;

const FIXTURE: &str = include_str!("../../../../tests/fixtures/ir_conformance.json");

/// One recorded outcome: either the value, or the error a fallible helper
/// returned. Rust uses `Result<_, String>` where Python raises, so the error
/// text is compared directly (the fixture stores it verbatim).
#[derive(Debug, PartialEq)]
enum Outcome {
    Ok(Value),
    Raise(String),
}

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("conformance fixture is valid JSON")
}

fn case<'a>(root: &'a Value, name: &str) -> &'a Value {
    root["cases"]
        .as_array()
        .expect("cases is an array")
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("fixture has no case named {name}"))
}

fn expect_outcome(value: &Value) -> Outcome {
    if let Some(ok) = value.get("ok") {
        // Python's `None` is JSON null; Rust's `None` is also null.
        Outcome::Ok(ok.clone())
    } else if let Some(raised) = value.get("raise") {
        // ["ValueError", "message"] -> the message is what Rust reproduces.
        let message = raised
            .as_array()
            .and_then(|a| a.get(1))
            .and_then(Value::as_str)
            .expect("raise payload is [type, message]");
        Outcome::Raise(message.to_string())
    } else {
        panic!("expect entry is neither ok nor raise: {value:?}")
    }
}

fn to_value<T: serde::Serialize>(v: T) -> Value {
    serde_json::to_value(v).expect("helper output serializes")
}

/// Assert one unary helper against every recorded vector for `name`.
fn check_unary<F>(root: &Value, name: &str, mut call: F)
where
    F: FnMut(&Value) -> Outcome,
{
    let c = case(root, name);
    let inputs = c["inputs"].as_array().expect("inputs array");
    let expects = c["expect"].as_array().expect("expect array");
    assert_eq!(
        inputs.len(),
        expects.len(),
        "{name}: fixture has mismatched input/expect lengths"
    );
    let mut checked = 0usize;
    for (input, expected) in inputs.iter().zip(expects) {
        let want = expect_outcome(expected);
        let got = call(input);
        assert_eq!(
            got, want,
            "{name}({input}) diverged from the Python implementation"
        );
        checked += 1;
    }
    assert!(checked > 0, "{name}: no vectors checked");
}

#[test]
fn fixture_is_present_and_populated() {
    let root = fixture();
    let cases = root["cases"].as_array().expect("cases array");
    assert_eq!(cases.len(), 28, "case count changed unexpectedly");
    let vectors: usize = cases
        .iter()
        .map(|c| c["inputs"].as_array().map(|a| a.len()).unwrap_or(0))
        .sum();
    assert!(vectors >= 500, "fixture shrank to {vectors} vectors");
}

/// The scalar helpers over hostile values. Python's `bool` is JSON `true` and
/// Rust's `bool` likewise, so the tables line up without translation.
#[test]
fn unary_helpers_match_python() {
    let root = fixture();

    check_unary(&root, "coerce_int", |v| match coerce_int(v) {
        Some(i) => Outcome::Ok(to_value(i)),
        None => Outcome::Ok(Value::Null),
    });
    check_unary(&root, "coerce_float", |v| match coerce_float(v) {
        Some(f) => Outcome::Ok(to_value(f)),
        None => Outcome::Ok(Value::Null),
    });
    check_unary(&root, "wire_bool", |v| Outcome::Ok(to_value(wire_bool(v))));
    check_unary(&root, "wire_bool_opt", |v| {
        Outcome::Ok(to_value(wire_bool_opt(v)))
    });
    check_unary(&root, "wire_int", |v| Outcome::Ok(to_value(wire_int(v))));
    check_unary(&root, "wire_number", |v| {
        Outcome::Ok(to_value(wire_number(v)))
    });
    check_unary(&root, "wire_bool_ok", |v| {
        Outcome::Ok(to_value(wire_bool_ok(v)))
    });
    check_unary(&root, "wire_str", |v| Outcome::Ok(to_value(wire_str(v))));
    check_unary(&root, "wire_str_map", |v| {
        Outcome::Ok(to_value(wire_str_map(v)))
    });
    check_unary(&root, "wire_number_map", |v| {
        Outcome::Ok(to_value(wire_number_map(v)))
    });
    check_unary(&root, "wire_str_list", |v| {
        Outcome::Ok(to_value(wire_str_list(v)))
    });
    check_unary(&root, "wire_object", |v| {
        Outcome::Ok(to_value(wire_object(v)))
    });
    check_unary(&root, "wire_array", |v| {
        Outcome::Ok(to_value(wire_array(v)))
    });
    check_unary(&root, "wire_str_or_object", |v| {
        Outcome::Ok(to_value(wire_str_or_object(v)))
    });
    check_unary(&root, "wire_array_or_str", |v| {
        Outcome::Ok(to_value(wire_array_or_str(v)))
    });
}

#[test]
fn ladders_and_finish_reasons_match_python() {
    let root = fixture();

    check_unary(&root, "effort_to_thinking_budget", |v| {
        let level = v.as_str().expect("effort vector is a string");
        match effort_to_thinking_budget(level) {
            Some(b) => Outcome::Ok(to_value(b)),
            None => Outcome::Ok(Value::Null),
        }
    });
    check_unary(&root, "thinking_budget_to_effort", |v| {
        let budget = v.as_i64().expect("budget vector is an integer");
        Outcome::Ok(to_value(thinking_budget_to_effort(budget)))
    });
    check_unary(&root, "normalize_finish_reason", |v| {
        Outcome::Ok(to_value(normalize_finish_reason(v).as_str()))
    });
    check_unary(&root, "ir_to_openai_finish", |v| {
        let reason = v.as_str().expect("stop reason vector is a string");
        Outcome::Ok(to_value(ir_to_openai_finish(reason)))
    });
}

#[test]
fn output_caps_match_python() {
    let root = fixture();

    check_unary(&root, "check_output_cap", |v| {
        let cap = v.as_i64(); // null -> None
        match check_output_cap(cap, "max_tokens") {
            Ok(value) => Outcome::Ok(to_value(value)),
            Err(message) => Outcome::Raise(message),
        }
    });
    check_unary(&root, "wire_output_cap", |v| {
        match wire_output_cap(v, "max_tokens") {
            Ok(value) => Outcome::Ok(to_value(value)),
            Err(message) => Outcome::Raise(message),
        }
    });
}

#[test]
fn prompt_rebase_matches_python() {
    let root = fixture();
    let c = case(&root, "prompt_rebase");
    let inputs = c["inputs"].as_array().expect("inputs");
    let expects = c["expect"].as_array().expect("expect");
    for (input, expected) in inputs.iter().zip(expects) {
        let args = input.as_array().expect("prompt_rebase vector is an array");
        let prompt = args[0].as_i64().expect("prompt");
        let cached = args[1].as_i64().expect("cached");
        let cip = args[2].as_bool();
        let got = to_value(serde_json::json!({
            "inclusive": inclusive_prompt(prompt, cached, cip),
            "exclusive": exclusive_prompt(prompt, cached, cip),
        }));
        // The fixture records each side as {"ok": ...}; unwrap that envelope.
        let want = to_value(serde_json::json!({
            "inclusive": expected["inclusive"]["ok"],
            "exclusive": expected["exclusive"]["ok"],
        }));
        assert_eq!(got, want, "prompt_rebase({input}) diverged");
    }
}

#[test]
fn tool_call_finish_validity_matches_python() {
    let root = fixture();
    let c = case(&root, "tool_call_finish_is_valid");
    let inputs = c["inputs"].as_array().expect("inputs");
    let expects = c["expect"].as_array().expect("expect");
    for (input, expected) in inputs.iter().zip(expects) {
        let args = input.as_array().expect("vector is an array");
        let reason = args[0].as_str().expect("stop reason");
        let emitted = args[1].as_u64().expect("emitted_calls") as usize;
        let server = args[2].as_u64().expect("emitted_server_calls") as usize;
        let got = tool_call_finish_is_valid(reason, emitted, server);
        let want = expected["ok"].as_bool().expect("ok bool");
        assert_eq!(got, want, "tool_call_finish_is_valid({input}) diverged");
    }
}

#[test]
fn effective_reasoning_matches_python() {
    let root = fixture();
    let c = case(&root, "effective_reasoning");
    let inputs = c["inputs"].as_array().expect("inputs");
    let expects = c["expect"].as_array().expect("expect");
    for (input, expected) in inputs.iter().zip(expects) {
        let args = input.as_array().expect("vector is an array");
        let opt_str = |v: &Value| v.as_str().map(str::to_string);
        let params = GenParams {
            reasoning_effort: opt_str(&args[0]),
            thinking_type: opt_str(&args[1]),
            effort: opt_str(&args[2]),
            thinking_budget: args[3].as_i64(),
            ..GenParams::default()
        };
        let got = to_value(serde_json::json!({
            "effort": params.effective_reasoning_effort(),
            "budget": params.effective_thinking_budget(),
        }));
        let want = to_value(serde_json::json!({
            "effort": expected["effort"]["ok"],
            "budget": expected["budget"]["ok"],
        }));
        assert_eq!(got, want, "effective_reasoning({input}) diverged");
    }
}

#[test]
fn builtin_registry_matrix_matches_python() {
    let root = fixture();

    check_unary(&root, "canonical_for", |v| {
        let args = v.as_array().expect("vector is an array");
        let surface = args[0].as_str().expect("surface");
        let wire_type = args[1].as_str().expect("wire_type");
        match canonical_for(surface, wire_type) {
            Some(c) => Outcome::Ok(to_value(c)),
            None => Outcome::Ok(Value::Null),
        }
    });
    check_unary(&root, "wire_type_for", |v| {
        let args = v.as_array().expect("vector is an array");
        let surface = args[0].as_str().expect("surface");
        let canonical = args[1].as_str().expect("canonical");
        match wire_type_for(surface, canonical) {
            Some(w) => Outcome::Ok(to_value(w)),
            None => Outcome::Ok(Value::Null),
        }
    });
    check_unary(&root, "is_builtin_name", |v| {
        let args = v.as_array().expect("vector is an array");
        let name = args[0].as_str().expect("name");
        Outcome::Ok(to_value(is_builtin_name(name)))
    });
}

/// Python's `StopReason` is a string `Literal`; the fixture records the IR
/// spelling, so the enum's `as_str` must reproduce it exactly for every legal
/// value (and degrade unknown ones to "stop", which Python cannot express and
/// so is excluded from the shared table).
#[test]
fn stop_reason_spellings_roundtrip() {
    let root = fixture();
    let c = case(&root, "stop_reason_parse");
    let inputs = c["inputs"].as_array().expect("inputs");
    let expects = c["expect"].as_array().expect("expect");
    for (input, expected) in inputs.iter().zip(expects) {
        let spelling = input[0].as_str().expect("spelling");
        let want = expected["ok"].as_str().expect("expected spelling");
        assert_eq!(
            StopReason::parse(spelling).as_str(),
            want,
            "StopReason::parse({spelling}) diverged"
        );
    }
}
