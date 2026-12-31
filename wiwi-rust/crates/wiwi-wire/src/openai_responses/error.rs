//! Error rendering for the OpenAI Responses dialect.

use serde_json::{Map, Value};

use super::helpers::{obj, s};

/// Port of `error_body` — render a `WiwiError` in the Responses dialect's
/// shape. (The `status` parameter is part of the codec's uniform signature;
/// the Responses error body does not carry it.)
pub fn error_body(_status: u16, etype: &str, message: &str) -> Map<String, Value> {
    obj(vec![(
        "error",
        Value::Object(obj(vec![
            ("message", s(message)),
            ("type", s(etype)),
            ("code", s(etype)),
            ("param", Value::Null),
        ])),
    )])
}
