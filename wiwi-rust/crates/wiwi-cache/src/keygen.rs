//! Port of `wiwi/cache/keygen.py` — normalized-IR hashing for the
//! exact-match response cache (docs/CORE.md §6).
//!
//! Two requests that decode to the same canonical IR must hit the same cache
//! entry regardless of inbound dialect — so the key is SHA-256 over a
//! normalized JSON projection of the IR request plus the routing context that
//! changes the answer (model group, surface, auth key). Auth key scoping
//! keeps one virtual key's cached responses from being served to another.

use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use wiwi_ir::types::{Message, Part, Request, ToolChoice};

/// Whether *ir_req* is deterministic enough to cache an exact response.
///
/// `response_cache_key` is a hash of the request, so it can only ever match a
/// request that is *identical* — but "identical request" is not the same as
/// "same expected answer". With `temperature > 0` the provider samples, so
/// two identical prompts legitimately produce different text. Caching those
/// pins the caller to whichever completion came back first, for the whole
/// TTL: a "write me a haiku" endpoint would return one haiku forever.
///
/// So admission is gated on determinism rather than left to the key:
///
/// - `temperature` unset or `0` → cacheable (greedy decoding; a given
///   model+prompt is reproducible in practice).
/// - `temperature > 0` → not cacheable.
/// - `n > 1` → not cacheable: the caller asked for several sampled
///   alternatives and caching would freeze all of them to the first
///   observed set.
///
/// `seed` is deliberately NOT a gate. A fixed seed makes sampling
/// reproducible across identical calls in principle, but providers do not
/// guarantee it (model versions, backend routing), and `temperature=0` is
/// already admitted without one.
pub fn is_cacheable_request(ir_req: &Request) -> bool {
    let gp = &ir_req.gen_params;
    // truthy check: rejects >0, admits None and 0/0.0
    if gp.temperature.is_some_and(|t| t != 0.0) {
        return false;
    }
    // `gp.n or 1`: zero means unset, which behaves as one candidate.
    let n = if gp.n != 0 { gp.n } else { 1 };
    n <= 1
}

