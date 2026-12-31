//! Decode side of the Anthropic Messages dialect.

use parking_lot::Mutex;
use std::collections::HashSet;

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::{builtin_tools as bt, translation as tr};

use crate::common::{str_or_empty, DialectError};

use super::helpers::{
    cache_control_of, canonical_anthropic, coerce_int_ladder, py_json_dumps, py_truthy,
};

// ---------------------------------------------------------------------------
// decode_request
// ---------------------------------------------------------------------------

/// Port of `decode_request` — Messages body → canonical IR.
///
/// Malformed caller input raises [`DialectError`] (HTTP 400), never a 500:
/// junk blocks are skipped in place, and only the shapes the API itself
/// rejects outright (a missing model, a tool_use with no id, a tool_result
/// with no tool_use_id, a non-list messages/tools) are hard errors.
pub fn decode_request(body: &Map<String, Value>) -> Result<ir::Request, DialectError> {
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|m| !m.is_empty())
        .ok_or_else(|| DialectError::new("'model' is required"))?;

    let mut messages: Vec<ir::Message> = Vec::new();

    // `system`: a bare string, or a list of cache-annotated text blocks.
    match body.get("system") {
        Some(Value::String(s)) if !s.is_empty() => {
            messages.push(ir::Message {
                role: ir::Role::System,
                parts: vec![ir::Part::Text(ir::TextPart {
                    text: s.clone(),
                    cache_control: None,
                })],
            });
        }
        Some(Value::Array(blocks)) => {
            let mut parts: Vec<ir::Part> = Vec::new();
            for b in blocks {
                let Some(b) = b.as_object() else {
                    // Python twin (round 238): a dropped block must be visible.
                    tracing::debug!(target: super::TRACE_TARGET,
                        block_type = ?b.get("type"),
                        "anthropic_unsupported_system_block"
                    );
                    continue;
                };
                if b.get("type").and_then(|v| v.as_str()) != Some("text") {
                    // A non-text system block has no IR part and was
                    // filtered out silently before; log the drop so it is
                    // visible in a proxy log (round 238).
                    tracing::debug!(target: super::TRACE_TARGET,
                        block_type = ?b.get("type"),
                        "anthropic_unsupported_system_block"
                    );
                    continue;
                }
                parts.push(ir::Part::Text(ir::TextPart {
                    // An explicit null/junk text is "", not an error.
                    text: b
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    cache_control: cache_control_of(b.get("cache_control")),
                }));
            }
            if !parts.is_empty() {
                messages.push(ir::Message {
                    role: ir::Role::System,
                    parts,
                });
            }
        }
        _ => {}
    }

    let raw_messages = body.get("messages");
    if let Some(v) = raw_messages {
        if !v.is_null() && !v.is_array() {
            // Mirror of the chat codec's guard: a non-list `messages` is not
            // iterable the way this loop needs, and the TypeError escaped as
            // a 500.
            return Err(DialectError::new("'messages' must be a list"));
        }
    }
    let empty: Vec<Value> = Vec::new();
    for m in raw_messages.and_then(|v| v.as_array()).unwrap_or(&empty) {
        let Some(m) = m.as_object() else {
            // Python twin (round 238): a dropped entry must be visible.
            tracing::debug!(target: super::TRACE_TARGET, "anthropic_malformed_message_skipped");
            continue; // malformed entry: skip rather than 500 on .get
        };
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        let content = m.get("content");
        let mut parts: Vec<ir::Part> = Vec::new();
        match content {
            Some(Value::String(s)) => {
                parts.push(ir::Part::Text(ir::TextPart {
                    text: s.clone(),
                    cache_control: None,
                }));
            }
            Some(Value::Array(blocks)) => {
                for b in blocks {
                    let Some(b) = b.as_object() else {
                        // Python twin (round 238): reason="malformed".
                        tracing::debug!(target: super::TRACE_TARGET, reason = "malformed", "anthropic_malformed_content_block");
                        continue; // malformed block: skip rather than 500 on .get
                    };
                    let Some(btype) = b.get("type").and_then(|v| v.as_str()) else {
                        // Missing (or non-string) type: no branch below
                        // matches it, and the `*_tool_result` arm calls
                        // .endswith on it — which raised AttributeError and
                        // turned one junk block into a gateway 500. Skip like
                        // the guard above.
                        tracing::debug!(target: super::TRACE_TARGET,
                            reason = "malformed_type",
                            "anthropic_malformed_content_block"
                        );
                        continue;
                    };
                    decode_content_block(b, btype, &mut parts)?;
                }
            }
            _ => {}
        }
        if !parts.is_empty() {
            // `role` is one of user/assistant/system. A `system` entry
            // appended MID-conversation (the mid-conversation-system beta) is
            // a real role the API accepts; rewriting it to `user` both
            // weakens the instruction and moves it to a different
            // cache-prefix position, which drops its cache_control
            // breakpoint. Only `tool` has no Messages representation, so it
            // alone folds into user (AUDIT #156).
            let normalized = match role {
                "user" => ir::Role::User,
                "assistant" => ir::Role::Assistant,
                "system" => ir::Role::System,
                _ => ir::Role::User,
            };
            messages.push(ir::Message {
                role: normalized,
                parts,
            });
        } else if role == "assistant" {
            // `content: null` is legal Anthropic input — it is what the API
            // itself emits for a tool-use-only turn, and Claude Code replays
            // it verbatim. Dropping the turn collapsed two consecutive user
            // turns into one, corrupting turn alternation on replayed history
            // (AUDIT #167). Append an empty-parts assistant message, exactly
            // as the Chat codec does.
            messages.push(ir::Message {
                role: ir::Role::Assistant,
                parts: Vec::new(),
            });
        } else {
            // Nothing decoded from this entry and it is not the legal empty
            // assistant turn: the whole message is dropped, so leave a trace
            // rather than losing the turn invisibly (round 238).
            tracing::debug!(target: super::TRACE_TARGET, role = role, "anthropic_empty_message_dropped");
        }
    }

    // -- tools --------------------------------------------------------------
    let mut tools: Vec<ir::Tool> = Vec::new();
    let raw_tools = body.get("tools");
    if let Some(v) = raw_tools {
        if !v.is_null() && !v.is_array() {
            return Err(DialectError::new("'tools' must be a list")); // non-iterable -> 500
        }
    }
    for t in raw_tools.and_then(|v| v.as_array()).unwrap_or(&empty) {
        let Some(t) = t.as_object() else {
            // Python twin (round 238): reason="malformed".
            tracing::debug!(target: super::TRACE_TARGET, reason = "malformed", "anthropic_malformed_tool_skipped");
            continue; // junk entry: skip rather than crash the whole request
        };
        let ttype = t.get("type").and_then(|v| v.as_str());
        match t.get("type") {
            // A non-string type (a list, a dict) is unhashable: the tuple
            // membership and `canonical_for` lookups raise TypeError -> 500.
            // Only an absent or null type means "function tool with the
            // type omitted" (`ttype is None` in Python); any other
            // non-string is junk, so skip it.
            Some(v) if !v.is_string() && !v.is_null() => {
                // Python twin (round 238): reason="malformed_type".
                tracing::debug!(target: super::TRACE_TARGET,
                    reason = "malformed_type",
                    "anthropic_malformed_tool_skipped"
                );
                continue;
            }
            _ => {}
        }
        match ttype {
            None | Some("custom") | Some("function") => {
                // Plain function tool (Anthropic function tools may omit "type").
                let raw_schema = t.get("input_schema");
                // A non-dict input_schema is otherwise stored verbatim and
                // crashes validate_tool_args inside the stream pump, cooling
                // a healthy deployment for a caller-controlled shape. Coerce
                // to the same empty-object default the missing case gets.
                let schema = match raw_schema {
                    Some(Value::Object(o)) => o.clone(),
                    _ => {
                        let mut m = Map::new();
                        m.insert("type".to_string(), json!("object"));
                        m
                    }
                };
                // An explicit JSON null is not a missing key: dict.get
                // returned the null and it reached the upstream verbatim, so
                // the model saw a nameless tool (AUDIT #186). Coerce like the
                // text fields.
                let name = t
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let description = t
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                tools.push(ir::Tool {
                    name,
                    description,
                    parameters_json_schema: schema,
                    strict: tr::wire_bool_opt(t.get("strict").unwrap_or(&Value::Null)),
                    // The Rust IR type is narrower than the Python's raw
                    // `Any`: only an array of objects is representable, so
                    // junk members are dropped rather than carried raw.
                    input_examples: match t.get("input_examples") {
                        Some(Value::Array(items)) => Some(
                            items
                                .iter()
                                .filter_map(|v| v.as_object().cloned())
                                .collect(),
                        ),
                        _ => None,
                    },
                    // Same narrow-type coercion as input_examples: strict
                    // bools (and 0/1) pass, junk degrades to None.
                    defer_loading: tr::wire_bool_opt(
                        t.get("defer_loading").unwrap_or(&Value::Null),
                    ),
                    cache_control: cache_control_of(t.get("cache_control")),
                    ..ir::Tool::default()
                });
            }
            Some(ttype) => {
                if let Some(canonical) = canonical_anthropic(ttype) {
                    // Provider-hosted builtin (web_search family): keep the
                    // canonical name + config subset; never emit it as a
                    // function tool.
                    let mut config = Map::new();
                    for k in bt::BUILTIN_CONFIG_KEYS {
                        if let Some(v) = t.get(*k) {
                            config.insert(k.to_string(), v.clone());
                        }
                    }
                    let name = {
                        let n = str_or_empty(t.get("name").unwrap_or(&Value::Null));
                        if n.is_empty() {
                            canonical.to_string()
                        } else {
                            n
                        }
                    };
                    tools.push(ir::Tool {
                        name,
                        builtin: Some(canonical.to_string()),
                        builtin_config: Some(config),
                        cache_control: cache_control_of(t.get("cache_control")),
                        ..ir::Tool::new("", "")
                    });
                } else {
                    // Unknown server tool (code_execution, computer, ...):
                    // preserve it as an unmapped builtin so no surface
                    // mangles it into a function tool. The raw wire type
                    // and the surface that declared it ride builtin_config,
                    // so an Anthropic -> Anthropic round trip can re-emit it
                    // verbatim (round 178) while a provider that cannot host
                    // it still drops it with a warning.
                    let mut config = Map::new();
                    config.insert(bt::WIRE_TYPE_KEY.to_string(), json!(ttype));
                    config.insert(bt::WIRE_SURFACE_KEY.to_string(), json!("anthropic"));
                    let name = {
                        let n = str_or_empty(t.get("name").unwrap_or(&Value::Null));
                        if n.is_empty() {
                            ttype.to_string()
                        } else {
                            n
                        }
                    };
                    tools.push(ir::Tool {
                        name,
                        builtin: Some(ttype.to_string()),
                        builtin_config: Some(config),
                        cache_control: cache_control_of(t.get("cache_control")),
                        ..ir::Tool::new("", "")
                    });
                }
            }
        }
    }

    // -- tool_choice --------------------------------------------------------
    let mut tool_choice: Option<ir::ToolChoice> = None;
    let mut disable_parallel: Option<bool> = None;
    if let Some(Value::Object(tc_raw)) = body.get("tool_choice").filter(|v| py_truthy(v)) {
        // A typed-wrong disable_parallel_tool_use (a string, a number) rode
        // into GenParams verbatim and re-emitted straight into tool_choice,
        // which the API rejects — the same class the top_k guard fixes.
        disable_parallel = match tc_raw.get("disable_parallel_tool_use") {
            Some(Value::Bool(b)) => Some(*b),
            _ => None,
        };
        match tc_raw.get("type").and_then(|v| v.as_str()) {
            Some("any") => tool_choice = Some(ir::ToolChoice::Required),
            Some("tool") => {
                // Same explicit-null trap as the tool blocks: `.get(k, "")`
                // defaults only a missing key, so `"name": null` reached
                // the upstream as null (AUDIT #186).
                tool_choice = Some(ir::ToolChoice::Named(
                    tc_raw
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                ));
            }
            Some("auto") => tool_choice = Some(ir::ToolChoice::Auto),
            Some("none") => tool_choice = Some(ir::ToolChoice::None),
            _ => {}
        }
    }

    // -- thinking / output_config --------------------------------------------
    // Malformed thinking (e.g. a string) is ignored rather than crashing.
    let empty_map = Map::new();
    let thinking = match body.get("thinking") {
        Some(Value::Object(o)) => o,
        _ => &empty_map,
    };
    // Thinking modes (2026): enabled carries budget_tokens; adaptive is
    // model-driven (no budget); disabled turns thinking off and also maps to
    // reasoning_effort="none" so OpenAI upstreams disable reasoning.
    let mut thinking_type = thinking
        .get("type")
        .and_then(|v| v.as_str())
        .filter(|t| matches!(*t, "enabled" | "adaptive" | "disabled"))
        .map(String::from);
    let reasoning_effort = if thinking_type.as_deref() == Some("disabled") {
        Some("none".to_string())
    } else {
        None
    };

    // Structured outputs GA: output_config.format is the native json_schema
    // carrier (analogous to OpenAI's response_format.json_schema).
    let mut response_format: Option<ir::ResponseFormat> = None;
    let oc = match body.get("output_config") {
        Some(Value::Object(o)) => o,
        _ => &empty_map,
    };
    if let Some(Value::Object(oc_fmt)) = oc.get("format") {
        if oc_fmt.get("type").and_then(|v| v.as_str()) == Some("json_schema") {
            // A non-dict schema ("oops") rides the IR to the adapter, which
            // re-emits it verbatim into output_config.format.schema — an
            // upstream 400 naming no field the caller sent (AUDIT #359).
            // Coerce to the always-legal empty object, matching the
            // parameters_json_schema convention; the name is coerced like
            // every other text field.
            let json_schema = match oc_fmt.get("schema") {
                Some(Value::Object(o)) => o.clone(),
                _ => {
                    let mut m = Map::new();
                    m.insert("type".to_string(), json!("object"));
                    m
                }
            };
            response_format = Some(ir::ResponseFormat::JsonSchema {
                json_schema,
                name: oc_fmt
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                strict: tr::wire_bool_opt(oc_fmt.get("strict").unwrap_or(&Value::Null)),
            });
        }
    }
    // output_config.effort is where Claude Code's /effort command, the
    // effort slider, --effort and CLAUDE_CODE_EFFORT_LEVEL all land. Only
    // `format` used to be read and `output_config` was not in
    // _PASSTHROUGH_KEYS, so every effort selection was silently discarded
    // and the model always ran at the API default (AUDIT #156).
    let effort = oc
        .get("effort")
        .and_then(|v| v.as_str())
        .filter(|e| !e.is_empty())
        .map(String::from);

    let budget_raw = if thinking_type.as_deref() == Some("enabled") {
        thinking.get("budget_tokens").filter(|v| !v.is_null())
    } else {
        None
    };
    // Coerce numeric strings ("1024") and reject garbage: a str budget
    // reaches the Anthropic adapter's `<=`/`>` comparisons and raises
    // TypeError — a gateway 500 on a merely-odd client value.
    let thinking_budget = budget_raw.and_then(coerce_int_ladder);
    // A MALFORMED budget ("abc", true, 8000.5) must not leave thinking_type
    // "enabled" behind: the mode now legitimately turns thinking on at a
    // default budget when no budget was given, so a junk value would be
    // silently replaced by a real one. Drop the mode with the budget — the
    // knob the caller sent was the budget, and it was unusable.
    if thinking_type.as_deref() == Some("enabled")
        && budget_raw.is_some()
        && thinking_budget.is_none()
    {
        thinking_type = None;
    }

    // An integer out of range is refused here rather than riding to the
    // upstream (`check_output_cap`, AUDIT #629); `0` stays the pre-warm signal.
    let max_tokens = tr::check_output_cap(
        body.get("max_tokens")
            .filter(|v| !v.is_null())
            .and_then(coerce_int_ladder),
        "max_tokens",
    )
    .map_err(DialectError::new)?;

    // stop_sequences: the spec says list[str], but a bare string is a common
    // client mistake — treat it as ONE sequence, not one per character.
    let stop_seqs: Vec<String> = match body.get("stop_sequences") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        _ => Vec::new(),
    };

    let g = ir::GenParams {
        // coerce_float: the sampling-param sibling of the max_tokens/top_k
        // ladders above (AUDIT #83 class) — a typed-wrong temperature/top_p
        // rode verbatim to an upstream 400 naming nothing the caller sent.
        temperature: body.get("temperature").and_then(tr::coerce_float),
        top_p: body.get("top_p").and_then(tr::coerce_float),
        max_tokens,
        stop: stop_seqs,
        thinking_budget,
        thinking_type,
        reasoning_effort,
        effort,
        // `isinstance(True, int)` is True, so a raw isinstance guard let
        // `"top_k": true` through and emitted `{"top_k": true}` upstream.
        // `ir::coerce_int` is the existing helper for this job and rejects
        // bools explicitly — the fix AUDIT #187's own sketch named.
        top_k: body.get("top_k").and_then(ir::coerce_int),
        disable_parallel_tool_use: disable_parallel,
        response_format,
        ..ir::GenParams::default()
    };

    let mut extras = Map::new();
    for (k, v) in body {
        if PASSTHROUGH_KEYS.contains(&k.as_str()) {
            extras.insert(k.clone(), v.clone());
        }
    }
    // The allowlist is deliberate — these are the request params the Messages
    // API accepts — but a *modelled* key missing from it was a silent drop:
    // the caller's param vanished with no trace, which is how
    // `output_config` went missing (see the note above). Log the unmodelled
    // remainder so the next such gap is visible in a proxy log rather than in
    // a behaviour difference.
    note_unmodelled_params(body, &extras);
    // A typed-wrong passthrough value is dropped (None-drop) instead of
    // riding to the upstream verbatim (AUDIT #629). Note the report above
    // runs on the carried set BEFORE the drop, so a known param with a bad
    // value is not misreported as one this codec never heard of.
    let extras = tr::drop_malformed(extras, TYPED_PASSTHROUGH);

    Ok(ir::Request {
        model: model.to_string(),
        messages,
        tools,
        tool_choice,
        gen_params: g,
        stream: tr::wire_bool(body.get("stream").unwrap_or(&Value::Null)),
        extras,
        ..ir::Request::default()
    })
}

