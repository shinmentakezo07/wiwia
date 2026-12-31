//! Decode side of the OpenAI Responses dialect.

use serde_json::{Map, Value};

use wiwi_ir::builtin_tools as bt;
use wiwi_ir::translation as tr;
use wiwi_ir::types as ir;
use wiwi_streaming::partial_json::repair_to_object;

use crate::common::*;

use super::helpers::{get, obj, s, truthy};

/// Port of `_load_args` — parse tool-call arguments, repairing a truncated
/// JSON string. A client replaying history may send arguments the upstream
/// stream never closed; parse them rather than dropping the whole call. A JSON
/// *object* (which some gateways emit instead of the spec's string) is used
/// directly.
pub fn load_args(raw_args: &Value) -> Map<String, Value> {
    if let Value::Object(m) = raw_args {
        return m.clone();
    }
    let text = match raw_args {
        Value::String(text) => text.as_str(),
        _ => return Map::new(),
    };
    if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(text) {
        return parsed;
    }
    repair_to_object(text).unwrap_or_default()
}

/// Port of `_decode_image` — parse an image reference, accepting a data URL
/// or a remote URL. Returns None (rather than raising) for a non-string value
/// so the caller skips the block instead of 500-ing (the codec's skip-don't-
/// crash policy). An EMPTY url is not a reference to anything: returning an
/// ImagePart for it sent a 4-byte "image" upstream (AUDIT #168).
pub(super) fn decode_image(url: &Value) -> Option<ir::ImagePart> {
    let url = match url {
        // The Python callers' or-ladder ends at "" (missing ⇒ empty); the
        // Rust twins end at Null, so a missing url is an EMPTY reference,
        // not a malformed one. Every drop is logged (round 238) so the
        // loss is visible rather than silent.
        Value::Null => {
            tracing::debug!(target: super::TRACE_TARGET,
                block_type = "image",
                reason = "empty_url",
                "responses_unsupported_content_block"
            );
            return None;
        }
        Value::String(s) => s.as_str(),
        _ => {
            tracing::debug!(target: super::TRACE_TARGET,
                block_type = "image",
                reason = "malformed_url",
                "responses_unsupported_content_block"
            );
            return None;
        }
    };
    if url.is_empty() {
        tracing::debug!(target: super::TRACE_TARGET,
            block_type = "image",
            reason = "empty_url",
            "responses_unsupported_content_block"
        );
        return None; // AUDIT #168
    }
    if let Some(rest) = url.strip_prefix("data:") {
        let (header, b64) = rest.split_once(',').unwrap_or((rest, ""));
        if b64.is_empty() {
            tracing::debug!(target: super::TRACE_TARGET,
                block_type = "image",
                reason = "empty_data_url",
                "responses_unsupported_content_block"
            );
            return None; // empty data URL payload: not an image (AUDIT #168)
        }
        let mime = header.split(';').next().unwrap_or("");
        let mut part = ir::ImagePart::new();
        part.b64 = Some(b64.to_string());
        if !mime.is_empty() {
            part.mime = mime.to_string();
        }
        return Some(part);
    }
    let mut part = ir::ImagePart::new();
    part.url = Some(url.to_string());
    Some(part)
}

/// Port of `_decode_document` — parse an `input_file` content block into a
/// DocumentPart. `name` is optional; junk becomes absent rather than ""
/// (AUDIT #184). `file_id` is a spec-legal Files-API reference (round 198).
pub(super) fn decode_document(c: &Map<String, Value>) -> Option<ir::DocumentPart> {
    let name = c.get("filename").and_then(Value::as_str).map(String::from);
    if let Some(file_id) = c.get("file_id").and_then(Value::as_str) {
        if !file_id.is_empty() {
            let mut doc = ir::DocumentPart::new();
            doc.file_id = Some(file_id.to_string());
            doc.name = name;
            return Some(doc);
        }
    }
    let raw = c
        .get("file_data")
        .filter(|v| truthy(v))
        .or_else(|| c.get("file_url").filter(|v| truthy(v)));
    let raw = match raw {
        // The Python or-ladder ends at "" — a missing payload is "no
        // payload", same as a non-string one (round 238).
        None => {
            tracing::debug!(target: super::TRACE_TARGET,
                block_type = "input_file",
                reason = "no_payload",
                "responses_unsupported_content_block"
            );
            return None;
        }
        Some(v) => match v.as_str() {
            Some(s) => s,
            // non-string file ref: skip rather than 500
            None => {
                tracing::debug!(target: super::TRACE_TARGET,
                    block_type = "input_file",
                    reason = "no_payload",
                    "responses_unsupported_content_block"
                );
                return None;
            }
        },
    };
    if raw.is_empty() {
        tracing::debug!(target: super::TRACE_TARGET,
            block_type = "input_file",
            reason = "no_payload",
            "responses_unsupported_content_block"
        );
        return None;
    }
    if let Some(rest) = raw.strip_prefix("data:") {
        let (header, b64) = rest.split_once(',').unwrap_or((rest, ""));
        if b64.is_empty() {
            tracing::debug!(target: super::TRACE_TARGET,
                block_type = "input_file",
                reason = "empty_data_url",
                "responses_unsupported_content_block"
            );
            return None; // empty data URL payload: not a document
        }
        let mime = header.split(';').next().unwrap_or("");
        let mut doc = ir::DocumentPart::new();
        doc.b64 = Some(b64.to_string());
        if !mime.is_empty() {
            doc.mime = mime.to_string();
        }
        doc.name = name;
        return Some(doc);
    }
    let mut doc = ir::DocumentPart::new();
    doc.url = Some(raw.to_string());
    doc.name = name;
    Some(doc)
}

