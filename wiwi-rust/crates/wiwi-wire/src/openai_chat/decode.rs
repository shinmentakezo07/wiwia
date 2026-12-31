//! Decode side of the Chat Completions dialect.

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::translation as tr;

use crate::common::{legacy_call_id, max_token_cap, stop_list, str_or_empty, DialectError};

use super::helpers::{data_url, py_str, role_of};

/// The keys the codec models. `functions`/`function_call` are the legacy
/// spellings of `tools`/`tool_choice` and are decoded into them — keeping
/// them here stops the OpenAI adapter forwarding a second, conflicting tool
/// declaration upstream (round 213).
pub const KNOWN_KEYS: &[&str] = &[
    "model",
    "messages",
    "tools",
    "functions",
    "function_call",
    "tool_choice",
    "temperature",
    "top_p",
    "top_k",
    "max_tokens",
    "max_completion_tokens",
    "stop",
    "seed",
    "n",
    "stream",
    "stream_options",
    "response_format",
    "parallel_tool_calls",
    "reasoning_effort",
];

/// Fields the surface knows and forwards without modelling, each with the
/// type the OpenAI wire defines for it. A value of the wrong type is dropped
/// like a malformed modelled param (None-drop) instead of riding to the
/// upstream verbatim (AUDIT #629). Only fields whose *absent* form is the
/// wire's documented default are listed.
pub const TYPED_PASSTHROUGH: tr::TypedPassthroughTable = &[
    ("user", tr::wire_str),
    ("service_tier", tr::wire_str),
    ("safety_identifier", tr::wire_str),
    ("prompt_cache_key", tr::wire_str),
    ("prompt_cache_retention", tr::wire_str),
    ("verbosity", tr::wire_str),
    ("store", tr::wire_bool_ok),
    ("logprobs", tr::wire_bool_ok),
    ("top_logprobs", tr::wire_int),
    ("frequency_penalty", tr::wire_number),
    ("presence_penalty", tr::wire_number),
    ("logit_bias", tr::wire_number_map),
    ("metadata", tr::wire_str_map),
    ("modalities", tr::wire_str_list),
    // `prediction.content` is a string OR an array of text parts, so only
    // the outer type is claimed.
    ("prediction", tr::wire_object),
    ("audio", tr::wire_object),
    ("moderation", tr::wire_object),
    ("prompt_cache_options", tr::wire_object),
    ("web_search_options", tr::wire_object),
];

