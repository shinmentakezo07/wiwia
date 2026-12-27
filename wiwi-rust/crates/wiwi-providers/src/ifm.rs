//! Port of `wiwi/providers/ifm.py` — IFM (MBZUAI Institute of Foundation
//! Models) request shaping.
//!
//! The hosted API is OpenAI Chat Completions compatible, but the K2 Horizon /
//! Jais 3 chat templates impose four requirements a plain OpenAI-shaped body
//! does not satisfy: `reasoning_content` replayed on every assistant turn,
//! string-only message content, `reasoning_effort` inside
//! `chat_template_kwargs`, and a stable `X-Session-ID`.

use std::collections::BTreeSet;

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const IFM_BASE_URL: &str = "https://api.ifm.ai/v1";

/// The only levels the hosted API documents. `high` is its default.
pub const IFM_EFFORTS: &[&str] = &["low", "medium", "high"];
pub const IFM_DEFAULT_EFFORT: &str = "high";

/// IFM caps `stop` at four sequences.
pub const IFM_MAX_STOP: usize = 4;

/// OpenAI-platform parameters the OpenAI adapter forwards from client extras
/// that IFM documents none of.
pub const UNSUPPORTED_PLATFORM_PARAMS: &[&str] = &[
    "prompt_cache_key",
    "safety_identifier",
    "store",
    "verbosity",
    "web_search_options",
    "prediction",
    "modalities",
    "audio",
    "logit_bias",
    "service_tier",
    "metadata",
    "user",
];

/// The OpenAI-platform keys the adapter strips from the body.
pub fn unsupported_platform_params() -> &'static [&'static str] {
    UNSUPPORTED_PLATFORM_PARAMS
}

/// Map any dialect's effort spelling onto an IFM level, or None.
pub fn normalize_reasoning_effort(effort: Option<&str>) -> Option<&'static str> {
    let effort = effort?.trim().to_lowercase();
    Some(match effort.as_str() {
        "minimal" | "low" => "low",
        "medium" => "medium",
        "high" | "xhigh" | "max" => "high",
        _ => return None,
    })
}

/// Flatten a Chat Completions content value to IFM's string form.
/// Returns `(text, dropped_part_types)`.
pub fn flatten_content(content: &Value) -> (String, BTreeSet<String>) {
    let mut dropped: BTreeSet<String> = BTreeSet::new();
    match content {
        Value::String(s) => (s.clone(), dropped),
        Value::Array(parts) => {
            let mut texts = String::new();
            for part in parts {
                match part {
                    Value::String(s) => texts.push_str(s),
                    Value::Object(obj) => {
                        let ptype = obj.get("type");
                        if ptype.and_then(Value::as_str) == Some("text") {
                            match obj.get("text").and_then(Value::as_str) {
                                Some(t) => texts.push_str(t),
                                None => {
                                    dropped.insert("text".to_string());
                                }
                            }
                            continue;
                        }
                        match ptype {
                            Some(Value::String(t)) if !t.is_empty() => {
                                dropped.insert(t.clone());
                            }
                            Some(Value::Bool(true)) => {
                                dropped.insert("True".to_string());
                            }
                            Some(Value::Number(n)) if n.as_f64() != Some(0.0) => {
                                dropped.insert(n.to_string());
                            }
                            _ => {
                                dropped.insert("non-text".to_string());
                            }
                        }
                    }
                    _ => {
                        dropped.insert("non-text".to_string());
                    }
                }
            }
            (texts, dropped)
        }
        _ => ("".to_string(), BTreeSet::from(["non-text".to_string()])),
    }
}