/// Port of `_item_text` — flatten a function_call_output `output` into a
/// single string. Only string text contributes from a block list; any other
/// JSON-serializable payload rides as its JSON dump.
pub(super) fn item_text(item: &Map<String, Value>) -> String {
    let output = get(item, "output");
    if let Some(text) = output.as_str() {
        return text.to_string();
    }
    if let Some(list) = output.as_array() {
        let texts: Vec<&str> = list
            .iter()
            .filter_map(|c| {
                let co = c.as_object()?;
                let ctype = co.get("type").and_then(Value::as_str);
                if !matches!(ctype, Some("output_text") | Some("text")) {
                    return None;
                }
                co.get("text").and_then(Value::as_str)
            })
            .collect();
        let joined = texts.join(" ");
        if !joined.is_empty() {
            return joined;
        }
        return serde_json::to_string(output).unwrap_or_default();
    }
    if output.is_null() {
        return String::new();
    }
    serde_json::to_string(output).unwrap_or_default()
}

/// Port of `_item_images` — collect image blocks in a function_call_output
/// (computer-use screenshots), mirroring the chat codec's tool-image handling
/// so multimodal tool results keep their images on this surface too.
pub(super) fn item_images(item: &Map<String, Value>) -> Vec<ir::ImagePart> {
    let output = match get(item, "output").as_array() {
        Some(a) => a,
        None => return Vec::new(),
    };
    let mut images = Vec::new();
    for c in output {
        let co = match c.as_object() {
            Some(o) => o,
            None => {
                // Malformed block: skip rather than 500 on .get; the drop
                // is logged so it is visible (round 238).
                tracing::debug!(target: super::TRACE_TARGET, "responses_malformed_content_block");
                continue;
            }
        };
        let ctype = co.get("type").and_then(Value::as_str);
        if !matches!(
            ctype,
            Some("input_image") | Some("image") | Some("computer_screenshot")
        ) {
            continue;
        }
        let url = co
            .get("image_url")
            .filter(|v| truthy(v))
            .or_else(|| co.get("image").filter(|v| truthy(v)))
            .or_else(|| co.get("file_data").filter(|v| truthy(v)))
            .unwrap_or(&Value::Null);
        if let Some(img) = decode_image(url) {
            images.push(img);
        }
    }
    images
}

