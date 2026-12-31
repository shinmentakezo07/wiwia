//! Small JSON helpers shared by the Responses dialect submodules.

use serde_json::{Map, Value};

/// `&Value::Null` for a missing key — Python's `.get(k)` returns None, and
/// every helper in this module treats None and null identically.
pub(super) fn get<'a>(m: &'a Map<String, Value>, k: &str) -> &'a Value {
    m.get(k).unwrap_or(&Value::Null)
}

/// Python truthiness for a decoded JSON value (None/False/0/""/[]/{} falsy).
pub(super) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub(super) fn s(v: impl Into<String>) -> Value {
    Value::String(v.into())
}

pub(super) fn num(v: i64) -> Value {
    Value::Number(v.into())
}

pub(super) fn obj(pairs: Vec<(&str, Value)>) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

pub(super) fn empty_obj() -> Value {
    Value::Object(Map::new())
}

pub(super) fn empty_arr() -> Value {
    Value::Array(Vec::new())
}
