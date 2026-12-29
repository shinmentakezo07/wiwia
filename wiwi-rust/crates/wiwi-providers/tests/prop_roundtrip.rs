//! Property-based twin of `tests/test_property_roundtrip.py` (properties
//! 1-5 and 7): adapter-encode ↔ wire-decode invariants over generated IR
//! requests. Property 6 (stream-encoder SSE legality) is wire-only and lives
//! in `wiwi-wire/tests/prop_stream.rs`.
//!
//! These mirror the Python hypothesis suite that guards the translation
//! layer: text must survive encode → decode round-trips, no OpenAI body may
//! carry `content: null` without `tool_calls`, OpenRouter must speak its
//! own reasoning/max_completion_tokens dialect, and a builtin tool never
//! degrades into a plain function tool.

use proptest::prelude::*;
use serde_json::{json, Map, Value};
use wiwi_ir::types as ir;
use wiwi_providers::anthropic_adapter::AnthropicAdapter;
use wiwi_providers::gemini_adapter::GeminiAdapter;
use wiwi_providers::openai_adapter::OpenAIAdapter;
use wiwi_providers::openrouter_adapter::OpenRouterAdapter;
use wiwi_providers::ProviderAdapter;
use wiwi_wire::anthropic_messages as am;
use wiwi_wire::openai_chat as oc;
use wiwi_wire::openai_responses as orp;

// -- Strategies: generate valid IR objects (the hypothesis twins) ----------

fn text(min: usize, max: usize) -> impl Strategy<Value = String> {
    prop::collection::vec(any::<char>(), min..=max).prop_map(|v| v.into_iter().collect())
}

/// The Python tool-name alphabet: letters, digits, '_' and '-'.
fn tool_name() -> impl Strategy<Value = String> {
    proptest::string::string_regex("[a-zA-Z0-9_-]{1,50}").expect("static regex")
}

/// The Python json-args key alphabet: letters, digits and '_'.
fn map_key() -> impl Strategy<Value = String> {
    proptest::string::string_regex("[a-zA-Z0-9_]{1,30}").expect("static regex")
}

fn json_value() -> BoxedStrategy<Value> {
    prop_oneof![
        text(0, 100).prop_map(Value::String),
        any::<i64>().prop_map(Value::from),
        any::<f64>()
            .prop_filter("finite floats only", |f| f.is_finite())
            .prop_map(Value::from),
        any::<bool>().prop_map(Value::Bool),
        Just(Value::Null),
    ]
    .boxed()
}

fn json_args() -> impl Strategy<Value = Map<String, Value>> {
    prop::collection::hash_map(map_key(), json_value(), 0..=5).prop_map(|m| m.into_iter().collect())
}

fn role() -> impl Strategy<Value = ir::Role> {
    prop::sample::select(vec![
        ir::Role::System,
        ir::Role::User,
        ir::Role::Assistant,
        ir::Role::Tool,
    ])
}

fn part() -> BoxedStrategy<ir::Part> {
    prop_oneof![
        text(0, 200).prop_map(|t| ir::Part::Text(ir::TextPart {
            text: t,
            cache_control: None,
        })),
        (text(1, 20), tool_name(), json_args()).prop_map(|(id, name, args)| ir::Part::ToolUse(
            ir::ToolUsePart {
                id,
                name,
                args,
                ..Default::default()
            }
        )),
        (text(1, 20), text(0, 200)).prop_map(|(tool_use_id, content)| {
            ir::Part::ToolResult(ir::ToolResultPart {
                tool_use_id,
                content,
                ..Default::default()
            })
        }),
        (text(0, 200), proptest::option::of(text(0, 50))).prop_map(|(text, signature)| {
            ir::Part::Thinking(ir::ThinkingPart {
                text,
                signature,
                ..Default::default()
            })
        }),
    ]
    .boxed()
}

fn message() -> impl Strategy<Value = ir::Message> {
    (role(), prop::collection::vec(part(), 1..=5))
        .prop_map(|(role, parts)| ir::Message { role, parts })
}

fn effort() -> impl Strategy<Value = String> {
    prop::sample::select(vec!["none", "low", "medium", "high", "xhigh"]).prop_map(str::to_string)
}