/// One `content` list entry → IR parts (the Chat surface's block shapes).
fn decode_content_part(c: &Map<String, Value>, parts: &mut Vec<ir::Part>) {
    match c.get("type").and_then(Value::as_str) {
        Some("text") => {
            parts.push(ir::Part::Text(ir::TextPart {
                text: c.get("text").map(str_or_empty).unwrap_or_default(),
                cache_control: None,
            }));
        }
        Some("image_url") => {
            // Python: url = ia.get("url", "") if isinstance(ia, dict) else
            // "" — a non-dict image_url object reads as an empty url, not a
            // malformed one; only a present-but-non-string url is malformed
            // (round 238).
            let url: &str = match c.get("image_url").and_then(Value::as_object) {
                Some(o) => match o.get("url") {
                    Some(Value::String(s)) => s.as_str(),
                    Some(_) => {
                        tracing::debug!(target: super::TRACE_TARGET,
                            block_type = "image_url",
                            reason = "malformed",
                            "openai_chat_unsupported_content_block"
                        );
                        return;
                    }
                    None => "",
                },
                None => "",
            };
            if url.starts_with("data:") {
                match data_url(url, "image/png") {
                    Some((b64, mime)) => parts.push(ir::Part::Image(ir::ImagePart {
                        b64: Some(b64),
                        mime,
                        ..ir::ImagePart::new()
                    })),
                    None => tracing::debug!(target: super::TRACE_TARGET,
                        block_type = "image_url",
                        reason = "empty_data_url",
                        "openai_chat_unsupported_content_block"
                    ),
                }
            } else if !url.is_empty() {
                parts.push(ir::Part::Image(ir::ImagePart {
                    url: Some(url.to_string()),
                    ..ir::ImagePart::new()
                }));
            } else {
                tracing::debug!(target: super::TRACE_TARGET,
                    block_type = "image_url",
                    reason = "empty_url",
                    "openai_chat_unsupported_content_block"
                );
            }
        }
        Some("input_audio") => {
            let ia = c.get("input_audio").and_then(Value::as_object);
            let data = ia.and_then(|a| a.get("data")).and_then(Value::as_str);
            let Some(data) = data.filter(|d| !d.is_empty()) else {
                // Python: a non-dict input_audio object, or a payload that is
                // not a non-empty string, is malformed (round 238).
                tracing::debug!(target: super::TRACE_TARGET,
                    block_type = "input_audio",
                    reason = "malformed",
                    "openai_chat_unsupported_content_block"
                );
                return;
            };
            let fmt = ia
                .and_then(|a| a.get("format"))
                .and_then(Value::as_str)
                .filter(|f| !f.is_empty())
                .unwrap_or("wav");
            parts.push(ir::Part::Audio(ir::AudioPart {
                b64: Some(data.to_string()),
                mime: format!("audio/{fmt}"),
            }));
        }
        Some("refusal") => {
            // A content-filter refusal item: the text the model actually
            // returned. Dropping it emptied the turn on replay (round 213).
            if let Some(t) = c
                .get("refusal")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                parts.push(ir::Part::Text(ir::TextPart {
                    text: t.to_string(),
                    cache_control: None,
                }));
            }
        }
        Some("file") => {
            // The Chat surface's own outbound document form. file_data may be
            // a data URL, a remote URL, or (files API) a bare file_id.
            let Some(cf) = c.get("file").and_then(Value::as_object) else {
                // Python: a non-dict file object is malformed (round 238).
                tracing::debug!(target: super::TRACE_TARGET,
                    block_type = "file",
                    reason = "malformed",
                    "openai_chat_unsupported_content_block"
                );
                return;
            };
            if let Some(fid) = cf
                .get("file_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                parts.push(ir::Part::Document(ir::DocumentPart {
                    file_id: Some(fid.to_string()),
                    ..ir::DocumentPart::new()
                }));
                return;
            }
            let Some(fraw) = cf
                .get("file_data")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                // Python: neither file_id nor a usable payload → no_payload
                // (round 238).
                tracing::debug!(target: super::TRACE_TARGET,
                    block_type = "file",
                    reason = "no_payload",
                    "openai_chat_unsupported_content_block"
                );
                return;
            };
            if fraw.starts_with("data:") {
                match data_url(fraw, "application/pdf") {
                    Some((b64, mime)) => parts.push(ir::Part::Document(ir::DocumentPart {
                        b64: Some(b64),
                        mime,
                        ..ir::DocumentPart::new()
                    })),
                    None => tracing::debug!(target: super::TRACE_TARGET,
                        block_type = "file",
                        reason = "empty_data_url",
                        "openai_chat_unsupported_content_block"
                    ),
                }
            } else {
                parts.push(ir::Part::Document(ir::DocumentPart {
                    url: Some(fraw.to_string()),
                    ..ir::DocumentPart::new()
                }));
            }
        }
        _ => {
            // Unknown content block type: dropped before, with no trace.
            // Log it (debug, like the Responses codec's
            // ``responses_unsupported_content_block``) so a future wire
            // addition is visible instead of silently missing.
            tracing::debug!(target: super::TRACE_TARGET,
                block_type = ?c.get("type"),
                "openai_chat_unsupported_content_block"
            );
        }
    }
}

