//! Port of `wiwi/wire/openai_chat.py` — the Chat Completions wire codec:
//! `/v1/chat/completions` decode + SSE encode (fsm_chat).
//!
//! Three public surfaces, mirroring the Python module:
//! * [`decode_request`] — Chat body → IR [`ir::Request`]
//! * [`ChatStreamEncoder`] — IR deltas → `chat.completion.chunk` SSE frames
//! * [`encode_response`] / [`error_body`] — a complete turn / an error, in
//!   the Chat dialect shape
//!
//! Porting notes (see the sibling `anthropic_messages` module): bodies are
//! built in the Python's key order, `Any` → [`serde_json::Value`], and the
//! Python's `_defer`/`_flush_deferred` buffering is ported verbatim because
//! it is a wire-order guarantee (prose must not land between two parallel
//! `tool_calls` fragments).

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::translation as tr;
use wiwi_streaming::deltas as dl;
use wiwi_streaming::{explain_encoder, sse_frame};

use crate::common::{legacy_call_id, max_token_cap, stop_list, str_or_empty, DialectError};

/// Cap on prose buffered while a tool call is open (AUDIT #594). Same bound
/// and same overflow policy as the sibling encoders: a model that narrates
/// around a call must not grow this without limit, and the newest content is
/// the one worth keeping.
pub const MAX_DEFERRED_CHARS: usize = 256 * 1024;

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

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Parse a `data:` URL into `(b64, mime)`. An absent media type falls back to
/// `default_mime` (`image/png` for images, `application/pdf` for documents).
fn data_url(url: &str, default_mime: &str) -> Option<(String, String)> {
    let (header, b64) = url.split_once(',')?;
    if b64.is_empty() {
        // An empty data URL payload is not an image/document: it used to
        // reach the upstream as `"data": ""` (the AUDIT #168 class).
        return None;
    }
    let raw = header.get(5..).unwrap_or("");
    let mime = raw.split(';').next().unwrap_or("");
    Some((
        b64.to_string(),
        if mime.is_empty() {
            default_mime.to_string()
        } else {
            mime.to_string()
        },
    ))
}

/// `role` → IR role. `developer` unifies to system and the legacy `function`
/// reply role to tool; anything unknown (including a non-string) becomes a
/// user message rather than being forwarded upstream (AUDIT #166).
fn role_of(raw: Option<&Value>) -> ir::Role {
    match raw.and_then(Value::as_str) {
        Some("system") | Some("developer") => ir::Role::System,
        Some("assistant") => ir::Role::Assistant,
        Some("tool") | Some("function") => ir::Role::Tool,
        _ => ir::Role::User,
    }
}

