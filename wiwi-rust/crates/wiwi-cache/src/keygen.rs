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
use wiwi_ir::types::{Message, Part, Request, ResponseFormat, ToolChoice};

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

/// Deterministic JSON bytes for hashing: every object key sorted recursively.
pub(crate) fn canonical_json_bytes(v: &Value) -> Vec<u8> {
    serde_json::to_vec(&canonicalize(v)).unwrap_or_default()
}

pub(crate) fn encode_part(p: &Part) -> Value {
    match p {
        Part::Text(x) => tagged("TextPart", to_value(x)),
        Part::Image(x) => tagged("ImagePart", to_value(x)),
        Part::ToolUse(x) => tagged("ToolUsePart", to_value(x)),
        Part::ToolResult(x) => {
            let mut v = to_value(x);
            if let Value::Object(m) = &mut v {
                // Python `_encode` recurses into nested `ImagePart` dataclasses.
                m.insert(
                    "images".to_string(),
                    Value::Array(
                        x.images
                            .iter()
                            .map(|im| tagged("ImagePart", to_value(im)))
                            .collect(),
                    ),
                );
            }
            tagged("ToolResultPart", v)
        }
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

fn encode_response_format(rf: &Option<ResponseFormat>) -> Value {
    let Some(rf) = rf else { return Value::Null };
    let (ty, schema, name, strict) = match rf {
        ResponseFormat::Text => ("text", Value::Null, Value::Null, Value::Null),
        ResponseFormat::JsonObject => ("json_object", Value::Null, Value::Null, Value::Null),
        ResponseFormat::JsonSchema {
            json_schema,
            name,
            strict,
        } => (
            "json_schema",
            to_value(json_schema),
            to_value(name),
            to_value(strict),
        ),
    };
    let mut m = Map::new();
    m.insert("type".to_string(), Value::String(ty.to_string()));
    m.insert("json_schema".to_string(), schema);
    m.insert("name".to_string(), name);
    m.insert("strict".to_string(), strict);
    tagged("ResponseFormat", Value::Object(m))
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
fn response_payload(
    ir_req: &Request,
    group: &str,
    surface: &str,
    key_id: &str,
    anthropic_beta: &str,
) -> Value {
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
    // Python `_encode` tags nested dataclasses too: ResponseFormat must be a
    // `{"__t": "ResponseFormat", type, json_schema, name, strict}` dict (not
    // serde's externally-tagged enum representation) for cross-language hits.
    let mut gp_val = match to_value(&ir_req.gen_params) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    gp_val.insert(
        "response_format".to_string(),
        encode_response_format(&ir_req.gen_params.response_format),
    );
    payload.insert(
        "gen_params".to_string(),
        tagged("GenParams", Value::Object(gp_val)),
    );
    // The outer canonicalisation sorts every level, so extras needs no
    // separate pass here.
    payload.insert("extras".to_string(), Value::Object(ir_req.extras.clone()));
    payload.insert(
        "anthropic_beta".to_string(),
        Value::String(anthropic_beta.to_string()),
    );
    payload.insert("stream".to_string(), Value::Bool(false));
    Value::Object(payload)
}

pub fn response_cache_key(
    ir_req: &Request,
    group: &str,
    surface: &str,
    key_id: &str,
    anthropic_beta: &str,
) -> String {
    let blob = canonical_json_bytes(&response_payload(
        ir_req,
        group,
        surface,
        key_id,
        anthropic_beta,
    ));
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
        r.gen_params.temperature = Some(-0.5);
        assert!(
            !is_cacheable_request(&r),
            "negative temp is truthy in Python"
        );
        r.gen_params.temperature = Some(-0.0);
        assert!(is_cacheable_request(&r));
    }

    #[test]
    fn cross_language_digests_match_python_orjson() {
        use wiwi_ir::types::*;
        use wiwi_ir::Role;

        let ephem = || serde_json::from_value(serde_json::json!({"type": "ephemeral"})).unwrap();
        // 0: unicode text
        let mut r1 = Request::new("gpt-4o");
        r1.messages = vec![Message {
            role: Role::User,
            parts: vec![Part::Text(TextPart {
                text: "héllo 世界".into(),
                cache_control: None,
            })],
        }];
        r1.gen_params.temperature = Some(0.0);
        assert_eq!(
            response_cache_key(&r1, "grp", "chat", "k1", ""),
            "54afa13427f32685ed34749a3b2d69c8e1308f65a0641ae30326e7098a9f67e1"
        );

        // 1: every part kind, nested ResponseFormat schema, tool config, extras
        let mut r2 = Request::new("claude-3-7-sonnet");
        r2.messages = vec![
            Message {
                role: Role::System,
                parts: vec![Part::Text(TextPart {
                    text: "sys".into(),
                    cache_control: Some(ephem()),
                })],
            },
            Message {
                role: Role::User,
                parts: vec![
                    Part::Text(TextPart {
                        text: "hi".into(),
                        cache_control: None,
                    }),
                    Part::Image(ImagePart {
                        url: Some("https://x/y.png".into()),
                        mime: "image/webp".into(),
                        file_id: Some("f1".into()),
                        cache_control: Some(ephem()),
                        ..Default::default()
                    }),
                    Part::Audio(AudioPart {
                        b64: Some("AAAA".into()),
                        mime: "audio/wav".into(),
                    }),
                    Part::Document(DocumentPart {
                        b64: Some("BB".into()),
                        url: Some("u".into()),
                        mime: "application/pdf".into(),
                        name: Some("n".into()),
                        context: Some("c".into()),
                        file_id: Some("df".into()),
                        cache_control: None,
                    }),
                ],
            },
            Message {
                role: Role::Assistant,
                parts: vec![
                    Part::Thinking(ThinkingPart {
                        text: "think".into(),
                        signature: Some("sig".into()),
                        block_type: ThinkingBlockType::Thinking,
                        data: None,
                        encrypted_content: Some("enc".into()),
                    }),
                    Part::ToolUse(ToolUsePart {
                        id: "t1".into(),
                        name: "f".into(),
                        args: serde_json::from_value(
                            serde_json::json!({"b":1.0, "a":[true, null, "é"]}),
                        )
                        .unwrap(),
                        raw_args: Some("{\"a\":1}".into()),
                        builtin: None,
                        block_type: ToolUseBlockType::ServerToolUse,
                        cache_control: None,
                    }),
                ],
            },
            Message {
                role: Role::Tool,
                parts: vec![Part::ToolResult(ToolResultPart {
                    tool_use_id: "t1".into(),
                    content: "ok".into(),
                    is_error: false,
                    cache_control: Some(ephem()),
                    block_type: "web_search_tool_result".into(),
                    images: vec![ImagePart {
                        b64: Some("Zm9v".into()),
                        mime: "image/png".into(),
                        ..Default::default()
                    }],
                    extra_blocks: vec![
                        serde_json::json!({"type":"tool_reference","tool_name":"x"}),
                    ],
                })],
            },
        ];
        let mut tool = Tool::new("f", "desc");
        tool.parameters_json_schema = serde_json::from_value(
            serde_json::json!({"type":"object","properties":{"z":{"type":"string"},"a":{"type":"number"}}}),
        )
        .unwrap();
        tool.strict = Some(true);
        tool.input_examples = Some(vec![
            serde_json::from_value(serde_json::json!({"a":1})).unwrap()
        ]);
        tool.cache_control = Some(ephem());
        tool.builtin_config =
            Some(serde_json::from_value(serde_json::json!({"max_uses":3})).unwrap());
        tool.defer_loading = Some(true);
        r2.tools = vec![tool];
        r2.tool_choice = Some(ToolChoice::Named("f".into()));
        r2.gen_params = GenParams {
            temperature: Some(0.0),
            top_p: Some(0.95),
            max_tokens: Some(1024),
            stop: vec!["END".into()],
            seed: Some(42),
            n: 1,
            response_format: Some(ResponseFormat::JsonSchema {
                json_schema: serde_json::from_value(serde_json::json!({"type":"object"})).unwrap(),
                name: Some("S".into()),
                strict: Some(false),
            }),
            parallel_tool_calls: Some(false),
            disable_parallel_tool_use: Some(true),
            reasoning_effort: Some("low".into()),
            thinking_budget: Some(2048),
            effort: Some("medium".into()),
            thinking_type: Some("enabled".into()),
            top_k: Some(5),
        };
        r2.stream = true;
        r2.extras = serde_json::from_value(
            serde_json::json!({"z_extra":{"b":1,"a":"é"},"a_extra":[1.5, 2.0, true]}),
        )
        .unwrap();
        assert_eq!(
            response_cache_key(&r2, "group-x", "anthropic", "key-9", "beta1,beta2"),
            "2d89c10555c4db76e824787ca23d3ff580aa01b19eb67a9f7280ce6542e48791"
        );

        // 2: ResponseFormat text + ToolChoiceAuto
        let mut r3 = Request::new("m3");
        r3.messages = vec![Message {
            role: Role::User,
            parts: vec![Part::Text(TextPart {
                text: "a".into(),
                cache_control: None,
            })],
        }];
        r3.tool_choice = Some(ToolChoice::Auto);
        r3.gen_params.response_format = Some(ResponseFormat::Text);
        assert_eq!(
            response_cache_key(&r3, "g", "responses", "k", ""),
            "c4f0478d6a4d0a1901a38db12334e6d30a0d9a0a9bec259df2ebc5cc9ca05971"
        );

        // 3-5: required / none / unset tool_choice + json_object format
        for (tc, expected) in [
            (
                Some(ToolChoice::Required),
                "42a46f9d5ac0f01a1a6191a7d3b740422d2680046424d4adeda9f0ad50c76170",
            ),
            (
                Some(ToolChoice::None),
                "820adba35311798e470e8266a84642a34b47882de8175959520a368221cff038",
            ),
            (
                None,
                "4d6f1d32c312792df86b7eda63da3b64fee9afbf87df2866f60982cded0f9616",
            ),
        ] {
            let mut r = Request::new("m4");
            r.messages = vec![Message {
                role: Role::User,
                parts: vec![],
            }];
            r.tool_choice = tc;
            r.gen_params.response_format = Some(ResponseFormat::JsonObject);
            assert_eq!(
                response_cache_key(&r, "g", "chat", "k", "anthropic-beta"),
                expected
            );
        }

        // 6: builtin tool, control chars, negative-zero temperature
        let mut r5 = Request::new("m5");
        r5.messages = vec![Message {
            role: Role::User,
            parts: vec![Part::Text(TextPart {
                text: "x\n\t\u{1}\"\\".into(),
                cache_control: None,
            })],
        }];
        let mut bt = Tool::new("web_search", "");
        bt.builtin = Some("web_search".into());
        r5.tools = vec![bt];
        r5.gen_params.temperature = Some(-0.0);
        r5.gen_params.top_p = Some(1.0);
        assert_eq!(
            response_cache_key(&r5, "g", "chat", "k", ""),
            "9f4d350e1d72d53fe389595271345b25e1d0490f9efd9c122e9cadae2bf04f3a"
        );
    }

    #[test]
    fn canonicalize_sorts_recursively() {
        let v = serde_json::json!({"b": {"d": 1, "c": 2}, "a": [{"z": 1, "y": 2}]});
        let s = serde_json::to_string(&canonicalize(&v)).unwrap();
        assert_eq!(s, r#"{"a":[{"y":2,"z":1}],"b":{"c":2,"d":1}}"#);
    }
}
