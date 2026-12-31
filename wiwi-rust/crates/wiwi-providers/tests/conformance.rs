//! Cross-language provider-encode conformance: the Rust half.
//!
//! Shares `tests/fixtures/wire_conformance.json` with the Python suite and
//! asserts every `provider_encode:*` vector: a canonical IR `Request` through
//! each provider adapter's `encode_request` must equal the body the Python
//! adapter produced.

use serde_json::{json, Value};
use wiwi_ir::Request;
use wiwi_providers::fresh_adapter;

const FIXTURE: &str = include_str!("../../../../tests/fixtures/wire_conformance.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("conformance fixture is valid JSON")
}

#[test]
fn provider_encode_matches_python() {
    let root = fixture();
    let cases: Vec<&Value> = root["cases"]
        .as_array()
        .expect("cases array")
        .iter()
        .filter(|c| {
            c["name"]
                .as_str()
                .is_some_and(|n| n.starts_with("provider_encode:"))
        })
        .collect();
    assert!(!cases.is_empty(), "fixture has no provider_encode cases");

    for c in cases {
        let name = c["name"].as_str().expect("case name");
        let ptype = c["provider_type"].as_str().expect("provider_type");
        let inputs = c["inputs"].as_array().expect("inputs");
        let expects = c["expect"].as_array().expect("expect");
        for (input, expected) in inputs.iter().zip(expects) {
            let req: Request = serde_json::from_value(input["request"].clone())
                .expect("request deserializes to IR");
            let model_id = input["model_id"].as_str().expect("model_id");
            let deployment_params = input["deployment_params"]
                .as_object()
                .expect("deployment_params");
            let mut adapter =
                fresh_adapter(ptype).unwrap_or_else(|| panic!("no adapter for {ptype}"));
            let body = adapter.encode_request(&req, model_id, deployment_params);
            let got = json!({"ok": Value::Object(body)});
            assert_eq!(&got, expected, "{name}: model_id {model_id}");
        }
    }
}