/// Decode one content block of a message into IR parts. Extracted from the
/// Python's inline loop; every arm preserves its guards and AUDIT notes.
fn decode_content_block(
    b: &Map<String, Value>,
    btype: &str,
    parts: &mut Vec<ir::Part>,
) -> Result<(), DialectError> {
    match btype {
        "text" => {
            parts.push(ir::Part::Text(ir::TextPart {
                text: b
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                cache_control: cache_control_of(b.get("cache_control")),
            }));
        }
        "image" => {
            // Python: src = b.get("source") or {} — a falsy (or missing)
            // source becomes an empty dict, which matches no source type and
            // logs unknown_source_type; a truthy non-dict source is
            // malformed_source (round 238).
            let empty = Map::new();
            let src = match b.get("source") {
                Some(v) if py_truthy(v) => match v.as_object() {
                    Some(o) => o,
                    None => {
                        tracing::debug!(target: super::TRACE_TARGET,
                            block_type = "image",
                            reason = "malformed_source",
                            "anthropic_unsupported_content_block"
                        );
                        return Ok(());
                    }
                },
                _ => &empty,
            };
            decode_image_block(b, src, parts);
        }
        "document" => {
            let empty = Map::new();
            let src = match b.get("source") {
                Some(v) if py_truthy(v) => match v.as_object() {
                    Some(o) => o,
                    None => return Ok(()), // same non-dict source guard as the image arm
                },
                _ => &empty,
            };
            // `name`/`context` are typed `str | None` and the adapter copies
            // them straight onto the outbound block, so a client sending
            // `"title": 5` had the junk stored in the IR and re-sent on every
            // later turn — an upstream 400 naming a field that looked fine to
            // the caller. The Responses codec guards the identical field
            // this way (AUDIT #184). Junk becomes absent rather than "".
            let name = b.get("title").and_then(|v| v.as_str()).map(String::from);
            let context = b.get("context").and_then(|v| v.as_str()).map(String::from);
            match src.get("type").and_then(|v| v.as_str()) {
                Some("base64") => {
                    let Some(raw_b64) = src
                        .get("data")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    else {
                        // Python twin (round 238): the drop must be visible.
                        tracing::debug!(target: super::TRACE_TARGET,
                            block_type = "document",
                            reason = "no_payload",
                            "anthropic_unsupported_content_block"
                        );
                        return Ok(()); // no payload: same junk as the image arm
                    };
                    let mime = match src.get("media_type") {
                        Some(Value::String(m)) => m.clone(),
                        _ => "application/pdf".to_string(),
                    };
                    parts.push(ir::Part::Document(ir::DocumentPart {
                        b64: Some(raw_b64.to_string()),
                        url: None,
                        mime,
                        name: name.clone(),
                        context: context.clone(),
                        file_id: None,
                        cache_control: cache_control_of(b.get("cache_control")),
                    }));
                }
                Some("url") => {
                    let Some(raw_url) = src
                        .get("url")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    else {
                        // Python twin (round 238): the drop must be visible.
                        tracing::debug!(target: super::TRACE_TARGET,
                            block_type = "document",
                            reason = "no_url",
                            "anthropic_unsupported_content_block"
                        );
                        return Ok(());
                    };
                    parts.push(ir::Part::Document(ir::DocumentPart {
                        b64: None,
                        url: Some(raw_url.to_string()),
                        mime: "application/pdf".to_string(),
                        name,
                        context,
                        file_id: None,
                        cache_control: cache_control_of(b.get("cache_control")),
                    }));
                }
                Some("file") => {
                    // Files-API reference. The image arm above decoded its
                    // `file` source; this arm did not, so a document the
                    // caller attached by id was dropped whole — the PDF, its
                    // title and its cache breakpoint — with no warning, and
                    // the model answered without it. The IR
                    // (`DocumentPart.file_id`) and the adapter's native
                    // re-emit already existed; only this decode was missing
                    // (round 198 did the same for the Responses surface).
                    let Some(raw_fid) = src
                        .get("file_id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    else {
                        // No id means no source at all: the adapter would
                        // re-render it as a base64 document with
                        // `"data": null` — the same bogus block the image
                        // arm drops (AUDIT #168).
                        return Ok(());
                    };
                    parts.push(ir::Part::Document(ir::DocumentPart {
                        b64: None,
                        url: None,
                        mime: "application/pdf".to_string(),
                        name,
                        context,
                        file_id: Some(raw_fid.to_string()),
                        cache_control: cache_control_of(b.get("cache_control")),
                    }));
                }
                _ => {
                    // Python twin (round 238): an unknown document source
                    // type has no IR part.
                    tracing::debug!(target: super::TRACE_TARGET,
                        block_type = "document",
                        reason = "unknown_source_type",
                        "anthropic_unsupported_content_block"
                    );
                }
            }
        }
        "tool_use" => {
            let raw_id = b
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let raw_id = match raw_id {
                // Mirror the tool_result guard (AUDIT #331): an empty id can
                // never be answered, and Anthropic rejects an unpaired
                // tool_use on replay (AUDIT #368).
                Some(id) => id.to_string(),
                None => return Err(DialectError::new("tool_use is missing 'id'")),
            };
            parts.push(ir::Part::ToolUse(ir::ToolUsePart {
                id: raw_id,
                // `b.get("name", "")` defaults only a MISSING key: an
                // explicit JSON null passed straight through and was
                // re-emitted upstream as `"name": null` (AUDIT #186). Coerce
                // like the text fields above.
                name: b
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                // Anthropic's `tool_use.input` is an OBJECT. `or {}` only
                // caught falsy values, so every truthy non-dict ("raw
                // string", [1, 2], 5) was forwarded verbatim and rejected
                // upstream far from its origin. Guard like the sibling read
                // in openai_chat.py.
                args: match b.get("input") {
                    Some(Value::Object(o)) => o.clone(),
                    _ => Map::new(),
                },
                builtin: None,
                block_type: ir::ToolUseBlockType::ToolUse,
                cache_control: cache_control_of(b.get("cache_control")),
                raw_args: None,
            }));
        }
        "server_tool_use" | "mcp_tool_use" => {
            // Server-side tools (web_search, code_execution, mcp, ...): the
            // PROVIDER executes these, so tag them builtin — the client
            // never dispatched them and cannot return a result. Keeping the
            // original block type matters on replay: an `mcp_tool_use`
            // paired with an `mcp_tool_result` must go back as
            // `mcp_tool_use` or the result is unpaired and Anthropic rejects
            // the history (AUDIT #156).
            let name = b
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            // `b.get("id", "")` defaults only a MISSING key: an explicit
            // JSON null came back as `None` (and any non-string passed
            // through untouched), so the IR carried an id that is not a str
            // and replay re-emitted it as the literal `"None"` on a
            // `*_tool_result` pair that names nothing — a 400 blamed on a
            // field the caller never wrote and could not see. Guard it like
            // `name` one line up (AUDIT #479).
            let id = b
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            parts.push(ir::Part::ToolUse(ir::ToolUsePart {
                id,
                name: name.clone(),
                args: match b.get("input") {
                    Some(Value::Object(o)) => o.clone(),
                    _ => Map::new(),
                },
                // `name or "server_tool"`: an empty name still tags the call
                // as hosted so the encoders suppress it.
                builtin: Some(if name.is_empty() {
                    "server_tool".to_string()
                } else {
                    name
                }),
                block_type: ir::ToolUseBlockType::parse_or_default(btype),
                cache_control: cache_control_of(b.get("cache_control")),
                raw_args: None,
            }));
        }
        "search_result" | "container_upload" | "tool_reference" => {
            // Blocks the IR has no first-class part for. They carry content
            // the model needs (a search result body, an uploaded file
            // reference, a deferred MCP tool reference), so render them as
            // text rather than dropping the block — silently losing a
            // `tool_reference` meant the model never learned which deferred
            // tool to load (AUDIT #156).
            let mut rendered = Map::new();
            for (k, v) in b {
                if k != "type" {
                    rendered.insert(k.clone(), v.clone());
                }
            }
            parts.push(ir::Part::Text(ir::TextPart {
                text: py_json_dumps(&Value::Object(rendered)),
                cache_control: None,
            }));
        }
        _ if btype == "tool_result" || btype.ends_with("_tool_result") => {
            // Covers user tool_result AND the server-tool result family
            // (web_search_tool_result, code_execution_tool_result,
            // mcp_tool_result, computer_tool_result, browser_tool_result).
            let mut images: Vec<ir::ImagePart> = Vec::new();
            let mut extra: Vec<Value> = Vec::new();
            let text: String = match b.get("content") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(items)) => {
                    let texts: Vec<&str> = items
                        .iter()
                        .filter(|blk| {
                            blk.get("type").and_then(|v| v.as_str()) == Some("text")
                                && blk.get("text").and_then(|v| v.as_str()).is_some()
                        })
                        .filter_map(|blk| blk.get("text").and_then(|v| v.as_str()))
                        .collect();
                    let joined: String = texts
                        .iter()
                        .filter(|t| !t.is_empty())
                        .copied()
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !joined.is_empty() {
                        joined
                    } else {
                        // keep non-text blocks, never base64 image blobs. The
                        // flattened JSON is the FALLBACK content for dialects
                        // with no block form (the OpenAI/Gemini arms read
                        // `content` as text); the Anthropic re-emit
                        // suppresses the duplicate text block at the adapter
                        // rather than emptying it here — emptying here
                        // starved the block-less dialects.
                        let others: Vec<&Value> = items
                            .iter()
                            .filter(|blk| {
                                blk.as_object().is_some_and(|o| {
                                    !matches!(
                                        o.get("type").and_then(|v| v.as_str()),
                                        Some("image") | Some("input_image")
                                    )
                                })
                            })
                            .collect();
                        if others.is_empty() {
                            String::new()
                        } else {
                            py_json_dumps(&Value::Array(others.into_iter().cloned().collect()))
                        }
                    }
                    // images/extra collected below (the Python's second
                    // loop over the same list).
                }
                // Python: `elif c is None: text = ""`. An explicit JSON
                // null arrives here as Some(Value::Null), not None, and used
                // to stringify to the literal "null".
                None | Some(Value::Null) => String::new(),
                Some(other) => py_json_dumps(other),
            };
            if let Some(Value::Array(items)) = b.get("content") {
                for blk in items {
                    let Some(blk) = blk.as_object() else {
                        // Python twin (round 238): reason="malformed".
                        tracing::debug!(target: super::TRACE_TARGET,
                            block_type = "tool_result",
                            reason = "malformed",
                            "anthropic_unsupported_content_block"
                        );
                        continue;
                    };
                    // Multimodal tool results: collect image blocks
                    // (base64/url/file sources) so providers with native
                    // image support can re-emit them.
                    if blk.get("type").and_then(|v| v.as_str()) == Some("image") {
                        let src = match blk.get("source") {
                            Some(v) if py_truthy(v) => match v.as_object() {
                                Some(o) => Some(o),
                                None => {
                                    // Python twin (round 238): a truthy
                                    // non-dict source is malformed; the falsy
                                    // path is the empty dict, which matches
                                    // no source type and stays silent.
                                    tracing::debug!(target: super::TRACE_TARGET,
                                        block_type = "tool_result",
                                        reason = "malformed_source",
                                        "anthropic_unsupported_content_block"
                                    );
                                    continue;
                                }
                            },
                            _ => None,
                        };
                        let Some(src) = src else {
                            continue; // non-dict source: skip, don't 500
                        };
                        match src.get("type").and_then(|v| v.as_str()) {
                            Some("base64") => {
                                let Some(raw_b64) = src
                                    .get("data")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                else {
                                    // No payload: the part re-encodes as
                                    // `"data": null` (AUDIT #168). Drop it.
                                    continue;
                                };
                                images.push(ir::ImagePart {
                                    b64: Some(raw_b64.to_string()),
                                    mime: match src.get("media_type") {
                                        Some(Value::String(m)) => m.clone(),
                                        _ => "image/png".to_string(),
                                    },
                                    cache_control: cache_control_of(blk.get("cache_control")),
                                    ..ir::ImagePart::new()
                                });
                            }
                            Some("url") => {
                                let Some(raw_url) = src
                                    .get("url")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                else {
                                    // Python twin (round 238).
                                    tracing::debug!(target: super::TRACE_TARGET,
                                        block_type = "tool_result",
                                        reason = "no_url",
                                        "anthropic_unsupported_content_block"
                                    );
                                    continue; // no URL: same junk as above
                                };
                                images.push(ir::ImagePart {
                                    url: Some(raw_url.to_string()),
                                    cache_control: cache_control_of(blk.get("cache_control")),
                                    ..ir::ImagePart::new()
                                });
                            }
                            Some("file") => {
                                let Some(raw_fid) = src
                                    .get("file_id")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                else {
                                    // Python twin (round 238).
                                    tracing::debug!(target: super::TRACE_TARGET,
                                        block_type = "tool_result",
                                        reason = "no_file_id",
                                        "anthropic_unsupported_content_block"
                                    );
                                    continue; // no file_id: no source at all
                                };
                                images.push(ir::ImagePart {
                                    file_id: Some(raw_fid.to_string()),
                                    cache_control: cache_control_of(blk.get("cache_control")),
                                    ..ir::ImagePart::new()
                                });
                            }
                            _ => {}
                        }
                        continue;
                    }
                    // Blocks with no IR representation but real meaning for
                    // the model — above all `tool_reference`, which is how
                    // tool search tells the model WHICH deferred tool to
                    // load. Keeping them only when the result carried no text
                    // at all meant the common "Found 1 tool. +
                    // tool_reference" result lost the reference and the
                    // model never discovered the tool. Carried verbatim for
                    // the Anthropic encoder; dialects without the block
                    // still get `content` — but only when it carries
                    // information the blocks themselves do not.
                    if blk.get("type").and_then(|v| v.as_str()) != Some("text") {
                        extra.push(Value::Object(blk.clone()));
                    }
                }
            }
            // A tool-result with no tool_use_id cannot be correlated to the
            // call it answers: upstream 400s, or worse, attaches the result
            // to the wrong call. Reject it here (AUDIT #331) rather than
            // substituting an empty/placeholder id.
            let tool_use_id = b
                .get("tool_use_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| DialectError::new("tool_result is missing 'tool_use_id'"))?;
            parts.push(ir::Part::ToolResult(ir::ToolResultPart {
                tool_use_id: tool_use_id.to_string(),
                content: text,
                is_error: b.get("is_error").map(py_truthy).unwrap_or(false),
                cache_control: cache_control_of(b.get("cache_control")),
                images,
                extra_blocks: extra,
                block_type: btype.to_string(),
            }));
        }
        "thinking" => {
            // Anthropic streams a null thinking value on redacted-thinking
            // turns; ThinkingPart.text is typed str and every downstream
            // consumer concatenates it — coerce once here rather than let
            // None crash the adapters (TypeError) or leak "thinking": null
            // back upstream.
            parts.push(ir::Part::Thinking(ir::ThinkingPart {
                text: b
                    .get("thinking")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                signature: b
                    .get("signature")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                ..Default::default()
            }));
        }
        "redacted_thinking" => {
            // Encrypted thinking block: preserve the blob verbatim so an
            // Anthropic upstream receives it back on replay (AUDIT #103).
            // Dropping it breaks tool-use continuity (the API requires the
            // prior assistant turn to carry it); other adapters see empty
            // text and skip it.
            parts.push(ir::Part::Thinking(ir::ThinkingPart {
                text: String::new(),
                block_type: ir::ThinkingBlockType::RedactedThinking,
                data: Some(
                    b.get("data")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                ),
                ..Default::default()
            }));
        }
        _ => {
            // Unknown content block type: the chain above has no catch-all,
            // so a future beta block was dropped with no trace. Mirror the
            // Responses codec's debug log (round 238).
            tracing::debug!(target: super::TRACE_TARGET, block_type = btype, "anthropic_unsupported_content_block");
        }
    }
    Ok(())
}