fn to_value<T: Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// `{"__t": TypeName, ...}` — the Python's recursive dataclass encoding.
/// Field order is irrelevant: the digest is taken over a fully sorted tree.
fn tagged(name: &str, v: Value) -> Value {
    match v {
        Value::Object(fields) => {
            let mut out = Map::new();
            out.insert("__t".to_string(), Value::String(name.to_string()));
            for (k, val) in fields {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        other => other,
    }
}

/// Sort every object's keys recursively (`orjson.OPT_SORT_KEYS` sorts ALL
/// dict levels, not just the top one).
pub(crate) fn canonicalize(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for k in keys {
                out.insert(k.clone(), canonicalize(&m[k]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
        other => other.clone(),
    }
}

pub(crate) fn encode_part(p: &Part) -> Value {
    match p {
        Part::Text(x) => tagged("TextPart", to_value(x)),
        Part::Image(x) => tagged("ImagePart", to_value(x)),
        Part::ToolUse(x) => tagged("ToolUsePart", to_value(x)),
        Part::ToolResult(x) => tagged("ToolResultPart", to_value(x)),
        Part::Thinking(x) => tagged("ThinkingPart", to_value(x)),
        Part::Audio(x) => tagged("AudioPart", to_value(x)),
        Part::Document(x) => tagged("DocumentPart", to_value(x)),
    }
}

fn encode_message(m: &Message) -> Value {
    let mut out = Map::new();
    out.insert("__t".to_string(), Value::String("Message".to_string()));
    out.insert("role".to_string(), to_value(&m.role));
    out.insert(
        "parts".to_string(),
        Value::Array(m.parts.iter().map(encode_part).collect()),
    );
    Value::Object(out)
}

fn encode_tool_choice(tc: &Option<ToolChoice>) -> Value {
    match tc {
        None => Value::Null,
        Some(ToolChoice::Auto) => tagged("ToolChoiceAuto", Value::Object(Map::new())),
        Some(ToolChoice::None) => tagged("ToolChoiceNone", Value::Object(Map::new())),
        Some(ToolChoice::Required) => tagged("ToolChoiceRequired", Value::Object(Map::new())),
        Some(ToolChoice::Named(name)) => {
            let mut m = Map::new();
            m.insert("name".to_string(), Value::String(name.clone()));
            tagged("ToolChoiceNamed", Value::Object(m))
        }
    }
}

/// SHA-256 hex digest over the normalized IR request + routing scope.
///
/// Every `Request` field that can change the answer is part of the digest.
/// `extras` in particular is NOT inert: the wire codecs park unmapped dialect
/// params there and the adapters forward the standard ones upstream
/// (`service_tier`, `logit_bias`, `store`, `metadata` on the OpenAI side;
/// `speed`, `container`, `context_management` on the Anthropic side), so two
/// requests differing only in an extra are two different requests.
///
/// `stream` is pinned to the literal `false` rather than read from the
/// request: admission only ever caches non-streaming responses, and a
/// streaming and non-streaming request produce different response shapes
/// that must not share an entry.
///
/// `anthropic_beta` is part of the key because the Anthropic Messages format
/// is header-and-body coupled: the beta gates features whose body fields are
/// rejected with a 400 when it is absent, and wiwi forwards it verbatim. Two
/// requests differing only in the header are two different upstream requests
/// and must not share a cache entry (AUDIT #329).
pub fn response_cache_key(
    ir_req: &Request,
    group: &str,
    surface: &str,
    key_id: &str,
    anthropic_beta: &str,
) -> String {
    let mut payload = Map::new();
    payload.insert("group".to_string(), Value::String(group.to_string()));
    payload.insert("surface".to_string(), Value::String(surface.to_string()));
    payload.insert("key_id".to_string(), Value::String(key_id.to_string()));
    payload.insert("model".to_string(), Value::String(ir_req.model.clone()));
    payload.insert(
        "messages".to_string(),
        Value::Array(ir_req.messages.iter().map(encode_message).collect()),
    );
    payload.insert(
        "tools".to_string(),
        Value::Array(
            ir_req
                .tools
                .iter()
                .map(|t| tagged("Tool", to_value(t)))
                .collect(),
        ),
    );
    payload.insert(
        "tool_choice".to_string(),
        encode_tool_choice(&ir_req.tool_choice),
    );
    // The Python also tags nested GenParams dataclasses (ResponseFormat);
    // hashing the serialized struct is equally injective, which is what the
    // cache key needs.
    payload.insert(
        "gen_params".to_string(),
        tagged("GenParams", to_value(&ir_req.gen_params)),
    );
    payload.insert(
        "extras".to_string(),
        canonicalize(&Value::Object(ir_req.extras.clone())),
    );
    payload.insert(
        "anthropic_beta".to_string(),
        Value::String(if anthropic_beta.is_empty() {
            String::new()
        } else {
            anthropic_beta.to_string()
        }),
    );
    payload.insert("stream".to_string(), Value::Bool(false));

    let blob = serde_json::to_vec(&canonicalize(&Value::Object(payload))).unwrap_or_default();
    hex::encode(Sha256::digest(&blob))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_req() -> Request {
        let mut r = Request::new("gpt-4o");
        r.gen_params.temperature = Some(0.0);
        r
    }

    #[test]
    fn key_is_stable_and_scoped() {
        let r = base_req();
        let a = response_cache_key(&r, "g", "chat", "k1", "");
        let b = response_cache_key(&r, "g", "chat", "k1", "");
        assert_eq!(a, b);
        assert_eq!(a.len(), 64, "sha-256 hex");
        assert_ne!(a, response_cache_key(&r, "g", "chat", "k2", ""));
        assert_ne!(a, response_cache_key(&r, "g", "responses", "k1", ""));
        assert_ne!(a, response_cache_key(&r, "g2", "chat", "k1", ""));
        assert_ne!(a, response_cache_key(&r, "g", "chat", "k1", "beta"));
    }

    #[test]
    fn extras_change_the_key() {
        let mut r = base_req();
        let a = response_cache_key(&r, "g", "chat", "k", "");
        r.extras
            .insert("service_tier".to_string(), serde_json::json!("priority"));
        assert_ne!(a, response_cache_key(&r, "g", "chat", "k", ""));
    }

    #[test]
    fn model_and_gen_params_change_the_key() {
        let r = base_req();
        let a = response_cache_key(&r, "g", "chat", "k", "");
        let mut r2 = base_req();
        r2.model = "gpt-4o-mini".to_string();
        assert_ne!(a, response_cache_key(&r2, "g", "chat", "k", ""));
        let mut r3 = base_req();
        r3.gen_params.temperature = Some(0.3);
        assert_ne!(a, response_cache_key(&r3, "g", "chat", "k", ""));
    }

    #[test]
    fn cacheable_gate() {
        let mut r = base_req();
        assert!(is_cacheable_request(&r)); // temperature 0.0
        r.gen_params.temperature = None;
        assert!(is_cacheable_request(&r));
        r.gen_params.temperature = Some(0.7);
        assert!(!is_cacheable_request(&r));
        r.gen_params.temperature = Some(0.0);
        r.gen_params.n = 2;
        assert!(!is_cacheable_request(&r));
        r.gen_params.n = 0; // `n or 1`
        assert!(is_cacheable_request(&r));
        r.gen_params.n = 1;
        assert!(is_cacheable_request(&r));
    }

    #[test]
    fn canonicalize_sorts_recursively() {
        let v = serde_json::json!({"b": {"d": 1, "c": 2}, "a": [{"z": 1, "y": 2}]});
        let s = serde_json::to_string(&canonicalize(&v)).unwrap();
        assert_eq!(s, r#"{"a":[{"y":2,"z":1}],"b":{"c":2,"d":1}}"#);
    }
}