/// Make a Chat Completions message list legal for IFM, in place.
pub fn shape_messages(messages: &mut [Value], warnings: &mut Vec<String>) {
    let mut dropped: BTreeSet<String> = BTreeSet::new();
    for m in messages.iter_mut() {
        let Some(m) = m.as_object_mut() else { continue };
        match m.get("content") {
            None | Some(Value::Null) => {
                m.insert("content".to_string(), Value::String(String::new()));
            }
            Some(Value::String(_)) => {}
            Some(other) => {
                let (text, kinds) = flatten_content(other);
                m.insert("content".to_string(), Value::String(text));
                dropped.extend(kinds);
            }
        }
        if m.get("role").and_then(Value::as_str) == Some("assistant") {
            let has_reasoning = m
                .get("reasoning_content")
                .map(Value::is_string)
                .unwrap_or(false);
            if !has_reasoning {
                m.insert(
                    "reasoning_content".to_string(),
                    Value::String(String::new()),
                );
            }
        }
    }
    if !dropped.is_empty() {
        warnings.push(format!(
            "IFM accepts text content only: dropped {} content part(s)",
            dropped.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
}

/// Derive the `X-Session-ID` value for this conversation.
pub fn conversation_session_id(
    messages: &[Value],
    model_id: &str,
    provided: Option<&str>,
) -> String {
    if let Some(p) = provided.map(str::trim).filter(|p| !p.is_empty()) {
        return p.chars().take(128).collect();
    }
    let mut digest = Sha256::new();
    digest.update(model_id.as_bytes());
    for m in messages {
        let Some(m) = m.as_object() else { continue };
        let role = match m.get("role").and_then(Value::as_str) {
            Some("system") => "system",
            Some("user") => "user",
            _ => continue,
        };
        digest.update([0u8]);
        digest.update(role.as_bytes());
        let content = match m.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        digest.update(content.as_bytes());
        if role == "user" {
            break;
        }
    }
    let hex = digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    format!("conv_{}", &hex[..24])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dropped_uses_python_str_for_truthy_non_string_types() {
        let (_t, dropped) = flatten_content(&json!([
            {"type": 5, "text": "x"},
            {"type": true},
            {"type": 0},
            {"type": false},
            {"type": null},
            {"type": ""}
        ]));
        let names: Vec<&str> = dropped.iter().map(String::as_str).collect();
        assert_eq!(names, vec!["5", "True", "non-text"]);
    }

    #[test]
    fn efforts_are_folded_onto_three_levels() {
        assert_eq!(normalize_reasoning_effort(Some("minimal")), Some("low"));
        assert_eq!(normalize_reasoning_effort(Some("xhigh")), Some("high"));
        assert_eq!(normalize_reasoning_effort(Some("MAX")), Some("high"));
        assert_eq!(normalize_reasoning_effort(Some("none")), None);
        assert_eq!(normalize_reasoning_effort(Some("turbo")), None);
        assert_eq!(normalize_reasoning_effort(None), None);
    }

    #[test]
    fn content_is_flattened_and_drops_are_reported() {
        let (text, dropped) = flatten_content(&json!([
            {"type": "text", "text": "a"},
            {"type": "image_url", "image_url": {"url": "x"}},
            "b"
        ]));
        assert_eq!(text, "ab");
        assert!(dropped.contains("image_url"));
    }

    #[test]
    fn shape_messages_pads_reasoning_and_content() {
        let mut messages = vec![
            json!({"role": "assistant", "content": null}),
            json!({"role": "user", "content": [{"type": "text", "text": "hi"},
                                                {"type": "image_url"}]}),
        ];
        let mut warnings = Vec::new();
        shape_messages(&mut messages, &mut warnings);
        assert_eq!(messages[0]["content"], json!(""));
        assert_eq!(messages[0]["reasoning_content"], json!(""));
        assert_eq!(messages[1]["content"], json!("hi"));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("image_url"));
    }

    #[test]
    fn session_id_prefers_a_client_value_and_is_stable_otherwise() {
        let messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "yo"}),
        ];
        let a = conversation_session_id(&messages, "m", None);
        assert!(a.starts_with("conv_"));
        assert_eq!(a.len(), 5 + 24);
        // Later turns append; the prefix does not move.
        let mut grown = messages.clone();
        grown.push(json!({"role": "user", "content": "more"}));
        assert_eq!(a, conversation_session_id(&grown, "m", None));
        assert_eq!(
            conversation_session_id(&messages, "m", Some("client-1")),
            "client-1"
        );
    }
}