/// Port of `_decode_tool` — map one Responses tool entry onto an IR Tool.
fn decode_tool(t: &Map<String, Value>) -> ir::Tool {
    // A non-string type (a list, a dict) is unhashable: the registry lookups
    // would raise. Only a string names a tool kind, so anything else takes
    // the same default as the type-omitted case.
    let ttype: Option<&str> = t.get("type").and_then(Value::as_str);
    if ttype.is_none() || ttype == Some("function") {
        // A missing/non-string type is the untyped function-tool default the
        // sibling codecs take; the old branch only matched "function", so a
        // typeless entry fell through to the unknown-hosted arm and lost its
        // parameters/description.
        // A non-dict schema is otherwise stored verbatim and crashes arg
        // validation inside the stream pump (same empty-object default as
        // the missing case). A non-string `name`/`description` reaches the
        // IR typed str and crashes the fallback estimator (AUDIT #184/#186)
        // — coerce both at the boundary.
        let parameters_json_schema = match t.get("parameters") {
            Some(Value::Object(m)) => m.clone(),
            _ => obj(vec![("type", s("object"))]),
        };
        // Responses defers a function by the same field name the Anthropic
        // surface uses, so it round-trips unchanged. (The IR field is
        // `bool | None`; strict bools and 0/1 coerce like the Anthropic twin.)
        let tool = ir::Tool {
            name: str_or_empty(get(t, "name")),
            description: str_or_empty(get(t, "description")),
            parameters_json_schema,
            strict: t.get("strict").and_then(tr::wire_bool_opt),
            defer_loading: tr::wire_bool_opt(get(t, "defer_loading")),
            ..Default::default()
        };
        return tool;
    }
    if let Some(canonical) = bt::canonical_for("openai_responses", ttype.unwrap_or("")) {
        // Hosted builtin (web_search family). OpenAI nests domain filters
        // under "filters"; normalize to the flat config subset.
        let mut config = Map::new();
        for k in bt::BUILTIN_CONFIG_KEYS {
            if let Some(v) = t.get(*k) {
                config.insert((*k).to_string(), v.clone());
            }
        }
        if let Some(filters) = t.get("filters").and_then(Value::as_object) {
            for key in ["allowed_domains", "blocked_domains"] {
                if let Some(v) = filters.get(key) {
                    config.insert(key.to_string(), v.clone());
                }
            }
        }
        // Python `ir.Tool(name=..., builtin=..., builtin_config=...)` keeps
        // the dataclass default parameters_json_schema `{"type": "object"}`
        // (NOT `{}` — `Tool::default()`'s derive would give an empty map).
        let mut tool = ir::Tool::new(canonical, "");
        tool.builtin = Some(canonical.to_string());
        tool.builtin_config = Some(config);
        return tool;
    }
    // Unknown hosted tool (file_search, computer, ...): keep it builtin-shaped
    // so no surface mangles it into a function tool. The raw wire type and the
    // surface that declared it ride builtin_config, so a surface that owns the
    // spelling can re-emit it verbatim (round 179); every other surface drops
    // it with a warning. Both operands of `name or ttype` can be a non-string
    // — a null there crashes the fallback estimator (AUDIT #184/#186).
    let cfg = obj(vec![
        (
            bt::WIRE_TYPE_KEY,
            ttype.map(Value::from).unwrap_or(Value::Null),
        ),
        (bt::WIRE_SURFACE_KEY, s("openai_responses")),
    ]);
    let mut tool = ir::Tool::new("", "");
    let name = str_or_empty(get(t, "name"));
    tool.name = if !name.is_empty() {
        name
    } else {
        ttype.unwrap_or("").to_string()
    };
    tool.builtin = ttype.map(String::from);
    tool.builtin_config = Some(cfg);
    tool
}

/// Port of `_decode_tool_choice`.
fn decode_tool_choice(tc_raw: &Value) -> Option<ir::ToolChoice> {
    if let Some(v) = tc_raw.as_str() {
        return match v {
            "auto" => Some(ir::ToolChoice::Auto),
            "none" => Some(ir::ToolChoice::None),
            "required" => Some(ir::ToolChoice::Required),
            _ => None,
        };
    }
    let m = tc_raw.as_object()?;
    let ttype = m.get("type").and_then(Value::as_str);
    if ttype == Some("function") {
        // A non-string (or explicit-null) name reaches ToolChoiceNamed.name,
        // typed str, and every adapter renders it onto the wire
        // (AUDIT #184/#186). Same coercion as a MISSING name.
        return Some(ir::ToolChoice::Named(str_or_empty(get(m, "name"))));
    }
    if ttype == Some("allowed_tools") {
        // 2025 form: {"type": "allowed_tools", "mode": ..., "tools": [...]}.
        // Responses has no allowed-list concept in the IR; keep the mode.
        return if m.get("mode").and_then(Value::as_str) == Some("required") {
            Some(ir::ToolChoice::Required)
        } else {
            Some(ir::ToolChoice::Auto)
        };
    }
    match ttype {
        // Named HOSTED tool choice ({"type": "web_search"}): Responses allows
        // pinning a provider-hosted tool; preserve it instead of dropping.
        Some(t) if !t.is_empty() => Some(ir::ToolChoice::Named(t.to_string())),
        _ => None,
    }
}

/// Port of `_effort_str` — coerce a client-supplied reasoning effort to a
/// string or drop it. A list/dict straight off the wire used to reach the
/// effort→budget mapping and 500 the request (AUDIT #351).
fn effort_str(value: &Value) -> Option<String> {
    value.as_str().map(String::from)
}