/// The image arm of the block decoder — shared by message images (base64 /
/// url / file sources). Split out of `decode_content_block` for length.
fn decode_image_block(b: &Map<String, Value>, src: &Map<String, Value>, parts: &mut Vec<ir::Part>) {
    match src.get("type").and_then(|v| v.as_str()) {
        Some("base64") => {
            let Some(raw_b64) = src
                .get("data")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                // A base64 source with no payload is junk, not an image: it
                // used to be re-emitted upstream as `"data": null` — a 400
                // that names no offending block (AUDIT #168). Drop it, like
                // the other malformed blocks in this loop.
                return;
            };
            parts.push(ir::Part::Image(ir::ImagePart {
                b64: Some(raw_b64.to_string()),
                // An explicit `"media_type": null` passed the dict.get
                // default and reached the upstream as null (AUDIT #187).
                mime: match src.get("media_type") {
                    Some(Value::String(m)) => m.clone(),
                    _ => "image/png".to_string(),
                },
                cache_control: cache_control_of(b.get("cache_control")),
                ..ir::ImagePart::new()
            }));
        }
        Some("url") => {
            let Some(raw_url) = src
                .get("url")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                // Python twin (round 238): the drop must be visible.
                tracing::debug!(target: super::TRACE_TARGET,
                    block_type = "image",
                    reason = "no_url",
                    "anthropic_unsupported_content_block"
                );
                return; // no URL to fetch: same junk as above
            };
            parts.push(ir::Part::Image(ir::ImagePart {
                url: Some(raw_url.to_string()),
                cache_control: cache_control_of(b.get("cache_control")),
                ..ir::ImagePart::new()
            }));
        }
        Some("file") => {
            let Some(raw_fid) = src
                .get("file_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                // With no file_id the part has no source at all and the
                // adapters re-render it as a base64 image with
                // `"data": null` — the same bogus media block (AUDIT #168).
                return;
            };
            parts.push(ir::Part::Image(ir::ImagePart {
                file_id: Some(raw_fid.to_string()),
                cache_control: cache_control_of(b.get("cache_control")),
                ..ir::ImagePart::new()
            }));
        }
        _ => {
            // Python twin (round 238): an unknown source type — including
            // the empty dict the falsy-source path yields — has no IR part.
            tracing::debug!(target: super::TRACE_TARGET,
                block_type = "image",
                reason = "unknown_source_type",
                "anthropic_unsupported_content_block"
            );
        }
    }
}

