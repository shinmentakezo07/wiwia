//! Port of `wiwi/wire/openai_completions.py` — the legacy OpenAI
//! `POST /v1/completions` dialect: a bare `prompt` in, `choices[].text` out.
//!
//! Refusals are deliberate and loud: `logprobs`, `best_of > 1`, `echo`,
//! `suffix` and a token-id prompt have no IR representation, and silently
//! dropping a parameter the caller sent is the failure class `UPDATE.md`
//! exists to record.

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::translation as tr;
use wiwi_streaming::deltas as dl;
use wiwi_streaming::machine::explain_encoder;
use wiwi_streaming::sse::sse_frame;

use crate::common::{max_token_cap, DialectError};

const KNOWN_KEYS: &[&str] = &[
    "model",
    "prompt",
    "suffix",
    "max_tokens",
    "max_completion_tokens",
    "temperature",
    "top_p",
    "stop",
    "seed",
    "n",
    "stream",
    "stream_options",
];

/// The legacy wire's own passthrough scalars. Deliberately NOT the Chat
/// table: the two surfaces spell some names with different types —
/// `logprobs` is an integer 0-5 here and a boolean on Chat — and a shared
/// table would have typed a legitimate value wrong (AUDIT #629).
pub const TYPED_PASSTHROUGH: tr::TypedPassthroughTable = &[
    ("user", tr::wire_str),
    ("frequency_penalty", tr::wire_number),
    ("presence_penalty", tr::wire_number),
    ("logit_bias", tr::wire_number_map),
];

/// Resolve the wire `prompt` to the text of one user turn.
pub fn prompt_text(body: &Map<String, Value>) -> Result<String, DialectError> {
    let prompt = body.get("prompt").unwrap_or(&Value::Null);
    match prompt {
        Value::Null => Err(DialectError("'prompt' is required".to_string())),
        Value::String(s) => Ok(s.clone()),
        Value::Array(items) => {
            if items.is_empty() {
                return Ok(String::new());
            }
            if !items.iter().all(Value::is_string) {
                return Err(DialectError(
                    "token-id prompts are not supported; send 'prompt' as a string".to_string(),
                ));
            }
            if items.len() > 1 {
                return Err(DialectError(
                    "'prompt' may hold at most one string (multi-prompt is unsupported)"
                        .to_string(),
                ));
            }
            Ok(items[0].as_str().unwrap_or("").to_string())
        }
        _ => Err(DialectError("'prompt' must be a string".to_string())),
    }
}

/// Port of `decode_request`.
pub fn decode_request(body: &Map<String, Value>) -> Result<ir::Request, DialectError> {
    let model = match body.get("model") {
        Some(Value::String(m)) if !m.is_empty() => m.clone(),
        _ => return Err(DialectError("'model' is required".to_string())),
    };
    if let Some(n) = body.get("n") {
        if !(n.is_null() || n.as_f64() == Some(1.0) || *n == Value::Bool(true)) {
            return Err(DialectError(
                "'n' must be 1 (multiple choices unsupported)".to_string(),
            ));
        }
    }
    for key in ["logprobs", "echo"] {
        // `false` is the DEFAULT for both fields: only a truthy request is
        // genuinely unsupported.
        match body.get(key) {
            None | Some(Value::Null) | Some(Value::Bool(false)) => {}
            Some(Value::Number(n)) if n.as_f64() == Some(0.0) => {}
            _ => {
                return Err(DialectError(format!(
                    "'{key}' is not supported on this surface"
                )))
            }
        }
    }
    let raw_best_of = body.get("best_of");
    let best_of = raw_best_of.and_then(ir::coerce_int);
    if best_of.is_some_and(|b| b > 1) {
        return Err(DialectError(
            "'best_of' must be 1 (unsupported on this surface)".to_string(),
        ));
    }
    if best_of.is_none() && raw_best_of.is_some_and(|v| !v.is_null()) {
        return Err(DialectError("'best_of' must be an integer".to_string()));
    }
    let text = prompt_text(body)?;
    if body
        .get("suffix")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return Err(DialectError(
            "'suffix' is not supported on this surface".to_string(),
        ));
    }
    let gen_params = ir::GenParams {
        temperature: tr::coerce_float(body.get("temperature").unwrap_or(&Value::Null)),
        top_p: tr::coerce_float(body.get("top_p").unwrap_or(&Value::Null)),
        max_tokens: max_token_cap(body)?,
        stop: crate::common::stop_list(body.get("stop").unwrap_or(&Value::Null)),
        seed: ir::coerce_int(body.get("seed").unwrap_or(&Value::Null)),
        ..Default::default()
    };
    let stream_opts = body.get("stream_options").and_then(Value::as_object);
    Ok(ir::Request {
        model,
        messages: vec![ir::Message {
            role: ir::Role::User,
            parts: vec![ir::Part::Text(ir::TextPart {
                text,
                cache_control: None,
            })],
        }],
        gen_params,
        stream: tr::wire_bool(body.get("stream").unwrap_or(&Value::Null)),
        stream_options_include_usage: stream_options_include_usage(stream_opts),
        extras: tr::drop_malformed(tr::carry_extras(body, KNOWN_KEYS), TYPED_PASSTHROUGH),
        ..Default::default()
    })
}