/// Port of `_decode_response_format` — Responses nests structured-output
/// config under `text.format`. A non-dict `format` (e.g. "text") is treated
/// as unset (AUDIT #100); a junk schema is coerced like the sibling codecs
/// (AUDIT #359); a junk `name`/`strict` is dropped (AUDIT #184, round 213).
fn decode_response_format(text_field: &Value) -> Option<ir::ResponseFormat> {
    let tf = text_field.as_object()?;
    let fmt = tf.get("format").and_then(Value::as_object)?;
    match fmt.get("type").and_then(Value::as_str) {
        Some("json_schema") => {
            let json_schema = match fmt.get("schema") {
                Some(Value::Object(m)) => m.clone(),
                _ => obj(vec![("type", s("object"))]),
            };
            Some(ir::ResponseFormat::JsonSchema {
                json_schema,
                name: fmt.get("name").and_then(Value::as_str).map(String::from),
                strict: fmt.get("strict").and_then(tr::wire_bool_opt),
            })
        }
        Some("json_object") => Some(ir::ResponseFormat::JsonObject),
        _ => {
            // A structured-output format this codec cannot model is
            // dropped: log it so the loss is visible rather than silent
            // (round 238). A non-dict text/format never reaches here.
            tracing::debug!(target: super::TRACE_TARGET,
                format_type = ?fmt.get("type"),
                "responses_unsupported_response_format"
            );
            None
        }
    }
}

/// Port of `with_history` — prepend a stored response's items to this
/// request's `input`. `previous_response_id` is dropped: the caller's next
/// hop must carry the literal history, because the upstream never saw our id.
///
/// `previous_input` is the stored turn's INPUT half — the user's message and
/// any tool results that went with it — prepended BEFORE the previous turn's
/// output, because that is the order the conversation actually happened in.
/// Without it the replay carried only the assistant's half (AUDIT #350).
///
/// A malformed `input` (a dict, 123, true) is left EXACTLY as the caller sent
/// it so `decode_request`'s own shape rejection fires (AUDIT #352's
/// precondition); overwriting it with the history alone dropped the caller's
/// turn silently.
pub fn with_history(
    body: &Map<String, Value>,
    previous: &[Value],
    previous_input: Option<&[Value]>,
) -> Map<String, Value> {
    let mut merged = body.clone();
    merged.remove("previous_response_id");
    let mut items: Vec<Value> = Vec::new();
    if let Some(prev_input) = previous_input {
        items.extend(prev_input.iter().cloned());
    }
    items.extend(previous.iter().cloned());
    match merged.get("input") {
        Some(Value::String(text)) => items.push(Value::Object(obj(vec![
            ("type", s("message")),
            ("role", s("user")),
            ("content", s(text.clone())),
        ]))),
        Some(Value::Array(arr)) => items.extend(arr.iter().cloned()),
        // null / missing: build the merged items list (Python's `.get`
        // returns None for a missing key and an explicit null alike).
        None | Some(Value::Null) => {}
        // Malformed input: leave it for decode_request to reject (AUDIT #352).
        Some(_) => return merged,
    }
    merged.insert("input".to_string(), Value::Array(items));
    merged
}