/// Decode one message's `tool_calls` entries (including the legacy
/// `function_call` synthesis) into [`ir::ToolUsePart`]s.
fn decode_tool_calls(
    tool_calls: &[Map<String, Value>],
    parts: &mut Vec<ir::Part>,
) -> Result<(), DialectError> {
    for tc in tool_calls {
        let Some(f) = tc.get("function").and_then(Value::as_object) else {
            // Python twin (round 238): a dropped entry must be visible.
            tracing::debug!(target: super::TRACE_TARGET, "openai_chat_malformed_tool_call_skipped");
            continue; // malformed tool_call: skip rather than 500 on .get
        };
        // Some OpenAI-compatible gateways emit `arguments` as a JSON OBJECT
        // rather than the spec's string; use it and keep the JSON spelling as
        // raw_args (AUDIT #124's sibling).
        let (args, raw_args) = match f.get("arguments") {
            Some(Value::Object(o)) => (
                o.clone(),
                serde_json::to_string(&Value::Object(o.clone())).unwrap_or_default(),
            ),
            Some(Value::String(s)) => (
                Map::new(),
                if s.is_empty() {
                    "{}".to_string()
                } else {
                    s.clone()
                },
            ),
            // A truthy scalar (`true`, `5`, `["a"]`) would make the parse
            // raise a TypeError in the Python; treat any non-string as
            // unparseable args rather than crashing (AUDIT #124).
            _ => (Map::new(), "{}".to_string()),
        };
        // Parse after the raw_args is resolved: a truncated JSON string gets
        // the shared repair pass, and a non-object parse becomes `{}`.
        let args = if args.is_empty() && raw_args != "{}" || args.is_empty() {
            match serde_json::from_str::<Value>(&raw_args) {
                Ok(Value::Object(o)) => o,
                Ok(_) => Map::new(),
                Err(_) => {
                    wiwi_streaming::partial_json::repair_to_object(&raw_args).unwrap_or_default()
                }
            }
        } else {
            args
        };
        let call_id = tc
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| DialectError::new("tool_call is missing 'id'"))?;
        parts.push(ir::Part::ToolUse(ir::ToolUsePart {
            id: call_id.to_string(),
            name: str_or_empty(f.get("name").unwrap_or(&Value::Null)),
            args,
            raw_args: Some(raw_args),
            builtin: None,
            block_type: ir::ToolUseBlockType::ToolUse,
            cache_control: None,
        }));
    }
    Ok(())
}