/// Python's `str(value)` for the junk shapes the tool-content arm stringifies.
fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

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
                        tracing::debug!(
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
                    None => tracing::debug!(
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
                tracing::debug!(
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
                tracing::debug!(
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
                tracing::debug!(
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
                tracing::debug!(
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
                    None => tracing::debug!(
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
            tracing::debug!(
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
            tracing::debug!("openai_chat_malformed_tool_call_skipped");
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
            tracing::debug!("openai_chat_malformed_message_skipped");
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
                        tracing::debug!(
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
                            tracing::debug!(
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
                                    tracing::debug!(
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
                                None => tracing::debug!(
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
                            tracing::debug!(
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
                tracing::debug!(tool_type = ?ttype, "openai_chat_unsupported_tool_skipped");
                continue;
            }
        };
        if ttype != "function" {
            tracing::debug!(tool_type = ttype, "openai_chat_unsupported_tool_skipped");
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
            tracing::debug!("openai_chat_malformed_tool_skipped");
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

// ---------------------------------------------------------------------------
// encode_response
// ---------------------------------------------------------------------------

/// Port of `encode_response` — one complete turn as a `chat.completion` body.
pub fn encode_response(turn: &ir::AssistantTurn, model: &str, req_id: &str) -> Map<String, Value> {
    let mut message = Map::new();
    message.insert("role".to_string(), json!("assistant"));
    message.insert(
        "content".to_string(),
        if turn.text.is_empty() {
            Value::Null
        } else {
            json!(turn.text)
        },
    );
    if let Some(refusal) = turn.refusal.as_ref().filter(|s| !s.is_empty()) {
        // Own slot, not content (AUDIT #618). The adapter mirrored the
        // refusal into text for refusal-less dialects; undo that mirror here
        // only.
        message.insert("refusal".to_string(), json!(refusal));
        if &turn.text == refusal {
            message.insert("content".to_string(), Value::Null);
        }
    }
    // A1: provider-hosted builtin calls are suppressed — the client would
    // otherwise try to execute a phantom function. Keyed on the `builtin`
    // flag, not the tool name (AUDIT #156).
    let tool_calls: Vec<&ir::ToolUsePart> = turn
        .tool_calls
        .iter()
        .filter(|t| t.builtin.is_none())
        .collect();
    if !tool_calls.is_empty() {
        message.insert(
            "tool_calls".to_string(),
            Value::Array(
                tool_calls
                    .iter()
                    .map(|t| {
                        json!({
                            "id": t.id,
                            "type": "function",
                            "function": {
                                "name": t.name,
                                // Never forward the original truncated
                                // raw_args; `args` is the repaired IR.
                                "arguments": serde_json::to_string(&Value::Object(t.args.clone()))
                                    .unwrap_or_default(),
                            }
                        })
                    })
                    .collect(),
            ),
        );
    }
    if !turn.thinking.is_empty() {
        let joined: String = turn.thinking.iter().map(|t| t.text.as_str()).collect();
        message.insert("reasoning_content".to_string(), json!(joined));
    }

    let u = &turn.usage;
    // Usage convention re-base: OpenAI totals the prompt INCLUDING cached
    // tokens, but an Anthropic-shaped upstream reports input_tokens EXCLUSIVE
    // of cache reads (cached_in_prompt=False).
    let prompt_incl = tr::inclusive_prompt(u.prompt_tokens, u.cached_tokens, u.cached_in_prompt);
    let usage = json!({
        "prompt_tokens": prompt_incl,
        "completion_tokens": u.completion_tokens,
        "total_tokens": prompt_incl + u.completion_tokens,
        "prompt_tokens_details": {"cached_tokens": u.cached_tokens},
        "completion_tokens_details": {"reasoning_tokens": u.reasoning_tokens},
    });

    let mut fr = tr::ir_to_openai_finish(turn.stop_reason.as_str());
    // A1 downgrade guard: a tool_calls finish with every call suppressed is
    // wrong.
    if fr == "tool_calls" && tool_calls.is_empty() {
        fr = "stop";
    }
    let mut choice = Map::new();
    choice.insert("index".to_string(), json!(0));
    choice.insert("message".to_string(), Value::Object(message));
    choice.insert("finish_reason".to_string(), json!(fr));
    // Per-token logprobs (AUDIT #326): emitted only when the upstream
    // actually returned them, so a response never grows a phantom field.
    if let Some(lp) = &turn.logprobs {
        choice.insert("logprobs".to_string(), Value::Object(lp.clone()));
    }
    // The matched stop sequence (AUDIT #497) rides next to the finish_reason
    // that describes it.
    if let Some(seq) = turn.stop_sequence.as_ref().filter(|s| !s.is_empty()) {
        choice.insert("stop_sequence".to_string(), json!(seq));
    }

    let mut body = Map::new();
    body.insert("id".to_string(), json!(format!("chatcmpl-{req_id}")));
    body.insert("object".to_string(), json!("chat.completion"));
    body.insert("created".to_string(), json!(now_unix()));
    body.insert("model".to_string(), json!(model));
    body.insert(
        "choices".to_string(),
        Value::Array(vec![Value::Object(choice)]),
    );
    body.insert("usage".to_string(), usage);
    body
}

/// Port of `error_body` — the OpenAI-shaped error envelope:
/// `{"error": {"message", "type", "code"}}` (`code` mirrors the type).
pub fn error_body(_status: u16, etype: &str, message: &str) -> Map<String, Value> {
    let mut error = Map::new();
    error.insert("message".to_string(), Value::String(message.to_string()));
    error.insert("type".to_string(), Value::String(etype.to_string()));
    error.insert("code".to_string(), Value::String(etype.to_string()));
    let mut body = Map::new();
    body.insert("error".to_string(), Value::Object(error));
    body
}

// ---------------------------------------------------------------------------
// ChatStreamEncoder
// ---------------------------------------------------------------------------

/// IR deltas → `chat.completion.chunk` frames (docs/CORE.md §7.2 fsm_chat).
pub struct ChatStreamEncoder {
    pub model: String,
    pub req_id: String,
    created: i64,
    /// OpenAI semantics: usage rides only in a final chunk with an EMPTY
    /// choices array, and only when the client asked for it.
    include_usage: bool,
    /// The matched stop sequence from Finish (AUDIT #497).
    stop_seq: Option<String>,
    usage: Option<dl::UsageFinal>,
    stop: String,
    /// A1 stop_reason guard: a builtin tool call was suppressed.
    #[allow(dead_code)]
    suppressed_builtin: bool,
    /// Any real (non-builtin) tool_calls frame emitted?
    saw_tool_calls: bool,
    /// Tool indices that emitted a real Open (so an ArgsDelta can be routed).
    pub tool_indices: HashSet<i64>,
    /// Indices whose Open was a suppressed builtin — their args/close are
    /// dropped by intent, not by accident.
    pub suppressed_indices: HashSet<i64>,
    /// Real client-visible calls that are OPEN. Parallel siblings open
    /// together and may close out of order, so a single "current tool" field
    /// is not enough (AUDIT #594).
    pub open_calls: BTreeSet<i64>,
    /// Prose held while a sibling call is still open.
    pub deferred: VecDeque<(String, String)>,
    pub deferred_chars: usize,
    /// `choices[0]` skeleton fields (index/delta/finish_reason).
    choice: Map<String, Value>,
}

impl ChatStreamEncoder {
    pub fn new(model: &str, req_id: &str, include_usage: bool) -> Self {
        let mut choice = Map::new();
        choice.insert("index".to_string(), json!(0));
        choice.insert("delta".to_string(), Value::Null);
        choice.insert("finish_reason".to_string(), Value::Null);
        ChatStreamEncoder {
            model: model.to_string(),
            req_id: req_id.to_string(),
            created: now_unix(),
            include_usage,
            stop_seq: None,
            usage: None,
            stop: "stop".to_string(),
            suppressed_builtin: false,
            saw_tool_calls: false,
            tool_indices: HashSet::new(),
            suppressed_indices: HashSet::new(),
            open_calls: BTreeSet::new(),
            deferred: VecDeque::new(),
            deferred_chars: 0,
            choice,
        }
    }

    /// Render a chunk body with the given `choices` value.
    fn render(&self, choices: Value) -> Vec<u8> {
        let mut chunk = Map::new();
        chunk.insert("id".to_string(), json!(format!("chatcmpl-{}", self.req_id)));
        chunk.insert("object".to_string(), json!("chat.completion.chunk"));
        chunk.insert("created".to_string(), json!(self.created));
        chunk.insert("model".to_string(), json!(self.model));
        chunk.insert("choices".to_string(), choices);
        sse_frame(
            "",
            &serde_json::to_vec(&Value::Object(chunk)).unwrap_or_default(),
            None,
        )
    }

    fn render_choice(&self) -> Vec<u8> {
        self.render(Value::Array(vec![Value::Object(self.choice.clone())]))
    }

    /// Port of `_shell` — set delta/finish_reason, drop a stale logprobs key,
    /// and frame the chunk.
    fn shell(&mut self, delta: Value, finish: Option<&str>) -> Vec<u8> {
        self.choice.insert("delta".to_string(), delta);
        self.choice.insert(
            "finish_reason".to_string(),
            finish.map(|f| json!(f)).unwrap_or(Value::Null),
        );
        // The choice is reused across frames, so a logprobs key set by the
        // LogprobsDelta arm would ride along on every later frame.
        self.choice.remove("logprobs");
        self.render_choice()
    }

    /// Port of `_defer` — buffer prose that arrived while a tool call was
    /// open, evicting from the front so the newest content survives.
    fn defer(&mut self, kind: &str, text: &str) {
        self.deferred
            .push_back((kind.to_string(), text.to_string()));
        let mut total = self.deferred_chars + text.chars().count();
        while total > MAX_DEFERRED_CHARS && !self.deferred.is_empty() {
            let (k, t) = self.deferred.pop_front().expect("checked non-empty");
            total -= t.chars().count();
            if total < MAX_DEFERRED_CHARS {
                let keep = MAX_DEFERRED_CHARS - total;
                if keep > 0 && !t.is_empty() {
                    let trimmed: String = t
                        .chars()
                        .skip(t.chars().count().saturating_sub(keep))
                        .collect();
                    self.deferred.push_front((k, trimmed));
                    total += keep;
                }
                break;
            }
        }
        self.deferred_chars = total;
    }

    /// Port of `_flush_deferred` — emit the buffered prose, oldest first.
    fn flush_deferred(&mut self) -> Vec<u8> {
        if self.deferred.is_empty() {
            return Vec::new();
        }
        let entries: Vec<(String, String)> = self.deferred.drain(..).collect();
        let mut out = Vec::new();
        for (kind, text) in entries {
            let key = if kind == "thinking" {
                "reasoning_content"
            } else {
                "content"
            };
            out.extend(self.shell(json!({ key: text }), None));
        }
        self.deferred_chars = 0;
        out
    }

    /// Feed one IR delta; returns the SSE bytes it produced (if any).
    pub fn feed(&mut self, d: &dl::IRStreamDelta) -> Option<Vec<u8>> {
        match d {
            dl::IRStreamDelta::StreamStart(_) => {
                Some(self.shell(json!({"role": "assistant", "content": ""}), None))
            }
            dl::IRStreamDelta::LogprobsDelta(l) => {
                // Per-token logprobs ride the CHOICE, not the delta (AUDIT
                // #326); the delta is an empty object so the frame stays a
                // well-formed chunk.
                let lp = l.logprobs.as_ref()?;
                if lp.is_empty() {
                    return None;
                }
                self.choice.insert("delta".to_string(), json!({}));
                self.choice.insert("finish_reason".to_string(), Value::Null);
                self.choice
                    .insert("logprobs".to_string(), Value::Object(lp.clone()));
                Some(self.render_choice())
            }
            dl::IRStreamDelta::TextDelta(t) => {
                if !self.open_calls.is_empty() {
                    self.defer("text", &t.text);
                    return None;
                }
                Some(self.shell(json!({"content": t.text}), None))
            }
            dl::IRStreamDelta::ThinkingDelta(t) => {
                if t.text.is_empty() {
                    return None; // signature-only delta: no content to emit
                }
                if !self.open_calls.is_empty() {
                    self.defer("thinking", &t.text);
                    return None;
                }
                Some(self.shell(json!({"reasoning_content": t.text}), None))
            }
            dl::IRStreamDelta::ToolCallOpen(t) => {
                // A1: provider-hosted builtin calls are suppressed — a
                // function tool_calls frame would invite the client to execute
                // a phantom function. Record the index EXPLICITLY rather than
                // relying on its absence from `tool_indices` (AUDIT #156).
                if t.builtin.is_some() {
                    self.suppressed_builtin = true;
                    self.suppressed_indices.insert(t.index);
                    return None;
                }
                self.tool_indices.insert(t.index);
                self.open_calls.insert(t.index);
                self.saw_tool_calls = true;
                Some(self.shell(
                    json!({"tool_calls": [{
                        "index": t.index, "id": t.id, "type": "function",
                        "function": {"name": t.name, "arguments": ""}}]}),
                    None,
                ))
            }
            dl::IRStreamDelta::ToolCallArgsDelta(t) => {
                if self.suppressed_indices.contains(&t.index) {
                    return None; // a hosted call's args never reach the client
                }
                if !self.tool_indices.contains(&t.index) {
                    // ArgsDelta with no preceding Open: contract-illegal; drop
                    // rather than emit a phantom args-only frame.
                    return None;
                }
                Some(self.shell(
                    json!({"tool_calls": [{
                        "index": t.index,
                        "function": {"arguments": t.args_fragment}}]}),
                    None,
                ))
            }
            dl::IRStreamDelta::ToolCallClose(t) => {
                self.suppressed_indices.remove(&t.index);
                if self.open_calls.remove(&t.index) {
                    // Deferred prose is safe only once NO sibling is still
                    // open: emitting it between two calls leaves one call
                    // half-delivered.
                    if self.open_calls.is_empty() {
                        return Some(self.flush_deferred());
                    }
                }
                None
            }
            dl::IRStreamDelta::UsageFinal(u) => {
                self.usage = Some(u.clone());
                None // emitted with the Finish frame
            }
            dl::IRStreamDelta::Finish(f) => {
                self.stop = f.stop_reason_or_default().as_str().to_string();
                // The matched stop sequence rides the IR Finish (AUDIT #497).
                self.stop_seq = f.stop_sequence.clone();
                // A tool_call finish is legal only when a function tool_calls
                // frame reached the client (AUDIT #271).
                if !tr::tool_call_finish_is_valid(&self.stop, usize::from(self.saw_tool_calls), 0) {
                    self.stop = "stop".to_string();
                    // Null the sequence now, or final_frame's re-check sees an
                    // already-"stop" reason and forwards the stale sequence.
                    self.stop_seq = None;
                }
                None // final_frame() emits finish_reason + usage together
            }
            dl::IRStreamDelta::StreamEnd => None, // [DONE] is the caller's job
            // No Chat representation for a provider-hosted result block: the
            // Python's `feed` falls through to `None` for it.
            dl::IRStreamDelta::ServerToolResultDelta(_) => None,
            dl::IRStreamDelta::StreamError(e) => {
                // Error frame only: connection close terminates the stream.
                // The type is NOT a constant — it keeps the classification the
                // caller retries on (AUDIT #478).
                let etype = dl::stream_error_type(e);
                let err = json!({
                    "error": {"message": e.message, "type": etype, "code": etype}
                });
                Some(sse_frame(
                    "",
                    &serde_json::to_vec(&err).unwrap_or_default(),
                    None,
                ))
            }
        }
    }

    /// Stable one-line state summary (streaming.machine.explain_encoder).
    pub fn explain(&self) -> String {
        let opens: Vec<i64> = self.open_calls.iter().copied().collect();
        explain_encoder(
            None,
            &opens,
            self.deferred.len(),
            self.deferred_chars,
            self.tool_indices.len(),
            self.usage.is_some(),
        )
    }

    /// Emit the terminal chunk(s): any buffered prose, the finish_reason
    /// chunk (with stop_sequence), then the usage chunk when requested.
    pub fn final_frame(&mut self, usage: Option<&dl::UsageFinal>, stop: Option<&str>) -> Vec<u8> {
        let mut out = self.flush_deferred();
        let mut stop = stop
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.stop.clone());
        // Authoritative tool-turn guard: `stop` may be supplied by the caller
        // (a failover/resume path), so the check cannot live only in feed
        // (AUDIT #271).
        if !tr::tool_call_finish_is_valid(&stop, usize::from(self.saw_tool_calls), 0) {
            stop = "stop".to_string();
            self.stop_seq = None;
        }
        let fr = tr::ir_to_openai_finish(&stop);
        let stop_seq = if fr == "stop" {
            self.stop_seq.clone()
        } else {
            None
        };
        out.extend(self.shell(json!({}), Some(fr)));
        if let Some(seq) = stop_seq.filter(|s| !s.is_empty()) {
            self.choice.insert("stop_sequence".to_string(), json!(seq));
            out.extend(self.render_choice());
        }
        if self.include_usage {
            let u = usage
                .cloned()
                .or_else(|| self.usage.clone())
                .unwrap_or_default();
            // Usage convention re-base (the sync twin's rule).
            let prompt_incl = tr::inclusive_prompt(u.prompt, u.cached, u.cached_in_prompt);
            let payload = json!({
                "prompt_tokens": prompt_incl,
                "completion_tokens": u.output,
                "total_tokens": prompt_incl + u.output,
                "prompt_tokens_details": {"cached_tokens": u.cached},
                "completion_tokens_details": {"reasoning_tokens": u.reasoning},
            });
            // OpenAI semantics: usage arrives in a final chunk carrying an
            // EMPTY choices array.
            out.extend(self.render_with_usage(payload));
        }
        out
    }

    /// The usage-only chunk: same skeleton, `choices: []`, plus `usage`.
    fn render_with_usage(&self, usage: Value) -> Vec<u8> {
        let mut chunk = Map::new();
        chunk.insert("id".to_string(), json!(format!("chatcmpl-{}", self.req_id)));
        chunk.insert("object".to_string(), json!("chat.completion.chunk"));
        chunk.insert("created".to_string(), json!(self.created));
        chunk.insert("model".to_string(), json!(self.model));
        chunk.insert("choices".to_string(), Value::Array(Vec::new()));
        chunk.insert("usage".to_string(), usage);
        sse_frame(
            "",
            &serde_json::to_vec(&Value::Object(chunk)).unwrap_or_default(),
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(v: Value) -> Map<String, Value> {
        v.as_object().expect("object body").clone()
    }

    fn events(raw: &[u8]) -> Vec<Value> {
        let text = String::from_utf8(raw.to_vec()).unwrap();
        text.split("\n\n")
            .filter(|f| !f.trim().is_empty())
            .map(|f| {
                let data = f
                    .lines()
                    .filter_map(|l| l.strip_prefix("data: "))
                    .collect::<Vec<_>>()
                    .join("");
                serde_json::from_str::<Value>(&data).expect("frame json")
            })
            .collect()
    }

    // -- tracing capture (round 238 / AUDIT #807) --------------------------

    use crate::test_capture::{capture_events, CapturedEvent};

    /// The captured events whose event name (the tracing message) matches.
    fn logged<'e>(events: &'e [CapturedEvent], name: &str) -> Vec<&'e CapturedEvent> {
        events.iter().filter(|e| e.message == name).collect()
    }

    #[test]
    fn unknown_content_block_drop_is_logged() {
        // The Python twin (test_fix_round238.py) asserts an unknown content
        // block is logged rather than dropped silently; this is its Rust
        // mirror over the tracing capture helper.
        let (events, req) = capture_events(|| {
            decode_request(&m(json!({
                "model": "m",
                "messages": [
                    {"role": "user", "content": [{"type": "future_block", "x": 1}]}
                ],
            })))
            .expect("well-formed body")
        });
        assert_eq!(req.messages.len(), 1);
        let hits = logged(&events, "openai_chat_unsupported_content_block");
        assert_eq!(
            hits.len(),
            1,
            "expected exactly one drop trace, got: {events:?}"
        );
        assert_eq!(hits[0].level, tracing::Level::DEBUG);
        assert_eq!(hits[0].target, "wiwi_wire::openai_chat");
        assert!(
            hits[0]
                .field("block_type")
                .is_some_and(|v| v.contains("future_block")),
            "block_type must name the dropped block: {events:?}"
        );
    }

    #[test]
    fn malformed_message_entry_is_logged() {
        // Python twin: a non-dict entry in `messages` is skipped with a
        // debug trace rather than 500ing on .get (round 238).
        let (events, req) = capture_events(|| {
            decode_request(&m(json!({
                "model": "m",
                "messages": ["junk", {"role": "user", "content": "hi"}],
            })))
            .expect("well-formed body")
        });
        assert_eq!(req.messages.len(), 1);
        let hits = logged(&events, "openai_chat_malformed_message_skipped");
        assert_eq!(hits.len(), 1, "expected one skip trace, got: {events:?}");
    }

    #[test]
    fn image_url_drop_reasons_match_python() {
        // Python's decode distinguishes an empty url, a non-dict image_url
        // (which reads as url=""), a dict whose url is not a string, and a
        // data URL with an empty payload: empty_url, empty_url, malformed,
        // empty_data_url, in that order (round 238).
        let (events, req) = capture_events(|| {
            decode_request(&m(json!({
                "model": "m",
                "messages": [{"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": ""}},
                    {"type": "image_url", "image_url": 7},
                    {"type": "image_url", "image_url": {"url": 7}},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,"}}
                ]}]
            })))
            .expect("well-formed body")
        });
        // All four blocks drop; the empty-turn filler (the Python codec's
        // "if not parts and role != 'assistant'" twin) is the only part.
        assert_eq!(
            req.messages[0].parts.len(),
            1,
            "{:?}",
            req.messages[0].parts
        );
        match &req.messages[0].parts[0] {
            ir::Part::Text(t) => assert!(t.text.is_empty()),
            other => panic!("expected the empty-turn filler, got {other:?}"),
        }
        let hits = logged(&events, "openai_chat_unsupported_content_block");
        assert_eq!(hits.len(), 4, "got: {events:?}");
        let reasons: Vec<Option<&str>> = hits.iter().map(|e| e.field("reason")).collect();
        assert_eq!(
            reasons,
            vec![
                Some("empty_url"),
                Some("empty_url"),
                Some("malformed"),
                Some("empty_data_url")
            ],
            "got: {events:?}"
        );
        for h in &hits {
            assert!(h
                .field("block_type")
                .is_some_and(|v| v.contains("image_url")));
        }
    }

    #[test]
    fn malformed_content_item_is_logged() {
        let (events, req) = capture_events(|| {
            decode_request(&m(json!({
                "model": "m",
                "messages": [{"role": "user", "content": [7, {"type": "text", "text": "hi"}]}]
            })))
            .expect("well-formed body")
        });
        let parts: usize = req.messages.iter().map(|m| m.parts.len()).sum();
        assert_eq!(parts, 1, "the text part survives");
        let hits = logged(&events, "openai_chat_unsupported_content_block");
        assert_eq!(hits.len(), 1, "got: {events:?}");
        assert_eq!(hits[0].field("reason"), Some("malformed"));
        assert!(hits[0]
            .field("block_type")
            .is_some_and(|v| v.contains("None")));
    }

    #[test]
    fn audio_and_file_drop_reasons_are_logged() {
        // input_audio with a non-string payload, input_audio that is not an
        // object, file that is not an object, file with no payload, and a
        // file data URL with an empty payload (round 238).
        let (events, req) = capture_events(|| {
            decode_request(&m(json!({
                "model": "m",
                "messages": [{"role": "user", "content": [
                    {"type": "input_audio", "input_audio": {"data": 5}},
                    {"type": "input_audio", "input_audio": 7},
                    {"type": "file", "file": 7},
                    {"type": "file", "file": {}},
                    {"type": "file", "file": {"file_data": "data:application/pdf;base64,"}}
                ]}]
            })))
            .expect("well-formed body")
        });
        // All five blocks drop; the empty-turn filler is the only part.
        assert_eq!(
            req.messages[0].parts.len(),
            1,
            "{:?}",
            req.messages[0].parts
        );
        match &req.messages[0].parts[0] {
            ir::Part::Text(t) => assert!(t.text.is_empty()),
            other => panic!("expected the empty-turn filler, got {other:?}"),
        }
        let hits = logged(&events, "openai_chat_unsupported_content_block");
        assert_eq!(hits.len(), 5, "got: {events:?}");
        let reasons: Vec<Option<&str>> = hits.iter().map(|e| e.field("reason")).collect();
        assert_eq!(
            reasons,
            vec![
                Some("malformed"),
                Some("malformed"),
                Some("malformed"),
                Some("no_payload"),
                Some("empty_data_url")
            ],
            "got: {events:?}"
        );
    }

    #[test]
    fn tools_and_tool_calls_drops_are_logged() {
        let (events, req) = capture_events(|| {
            decode_request(&m(json!({
                "model": "m",
                "messages": [
                    {"role": "assistant", "tool_calls": [{"id": "c1", "function": 7}]}
                ],
                "tools": [{"type": 7}, {"type": "banana"}, {"type": "function"}]
            })))
            .expect("well-formed body")
        });
        assert!(req.tools.is_empty(), "all three tools must drop");
        let unsupported = logged(&events, "openai_chat_unsupported_tool_skipped");
        assert_eq!(unsupported.len(), 2, "got: {events:?}");
        // A non-string type logs tool_type=None; a string logs it verbatim.
        assert!(unsupported[0]
            .field("tool_type")
            .is_some_and(|v| v.contains("None")));
        assert!(unsupported[1]
            .field("tool_type")
            .is_some_and(|v| v.contains("banana")));
        assert_eq!(
            logged(&events, "openai_chat_malformed_tool_skipped").len(),
            1
        );
        assert_eq!(
            logged(&events, "openai_chat_malformed_tool_call_skipped").len(),
            1
        );
    }

    #[test]
    fn tool_message_image_drops_are_logged() {
        // The tool-message content loop's image blocks mirror the main
        // image_url arm's reasons; a non-dict block logs block_type=None
        // (Python round 238).
        let (events, req) = capture_events(|| {
            decode_request(&m(json!({
                "model": "m",
                "messages": [{"role": "tool", "tool_call_id": "c1", "content": [
                    {"type": "image_url", "image_url": {"url": ""}},
                    {"type": "image_url", "image_url": {"url": 7}},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,"}},
                    7
                ]}]
            })))
            .expect("well-formed body")
        });
        // The ToolResultPart is the only part; the four blocks dropped.
        // Python scans tool-message list content twice — once in the generic
        // content loop, once in the tool-specific image loop before "parts"
        // is replaced — so the same 4-reason sequence appears twice (this
        // ordering was verified against the Python twin, round 238).
        assert_eq!(req.messages.len(), 1);
        assert_eq!(req.messages[0].parts.len(), 1);
        let hits = logged(&events, "openai_chat_unsupported_content_block");
        assert_eq!(hits.len(), 8, "got: {events:?}");
        let seq = [
            Some("empty_url"),
            Some("malformed"),
            Some("empty_data_url"),
            Some("malformed"),
        ];
        let reasons: Vec<Option<&str>> = hits.iter().map(|e| e.field("reason")).collect();
        for (i, r) in reasons.iter().enumerate() {
            assert_eq!(*r, seq[i % 4], "got: {events:?}");
        }
        for (i, h) in hits.iter().enumerate() {
            let bt = h.field("block_type").unwrap_or("");
            let want = if i % 4 == 3 { "None" } else { "image_url" };
            assert!(bt.contains(want), "got: {events:?}");
        }
    }

    #[test]
    fn error_envelope_is_openai_shaped() {
        let body = error_body(400, "invalid_request_error", "bad");
        assert_eq!(body.len(), 1);
        assert_eq!(body["error"]["message"], json!("bad"));
        assert_eq!(body["error"]["type"], json!("invalid_request_error"));
        // `code` mirrors the type: Python's `{"code": etype}`.
        assert_eq!(body["error"]["code"], json!("invalid_request_error"));
    }

    #[test]
    fn decode_requires_a_model_and_one_choice() {
        assert!(decode_request(&m(json!({"messages": []}))).is_err());
        assert!(decode_request(&m(json!({"model": "", "messages": []}))).is_err());
        assert!(decode_request(&m(json!({"model": "m", "n": 2}))).is_err());
        assert!(decode_request(&m(json!({"model": "m", "n": 1}))).is_ok());
        assert!(decode_request(&m(json!({"model": "m", "messages": "abc"}))).is_err());
        assert!(decode_request(&m(json!({"model": "m", "tools": 7}))).is_err());
        assert!(decode_request(&m(json!({"model": "m", "functions": "no"}))).is_err());
    }

    #[test]
    fn decode_roles_are_normalized() {
        let req = decode_request(&m(json!({
            "model": "m",
            "messages": [
                {"role": "developer", "content": "sys"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "yo"},
                {"role": "nonsense", "content": "x"},
                {"content": "no role"}
            ]
        })))
        .unwrap();
        let roles: Vec<&'static str> = req.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["system", "user", "assistant", "user", "user"]);
        // An empty user part keeps its slot.
        match &req.messages[3].parts[0] {
            ir::Part::Text(t) => assert_eq!(t.text, "x"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_image_data_urls_and_documents() {
        let req = decode_request(&m(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "see"},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,QQ=="}},
                {"type": "image_url", "image_url": {"url": "https://x/y.png"}},
                {"type": "image_url", "image_url": {"url": ""}},
                {"type": "image_url", "image_url": 7},
                {"type": "file", "file": {"file_id": "file-9"}},
                {"type": "file", "file": {"file_data": "data:application/pdf;base64,QQ=="}},
                {"type": "input_audio", "input_audio": {"data": "AAA", "format": "mp3"}},
                {"type": "refusal", "refusal": "nope"},
            ]}]
        })))
        .unwrap();
        let parts = &req.messages[0].parts;
        assert_eq!(parts.len(), 7, "{parts:?}");
        match &parts[1] {
            ir::Part::Image(i) => {
                assert_eq!(i.b64.as_deref(), Some("QQ=="));
                assert_eq!(i.mime, "image/jpeg");
            }
            other => panic!("{other:?}"),
        }
        match &parts[2] {
            ir::Part::Image(i) => assert_eq!(i.url.as_deref(), Some("https://x/y.png")),
            other => panic!("{other:?}"),
        }
        match &parts[3] {
            ir::Part::Document(d) => assert_eq!(d.file_id.as_deref(), Some("file-9")),
            other => panic!("{other:?}"),
        }
        match &parts[4] {
            ir::Part::Document(d) => {
                assert_eq!(d.b64.as_deref(), Some("QQ=="));
                assert_eq!(d.mime, "application/pdf");
            }
            other => panic!("{other:?}"),
        }
        match &parts[5] {
            ir::Part::Audio(a) => {
                assert_eq!(a.b64.as_deref(), Some("AAA"));
                assert_eq!(a.mime, "audio/mp3");
            }
            other => panic!("{other:?}"),
        }
        match &parts[6] {
            ir::Part::Text(t) => assert_eq!(t.text, "nope"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_tool_calls_and_results() {
        let req = decode_request(&m(json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": null,
                 "reasoning_content": "think",
                 "tool_calls": [
                    {"id": "c1", "type": "function",
                     "function": {"name": "f", "arguments": "{\"a\": 1}"}},
                    {"id": "c2", "type": "function",
                     "function": {"name": "g", "arguments": {"b": 2}}}
                 ]},
                {"role": "tool", "tool_call_id": "c1", "content": "ok"},
                {"role": "tool", "name": "g", "content": [{"type": "text", "text": "done"}]}
            ]
        })))
        .unwrap();
        // reasoning_content precedes the tool calls (Anthropic replay order).
        match &req.messages[0].parts[0] {
            ir::Part::Thinking(t) => assert_eq!(t.text, "think"),
            other => panic!("{other:?}"),
        }
        match &req.messages[0].parts[1] {
            ir::Part::ToolUse(t) => {
                assert_eq!(t.id, "c1");
                assert_eq!(t.args["a"], json!(1));
                assert_eq!(t.raw_args.as_deref(), Some("{\"a\": 1}"));
            }
            other => panic!("{other:?}"),
        }
        match &req.messages[0].parts[2] {
            ir::Part::ToolUse(t) => {
                assert_eq!(t.id, "c2");
                assert_eq!(t.args["b"], json!(2));
            }
            other => panic!("{other:?}"),
        }
        match &req.messages[1].parts[0] {
            ir::Part::ToolResult(t) => {
                assert_eq!(t.tool_use_id, "c1");
                assert_eq!(t.content, "ok");
            }
            other => panic!("{other:?}"),
        }
        match &req.messages[2].parts[0] {
            ir::Part::ToolResult(t) => {
                // Legacy role:"function" reply pairs by name.
                assert_eq!(t.tool_use_id, "call_legacy_g");
                assert_eq!(t.content, "done");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_tool_call_needs_an_id_and_tool_result_needs_an_id() {
        let e = decode_request(&m(json!({
            "model": "m",
            "messages": [{"role": "assistant",
             "tool_calls": [{"type": "function", "function": {"name": "f", "arguments": "{}"}}]}]
        })))
        .unwrap_err();
        assert!(e.0.contains("tool_call is missing 'id'"), "{e}");
        let e = decode_request(&m(json!({
            "model": "m",
            "messages": [{"role": "tool", "content": "x"}]
        })))
        .unwrap_err();
        assert!(e.0.contains("tool_call_id"), "{e}");
    }

    #[test]
    fn decode_legacy_functions_and_function_call() {
        let req = decode_request(&m(json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "function_call": {"name": "lookup", "arguments": "{\"q\":1}"}},
                {"role": "function", "name": "lookup", "content": "res"}
            ],
            "functions": [{"name": "lookup", "description": "d",
                           "parameters": {"type": "object"}}],
            "function_call": {"name": "lookup"}
        })))
        .unwrap();
        assert_eq!(req.tools.len(), 1);
        assert_eq!(req.tools[0].name, "lookup");
        assert_eq!(
            req.tool_choice,
            Some(ir::ToolChoice::Named("lookup".to_string()))
        );
        match &req.messages[0].parts[0] {
            ir::Part::ToolUse(t) => {
                assert_eq!(t.id, "call_legacy_lookup");
                assert_eq!(t.name, "lookup");
            }
            other => panic!("{other:?}"),
        }
        match &req.messages[1].parts[0] {
            ir::Part::ToolResult(t) => assert_eq!(t.tool_use_id, "call_legacy_lookup"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_tools_typeless_and_junk() {
        let req = decode_request(&m(json!({
            "model": "m",
            "messages": [],
            "tools": [
                {"type": "function", "function": {"name": "a", "parameters": {"type": "object"}}},
                {"name": "b", "description": "inline", "parameters": "oops"},
                {"type": "other", "function": {"name": "c"}},
                {"type": "function", "function": {"name": null}}
            ]
        })))
        .unwrap();
        let names: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", ""]);
        // A junk schema coerces to the empty-object default.
        assert_eq!(req.tools[1].parameters_json_schema["type"], json!("object"));
    }

    #[test]
    fn decode_tool_choice_spellings() {
        let auto = decode_request(&m(
            json!({"model": "m", "messages": [], "tool_choice": "auto"}),
        ))
        .unwrap();
        assert_eq!(auto.tool_choice, Some(ir::ToolChoice::Auto));
        let none = decode_request(&m(json!({"model": "m", "messages": [],
                                            "tool_choice": {"type": "none"}})))
        .unwrap();
        assert_eq!(none.tool_choice, Some(ir::ToolChoice::None));
        let named = decode_request(&m(json!({"model": "m", "messages": [],
                                             "tool_choice": {"type": "function",
                                                             "function": {"name": "f"}}})))
        .unwrap();
        assert_eq!(
            named.tool_choice,
            Some(ir::ToolChoice::Named("f".to_string()))
        );
    }

    #[test]
    fn decode_params_extras_and_response_format() {
        let req = decode_request(&m(json!({
            "model": "m",
            "messages": [],
            "temperature": 0.5, "top_p": 0.9, "max_tokens": 0,
            "max_completion_tokens": 99, "stop": "END", "seed": 3,
            "top_k": 5, "parallel_tool_calls": false,
            "reasoning_effort": "low", "stream": true,
            "stream_options": {"include_usage": true},
            "response_format": {"type": "json_schema",
                "json_schema": {"name": "s", "strict": true, "schema": {"type": "object"}}},
            "extra_thing": 1
        })))
        .unwrap();
        let g = &req.gen_params;
        assert_eq!(g.temperature, Some(0.5));
        // A numeric string is NOT a number (AUDIT #83): the decoder drops it.
        let junk = decode_request(&m(json!({
            "model": "m", "messages": [], "temperature": "0.5"})))
        .unwrap();
        assert_eq!(junk.gen_params.temperature, None);
        assert_eq!(g.top_p, Some(0.9));
        // max_tokens=0 is a real cap and wins over the alias.
        assert_eq!(g.max_tokens, Some(0));
        assert_eq!(g.stop, vec!["END".to_string()]);
        assert_eq!(g.seed, Some(3));
        assert_eq!(g.top_k, Some(5));
        assert_eq!(g.n, 1);
        assert_eq!(g.parallel_tool_calls, Some(false));
        assert_eq!(g.disable_parallel_tool_use, Some(true));
        assert_eq!(g.reasoning_effort.as_deref(), Some("low"));
        assert!(req.stream);
        assert!(req.stream_options_include_usage);
        match g.response_format.as_ref().unwrap() {
            ir::ResponseFormat::JsonSchema { name, strict, .. } => {
                assert_eq!(name.as_deref(), Some("s"));
                assert_eq!(*strict, Some(true));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(req.extras["extra_thing"], json!(1));
        // The known keys never leak into extras.
        assert!(!req.extras.contains_key("temperature"));
    }

    #[test]
    fn encode_response_shape_and_usage_rebase() {
        let mut turn = ir::AssistantTurn {
            text: "hello".into(),
            stop_reason: ir::StopReason::Stop,
            ..Default::default()
        };
        turn.usage = ir::Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            cached_tokens: 4,
            reasoning_tokens: 2,
            cached_in_prompt: Some(false),
            ..Default::default()
        };
        let body = encode_response(&turn, "gpt-x", "req1");
        assert_eq!(
            body.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["id", "object", "created", "model", "choices", "usage"]
        );
        assert_eq!(body["id"], json!("chatcmpl-req1"));
        assert_eq!(body["object"], json!("chat.completion"));
        assert_eq!(body["model"], json!("gpt-x"));
        let choice = &body["choices"][0];
        assert_eq!(choice["finish_reason"], json!("stop"));
        assert_eq!(choice["message"]["content"], json!("hello"));
        // input_tokens EXCLUSIVE of cache reads → re-based to inclusive.
        assert_eq!(body["usage"]["prompt_tokens"], json!(14));
        assert_eq!(body["usage"]["total_tokens"], json!(19));
        assert_eq!(
            body["usage"]["prompt_tokens_details"]["cached_tokens"],
            json!(4)
        );
        assert_eq!(
            body["usage"]["completion_tokens_details"]["reasoning_tokens"],
            json!(2)
        );
    }

    #[test]
    fn encode_response_suppresses_builtins_and_downgrades() {
        let turn = ir::AssistantTurn {
            text: "x".into(),
            stop_reason: ir::StopReason::ToolCall,
            tool_calls: vec![ir::ToolUsePart {
                id: "srv".into(),
                name: "web_search".into(),
                builtin: Some("web_search".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let body = encode_response(&turn, "m", "r");
        // The hosted call is suppressed, so the finish downgrades.
        assert_eq!(body["choices"][0]["finish_reason"], json!("stop"));
        assert!(body["choices"][0]["message"].get("tool_calls").is_none());
    }

    #[test]
    fn encode_response_refusal_keeps_its_own_slot() {
        let turn = ir::AssistantTurn {
            text: "no".into(),
            refusal: Some("no".into()),
            ..Default::default()
        };
        let body = encode_response(&turn, "m", "r");
        let msg = &body["choices"][0]["message"];
        assert_eq!(msg["refusal"], json!("no"));
        // text == refusal: the mirrored text is removed from content.
        assert_eq!(msg["content"], Value::Null);
    }

    #[test]
    fn empty_refusal_and_stop_sequence_are_omitted() {
        let turn = ir::AssistantTurn {
            text: String::new(),
            refusal: Some(String::new()),
            stop_sequence: Some(String::new()),
            ..Default::default()
        };
        let body = encode_response(&turn, "m", "r");
        assert!(body["choices"][0]["message"].get("refusal").is_none());
        assert!(body["choices"][0].get("stop_sequence").is_none());
        assert_eq!(body["choices"][0]["message"]["content"], Value::Null);

        // Empty refusal with non-empty text must not null out content.
        let turn2 = ir::AssistantTurn {
            text: "hi".into(),
            refusal: Some(String::new()),
            ..Default::default()
        };
        let body2 = encode_response(&turn2, "m", "r");
        assert_eq!(body2["choices"][0]["message"]["content"], json!("hi"));
    }

    #[test]
    fn stream_empty_stop_sequence_emits_no_extra_chunk() {
        let count_frames = |seq: Option<&str>| {
            let mut enc = ChatStreamEncoder::new("m", "r1", false);
            let mut raw = Vec::new();
            for d in [
                start(),
                dl::IRStreamDelta::Finish(dl::Finish {
                    stop_reason: Some(ir::StopReason::Stop),
                    stop_sequence: seq.map(str::to_string),
                }),
            ] {
                if let Some(chunk) = enc.feed(&d) {
                    raw.extend(chunk);
                }
            }
            raw.extend(enc.final_frame(None, None));
            events(&raw)
        };
        let none_frames = count_frames(None);
        assert!(none_frames
            .iter()
            .all(|f| f["choices"][0].get("stop_sequence").is_none()));
        let empty_frames = count_frames(Some(""));
        assert_eq!(empty_frames, none_frames);
        let named_frames = count_frames(Some("END"));
        assert_eq!(named_frames.len(), none_frames.len() + 1);
        assert_eq!(
            named_frames.last().unwrap()["choices"][0]["stop_sequence"],
            json!("END")
        );
    }

    fn start() -> dl::IRStreamDelta {
        dl::IRStreamDelta::StreamStart(dl::StreamStart {
            model: "m".into(),
            ..Default::default()
        })
    }

    fn open(index: i64, id: &str, name: &str) -> dl::IRStreamDelta {
        dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
            index,
            id: id.into(),
            name: name.into(),
            builtin: None,
            block_type: Default::default(),
        })
    }

    fn builtin_open(index: i64, id: &str, name: &str) -> dl::IRStreamDelta {
        dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
            index,
            id: id.into(),
            name: name.into(),
            builtin: Some(name.into()),
            block_type: ir::ToolUseBlockType::ServerToolUse,
        })
    }

    #[test]
    fn stream_text_and_finish_shape() {
        let mut enc = ChatStreamEncoder::new("gpt-x", "r1", false);
        let mut raw = Vec::new();
        for d in [
            start(),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: None,
            }),
        ] {
            if let Some(chunk) = enc.feed(&d) {
                raw.extend(chunk);
            }
        }
        raw.extend(enc.final_frame(None, None));
        let frames = events(&raw);
        assert_eq!(frames[0]["object"], json!("chat.completion.chunk"));
        assert_eq!(frames[0]["choices"][0]["delta"]["role"], json!("assistant"));
        assert_eq!(frames[1]["choices"][0]["delta"]["content"], json!("hi"));
        assert_eq!(frames[2]["choices"][0]["finish_reason"], json!("stop"));
        // include_usage=false: no usage chunk.
        assert!(frames.iter().all(|f| f.get("usage").is_none()));
    }

    #[test]
    fn stream_tool_calls_and_deferred_prose() {
        let mut enc = ChatStreamEncoder::new("m", "r", false);
        let mut raw = Vec::new();
        for d in [
            start(),
            open(0, "c1", "f"),
            open(1, "c2", "g"),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "mid".into() }),
            dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 1 }),
        ] {
            if let Some(chunk) = enc.feed(&d) {
                raw.extend(chunk);
            }
        }
        // The prose is still buffered: a sibling is open.
        let frames = events(&raw);
        // The role frame carries an empty `content` (as the Python does);
        // what must not appear is the deferred PROSE.
        assert!(
            frames.iter().all(|f| {
                f["choices"][0]["delta"]["content"]
                    .as_str()
                    .is_none_or(str::is_empty)
            }),
            "prose emitted between two parallel calls"
        );
        assert!(!enc.deferred.is_empty());
        // Closing the last sibling flushes it.
        let chunk = enc
            .feed(&dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                index: 0,
            }))
            .expect("flush on last close");
        let flushed = events(&chunk);
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0]["choices"][0]["delta"]["content"], json!("mid"));
    }

    #[test]
    fn stream_suppresses_builtin_calls() {
        let mut enc = ChatStreamEncoder::new("m", "r", false);
        let mut raw = Vec::new();
        for d in [
            start(),
            builtin_open(0, "srv", "web_search"),
            dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
                index: 0,
                args_fragment: "{\"q\":".into(),
            }),
            dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::ToolCall),
                stop_sequence: None,
            }),
        ] {
            if let Some(chunk) = enc.feed(&d) {
                raw.extend(chunk);
            }
        }
        raw.extend(enc.final_frame(None, None));
        let frames = events(&raw);
        assert!(frames
            .iter()
            .all(|f| f["choices"][0]["delta"].get("tool_calls").is_none()));
        // No real call reached the client → the tool finish downgrades.
        assert_eq!(
            frames.last().unwrap()["choices"][0]["finish_reason"],
            json!("stop")
        );
    }

    #[test]
    fn stream_usage_chunk_only_when_requested() {
        let mut enc = ChatStreamEncoder::new("m", "r", true);
        enc.feed(&start());
        enc.feed(&dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
            prompt: 10,
            cached: 4,
            cached_in_prompt: Some(false),
            output: 6,
            reasoning: 1,
            ..Default::default()
        }));
        let raw = enc.final_frame(None, None);
        let frames = events(&raw);
        let usage = frames.last().unwrap();
        assert_eq!(usage["choices"], json!([]));
        assert_eq!(usage["usage"]["prompt_tokens"], json!(14));
        assert_eq!(usage["usage"]["total_tokens"], json!(20));
    }

    #[test]
    fn stream_error_frame_keeps_the_vendor_type() {
        let mut enc = ChatStreamEncoder::new("m", "r", false);
        let raw = enc
            .feed(&dl::IRStreamDelta::StreamError(dl::StreamError {
                message: "boom".into(),
                status: Some(429),
                ..Default::default()
            }))
            .expect("error frame");
        let frames = events(&raw);
        assert_eq!(frames[0]["error"]["message"], json!("boom"));
        assert_eq!(frames[0]["error"]["type"], json!("rate_limit_error"));
        assert_eq!(frames[0]["error"]["code"], json!("rate_limit_error"));
    }

    #[test]
    fn explain_reports_the_shared_vocabulary() {
        let mut enc = ChatStreamEncoder::new("m", "r", false);
        assert!(enc.explain().starts_with("open=none"));
        enc.feed(&open(0, "c1", "f"));
        let e = enc.explain();
        assert!(e.contains("open_tools=[0]"), "{e}");
        assert!(e.contains("tool_calls=1"), "{e}");
    }

    #[test]
    fn typed_passthrough_is_filtered_and_valid_values_ride() {
        let req = decode_request(&m(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "user": 7,
            "store": "yes",
            "top_logprobs": true,
            "frequency_penalty": "x",
            "logit_bias": {"1": "x"},
            "metadata": {"a": 1},
            "modalities": ["text", 2],
            "prediction": "x",
            "zqx": {"kept": true}
        })))
        .unwrap();
        for field in [
            "user",
            "store",
            "top_logprobs",
            "frequency_penalty",
            "logit_bias",
            "metadata",
            "modalities",
            "prediction",
        ] {
            assert!(!req.extras.contains_key(field), "{field}");
        }
        // An unlisted key is never touched.
        assert_eq!(req.extras.get("zqx"), Some(&json!({"kept": true})));

        let req = decode_request(&m(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "user": "u",
            "store": false,
            "top_logprobs": 2,
            "frequency_penalty": 0.5,
            "logit_bias": {"1": -2},
            "metadata": {"a": "b"},
            "modalities": ["text"],
            "prediction": {"type": "content", "content": "x"}
        })))
        .unwrap();
        for field in [
            "user",
            "store",
            "top_logprobs",
            "frequency_penalty",
            "logit_bias",
            "metadata",
            "modalities",
            "prediction",
        ] {
            assert!(req.extras.contains_key(field), "{field}");
        }
    }

    #[test]
    fn output_token_cap_has_a_range() {
        let err = decode_request(&m(json!({
            "model": "m", "messages": [], "max_tokens": -1
        })))
        .unwrap_err();
        assert!(err.0.contains("must not be negative"), "{}", err.0);
        let err = decode_request(&m(json!({
            "model": "m", "messages": [], "max_tokens": 2147483648i64
        })))
        .unwrap_err();
        assert!(err.0.contains("must be no greater than"), "{}", err.0);
        // An explicit zero stays a real cap.
        let req = decode_request(&m(json!({
            "model": "m", "messages": [], "max_tokens": 0
        })))
        .unwrap();
        assert_eq!(req.gen_params.max_tokens, Some(0));
    }

    #[test]
    fn non_assistant_tool_calls_are_ignored() {
        let req = decode_request(&m(json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "hi", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": {"a": 1}, "tool_calls": [{"function": {"name": "g"}}]}
            ]
        })))
        .unwrap();
        assert!(!req.messages[0]
            .parts
            .iter()
            .any(|p| matches!(p, ir::Part::ToolUse(_))));
        match &req.messages[1].parts[0] {
            ir::Part::ToolResult(t) => assert_eq!(t.content, r#"{"a":1}"#),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn empty_data_url_payloads_are_skipped() {
        assert!(data_url("data:image/png;base64,", "image/png").is_none());
        let req = decode_request(&m(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,"}},
                {"type": "file", "file": {"file_data": "data:application/pdf;base64,"}}
            ]}]
        })))
        .unwrap();
        assert!(!req.messages[0]
            .parts
            .iter()
            .any(|p| matches!(p, ir::Part::Image(_) | ir::Part::Document(_))));
    }
}