/// 2026 Anthropic top-level params the IR doesn't model as GenParams fields.
/// Known-safe to forward to an Anthropic upstream verbatim; other adapters
/// ignore extras they don't understand (subject to their drop_params policy).
pub const PASSTHROUGH_KEYS: &[&str] = &[
    "service_tier",
    "speed",
    "metadata",
    "mcp_servers",
    "container",
    "context_management",
    "fallbacks",
    "cache_control",
];

/// Passthrough params with the type the Messages wire defines for them. A
/// typed-wrong value is dropped (None-drop) instead of riding to the upstream
/// verbatim (AUDIT #629). The outer type is all that is claimed: `fallbacks`
/// takes a list of request objects OR the literal `"default"`, and
/// `container` an id or a parameters object, so a guess at the element shape
/// would have dropped legitimate values.
pub const TYPED_PASSTHROUGH: tr::TypedPassthroughTable = &[
    ("service_tier", tr::wire_str),
    ("speed", tr::wire_str),
    ("metadata", tr::wire_str_map),
    ("cache_control", tr::wire_object),
    ("container", tr::wire_str_or_object),
    ("context_management", tr::wire_object),
    ("mcp_servers", tr::wire_array),
    ("fallbacks", tr::wire_array_or_str),
];

/// Top-level keys this codec reads. Anything in the inbound body that is in
/// neither this set nor [`PASSTHROUGH_KEYS`] is dropped by the allowlist, and
/// [`note_unmodelled_params`] reports it.
///
/// Every name here must be a key `decode_request` actually reads at the TOP
/// level, or the set hides the very drop it exists to report. Two names were
/// removed for exactly that reason: `response_format` is read only as
/// `output_config.format` (never at the top level), so listing it made a
/// client's top-level `response_format` vanish silently; and `metadata` is
/// carried by `PASSTHROUGH_KEYS` (subtracted from the report anyway), so
/// listing it here misstated this set's own contract.
pub const READ_KEYS: &[&str] = &[
    "model",
    "messages",
    "system",
    "tools",
    "tool_choice",
    "max_tokens",
    "temperature",
    "top_p",
    "top_k",
    "stop_sequences",
    "stream",
    "thinking",
    "output_config",
];