/// Port of `decode_request` — decode a `/v1/responses` body into the IR.
///
/// Items/prompt decoding: message, function_call, function_call_output,
/// reasoning items with `encrypted_content`, hosted web_search /
/// tool_search items; `input` as string vs array. Raises
/// [`DialectError`] (HTTP 400) for shape errors the caller controls.
pub fn decode_request(
    body: &Map<String, Value>,
    previous_output: Option<&[Value]>,
) -> Result<ir::Request, DialectError> {
    let model = get(body, "model").as_str();
    if model.is_none() || model == Some("") {
        return Err(DialectError::new("'model' is required"));
    }
    let model = model.expect("checked non-empty above").to_string();
    if truthy(get(body, "previous_response_id")) && previous_output.is_none() {
        // Reachable only when the caller bypasses the store (state disabled,
        // or a direct codec call). The surface loads and key-checks the row
        // first and hands the items in as `previous_output`.
        return Err(DialectError::new(
            "previous_response_id is unknown or expired; send full input",
        ));
    }

    let mut messages: Vec<ir::Message> = Vec::new();
    if let Some(instructions) = get(body, "instructions").as_str() {
        if !instructions.is_empty() {
            messages.push(ir::Message {
                role: ir::Role::System,
                parts: vec![ir::Part::Text(ir::TextPart {
                    text: instructions.to_string(),
                    cache_control: None,
                })],
            });
        }
    }

    let raw_input = get(body, "input");
    let mut items: Vec<Value> = match raw_input {
        Value::String(text) => vec![Value::Object(obj(vec![
            ("type", s("message")),
            ("role", s("user")),
            ("content", s(text.clone())),
        ]))],
        Value::Array(arr) => arr.clone(),
        Value::Null => Vec::new(),
        // A non-list/non-string input used to fall through to an empty prompt:
        // the gateway called the upstream with nothing, got a 200, and billed
        // for an answer to a question nobody asked (AUDIT #352). A MISSING
        // input still means empty.
        _ => return Err(DialectError::new("'input' must be a string or a list")),
    };
    // Stored history first: the caller's own input is the continuation.
    if let Some(prev) = previous_output {
        if !prev.is_empty() {
            let mut merged = prev.to_vec();
            merged.extend(items);
            items = merged;
        }
    }

    for item in &items {
        let item = match item {
            Value::Object(m) => m,
            // Malformed item: skip rather than 500 (same policy as the chat
            // and anthropic codecs); the drop is logged (round 238).
            _ => {
                tracing::debug!(target: super::TRACE_TARGET, "responses_malformed_input_item");
                continue;
            }
        };
        // `item.get("type", "message")` defaults only a MISSING key: a null
        // or non-string type matches no arm and lands in the warning branch,
        // exactly like Python's None.
        let tval = item.get("type");
        let itype = tval.and_then(Value::as_str);
        if itype == Some("message") || (itype.is_none() && tval.is_none()) {
            decode_message_item(item, &mut messages);
        } else if itype == Some("function_call") {
            decode_function_call_item(item, &mut messages)?;
        } else if itype == Some("function_call_output") {
            decode_function_call_output_item(item, &mut messages)?;
        } else if itype == Some("web_search_call") || itype == Some("tool_search_call") {
            decode_hosted_search_item(itype.expect("matched above"), item, &mut messages);
        } else if itype == Some("reasoning") {
            decode_reasoning_item(item, &mut messages);
        } else {
            // Unsupported item (computer_call, mcp_call, item_reference,
            // ...): warn rather than reject — a client that currently gets
            // partial results keeps working, and the loss is visible.
            tracing::warn!(target: super::TRACE_TARGET, item_type = ?tval, "responses_unsupported_input_item");
        }
    }

    let raw_tools = get(body, "tools");
    if !raw_tools.is_null() && !raw_tools.is_array() {
        return Err(DialectError::new("'tools' must be a list")); // non-iterable → 500
    }
    let tools: Vec<ir::Tool> = raw_tools
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|t| {
                    let to = match t.as_object() {
                        Some(to) => to,
                        None => {
                            // A non-dict entry is not a tool: skip rather
                            // than 500, and leave a trace (round 238).
                            tracing::debug!(target: super::TRACE_TARGET, "responses_malformed_tool_skipped");
                            return None;
                        }
                    };
                    Some(decode_tool(to))
                })
                .collect()
        })
        .unwrap_or_default();
    let tc_raw = get(body, "tool_choice");
    let tool_choice = decode_tool_choice(tc_raw);
    if tool_choice.is_none() && !tc_raw.is_null() {
        // Nothing matched: the choice decodes to None, i.e. unconstrained,
        // which is not what the caller asked for. Leave a trace (round 238).
        // Missing and explicit-null both stay silent, like Python's
        // 'tc_raw is not None' check.
        tracing::debug!(target: super::TRACE_TARGET, "responses_unknown_tool_choice");
    }

    let raw_ptc = get(body, "parallel_tool_calls");
    let raw_reasoning = get(body, "reasoning");
    // `stop` is not a documented Responses param, but clients that send it
    // mean the same thing; junk (true, 7, {...}) is not a stop sequence —
    // forwarding it verbatim 400'd naming nothing the caller sent (AUDIT #185).
    // Same class as `max_output_tokens`: a non-int `top_k` was forwarded
    // upstream verbatim (AUDIT #187).
    let g = ir::GenParams {
        temperature: get(body, "temperature").pipe(tr::coerce_float),
        top_p: get(body, "top_p").pipe(tr::coerce_float),
        max_tokens: tr::wire_output_cap(get(body, "max_output_tokens"), "max_output_tokens")
            .map_err(DialectError::new)?,
        stop: stop_list(get(body, "stop")),
        seed: get(body, "seed").pipe(ir::coerce_int),
        top_k: get(body, "top_k").pipe(ir::coerce_int),
        parallel_tool_calls: raw_ptc.as_bool(),
        disable_parallel_tool_use: match raw_ptc {
            Value::Bool(false) => Some(true),
            _ => None,
        },
        reasoning_effort: raw_reasoning
            .as_object()
            .and_then(|r| effort_str(get(r, "effort"))),
        response_format: decode_response_format(get(body, "text")),
        ..Default::default()
    };

    // Params decode_request maps onto the IR; everything else rides
    // Request.extras so adapters that forward standard OpenAI fields still
    // see them. A typed-wrong passthrough value is dropped (None-drop)
    // instead of riding to the upstream verbatim (AUDIT #629).
    let mut extras = Map::new();
    for (k, v) in body {
        if !KNOWN_KEYS.contains(&k.as_str()) {
            extras.insert(k.clone(), v.clone());
        }
    }
    let mut extras = tr::drop_malformed(extras, TYPED_PASSTHROUGH);
    // `text` is denylisted above so the whole object could not ride extras,
    // but only `text.format` is read into the IR. `text.verbosity` is on the
    // adapters' explicit forward list — the decoder was discarding it before
    // it got there (AUDIT #369). Flatten it to the bare string the adapter
    // expects, mirroring the Chat surface's `verbosity` field.
    if let Some(verbosity) = get(body, "text")
        .as_object()
        .and_then(|t| t.get("verbosity"))
    {
        if let Some(v) = verbosity.as_str() {
            extras.insert("verbosity".to_string(), s(v));
        }
    }
    // `reasoning` is in KNOWN_KEYS so only `.effort` was read; a `summary`
    // selection ("detailed"/"none"/"auto") rode nothing at all — the same
    // class as text.verbosity (AUDIT #369). Hand the adapter the documented
    // bare-key form.
    if let Some(r_summary) = raw_reasoning.as_object().and_then(|r| r.get("summary")) {
        if let Some(v) = r_summary.as_str() {
            if !v.is_empty() {
                extras.insert("reasoning_summary".to_string(), s(v));
            }
        }
    }

    let mut req = ir::Request::new(model);
    req.messages = messages;
    req.tools = tools;
    req.tool_choice = tool_choice;
    req.gen_params = g;
    req.stream = tr::wire_bool(get(body, "stream"));
    req.extras = extras;
    Ok(req)
}