/// Unix seconds (`int(time.time())`).
fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn stream_options_include_usage(stream_opts: Option<&Map<String, Value>>) -> bool {
    stream_opts
        .and_then(|m| m.get("include_usage"))
        .map(tr::wire_bool)
        .unwrap_or(false)
}

/// Port of `encode_response` — `choices[].text` plus usage.
///
/// Tool calls are dropped and the finish reason forced to `"stop"`: this
/// dialect has no tool protocol.
pub fn encode_response(turn: &ir::AssistantTurn, model: &str, req_id: &str) -> Map<String, Value> {
    let mut finish = tr::ir_to_openai_finish_typed(turn.stop_reason);
    if !turn.tool_calls.is_empty() || finish == "tool_calls" {
        finish = "stop";
    }
    let u = &turn.usage;
    let prompt_incl = tr::inclusive_prompt(u.prompt_tokens, u.cached_tokens, u.cached_in_prompt);
    let mut body = Map::new();
    body.insert("id".to_string(), json!(format!("cmpl-{req_id}")));
    body.insert("object".to_string(), json!("text_completion"));
    body.insert("created".to_string(), json!(now_unix()));
    body.insert("model".to_string(), json!(model));
    body.insert(
        "choices".to_string(),
        json!([{"index": 0, "text": turn.text, "logprobs": null, "finish_reason": finish}]),
    );
    body.insert(
        "usage".to_string(),
        json!({
            "prompt_tokens": prompt_incl,
            "completion_tokens": u.completion_tokens,
            "total_tokens": prompt_incl + u.completion_tokens,
        }),
    );
    body
}

/// Port of `CompletionStreamEncoder` — IR deltas → `text_completion` SSE.
pub struct CompletionStreamEncoder {
    model: String,
    req_id: String,
    include_usage: bool,
    usage: Option<dl::UsageFinal>,
    stop: ir::StopReason,
    suppressed_tool: bool,
    created: i64,
}

impl CompletionStreamEncoder {
    pub fn new(model: impl Into<String>, req_id: impl Into<String>, include_usage: bool) -> Self {
        CompletionStreamEncoder {
            model: model.into(),
            req_id: req_id.into(),
            include_usage,
            usage: None,
            stop: ir::StopReason::Stop,
            suppressed_tool: false,
            created: now_unix(),
        }
    }

    fn shell(&self, text: &str, finish: Option<&str>) -> Vec<u8> {
        let chunk = json!({
            "id": format!("cmpl-{}", self.req_id),
            "object": "text_completion",
            "created": self.created,
            "model": self.model,
            "choices": [{"index": 0, "text": text, "finish_reason": finish}],
        });
        sse_frame("", &serde_json::to_vec(&chunk).unwrap_or_default(), None)
    }