/// Distinct dropped param names already logged, so a hot loop cannot flood
/// the proxy log with one line per request. Bounded: these names come from
/// the caller's request body, so an unbounded set is a slow memory leak that
/// a client sending unique junk keys can drive. Past the cap the dedup stops
/// (a few extra log lines) rather than the set growing without limit.
static UNMODELLED_LOGGED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
const UNMODELLED_LOGGED_CAP: usize = 1000;

/// Port of `_note_unmodelled_params` — log inbound params that were neither
/// read nor carried through. Observability only — the allowlist still decides
/// the request. Once per distinct key name per process, up to the cap.
fn note_unmodelled_params(body: &Map<String, Value>, extras: &Map<String, Value>) {
    let mut new: Vec<String> = Vec::new();
    for k in body.keys() {
        if READ_KEYS.contains(&k.as_str()) || extras.contains_key(k) {
            continue;
        }
        new.push(k.clone());
    }
    if new.is_empty() {
        return;
    }
    let mut guard = UNMODELLED_LOGGED.lock();
    let set = guard.get_or_insert_with(HashSet::new);
    new.retain(|k| !set.contains(k));
    if new.is_empty() {
        return;
    }
    if set.len() < UNMODELLED_LOGGED_CAP {
        for k in &new {
            set.insert(k.clone());
        }
    }
    new.sort();
    tracing::debug!(target: super::TRACE_TARGET, dropped = ?new, "anthropic_params_unmodelled");
}