fn gen_params() -> impl Strategy<Value = ir::GenParams> {
    (
        proptest::option::of(0.0f64..=2.0),
        proptest::option::of(0.0f64..=1.0),
        proptest::option::of(1i64..=100_000),
        prop::collection::vec(text(0, 20), 0..=4),
        proptest::option::of(any::<i64>()),
        proptest::option::of(effort()),
        proptest::option::of(1024i64..=64_000),
    )
        .prop_map(
            |(temperature, top_p, max_tokens, stop, seed, reasoning_effort, thinking_budget)| {
                ir::GenParams {
                    temperature,
                    top_p,
                    max_tokens,
                    stop,
                    seed,
                    reasoning_effort,
                    thinking_budget,
                    ..Default::default()
                }
            },
        )
}

fn request() -> impl Strategy<Value = ir::Request> {
    (
        text(1, 50),
        prop::collection::vec(message(), 1..=10),
        gen_params(),
        any::<bool>(),
    )
        .prop_map(|(model, messages, gen_params, stream)| ir::Request {
            model,
            messages,
            gen_params,
            stream,
            ..Default::default()
        })
}

/// The Python helper: collect TextPart strings from user/assistant turns.
fn user_assistant_texts(req: &ir::Request) -> Vec<String> {
    req.messages
        .iter()
        .filter(|m| matches!(m.role, ir::Role::User | ir::Role::Assistant))
        .flat_map(|m| m.parts.iter())
        .filter_map(|p| match p {
            ir::Part::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect()
}

// -- Properties 1-5 ---------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]

    /// Property 1: OpenAI chat encode → decode preserves text content.
    #[test]
    fn openai_roundtrip_preserves_text(req in request()) {
        let mut dp = Map::new();
        dp.insert("provider_type".to_string(), json!("openai"));
        let encoded = OpenAIAdapter::new().encode_request(&req, &req.model, &dp);

        let mut body = Map::new();
        body.insert("model".to_string(), json!(req.model));
        body.insert(
            "messages".to_string(),
            encoded.get("messages").cloned().unwrap_or(json!([])),
        );
        let decoded = oc::decode_request(&body).expect("chat decode failed");

        let orig = user_assistant_texts(&req);
        let round = user_assistant_texts(&decoded);
        for o in &orig {
            if o.is_empty() {
                continue;
            }
            prop_assert!(
                round.iter().any(|d| d.contains(o.as_str()) || o.contains(d.as_str())),
                "text {o:?} lost in round-trip; decoded: {round:?}"
            );
        }
    }

    /// Property 2: Anthropic encode → decode preserves text content.
    #[test]
    fn anthropic_roundtrip_preserves_text(req in request()) {
        let encoded = AnthropicAdapter::new().encode_request(&req, &req.model, &Map::new());
        let Some(msgs) = encoded.get("messages").and_then(Value::as_array) else {
            return Ok(()); // system-only: nothing to round-trip
        };
        if msgs.is_empty() {
            return Ok(());
        }
        let mut body = Map::new();
        body.insert("model".to_string(), json!(req.model));
        body.insert(
            "max_tokens".to_string(),
            encoded.get("max_tokens").cloned().unwrap_or(json!(4096)),
        );
        body.insert("messages".to_string(), Value::Array(msgs.clone()));
        let decoded = am::decode_request(&body).expect("anthropic decode failed");

        let orig = user_assistant_texts(&req);
        let round = user_assistant_texts(&decoded);
        for o in &orig {
            if o.is_empty() {
                continue;
            }
            prop_assert!(
                round.iter().any(|d| d.contains(o.as_str()) || o.contains(d.as_str())),
                "text {o:?} lost in Anthropic round-trip; decoded: {round:?}"
            );
        }
    }

    /// Property 3: no `content: null` without `tool_calls` in an OpenAI body.
    #[test]
    fn no_null_content_without_tool_calls(req in request()) {
        let mut dp = Map::new();
        dp.insert("provider_type".to_string(), json!("openai"));
        let encoded = OpenAIAdapter::new().encode_request(&req, &req.model, &dp);
        let msgs = encoded
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for msg in &msgs {
            let Some(m) = msg.as_object() else { continue };
            let content_null = m.get("content").is_none_or(Value::is_null);
            prop_assert!(
                !(content_null && !m.contains_key("tool_calls")),
                "null content without tool_calls: {m:?}"
            );
        }
    }

    /// Property 4: OpenRouter never sends `reasoning_effort`; its
    /// `reasoning` object uses only the documented keys.
    #[test]
    fn openrouter_never_sends_reasoning_effort(req in request()) {
        let mut dp = Map::new();
        dp.insert("provider_type".to_string(), json!("openrouter"));
        let encoded = OpenRouterAdapter::new().encode_request(&req, &req.model, &dp);
        prop_assert!(
            !encoded.contains_key("reasoning_effort"),
            "reasoning_effort leaked into OpenRouter body"
        );
        if let Some(r) = encoded.get("reasoning") {
            let obj = r.as_object().expect("reasoning must be an object");
            for k in obj.keys() {
                prop_assert!(
                    matches!(k.as_str(), "effort" | "max_tokens" | "enabled" | "exclude"),
                    "invalid reasoning key: {k}"
                );
            }
        }
    }

    /// Property 5: OpenRouter uses max_completion_tokens, never max_tokens.
    #[test]
    fn openrouter_uses_max_completion_tokens(req in request()) {
        let encoded = OpenRouterAdapter::new().encode_request(&req, &req.model, &Map::new());
        prop_assert!(
            !encoded.contains_key("max_tokens"),
            "max_tokens should be renamed to max_completion_tokens"
        );
    }
}

// -- Property 7: builtin tool translation -----------------------------------

fn builtin_config() -> BoxedStrategy<Map<String, Value>> {
    let key = prop::sample::select(vec![
        "max_uses",
        "allowed_domains",
        "blocked_domains",
        "user_location",
        "search_context_size",
    ]);
    let vint = (1i64..=20).prop_map(|i| json!(i));
    let vlist = prop::collection::vec(text(1, 50), 0..=3).prop_map(|l| json!(l));
    let vsize = prop::sample::select(vec!["low", "medium", "high"]).prop_map(|s| json!(s));
    let vloc = prop::collection::hash_map(
        prop::sample::select(vec!["type", "city", "country"]),
        text(1, 30),
        0..=3,
    )
    .prop_map(|m| json!(m));
    let val = prop_oneof![vint, vlist, vsize, vloc].boxed();
    prop::collection::vec((key, val), 0..=3)
        .prop_map(|pairs| pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
        .boxed()
}

fn builtin_tool() -> impl Strategy<Value = ir::Tool> {
    proptest::option::of(builtin_config()).prop_map(|builtin_config| {
        let mut parameters_json_schema = Map::new();
        parameters_json_schema.insert("type".to_string(), json!("object"));
        ir::Tool {
            name: "web_search".to_string(),
            description: String::new(),
            parameters_json_schema,
            builtin: Some("web_search".to_string()),
            builtin_config,
            ..Default::default()
        }
    })
}

fn builtin_req(t: ir::Tool) -> ir::Request {
    ir::Request {
        model: "m".to_string(),
        messages: vec![ir::Message {
            role: ir::Role::User,
            parts: vec![ir::Part::Text(ir::TextPart {
                text: "hi".to_string(),
                cache_control: None,
            })],
        }],
        tools: vec![t],
        ..Default::default()
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(50))]

    /// Property 7a: a web_search builtin survives the Anthropic wire
    /// round-trip with the builtin flag intact — never as a function tool.
    #[test]
    fn builtin_tool_decode_encode_preserves_builtin(t in builtin_tool()) {
        let req = builtin_req(t.clone());
        let body = AnthropicAdapter::new().encode_request(&req, "claude-x", &Map::new());
        let Some(tools) = body.get("tools").and_then(Value::as_array) else {
            prop_assert!(t.builtin.is_none(), "builtin dropped from Anthropic encode");
            return Ok(());
        };
        if tools.is_empty() {
            prop_assert!(t.builtin.is_none(), "builtin dropped from Anthropic encode");
            return Ok(());
        }

        let mut dbody = Map::new();
        dbody.insert("model".to_string(), json!("claude-x"));
        dbody.insert("max_tokens".to_string(), json!(64));
        dbody.insert(
            "messages".to_string(),
            json!([{"role": "user", "content": "hi"}]),
        );
        dbody.insert("tools".to_string(), Value::Array(tools.clone()));
        let decoded = am::decode_request(&dbody).expect("anthropic decode failed");

        prop_assert_eq!(decoded.tools.len(), 1);
        prop_assert_eq!(decoded.tools[0].builtin.as_deref(), Some("web_search"));
        // The config subset the surface understands survives the round-trip.
        for k in ["max_uses", "allowed_domains", "blocked_domains", "user_location"] {
            if let Some(v) = t.builtin_config.as_ref().and_then(|c| c.get(k)) {
                let cfg = decoded.tools[0]
                    .builtin_config
                    .as_ref()
                    .expect("builtin_config lost in round-trip");
                prop_assert_eq!(cfg.get(k), Some(v), "config key {} lost", k);
            }
        }
    }

    /// Property 7b: a builtin tool never renders as a `type: "function"`
    /// entry on any provider — hostable surfaces render their native shape.
    #[test]
    fn builtin_tool_never_renders_as_function(t in builtin_tool()) {
        let req = builtin_req(t.clone());

        let a_body = AnthropicAdapter::new().encode_request(&req, "claude-x", &Map::new());
        for entry in a_body.get("tools").and_then(Value::as_array).into_iter().flatten() {
            prop_assert!(
                entry.get("type") != Some(&json!("function")),
                "Anthropic: {entry}"
            );
        }

        let g_body = GeminiAdapter::new().encode_request(&req, "gemini-x", &Map::new());
        for entry in g_body.get("tools").and_then(Value::as_array).into_iter().flatten() {
            let has_fdecl = entry
                .as_object()
                .is_some_and(|o| o.contains_key("functionDeclarations"));
            prop_assert!(!has_fdecl, "Gemini: {entry}");
        }

        let mut dp = Map::new();
        dp.insert("drop_params".to_string(), json!(true));
        let o_body = OpenAIAdapter::new().encode_request(&req, "gpt-x", &dp);
        prop_assert!(
            !o_body.contains_key("tools"),
            "OpenAI chat: {:?}",
            o_body.get("tools")
        );

        let or_body = OpenRouterAdapter::new().encode_request(&req, "openai/gpt-x", &Map::new());
        for entry in or_body.get("tools").and_then(Value::as_array).into_iter().flatten() {
            prop_assert!(
                entry.get("type") != Some(&json!("function")),
                "OpenRouter: {entry}"
            );
            prop_assert_eq!(entry.get("type"), Some(&json!("openrouter:web_search")));
        }
    }

    /// Property 7c: the Responses surface decodes web_search back to the
    /// same builtin IR tool.
    #[test]
    fn builtin_tool_responses_wire_roundtrip(t in builtin_tool()) {
        let cfg = t.builtin_config.clone().unwrap_or_default();
        let mut tool_def = Map::new();
        tool_def.insert("type".to_string(), json!("web_search"));
        if let Some(v) = cfg.get("search_context_size") {
            tool_def.insert("search_context_size".to_string(), v.clone());
        }
        if let Some(v) = cfg.get("user_location") {
            tool_def.insert("user_location".to_string(), v.clone());
        }
        let mut filters = Map::new();
        for k in ["allowed_domains", "blocked_domains"] {
            if let Some(v) = cfg.get(k) {
                filters.insert(k.to_string(), v.clone());
            }
        }
        if !filters.is_empty() {
            tool_def.insert("filters".to_string(), Value::Object(filters));
        }

        let mut body = Map::new();
        body.insert("model".to_string(), json!("gpt-5"));
        body.insert(
            "input".to_string(),
            json!([{"type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": "hi"}]}]),
        );
        body.insert(
            "tools".to_string(),
            Value::Array(vec![Value::Object(tool_def)]),
        );
        let decoded = orp::decode_request(&body, None).expect("responses decode failed");

        prop_assert_eq!(decoded.tools.len(), 1);
        prop_assert_eq!(decoded.tools[0].builtin.as_deref(), Some("web_search"));
        prop_assert_eq!(&decoded.tools[0].name, "web_search");
    }
}