/// Port of `decode_request` — a Chat Completions body into the IR.
pub fn decode_request(body: &Map<String, Value>) -> Result<ir::Request, DialectError> {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty());
    let Some(model) = model else {
        return Err(DialectError::new("'model' is required"));
    };
    // `n` may be absent (null) or 1; anything else is unsupported.
    if let Some(n) = body.get("n") {
        if !(n.is_null() || n.as_f64() == Some(1.0) || *n == Value::Bool(true)) {
            return Err(DialectError::new(
                "'n' must be 1 (multiple choices unsupported)",
            ));
        }
    }
    let raw_messages = match body.get("messages") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        // A non-list `messages` is not iterable the way the loop needs: it
        // 500'd instead of reaching the 400 path.
        Some(_) => return Err(DialectError::new("'messages' must be a list")),
    };

    let mut messages: Vec<ir::Message> = Vec::with_capacity(raw_messages.len());
    for m in &raw_messages {
        let Some(m) = m.as_object() else {
            // Python twin (round 238): a dropped entry must be visible.
            tracing::debug!(target: super::TRACE_TARGET, "openai_chat_malformed_message_skipped");
            continue; // malformed entry: skip rather than 500 on .get
        };
        let role = role_of(m.get("role"));
        let content = m.get("content");
        let mut parts: Vec<ir::Part> = Vec::new();

        let mut tool_calls: Vec<Map<String, Value>> = match m.get("tool_calls") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|tc| tc.as_object().cloned())
                .collect(),
            _ => Vec::new(),
        };
        if role == ir::Role::Assistant && tool_calls.is_empty() {
            // Legacy single-call protocol: `function_call` replaces
            // `tool_calls` and carries no id. Synthesize the deterministic id
            // so the paired `role:"function"` reply answers this call.
            if let Some(fc) = m.get("function_call").and_then(Value::as_object) {
                if let Some(name) = fc
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty())
                {
                    let mut wrapper = Map::new();
                    wrapper.insert("id".to_string(), json!(legacy_call_id(name)));
                    wrapper.insert("function".to_string(), Value::Object(fc.clone()));
                    tool_calls.push(wrapper);
                }
            }
        }

        match content {
            Some(Value::String(s)) => parts.push(ir::Part::Text(ir::TextPart {
                text: s.clone(),
                cache_control: None,
            })),
            Some(Value::Array(items)) => {
                for c in items {
                    if let Some(co) = c.as_object() {
                        decode_content_part(co, &mut parts);
                    } else {
                        // Python twin (round 238): block_type=None.
                        tracing::debug!(target: super::TRACE_TARGET,
                            block_type = ?c.get("type"),
                            reason = "malformed",
                            "openai_chat_unsupported_content_block"
                        );
                    }
                }
            }
            _ => {}
        }

        if role == ir::Role::Assistant {
            // `message.refusal` is the message-level spelling of the same
            // content-filter text (arrives with `content: null`). It is model
            // history: without it the replayed turn reached the upstream
            // empty. Assistant-only.
            if let Some(r) = m
                .get("refusal")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
            {
                parts.push(ir::Part::Text(ir::TextPart {
                    text: r.to_string(),
                    cache_control: None,
                }));
            }
            // Reasoning models emit a separate reasoning_content field; lift
            // it into a ThinkingPart. It must be the FIRST part: Anthropic
            // extended-thinking requires the final assistant turn to begin
            // with a thinking block.
            if let Some(rc) = m
                .get("reasoning_content")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
            {
                parts.insert(
                    0,
                    ir::Part::Thinking(ir::ThinkingPart {
                        text: rc.to_string(),
                        ..Default::default()
                    }),
                );
            }
        }

        if role == ir::Role::Assistant {
            // `tool_calls` is an assistant-only field. A user/system/tool
            // message carrying one must not become a ToolUsePart in that
            // role (adapters would emit a tool_use block inside a user turn).
            decode_tool_calls(&tool_calls, &mut parts)?;
        }

        if role == ir::Role::Tool {
            // OpenAI spec: tool message content is a string. Coerce the other
            // shapes so downstream adapters never receive a list/dict.
            let mut tool_images: Vec<ir::ImagePart> = Vec::new();
            let tool_content: String = match content {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(items)) => {
                    let pieces: Vec<&str> = items
                        .iter()
                        .filter_map(|b| b.as_object())
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                        .collect();
                    for b in items {
                        let Some(b) = b.as_object() else {
                            // Python twin (round 238): block_type=None.
                            tracing::debug!(target: super::TRACE_TARGET,
                                block_type = ?b.get("type"),
                                reason = "malformed",
                                "openai_chat_unsupported_content_block"
                            );
                            continue;
                        };
                        if b.get("type").and_then(Value::as_str) != Some("image_url") {
                            continue;
                        }
                        // The same ladder as the main image_url arm (round
                        // 238): a non-dict image_url reads as empty, a
                        // present-but-non-string url is malformed.
                        let url: &str = match b.get("image_url").and_then(Value::as_object) {
                            Some(o) => match o.get("url") {
                                Some(Value::String(s)) => s.as_str(),
                                Some(_) => {
                                    tracing::debug!(target: super::TRACE_TARGET,
                                        block_type = "image_url",
                                        reason = "malformed",
                                        "openai_chat_unsupported_content_block"
                                    );
                                    continue;
                                }
                                None => "",
                            },
                            None => "",
                        };
                        if url.starts_with("data:") {
                            match data_url(url, "image/png") {
                                Some((b64, mime)) => tool_images.push(ir::ImagePart {
                                    b64: Some(b64),
                                    mime,
                                    ..ir::ImagePart::new()
                                }),
                                None => tracing::debug!(target: super::TRACE_TARGET,
                                    block_type = "image_url",
                                    reason = "empty_data_url",
                                    "openai_chat_unsupported_content_block"
                                ),
                            }
                        } else if !url.is_empty() {
                            tool_images.push(ir::ImagePart {
                                url: Some(url.to_string()),
                                ..ir::ImagePart::new()
                            });
                        } else {
                            tracing::debug!(target: super::TRACE_TARGET,
                                block_type = "image_url",
                                reason = "empty_url",
                                "openai_chat_unsupported_content_block"
                            );
                        }
                    }
                    if pieces.is_empty() {
                        serde_json::to_string(&Value::Array(items.clone())).unwrap_or_default()
                    } else {
                        pieces.join("\n")
                    }
                }
                Some(other) => py_str(other),
            };
            // A tool message with no tool_call_id cannot be correlated to the
            // call it answers (AUDIT #331).
            let tool_call_id = m
                .get("tool_call_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from)
                // Legacy `role:"function"` replies carry `name` instead of an
                // id; `_legacy_call_id` is the same derivation the assistant
                // side used, so the pair still matches.
                .or_else(|| {
                    m.get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(legacy_call_id)
                })
                .ok_or_else(|| DialectError::new("tool message is missing 'tool_call_id'"))?;
            parts = vec![ir::Part::ToolResult(ir::ToolResultPart {
                tool_use_id: tool_call_id,
                content: tool_content,
                is_error: false,
                cache_control: None,
                block_type: "tool_result".to_string(),
                images: tool_images,
                extra_blocks: Vec::new(),
            })];
        }

        if parts.is_empty() && role != ir::Role::Assistant {
            parts = vec![ir::Part::Text(ir::TextPart {
                text: String::new(),
                cache_control: None,
            })];
        }
        messages.push(ir::Message { role, parts });
    }

    // -- tools ---------------------------------------------------------------
    let raw_tools = match body.get("tools") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        // A non-list tools value (7, "oops") iterated into junk / raised; send
        // it down the 400 path instead.
        Some(_) => return Err(DialectError::new("'tools' must be a list")),
    };
    let legacy_functions = match body.get("functions") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        Some(_) => return Err(DialectError::new("'functions' must be a list")),
    };
    let mut tool_entries: Vec<Value> = raw_tools.into_iter().filter(Value::is_object).collect();
    tool_entries.extend(
        legacy_functions
            .into_iter()
            .filter(Value::is_object)
            .map(|f| json!({"type": "function", "function": f})),
    );

    let mut tools: Vec<ir::Tool> = Vec::new();
    for t in &tool_entries {
        let Some(t) = t.as_object() else { continue };
        let ttype = match t.get("type") {
            // A typeless entry is a function definition (`tools` may carry the
            // function object inline).
            None | Some(Value::Null) => "function",
            Some(Value::String(s)) => s.as_str(),
            // Python (round 238): tool_type=ttype if isinstance(ttype, str)
            // else None — a non-string type logs None, not a repr. The lookup
            // is hoisted out of the macro: a bare Value:: path inside a
            // tracing field expression resolves against the macro's own
            // tracing::field::Value trait, not serde_json's struct.
            _ => {
                let ttype = t.get("type").and_then(Value::as_str);
                tracing::debug!(target: super::TRACE_TARGET, tool_type = ?ttype, "openai_chat_unsupported_tool_skipped");
                continue;
            }
        };
        if ttype != "function" {
            tracing::debug!(target: super::TRACE_TARGET, tool_type = ttype, "openai_chat_unsupported_tool_skipped");
            continue;
        }
        let fn_ = match t.get("function").and_then(Value::as_object) {
            Some(f) => Some(f.clone()),
            // Typeless entry with the function object at the top level.
            None if t.get("name").is_some_and(Value::is_string) => Some(t.clone()),
            None => None,
        };
        let Some(fn_) = fn_ else {
            // Python twin (round 238): a dropped entry must be visible.
            tracing::debug!(target: super::TRACE_TARGET, "openai_chat_malformed_tool_skipped");
            continue;
        };
        let parameters = match fn_.get("parameters") {
            Some(Value::Object(o)) => o.clone(),
            _ => {
                let mut m = Map::new();
                m.insert("type".to_string(), json!("object"));
                m
            }
        };
        tools.push(ir::Tool {
            // An explicit JSON null passes `fn.get("name", "")` in the Python
            // (AUDIT #186): coerce at the boundary.
            name: fn_.get("name").map(str_or_empty).unwrap_or_default(),
            description: fn_.get("description").map(str_or_empty).unwrap_or_default(),
            parameters_json_schema: parameters,
            strict: tr::wire_bool_opt(fn_.get("strict").unwrap_or(&Value::Null)),
            input_examples: None,
            cache_control: None,
            builtin: None,
            builtin_config: None,
            // Chat Completions has no tool search, but a caller may still send
            // the flag (a shared tool catalog across surfaces).
            defer_loading: tr::wire_bool_opt(fn_.get("defer_loading").unwrap_or(&Value::Null)),
        });
    }

    // -- tool_choice ---------------------------------------------------------
    let tc_raw = body.get("tool_choice");
    let mut tool_choice: Option<ir::ToolChoice> = None;
    match tc_raw {
        Some(Value::String(s)) if s == "auto" => tool_choice = Some(ir::ToolChoice::Auto),
        Some(Value::String(s)) if s == "none" => tool_choice = Some(ir::ToolChoice::None),
        Some(Value::String(s)) if s == "required" => tool_choice = Some(ir::ToolChoice::Required),
        Some(Value::Object(o)) => {
            match o.get("type").and_then(Value::as_str) {
                // The object spelling of a constraint ({"type": "none"}) —
                // decoded so "no tools" cannot turn into "unconstrained"
                // (round 194).
                Some("auto") => tool_choice = Some(ir::ToolChoice::Auto),
                Some("none") => tool_choice = Some(ir::ToolChoice::None),
                Some("required") => tool_choice = Some(ir::ToolChoice::Required),
                Some("function") => {
                    if let Some(f) = o.get("function").and_then(Value::as_object) {
                        tool_choice = Some(ir::ToolChoice::Named(
                            f.get("name").map(str_or_empty).unwrap_or_default(),
                        ));
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    if tool_choice.is_none() {
        // Legacy `function_call` is `tool_choice` in the old protocol:
        // "auto" | "none" | {"name": ...}.
        match body.get("function_call") {
            Some(Value::String(s)) if s == "auto" => tool_choice = Some(ir::ToolChoice::Auto),
            Some(Value::String(s)) if s == "none" => tool_choice = Some(ir::ToolChoice::None),
            Some(Value::Object(o)) => {
                tool_choice = Some(ir::ToolChoice::Named(
                    o.get("name").map(str_or_empty).unwrap_or_default(),
                ))
            }
            _ => {}
        }
    }

    // -- generation params ---------------------------------------------------
    let raw_ptc = body.get("parallel_tool_calls");
    let mut g = ir::GenParams {
        temperature: body.get("temperature").and_then(tr::coerce_float),
        top_p: body.get("top_p").and_then(tr::coerce_float),
        max_tokens: max_token_cap(body)?,
        stop: stop_list(body.get("stop").unwrap_or(&Value::Null)),
        seed: body.get("seed").and_then(ir::coerce_int),
        n: body.get("n").and_then(ir::coerce_int).unwrap_or(1),
        parallel_tool_calls: raw_ptc.and_then(Value::as_bool),
        // OpenAI has no disable_parallel_tool_use; derive it from
        // parallel_tool_calls=false.
        disable_parallel_tool_use: match raw_ptc {
            Some(Value::Bool(false)) => Some(true),
            _ => None,
        },
        reasoning_effort: body
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(String::from),
        // Chat Completions has no top_k, but the IR models it and the other
        // three codecs decode it; leaving it out sent the parameter into
        // extras where the OpenAI adapter drops it silently.
        top_k: body.get("top_k").and_then(ir::coerce_int),
        ..Default::default()
    };
    if let Some(rf) = body.get("response_format").and_then(Value::as_object) {
        match rf.get("type").and_then(Value::as_str) {
            Some("json_object") => g.response_format = Some(ir::ResponseFormat::JsonObject),
            Some("json_schema") => {
                // A non-dict json_schema has no .get (AUDIT #100's twin): treat
                // it as an unnamed schema. The INNER schema is guarded too
                // (AUDIT #359).
                let js = rf.get("json_schema").and_then(Value::as_object);
                let inner = js
                    .and_then(|j| j.get("schema"))
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_else(|| {
                        let mut m = Map::new();
                        m.insert("type".to_string(), json!("object"));
                        m
                    });
                g.response_format = Some(ir::ResponseFormat::JsonSchema {
                    json_schema: inner,
                    name: js
                        .and_then(|j| j.get("name"))
                        .and_then(Value::as_str)
                        .map(String::from),
                    strict: tr::wire_bool_opt(
                        js.and_then(|j| j.get("strict")).unwrap_or(&Value::Null),
                    ),
                });
            }
            _ => {}
        }
    }

    let stream_opts = body.get("stream_options").and_then(Value::as_object);
    Ok(ir::Request {
        model: model.to_string(),
        messages,
        tools,
        tool_choice,
        gen_params: g,
        stream: tr::wire_bool(body.get("stream").unwrap_or(&Value::Null)),
        stream_options_include_usage: tr::wire_bool(
            stream_opts
                .and_then(|o| o.get("include_usage"))
                .unwrap_or(&Value::Null),
        ),
        extras: tr::drop_malformed(tr::carry_extras(body, KNOWN_KEYS), TYPED_PASSTHROUGH),
    })
}
