//! Decode side of the legacy OpenAI Completions dialect.

use serde_json::{Map, Value};

use wiwi_ir as ir;
use wiwi_ir::translation as tr;

use crate::common::{
    check_single_choice, max_token_cap, non_empty_str, required_model, stop_list,
    stream_include_usage, DialectError,
};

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
    let model = required_model(body)?.to_string();
    check_single_choice(body)?;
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
    if non_empty_str(body.get("suffix")).is_some() {
        return Err(DialectError(
            "'suffix' is not supported on this surface".to_string(),
        ));
    }
    let gen_params = ir::GenParams {
        temperature: tr::coerce_float(body.get("temperature").unwrap_or(&Value::Null)),
        top_p: tr::coerce_float(body.get("top_p").unwrap_or(&Value::Null)),
        max_tokens: max_token_cap(body)?,
        stop: stop_list(body.get("stop").unwrap_or(&Value::Null)),
        seed: ir::coerce_int(body.get("seed").unwrap_or(&Value::Null)),
        ..Default::default()
    };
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
        stream_options_include_usage: stream_include_usage(body),
        extras: tr::drop_malformed(tr::carry_extras(body, KNOWN_KEYS), TYPED_PASSTHROUGH),
        ..Default::default()
    })
}