    /// Port of `feed`.
    pub fn feed(&mut self, d: &dl::IRStreamDelta) -> Option<Vec<u8>> {
        match d {
            dl::IRStreamDelta::StreamStart(_) => Some(self.shell("", None)),
            dl::IRStreamDelta::TextDelta(t) => Some(self.shell(&t.text, None)),
            dl::IRStreamDelta::ToolCallOpen(_) | dl::IRStreamDelta::ToolCallArgsDelta(_) => {
                self.suppressed_tool = true;
                None
            }
            dl::IRStreamDelta::ToolCallClose(_) => None,
            dl::IRStreamDelta::UsageFinal(u) => {
                self.usage = Some(u.clone());
                None
            }
            dl::IRStreamDelta::Finish(f) => {
                self.stop = f.stop_reason.unwrap_or(ir::StopReason::Stop);
                None // emitted by final_frame()
            }
            dl::IRStreamDelta::StreamError(e) => {
                let etype = dl::stream_error_type(e);
                let err = json!({"error": {"message": e.message, "type": etype, "code": etype}});
                Some(sse_frame(
                    "",
                    &serde_json::to_vec(&err).unwrap_or_default(),
                    None,
                ))
            }
            _ => None,
        }
    }

    pub fn explain(&self) -> String {
        explain_encoder(None, &[], 0, 0, 0, self.usage.is_some())
    }