/// The `type: "message"` arm of [`decode_request`].
fn decode_message_item(item: &Map<String, Value>, messages: &mut Vec<ir::Message>) {
    let role = get(item, "role").as_str().unwrap_or("user");
    let content = get(item, "content");
    let mut parts: Vec<ir::Part> = Vec::new();
    if let Some(text) = content.as_str() {
        parts.push(ir::Part::Text(ir::TextPart {
            text: text.to_string(),
            cache_control: None,
        }));
    } else if let Some(blocks) = content.as_array() {
        for c in blocks {
            let co = match c.as_object() {
                Some(o) => o,
                // Malformed block: skip rather than 500 on .get; the drop
                // is logged so it is visible rather than silent (round 238).
                None => {
                    tracing::debug!(target: super::TRACE_TARGET, "responses_malformed_content_block");
                    continue;
                }
            };
            // `c.get("type", default)` defaults only a MISSING key; a null
            // or non-string type matches no arm (Python's None).
            let ctype = match co.get("type") {
                None => Some(if role == "assistant" {
                    "output_text"
                } else {
                    "input_text"
                }),
                Some(Value::String(v)) => Some(v.as_str()),
                Some(_) => None,
            };
            let ctype = match ctype {
                Some(ct) => ct,
                None => {
                    tracing::debug!(target: super::TRACE_TARGET, block_type = ?co.get("type"), "responses_unsupported_content_block");
                    continue;
                }
            };
            match ctype {
                "input_text" | "output_text" | "text" => {
                    // A non-string `text` reaches the IR typed str and later
                    // crashes the fallback estimator — a 500 on the success
                    // path, after the upstream was billed (AUDIT #184).
                    parts.push(ir::Part::Text(ir::TextPart {
                        text: str_or_empty(get(co, "text")),
                        cache_control: None,
                    }));
                }
                "input_image" | "image" => {
                    // `file_id` is a spec-legal image reference the Files API
                    // resolves server-side; ImagePart.file_id carries it so
                    // an Anthropic upstream can re-emit it natively.
                    let fid = co.get("file_id").and_then(Value::as_str);
                    if let Some(fid) = fid {
                        if !fid.is_empty() {
                            let mut img = ir::ImagePart::new();
                            img.file_id = Some(fid.to_string());
                            parts.push(ir::Part::Image(img));
                            continue;
                        }
                    }
                    let url = co
                        .get("image_url")
                        .filter(|v| truthy(v))
                        .unwrap_or(&Value::Null);
                    if let Some(img) = decode_image(url) {
                        parts.push(ir::Part::Image(img));
                    }
                }
                "input_file" => {
                    if let Some(doc) = decode_document(co) {
                        parts.push(ir::Part::Document(doc));
                    }
                }
                "input_audio" => {
                    let ia = co.get("input_audio").filter(|v| truthy(v));
                    let data = ia
                        .and_then(Value::as_object)
                        .and_then(|m| m.get("data"))
                        .and_then(Value::as_str);
                    match data {
                        Some(data) if !data.is_empty() => {
                            // A non-string format became `audio/5` on the IR
                            // and rode upstream — mirror the Chat twin's
                            // guard rather than forward junk (AUDIT #599).
                            let fmt = ia
                                .and_then(Value::as_object)
                                .and_then(|m| m.get("format"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let mime = if !fmt.is_empty() {
                                format!("audio/{fmt}")
                            } else {
                                "audio/wav".to_string()
                            };
                            parts.push(ir::Part::Audio(ir::AudioPart {
                                b64: Some(data.to_string()),
                                mime,
                            }));
                        }
                        _ => {
                            tracing::debug!(target: super::TRACE_TARGET,
                                block_type = ctype,
                                "responses_unsupported_content_block"
                            );
                        }
                    }
                }
                _ => {
                    tracing::debug!(target: super::TRACE_TARGET, block_type = ctype, "responses_unsupported_content_block");
                }
            }
        }
    }
    let ir_role = if role == "system" || role == "developer" {
        ir::Role::System
    } else if role == "assistant" {
        ir::Role::Assistant
    } else {
        ir::Role::User
    };
    messages.push(ir::Message {
        role: ir_role,
        parts,
    });
}

/// The `type: "function_call"` arm (AUDIT #368/#124/#184 guards included).
fn decode_function_call_item(
    item: &Map<String, Value>,
    messages: &mut Vec<ir::Message>,
) -> Result<(), DialectError> {
    let raw_args_val = get(item, "arguments");
    let raw_args: String = match raw_args_val {
        Value::Object(m) => serde_json::to_string(&Value::Object(m.clone())).unwrap_or_default(),
        Value::String(text) if !text.is_empty() => text.clone(),
        // A truthy scalar (5, true, ["a"]) is not a JSON argument string and
        // `raw_args` is typed `str | None` — the fallback estimator would
        // raise (AUDIT #184). Same guard the chat codec applies (AUDIT #124).
        _ => "{}".to_string(),
    };
    let call_id = get(item, "call_id").as_str();
    if call_id.is_none() || call_id == Some("") {
        // Mirror the function_call_output guard (AUDIT #331): a call with no
        // id can never be paired with a result (AUDIT #368).
        return Err(DialectError::new("function_call is missing 'call_id'"));
    }
    let mut part = ir::ToolUsePart::new(
        call_id.expect("checked above"),
        str_or_empty(get(item, "name")),
        load_args(&Value::String(raw_args.clone())),
    );
    part.raw_args = Some(raw_args);
    messages.push(ir::Message {
        role: ir::Role::Assistant,
        parts: vec![ir::Part::ToolUse(part)],
    });
    Ok(())
}

/// The `type: "function_call_output"` arm — images in a tool result
/// (computer-use screenshots) ride ToolResultPart.images so multimodal
/// adapters can re-emit them. A result with no call_id cannot be correlated
/// to the call it answers (AUDIT #331).
fn decode_function_call_output_item(
    item: &Map<String, Value>,
    messages: &mut Vec<ir::Message>,
) -> Result<(), DialectError> {
    let raw_call_id = get(item, "call_id").as_str();
    if raw_call_id.is_none() || raw_call_id == Some("") {
        return Err(DialectError::new(
            "function_call_output is missing 'call_id'",
        ));
    }
    let mut part = ir::ToolResultPart::new(raw_call_id.expect("checked above"), item_text(item));
    part.images = item_images(item);
    messages.push(ir::Message {
        role: ir::Role::Tool,
        parts: vec![ir::Part::ToolResult(part)],
    });
    Ok(())
}

/// The `web_search_call` / `tool_search_call` arm — a hosted
/// (provider-executed) tool call, the item the Responses surface itself emits
/// on the way out. Decode it so a stored turn continued with
/// `previous_response_id` round-trips: the upstream sees that a search ran
/// (AUDIT #575). Re-encoding renders it as a hosted tool on this surface;
/// other surfaces gate it on pairing.
fn decode_hosted_search_item(
    itype: &str,
    item: &Map<String, Value>,
    messages: &mut Vec<ir::Message>,
) {
    let (canonical, query, hosted_id): (&str, Value, &Value) = if itype == "web_search_call" {
        let query = get(item, "action")
            .as_object()
            .and_then(|a| a.get("query"))
            .cloned()
            .unwrap_or(Value::Null);
        ("web_search", query, get(item, "id"))
    } else {
        let query = get(item, "arguments")
            .as_object()
            .and_then(|a| a.get("query"))
            .cloned()
            .unwrap_or(Value::Null);
        // bm25 owns the shared "tool_search" wire type (registration order in
        // builtin_tools), so the round trip lands back on tool_search_call.
        ("tool_search_bm25", query, {
            // `call_id or id` — truthiness chain.
            let call_id = get(item, "call_id");
            if truthy(call_id) {
                call_id
            } else {
                get(item, "id")
            }
        })
    };
    let call_id = hosted_id.as_str().unwrap_or("");
    if call_id.is_empty() {
        // An id-less hosted call pairs with nothing and is useless on
        // replay; drop it rather than mint a fake id.
        tracing::warn!(target: super::TRACE_TARGET, item_type = itype, "responses_unsupported_input_item");
        return;
    }
    let mut args = Map::new();
    args.insert("query".to_string(), s(str_or_empty(&query)));
    let mut part = ir::ToolUsePart::new(call_id, canonical, args);
    part.builtin = Some(canonical.to_string());
    part.block_type = ir::ToolUseBlockType::ServerToolUse;
    messages.push(ir::Message {
        role: ir::Role::Assistant,
        parts: vec![ir::Part::ToolUse(part)],
    });
}

/// The `type: "reasoning"` arm — the opaque blob the Responses API demands
/// back on the next turn. Codex sends `include: ["reasoning.encrypted_content"]`
/// on EVERY request and must replay every output item verbatim, blob included
/// — without it the next turn is rejected and reasoning-model multi-turn
/// breaks on turn 2 (AUDIT #355). The item is emitted even when the summary is
/// empty, because the blob alone is what the API requires back.
fn decode_reasoning_item(item: &Map<String, Value>, messages: &mut Vec<ir::Message>) {
    let mut summary = get(item, "summary");
    if !truthy(summary) {
        summary = &Value::Null; // non-list/empty summary: nothing to flatten
    }
    let mut text = String::new();
    if let Some(entries) = summary.as_array() {
        let texts: Vec<&str> = entries
            .iter()
            .filter_map(|e| {
                let eo = e.as_object()?;
                eo.get("text").and_then(Value::as_str)
            })
            .collect();
        text = texts.join(" ");
    }
    let blob = get(item, "encrypted_content").as_str();
    let blob = match blob {
        Some(b) if !b.is_empty() => Some(b.to_string()),
        _ => None,
    };
    if !text.is_empty() || blob.is_some() {
        messages.push(ir::Message {
            role: ir::Role::Assistant,
            parts: vec![ir::Part::Thinking(ir::ThinkingPart {
                text,
                encrypted_content: blob,
                ..Default::default()
            })],
        });
    }
}

/// Params the surface knows and forwards without modelling, each with the
/// type the Responses wire defines for it. A typed-wrong value is dropped
/// (None-drop) instead of riding to the upstream verbatim (AUDIT #629). Only
/// fields whose *absent* form is the wire's documented default are listed —
/// so `include` (an output selector) and `max_tool_calls` (a cap) are not
/// here.
pub const TYPED_PASSTHROUGH: tr::TypedPassthroughTable = &[
    ("user", tr::wire_str),
    ("service_tier", tr::wire_str),
    ("truncation", tr::wire_str),
    ("prompt_cache_key", tr::wire_str),
    ("prompt_cache_retention", tr::wire_str),
    ("safety_identifier", tr::wire_str),
    ("store", tr::wire_bool_ok),
    ("background", tr::wire_bool_ok),
    ("top_logprobs", tr::wire_int),
    ("metadata", tr::wire_str_map),
    ("context_management", tr::wire_array),
    ("background_options", tr::wire_object),
    ("image", tr::wire_object),
    ("moderation", tr::wire_object),
    ("prompt_cache_options", tr::wire_object),
    ("storage_routing", tr::wire_object),
    ("stream_options", tr::wire_object),
    ("access_programs", tr::wire_object),
];

/// Params [`decode_request`] maps onto the IR; everything else rides
/// Request.extras so adapters that forward standard OpenAI fields still see
/// them.
const KNOWN_KEYS: &[&str] = &[
    "model",
    "input",
    "instructions",
    "previous_response_id",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "text",
    "stream",
    "temperature",
    "top_p",
    "max_output_tokens",
    "stop",
    "seed",
    "top_k",
];

// A tiny pipe helper for the Option-returning coercions over `get(...)`.
trait Pipe<T> {
    fn pipe(self, f: impl FnOnce(&Value) -> T) -> T;
}
impl Pipe<Option<f64>> for &Value {
    fn pipe(self, f: impl FnOnce(&Value) -> Option<f64>) -> Option<f64> {
        f(self)
    }
}
impl Pipe<Option<i64>> for &Value {
    fn pipe(self, f: impl FnOnce(&Value) -> Option<i64>) -> Option<i64> {
        f(self)
    }
}