    /// Port of `final_frame`.
    pub fn final_frame(
        &mut self,
        usage: Option<dl::UsageFinal>,
        stop: Option<ir::StopReason>,
    ) -> Vec<u8> {
        let u = usage.or_else(|| self.usage.clone()).unwrap_or_default();
        let mut stop = stop.unwrap_or(self.stop);
        if self.suppressed_tool || tr::ir_to_openai_finish_typed(stop) == "tool_calls" {
            stop = ir::StopReason::Stop;
        }
        let finish = tr::ir_to_openai_finish_typed(stop);
        let mut out = self.shell("", Some(finish));
        if self.include_usage {
            let prompt_incl = tr::inclusive_prompt(u.prompt, u.cached, u.cached_in_prompt);
            let chunk = json!({
                "id": format!("cmpl-{}", self.req_id),
                "object": "text_completion",
                "created": self.created,
                "model": self.model,
                "choices": [],
                "usage": {
                    "prompt_tokens": prompt_incl,
                    "completion_tokens": u.output,
                    "total_tokens": prompt_incl + u.output,
                },
            });
            out.extend(sse_frame(
                "",
                &serde_json::to_vec(&chunk).unwrap_or_default(),
                None,
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn a_bare_prompt_becomes_one_user_turn() {
        let req = decode_request(&body(json!({"model": "g", "prompt": "hi"}))).unwrap();
        assert_eq!(req.messages.len(), 1);
        assert!(matches!(req.messages[0].role, ir::Role::User));
        match &req.messages[0].parts[0] {
            ir::Part::Text(t) => assert_eq!(t.text, "hi"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn logprobs_and_echo_accept_false_zero_and_null_only() {
        for v in [json!(0), json!(0.0), json!(false), json!(null)] {
            assert!(
                decode_request(&body(
                    json!({"model": "g", "prompt": "hi", "logprobs": v, "echo": v})
                ))
                .is_ok(),
                "{v}"
            );
        }
        for v in [json!(1), json!(true), json!("false"), json!("0")] {
            assert!(
                decode_request(&body(json!({"model": "g", "prompt": "hi", "logprobs": v})))
                    .is_err(),
                "{v}"
            );
        }
    }

    #[test]
    fn unsupported_parameters_are_refused_loudly() {
        for (extra, needle) in [
            (json!({"logprobs": 2}), "logprobs"),
            (json!({"echo": true}), "echo"),
            (json!({"best_of": 2}), "best_of"),
            (json!({"suffix": "x"}), "suffix"),
            (json!({"n": 2}), "n"),
        ] {
            let mut v = json!({"model": "g", "prompt": "hi"});
            for (k, val) in extra.as_object().unwrap() {
                v[k] = val.clone();
            }
            let err = decode_request(&body(v)).unwrap_err();
            assert!(err.0.contains(needle), "{}", err.0);
        }
        // `false`-valued no-ops are accepted.
        assert!(decode_request(&body(
            json!({"model": "g", "prompt": "hi", "logprobs": false, "echo": false})
        ))
        .is_ok());
        // A token-id prompt is refused.
        assert!(decode_request(&body(json!({"model": "g", "prompt": [1, 2]}))).is_err());
        // Multi-prompt is refused; a one-element list is accepted.
        assert!(decode_request(&body(json!({"model": "g", "prompt": ["a", "b"]}))).is_err());
        assert!(decode_request(&body(json!({"model": "g", "prompt": ["a"]}))).is_ok());
    }

    #[test]
    fn max_completion_tokens_is_the_alias() {
        let req = decode_request(&body(
            json!({"model": "g", "prompt": "x", "max_completion_tokens": 7}),
        ))
        .unwrap();
        assert_eq!(req.gen_params.max_tokens, Some(7));
        let req =
            decode_request(&body(json!({"model": "g", "prompt": "x", "max_tokens": 0}))).unwrap();
        assert_eq!(req.gen_params.max_tokens, Some(0));
    }

    #[test]
    fn encode_drops_tools_and_rebases_the_prompt() {
        let turn = ir::AssistantTurn {
            text: "done".into(),
            tool_calls: vec![ir::ToolUsePart {
                name: "f".into(),
                ..Default::default()
            }],
            stop_reason: ir::StopReason::ToolCall,
            usage: ir::Usage {
                prompt_tokens: 10,
                cached_tokens: 4,
                completion_tokens: 3,
                cached_in_prompt: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };
        let out = encode_response(&turn, "m", "r1");
        assert_eq!(out["choices"][0]["finish_reason"], json!("stop"));
        assert_eq!(out["usage"]["prompt_tokens"], json!(14));
        assert_eq!(out["usage"]["total_tokens"], json!(17));
        assert_eq!(out["object"], json!("text_completion"));
    }

    #[test]
    fn stream_emits_text_and_a_usage_tail_only_when_asked() {
        let mut enc = CompletionStreamEncoder::new("m", "r", true);
        assert!(enc
            .feed(&dl::IRStreamDelta::StreamStart(Default::default()))
            .is_some());
        let frame = enc
            .feed(&dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "hi".into(),
            }))
            .unwrap();
        let text = String::from_utf8(frame).unwrap();
        assert!(text.contains("\"text\":\"hi\""), "{text}");
        assert!(enc
            .feed(&dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "why".into(),
                ..Default::default()
            }))
            .is_none());
        let tail = enc.final_frame(
            Some(dl::UsageFinal {
                prompt: 2,
                output: 1,
                ..Default::default()
            }),
            Some(ir::StopReason::Stop),
        );
        let tail = String::from_utf8(tail).unwrap();
        assert!(tail.contains("\"finish_reason\":\"stop\""), "{tail}");
        assert!(tail.contains("\"usage\""), "{tail}");
        assert_eq!(tail.matches("data:").count(), 2, "{tail}");

        let mut quiet = CompletionStreamEncoder::new("m", "r", false);
        let tail = String::from_utf8(quiet.final_frame(None, None)).unwrap();
        assert!(!tail.contains("usage"), "{tail}");
    }

    #[test]
    fn typed_passthrough_is_filtered_and_valid_values_ride() {
        let req = decode_request(&body(json!({
            "model": "g",
            "prompt": "hi",
            "user": 7,
            "frequency_penalty": "x",
            "logit_bias": {"1": "x"},
            "zqx": 3
        })))
        .unwrap();
        for field in ["user", "frequency_penalty", "logit_bias"] {
            assert!(!req.extras.contains_key(field), "{field}");
        }
        assert_eq!(req.extras.get("zqx"), Some(&json!(3)));

        let req = decode_request(&body(json!({
            "model": "g",
            "prompt": "hi",
            "user": "u",
            "frequency_penalty": 0.5,
            "logit_bias": {"1": -2}
        })))
        .unwrap();
        for field in ["user", "frequency_penalty", "logit_bias"] {
            assert!(req.extras.contains_key(field), "{field}");
        }
    }

    #[test]
    fn output_token_cap_has_a_range() {
        let err = decode_request(&body(json!({
            "model": "g", "prompt": "x", "max_tokens": -1
        })))
        .unwrap_err();
        assert!(err.0.contains("must not be negative"), "{}", err.0);
        let err = decode_request(&body(json!({
            "model": "g", "prompt": "x", "max_completion_tokens": 2147483648i64
        })))
        .unwrap_err();
        assert!(err.0.contains("must be no greater than"), "{}", err.0);
        let req = decode_request(&body(json!({
            "model": "g", "prompt": "x", "max_tokens": 0
        })))
        .unwrap();
        assert_eq!(req.gen_params.max_tokens, Some(0));
    }
}
