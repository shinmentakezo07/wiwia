//! Port of `wiwi/wire/openai_responses.py` — OpenAI Responses wire codec:
//! `/v1/responses` decode + stream events (`docs/CORE.md` §7.2 fsm_responses).
//!
//! State lives in the server's response store: the surface loads a stored
//! response's output items, hands them to [`decode_request`] as
//! `previous_output` (or to [`with_history`] to rewrite the body), and the
//! codec stays the pure translation layer.
//!
//! Porting notes:
//! * Python's `ctx: RequestContext` parameter on `encode_response` is unused
//!   by the codec and is dropped here (the wire crate does not depend on the
//!   context crate); everything else follows the Python signatures 1:1.
//! * Python's `dict[str, Any]` → `serde_json::Map<String, Value>`; bodies are
//!   built in the same key order the Python builds them (preserve_order).
//! * `ResponsesStreamEncoder::feed` returns `Vec<u8>` — an EMPTY vec is the
//!   Python `None` return. The terminal frame method is
//!   [`ResponsesStreamEncoder::completed`] (Python `_completed`); this surface
//!   has no `final_frame` — the caller emits `response.completed` via
//!   `completed()` after the delta loop.
//! * The streaming contract (binding): encoders never defend against illegal
//!   delta sequences; `UsageFinal` may repeat and may precede the last content
//!   delta — buffered last-write-wins, emitted once from the terminal frame.

use std::collections::{BTreeMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use wiwi_ir::builtin_tools as bt;
use wiwi_ir::translation as tr;
use wiwi_ir::types as ir;
use wiwi_streaming::deltas as dl;
use wiwi_streaming::deltas::IRStreamDelta;
use wiwi_streaming::machine::explain_encoder;
use wiwi_streaming::partial_json::repair_to_object;
use wiwi_streaming::sse;

use crate::common::*;

// ---------------------------------------------------------------------------
// small JSON helpers (Python's dict literals; preserve_order keeps insertion
// order, so building maps key-by-key reproduces the Python bodies byte-for-
// byte modulo orjson/serde_json escaping differences)
// ---------------------------------------------------------------------------

/// `&Value::Null` for a missing key — Python's `.get(k)` returns None, and
/// every helper in this module treats None and null identically.
fn get<'a>(m: &'a Map<String, Value>, k: &str) -> &'a Value {
    m.get(k).unwrap_or(&Value::Null)
}

/// Python truthiness for a decoded JSON value (None/False/0/""/[]/{} falsy).
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn s(v: impl Into<String>) -> Value {
    Value::String(v.into())
}

fn num(v: i64) -> Value {
    Value::Number(v.into())
}

fn obj(pairs: Vec<(&str, Value)>) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn empty_obj() -> Value {
    Value::Object(Map::new())
}

fn empty_arr() -> Value {
    Value::Array(Vec::new())
}

// ---------------------------------------------------------------------------
// decode-side helpers
// ---------------------------------------------------------------------------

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
fn decode_image(url: &Value) -> Option<ir::ImagePart> {
    let url = match url {
        // The Python callers' or-ladder ends at "" (missing ⇒ empty); the
        // Rust twins end at Null, so a missing url is an EMPTY reference,
        // not a malformed one. Every drop is logged (round 238) so the
        // loss is visible rather than silent.
        Value::Null => {
            tracing::debug!(
                block_type = "image",
                reason = "empty_url",
                "responses_unsupported_content_block"
            );
            return None;
        }
        Value::String(s) => s.as_str(),
        _ => {
            tracing::debug!(
                block_type = "image",
                reason = "malformed_url",
                "responses_unsupported_content_block"
            );
            return None;
        }
    };
    if url.is_empty() {
        tracing::debug!(
            block_type = "image",
            reason = "empty_url",
            "responses_unsupported_content_block"
        );
        return None; // AUDIT #168
    }
    if let Some(rest) = url.strip_prefix("data:") {
        let (header, b64) = rest.split_once(',').unwrap_or((rest, ""));
        if b64.is_empty() {
            tracing::debug!(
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
fn decode_document(c: &Map<String, Value>) -> Option<ir::DocumentPart> {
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
            tracing::debug!(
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
                tracing::debug!(
                    block_type = "input_file",
                    reason = "no_payload",
                    "responses_unsupported_content_block"
                );
                return None;
            }
        },
    };
    if raw.is_empty() {
        tracing::debug!(
            block_type = "input_file",
            reason = "no_payload",
            "responses_unsupported_content_block"
        );
        return None;
    }
    if let Some(rest) = raw.strip_prefix("data:") {
        let (header, b64) = rest.split_once(',').unwrap_or((rest, ""));
        if b64.is_empty() {
            tracing::debug!(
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
fn item_text(item: &Map<String, Value>) -> String {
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
fn item_images(item: &Map<String, Value>) -> Vec<ir::ImagePart> {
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
                tracing::debug!("responses_malformed_content_block");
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
            tracing::debug!(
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
                tracing::debug!("responses_malformed_input_item");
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
            tracing::warn!(item_type = ?tval, "responses_unsupported_input_item");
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
                            tracing::debug!("responses_malformed_tool_skipped");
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
        tracing::debug!("responses_unknown_tool_choice");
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
                    tracing::debug!("responses_malformed_content_block");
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
                    tracing::debug!(block_type = ?co.get("type"), "responses_unsupported_content_block");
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
                            tracing::debug!(
                                block_type = ctype,
                                "responses_unsupported_content_block"
                            );
                        }
                    }
                }
                _ => {
                    tracing::debug!(block_type = ctype, "responses_unsupported_content_block");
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
        tracing::warn!(item_type = itype, "responses_unsupported_input_item");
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

// ---------------------------------------------------------------------------
// response-object builders (shared by encode_response and the stream encoder)
// ---------------------------------------------------------------------------

/// Port of `_usage_obj` — the OpenAI Responses usage block, shared by the sync
/// and stream paths.
pub fn usage_obj(prompt: i64, output: i64, cached: i64, reasoning: i64) -> Map<String, Value> {
    obj(vec![
        ("input_tokens", num(prompt)),
        ("output_tokens", num(output)),
        ("total_tokens", num(prompt + output)),
        (
            "input_tokens_details",
            Value::Object(obj(vec![("cached_tokens", num(cached))])),
        ),
        (
            "output_tokens_details",
            Value::Object(obj(vec![("reasoning_tokens", num(reasoning))])),
        ),
    ])
}

/// Port of `_INCOMPLETE_REASONS` — stop_reason → Responses
/// `incomplete_details.reason`. A safety block is NOT a successful
/// completion; reporting "completed" would hide it from the client.
/// `context_window_exceeded` and `pause_turn` are here for the same reason:
/// both mean the turn did NOT complete, and reporting "completed" for a
/// context overflow removed the client's only auto-compact signal
/// (AUDIT #272/#358).
pub fn incomplete_reason(stop: &str) -> Option<&'static str> {
    match stop {
        "length" => Some("max_output_tokens"),
        "content_filter" => Some("content_filter"),
        // A context overflow is a truncation by another name; the spec's own
        // vocabulary for "the turn did not finish" is the reason string, and
        // `max_output_tokens` is the closest existing value.
        "context_window_exceeded" => Some("max_output_tokens"),
        // A paused turn (the provider yielded control back) is likewise not
        // a completion.
        "pause_turn" => Some("pause_turn"),
        _ => None,
    }
}

/// Cap on content buffered while a tool item is open (AUDIT #367). Matches the
/// Anthropic encoder's MAX_DEFERRED_CHARS: a model that narrates around a tool
/// call must not be able to grow this without bound, and the newest content is
/// the one worth keeping.
pub const MAX_DEFERRED_CHARS: usize = 64 * 1024;

/// Port of `_response_obj` — terminal response object, shared by
/// [`encode_response`] and the stream encoder's completed frame. Truncated or
/// filtered output is a distinct status ("incomplete" + incomplete_details).
/// `usage` is a `Value` because the Python helper accepts any mapping (its own
/// tests pass None); `created_at` is sync-path only.
pub fn response_obj(
    model: &str,
    req_id: &str,
    stop: &str,
    output: Vec<Map<String, Value>>,
    usage: Value,
    created_at: Option<i64>,
) -> Map<String, Value> {
    let mut resp = obj(vec![
        ("id", s(format!("resp_{req_id}"))),
        ("object", s("response")),
    ]);
    if let Some(ca) = created_at {
        resp.insert("created_at".to_string(), num(ca));
    }
    let reason = incomplete_reason(stop);
    resp.insert(
        "status".to_string(),
        s(if reason.is_some() {
            "incomplete"
        } else {
            "completed"
        }),
    );
    resp.insert("model".to_string(), s(model));
    resp.insert(
        "output".to_string(),
        Value::Array(output.into_iter().map(Value::Object).collect()),
    );
    resp.insert("usage".to_string(), usage);
    if let Some(reason) = reason {
        resp.insert(
            "incomplete_details".to_string(),
            Value::Object(obj(vec![("reason", s(reason))])),
        );
    }
    resp
}

// --- output item builders (shared by encode_response and the stream encoder) --

/// Port of `_reasoning_item` — a reasoning output item; `n` disambiguates
/// multiple thinking blocks. `encrypted_content` is the opaque blob the
/// Responses API hands back and demands back on the next turn (AUDIT #355);
/// it is emitted only when present — a reasoning item with no blob must not
/// grow a fake one.
pub fn reasoning_item(
    text: &str,
    req_id: &str,
    n: i64,
    encrypted_content: Option<&str>,
) -> Map<String, Value> {
    let mut item = obj(vec![
        ("type", s("reasoning")),
        ("id", s(format!("rs_{req_id}_{n}"))),
        (
            "summary",
            Value::Array(vec![Value::Object(obj(vec![
                ("type", s("summary_text")),
                ("text", s(text)),
            ]))]),
        ),
    ]);
    if let Some(ec) = encrypted_content {
        if !ec.is_empty() {
            item.insert("encrypted_content".to_string(), s(ec));
        }
    }
    item
}

/// Port of `_message_item_id` — the output item id for a streamed message
/// item. Streaming emits one message item per interleaved text run, so the id
/// has to be per-item: a bare `msg_<req>` gave a text run before a tool call
/// and the one flushed after it the same id, and a client accumulating output
/// items by id cannot tell two items with one name apart (AUDIT #375). The
/// non-stream path keeps the plain `msg_<req>` spelling.
pub fn message_item_id(req_id: &str, n: i64) -> String {
    format!("msg_{req_id}_{n}")
}

/// Port of `_message_item`.
pub fn message_item(text: &str, req_id: &str, n: Option<i64>) -> Map<String, Value> {
    let item_id = match n {
        Some(n) => message_item_id(req_id, n),
        None => format!("msg_{req_id}"),
    };
    obj(vec![
        ("type", s("message")),
        ("id", s(item_id)),
        ("status", s("completed")),
        ("role", s("assistant")),
        (
            "content",
            Value::Array(vec![Value::Object(obj(vec![
                ("type", s("output_text")),
                ("text", s(text)),
                ("annotations", empty_arr()),
            ]))]),
        ),
    ])
}

/// Port of `_function_call_item`.
pub fn function_call_item(
    item_id: &str,
    call_id: &str,
    name: &str,
    arguments: &str,
) -> Map<String, Value> {
    obj(vec![
        ("type", s("function_call")),
        ("id", s(item_id)),
        ("call_id", s(call_id)),
        ("name", s(name)),
        ("arguments", s(arguments)),
    ])
}

/// Port of `_builtin_is_tool_search` — true when a hosted builtin is a tool
/// search rather than a web search. The registry is the source of truth: both
/// `tool_search_bm25` and `tool_search_regex` map onto the Responses
/// surface's generic `tool_search` wire type, while `web_search` maps onto
/// `web_search`. Accepts either the canonical name or the Anthropic wire
/// spelling, since `ToolCallOpen.builtin` carries whatever the provider named
/// the block.
pub fn builtin_is_tool_search(builtin: Option<&str>) -> bool {
    let builtin = match builtin {
        Some(b) if !b.is_empty() => b,
        _ => return false,
    };
    let canonical = canonical_anthropic(builtin).unwrap_or(builtin);
    bt::wire_type_for("openai_responses", canonical) == Some("tool_search")
}

/// `bt::canonical_for("anthropic", ...)` plus the bare family-stem match
/// (`builtin_tools.py:canonical_for`, AUDIT #691): `wiwi-ir`'s port checks
/// `stem_` prefixes only, missing exact stems like `tool_search_tool_regex`.
fn canonical_anthropic(wire_type: &str) -> Option<&'static str> {
    if let Some(c) = bt::canonical_for("anthropic", wire_type) {
        return Some(c);
    }
    for (canonical, row) in bt::builtin_tool_types() {
        if let Some(Some(family)) = row.get("anthropic") {
            if let Some((stem, _)) = family.rsplit_once('_') {
                if wire_type == stem {
                    return Some(*canonical);
                }
            }
        }
    }
    None
}

/// Port of `_builtin_call_item` — A1 carve-out: a hosted builtin call is a
/// self-contained item. The Responses protocol has no separate result item
/// for hosted tools, so replay needs no pairing. Takes the query already
/// extracted — the sync path reads a parsed args dict while the stream path
/// parses a raw JSON string, and the two are not interchangeable (see
/// [`builtin_query`]).
///
/// A tool search is a DIFFERENT item type from a web search: labelling a
/// tool-search step as a web search told the client a search that never
/// happened had run, and hid the real one.
pub fn builtin_call_item(
    item_id: &str,
    query: &Value,
    builtin: Option<&str>,
) -> Map<String, Value> {
    // The model's args are unvalidated JSON: `{"query": 5}` must not put a
    // non-string into the item's string-typed query field.
    let query = query.as_str().unwrap_or("");
    if builtin_is_tool_search(builtin) {
        return obj(vec![
            ("type", s("tool_search_call")),
            ("id", s(item_id)),
            ("status", s("completed")),
            ("execution", s("server")),
            ("call_id", Value::Null),
            ("arguments", Value::Object(obj(vec![("query", s(query))]))),
        ]);
    }
    obj(vec![
        ("type", s("web_search_call")),
        ("id", s(item_id)),
        ("status", s("completed")),
        (
            "action",
            Value::Object(obj(vec![("type", s("search")), ("query", s(query))])),
        ),
    ])
}

/// Port of `_builtin_query` — extract the search query from a hosted call's
/// raw argument string. A well-formed JSON scalar or array parses cleanly but
/// has no `.get`: an upstream that streamed `[1]`, `5` or `"abc"` as the
/// arguments crashed the encoder mid-stream, after content had already been
/// sent (AUDIT #165). Only a JSON object can carry a query.
pub fn builtin_query(arguments: &str) -> Value {
    builtin_query_for(arguments, false)
}

/// Port of `_builtin_query(arguments, tool_search=...)` — with the regex
/// tool-search `pattern` fallback (AUDIT #691, UPDATE.md Round 235). Returns
/// a JSON string (`Value::String`).
pub fn builtin_query_for(arguments: &str, tool_search: bool) -> Value {
    let parsed: Value = if arguments.is_empty() {
        empty_obj()
    } else {
        serde_json::from_str(arguments).unwrap_or_else(|_| empty_obj())
    };
    match parsed {
        Value::Object(m) => Value::String(query_from_args(&m, tool_search)),
        _ => Value::String(String::new()),
    }
}

/// Port of `_query_from_args` — read `query` from hosted-tool args, falling
/// back to regex `pattern` when `tool_search` is set. A non-string `query`
/// (or null) falls back to a string `pattern` on tool search, else `""`.
pub fn query_from_args(args: &Map<String, Value>, tool_search: bool) -> String {
    if let Some(q) = args.get("query").and_then(Value::as_str) {
        return q.to_string();
    }
    if tool_search {
        if let Some(pat) = args.get("pattern").and_then(Value::as_str) {
            return pat.to_string();
        }
    }
    String::new()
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

/// Port of `encode_response` — re-encode a complete [`ir::AssistantTurn`] as
/// a non-streaming Responses payload.
///
/// (Python's first parameter is the `RequestContext`; the codec never reads
/// it, so it is not part of the Rust signature.)
pub fn encode_response(turn: &ir::AssistantTurn, model: &str, req_id: &str) -> Map<String, Value> {
    let mut output: Vec<Map<String, Value>> = Vec::new();
    // One counter across thinking/message/tool items: a function_call's item
    // id depends on how many items preceded it, so numbering each list
    // separately would renumber ids and break multi-turn replay.
    let mut out_id: i64 = 0;
    for t in &turn.thinking {
        // The blob rides on the item so the next turn can replay it
        // verbatim (AUDIT #355).
        output.push(reasoning_item(
            &t.text,
            req_id,
            out_id,
            t.encrypted_content.as_deref(),
        ));
        out_id += 1;
    }
    if !turn.text.is_empty() || (turn.thinking.is_empty() && turn.tool_calls.is_empty()) {
        // A message rides along when there is text, or when the turn is
        // EMPTY — the client needs some output to read. A reasoning-only or
        // tool-only turn carries its real items; an empty-string message
        // after them is noise the stream arm never emits, and on replay it
        // round-tripped into a placeholder text block (round 213).
        let mut item = message_item(&turn.text, req_id, None);
        if let Some(refusal) = turn.refusal.as_deref() {
            if !refusal.is_empty() {
                // Responses spells a refusal as its own content part
                // (AUDIT #618).
                let base: Vec<Value> = if turn.text == refusal {
                    Vec::new()
                } else {
                    item.get("content")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                };
                let mut content = base;
                content.push(Value::Object(obj(vec![
                    ("type", s("refusal")),
                    ("refusal", s(refusal)),
                ])));
                item.insert("content".to_string(), Value::Array(content));
            }
        }
        output.push(item);
        out_id += 1;
    }
    for t in &turn.tool_calls {
        if t.builtin.is_some() {
            // Provider-hosted call (web_search, ...): render as a hosted
            // item rather than a phantom function call the client cannot
            // dispatch. Keyed on the flag, not the name (AUDIT #156). Read
            // the parsed dict, not raw_args: a raw_args that failed to parse
            // must not blank an available query.
            // `_query_from_args(t.args, _builtin_is_tool_search(t.builtin))`
            // — tool search falls back to `pattern` when `query` is absent
            // or non-string (AUDIT #691).
            let query = Value::String(query_from_args(
                &t.args,
                builtin_is_tool_search(t.builtin.as_deref()),
            ));
            output.push(builtin_call_item(&t.id, &query, t.builtin.as_deref()));
        } else {
            let arguments =
                serde_json::to_string(&Value::Object(t.args.clone())).unwrap_or_default();
            output.push(function_call_item(
                &format!("fc_{req_id}_{out_id}"),
                &t.id,
                &t.name,
                &arguments,
            ));
        }
        out_id += 1;
    }
    let u = &turn.usage;
    // Usage convention re-base: OpenAI totals the prompt INCLUDING cached
    // tokens; an Anthropic-shaped upstream reports input_tokens EXCLUSIVE of
    // cache reads (cached_in_prompt=false). Re-emit in this surface's own
    // convention so an OpenAI client's totals are self-consistent. None —
    // emit verbatim rather than shift the total on a guess (round 213).
    let prompt_incl = tr::inclusive_prompt(u.prompt_tokens, u.cached_tokens, u.cached_in_prompt);
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut resp = response_obj(
        model,
        req_id,
        turn.stop_reason.as_str(),
        output,
        Value::Object(usage_obj(
            prompt_incl,
            u.completion_tokens,
            u.cached_tokens,
            u.reasoning_tokens,
        )),
        Some(created_at),
    );
    // The matched stop sequence (AUDIT #497): the Responses surface has no
    // `stop_sequence` field of its own, but the information was on the IR
    // and the caller had no way to learn it.
    if let Some(seq) = turn.stop_sequence.as_deref() {
        if !seq.is_empty() {
            resp.insert("stop_sequence".to_string(), s(seq));
        }
    }
    // Per-token logprobs (AUDIT #326): the Responses API has no logprobs
    // field, but the caller asked for them and the upstream billed for them.
    // None means "no logprobs" and is distinct from an empty dict.
    if let Some(logprobs) = &turn.logprobs {
        resp.insert("logprobs".to_string(), Value::Object(logprobs.clone()));
    }
    resp
}

// ---------------------------------------------------------------------------
// the stream encoder
// ---------------------------------------------------------------------------

/// Per-tool-call state, keyed by the IR stream's tool index, so interleaved
/// parallel tool calls (Open(0) Open(1) Args(0) ...) don't corrupt each
/// other's item ids / argument buffers. `args` is a LIST of fragments joined
/// once at close (round 182: string `+=` per fragment made a large tool call
/// quadratic on the event loop).
#[derive(Debug, Clone)]
pub struct ToolCallState {
    pub index: i64,
    pub name: String,
    pub call_id: String,
    pub args: Vec<String>,
    pub output_index: i64,
    pub builtin: Option<String>,
    /// Insertion sequence. Python dicts iterate in insertion order and
    /// `_close_tool`'s "next open sibling" picks the first-inserted remaining
    /// key; a BTreeMap alone would pick the smallest index instead.
    pub order: u64,
}

/// One deferred content entry: `(kind, text, encrypted_content)`.
#[derive(Debug, Clone)]
pub struct DeferredEntry {
    pub kind: &'static str,
    pub text: String,
    pub blob: Option<String>,
}

/// Port of `ResponsesStreamEncoder` — IR deltas → Responses SSE events
/// (`docs/CORE.md` §7.2 fsm_responses). Field names mirror the Python
/// private fields (underscores dropped per Rust convention):
/// `_item_open`→`item_open`, `_open_out`→`open_out`, `_tools`→`tools`,
/// `_deferred`→`deferred`, and so on.
#[derive(Debug)]
pub struct ResponsesStreamEncoder {
    pub model: String,
    pub req_id: String,
    pub seq: i64,
    /// "message" | "thinking" | "tool".
    pub item_open: Option<&'static str>,
    /// output_index of the currently open item.
    pub open_out: i64,
    pub usage: Option<dl::UsageFinal>,
    pub stop: ir::StopReason,
    /// The matched stop sequence from Finish (AUDIT #497, streaming half);
    /// surfaced on the terminal response object.
    pub stop_seq: Option<String>,
    /// Piece lists rather than repeated `+=`: joining once at close is O(n)
    /// total instead of O(n^2) copying for a long stream.
    pub text_buf: Vec<String>,
    pub think_buf: Vec<String>,
    /// The opaque `encrypted_content` blob of the open reasoning item, if the
    /// delta carried one. Codex demands it back on the next turn, so it must
    /// ride on the emitted item (AUDIT #355).
    pub think_blob: Option<String>,
    pub tools: BTreeMap<i64, ToolCallState>,
    pub open_tool: Option<i64>,
    /// Text/thinking that arrived while a tool item was open. It cannot be
    /// emitted inline — a text delta must never close an open tool item, or
    /// close_tool POPS the entry and the tool's later args fragments are
    /// dropped mid-call — so it is buffered here and flushed as its own
    /// output item on ToolCallClose, exactly as the Anthropic encoder's
    /// defer/flush pair does (AUDIT #367). This buffer used to not exist: the
    /// encoder returned None and the content was silently discarded.
    pub deferred: VecDeque<DeferredEntry>,
    pub deferred_chars: usize,
    /// Streaming logprobs accumulator (AUDIT #326): LogprobsDelta has no
    /// Responses event, so the tokens collect here for the terminal object.
    pub logprobs: Option<Map<String, Value>>,
    /// Closed item payloads (the dicts emitted by output_item.done), so the
    /// terminal response.completed/response.incomplete event can carry the
    /// full output array as the spec (and Codex CLI) require.
    pub output: Vec<Map<String, Value>>,
    order_counter: u64,
}

impl ResponsesStreamEncoder {
    pub fn new(model: impl Into<String>, req_id: impl Into<String>) -> Self {
        ResponsesStreamEncoder {
            model: model.into(),
            req_id: req_id.into(),
            seq: 0,
            item_open: None,
            open_out: -1,
            usage: None,
            stop: ir::StopReason::Stop,
            stop_seq: None,
            text_buf: Vec::new(),
            think_buf: Vec::new(),
            think_blob: None,
            tools: BTreeMap::new(),
            open_tool: None,
            deferred: VecDeque::new(),
            deferred_chars: 0,
            logprobs: None,
            output: Vec::new(),
            order_counter: 0,
        }
    }

    fn next_output_index(&mut self) -> i64 {
        self.open_out += 1;
        self.open_out
    }

    /// Port of `_evt` — one SSE data frame with the sequence number.
    pub fn evt(&mut self, etype: &str, payload: Map<String, Value>) -> Vec<u8> {
        let mut frame = Map::new();
        frame.insert("type".to_string(), s(etype));
        frame.insert("sequence_number".to_string(), num(self.seq));
        self.seq += 1;
        for (k, v) in payload {
            frame.insert(k, v);
        }
        let bytes = serde_json::to_vec(&Value::Object(frame)).unwrap_or_default();
        sse::sse_frame("", &bytes, None)
    }

    /// Port of `_item_done` — output_item.done, the one event every closed
    /// item has in common. The item is inserted at its `output_index`, not
    /// appended: the delta contract permits batch closes in ANY order, so
    /// the CLOSE order is not the display order. Appending put the terminal
    /// `response.completed.output` array in close order while the per-item
    /// events were in output_index order (AUDIT #357).
    pub fn item_done(&mut self, idx: i64, item: Map<String, Value>) -> Vec<u8> {
        while self.output.len() < idx as usize {
            self.output.push(Map::new());
        }
        if (idx as usize) < self.output.len() {
            self.output[idx as usize] = item.clone();
        } else {
            self.output.push(item.clone());
        }
        self.evt(
            "response.output_item.done",
            obj(vec![
                ("output_index", num(idx)),
                ("item", Value::Object(item)),
            ]),
        )
    }

    /// Port of `_hosted_item_id` — one id per hosted item, shared by its
    /// `added` and `done` frames. `ts_` for a tool search, `ws_` for any other
    /// hosted call. The two sites used to derive this independently, and the
    /// `done` half always minted `ws_` — a tool_search with no upstream call
    /// id was added as `ts_<req>_<n>` and completed as `ws_<req>_<n>`, so a
    /// client keying on the item id saw two items where the server had one.
    pub fn hosted_item_id(&self, n: i64, call_id: &str, builtin: Option<&str>) -> String {
        let prefix = if builtin_is_tool_search(builtin) {
            "ts"
        } else {
            "ws"
        };
        if !call_id.is_empty() {
            call_id.to_string()
        } else {
            format!("{prefix}_{}_{n}", self.req_id)
        }
    }

    /// Port of `_close_tool` — close a specific tool item by IR index
    /// (parallel-safe).
    pub fn close_tool(&mut self, index: i64) -> Vec<u8> {
        if self.item_open == Some("tool") && self.open_tool == Some(index) {
            // Keep text/thinking deferred while another sibling is open.
            // open_tool must name that sibling: StreamEnd calls close_item
            // before the final sweep, and None would leave the item
            // unfinished.
            self.item_open = if self.tools.len() > 1 {
                Some("tool")
            } else {
                None
            };
            self.open_tool = self.first_sibling(index);
        }
        let t = match self.tools.remove(&index) {
            Some(t) => t,
            None => return Vec::new(),
        };
        let idx = t.output_index;
        let n = t.index;
        // Fragments accumulate in a list and are joined once here: `+=` on
        // the accumulated string made a large tool call quadratic. The
        // gateway pump and the Anthropic encoder already use this shape.
        let args = t.args.concat();
        let mut out = Vec::new();
        if t.builtin.as_deref().is_some_and(|b| !b.is_empty()) {
            // Stream path has only the accumulated raw argument string.
            let item = builtin_call_item(
                &self.hosted_item_id(n, &t.call_id, t.builtin.as_deref()),
                &builtin_query_for(&args, builtin_is_tool_search(t.builtin.as_deref())),
                t.builtin.as_deref(),
            );
            out.extend_from_slice(&self.item_done(idx, item));
        } else {
            // The item id keys on the OUTPUT INDEX, not the IR tool index:
            // encode_response (the non-streaming twin) mints
            // `fc_{req_id}_{out_id}` from a counter over every output item —
            // thinking, message and tool alike. The stream used the IR tool
            // index instead, so the same turn carried TWO different ids for
            // the same call, and the gap grew with every preceding item
            // (AUDIT #356).
            let item_id = format!("fc_{}_{idx}", self.req_id);
            let item = function_call_item(&item_id, &t.call_id, &t.name, &args);
            out.extend_from_slice(&self.evt(
                "response.function_call_arguments.done",
                obj(vec![
                    ("item_id", s(item_id.clone())),
                    ("output_index", num(idx)),
                    ("arguments", s(args)),
                ]),
            ));
            out.extend_from_slice(&self.item_done(idx, item));
        }
        // Once the LAST open tool is closed the buffer is safe to emit (AUDIT
        // #367). It goes after the tool's own done event, preserving the
        // order the client saw the content in. With a parallel sibling still
        // open the flush waits for it: a message item emitted between the two
        // tools' done events would interleave output items mid-call. This
        // runs for a hosted (builtin) close too — that branch used to return
        // early, so narrative text written around a `web_search_call` was
        // buffered and never emitted (AUDIT #374).
        if self.tools.is_empty() {
            out.extend_from_slice(&self.flush_deferred());
        }
        out
    }

    /// Python's `next((i for i in self._tools if i != index), None)` — the
    /// first-inserted remaining sibling (Python dict iteration order).
    fn first_sibling(&self, index: i64) -> Option<i64> {
        self.tools
            .iter()
            .filter(|(k, _)| **k != index)
            .min_by_key(|(_, t)| t.order)
            .map(|(k, _)| *k)
    }

    /// Port of `_defer` — buffer content that arrived while a tool item was
    /// open. Capped like the Anthropic encoder's MAX_DEFERRED_CHARS: evict
    /// from the front so the newest content survives, and trim the boundary
    /// entry from its head rather than dropping it whole, so the buffer
    /// always ends up within the cap even when one delta is itself larger
    /// than it (AUDIT #376). A blob-only thinking delta (no text) still
    /// buffers an entry: the `encrypted_content` is what Codex must replay
    /// next turn (AUDIT #355), and the old `if not text: return` dropped it.
    pub fn defer(&mut self, kind: &'static str, text: &str, encrypted_content: Option<&str>) {
        if text.is_empty() && encrypted_content.is_none_or(|b| b.is_empty()) {
            return;
        }
        self.deferred.push_back(DeferredEntry {
            kind,
            text: text.to_string(),
            blob: encrypted_content.map(String::from),
        });
        // Charge the encrypted blob too: it is the largest part of a reasoning
        // entry and was excluded from the cap, so a stream of blob-only
        // thinking deltas behind an open tool could grow unbounded.
        let blob_len = encrypted_content.map_or(0, |b| b.chars().count());
        let mut total = self.deferred_chars + text.chars().count() + blob_len;
        while total > MAX_DEFERRED_CHARS && !self.deferred.is_empty() {
            let entry = self.deferred.pop_front().expect("checked non-empty");
            let entry_blob_len = entry.blob.as_deref().map_or(0, |b| b.chars().count());
            total -= entry.text.chars().count() + entry_blob_len;
            if total < MAX_DEFERRED_CHARS {
                let mut room = MAX_DEFERRED_CHARS - total;
                let mut blob = entry.blob;
                if let Some(b) = &blob {
                    let blen = b.chars().count();
                    if blen > room {
                        blob = None;
                    } else {
                        room -= blen;
                    }
                }
                let trimmed: String = if room > 0 && !entry.text.is_empty() {
                    entry
                        .text
                        .chars()
                        .rev()
                        .take(room)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect()
                } else {
                    String::new()
                };
                let kept_blob_len = blob.as_deref().map_or(0, |b| b.chars().count());
                if !trimmed.is_empty() || blob.is_some() {
                    total += trimmed.chars().count() + kept_blob_len;
                    self.deferred.push_front(DeferredEntry {
                        kind: entry.kind,
                        text: trimmed,
                        blob,
                    });
                }
                break;
            }
        }
        self.deferred_chars = total;
    }

    /// Port of `_flush_deferred` — emit buffered content as its own output
    /// item(s). Only safe when no tool item is open — the buffer exists
    /// precisely because one was. Consecutive same-kind entries coalesce
    /// into one item (AUDIT #375); the LAST blob in a thinking run wins —
    /// adapters send one blob per reasoning block, and a run is one block
    /// (AUDIT #355).
    pub fn flush_deferred(&mut self) -> Vec<u8> {
        if self.deferred.is_empty() {
            return Vec::new();
        }
        let mut runs: Vec<(&'static str, String, Option<String>)> = Vec::new();
        for entry in self.deferred.drain(..) {
            match runs.last_mut() {
                Some(last) if last.0 == entry.kind => {
                    last.1.push_str(&entry.text);
                    if entry.blob.as_deref().is_some_and(|b| !b.is_empty()) {
                        last.2 = entry.blob;
                    }
                }
                _ => runs.push((entry.kind, entry.text, entry.blob)),
            }
        }
        let mut out = Vec::new();
        for (kind, text, blob) in runs {
            if kind == "thinking" {
                out.extend_from_slice(&self.reasoning_item_events(&text, blob.as_deref()));
            } else {
                out.extend_from_slice(&self.message_item_events(&text));
            }
        }
        self.deferred.clear();
        self.deferred_chars = 0;
        out
    }

    /// Port of `_reasoning_item_events` — add → summary delta → summary done
    /// → item.done for a reasoning item. `encrypted_content` is the AUDIT
    /// #355 blob: when the reasoning was buffered behind an open tool item,
    /// the flush path used to drop it, so a Codex turn whose thinking
    /// interleaved with a tool call replayed WITHOUT its blob and the next
    /// request was rejected with "'encrypted_content' is required".
    fn reasoning_item_events(&mut self, text: &str, encrypted_content: Option<&str>) -> Vec<u8> {
        let oi = self.next_output_index();
        let item_id = format!("rs_{}_{oi}", self.req_id);
        let mut out = Vec::new();
        out.extend_from_slice(&self.evt(
            "response.output_item.added",
            obj(vec![
                ("output_index", num(oi)),
                (
                    "item",
                    Value::Object(obj(vec![
                        ("type", s("reasoning")),
                        ("id", s(item_id.clone())),
                        ("summary", empty_arr()),
                    ])),
                ),
            ]),
        ));
        if !text.is_empty() {
            out.extend_from_slice(&self.evt(
                "response.reasoning_summary_text.delta",
                obj(vec![
                    ("item_id", s(item_id.clone())),
                    ("output_index", num(oi)),
                    ("delta", s(text)),
                ]),
            ));
            out.extend_from_slice(&self.evt(
                "response.reasoning_summary_text.done",
                obj(vec![
                    ("item_id", s(item_id)),
                    ("output_index", num(oi)),
                    ("text", s(text)),
                ]),
            ));
        }
        // item_done, not a bare event: it records the item so the terminal
        // response.completed output array carries it too.
        out.extend_from_slice(&self.item_done(
            oi,
            reasoning_item(text, &self.req_id, oi, encrypted_content),
        ));
        out
    }

    /// Port of `_message_item_events` — add → content_part.added →
    /// text.done → content_part.done → item.done. Clients (Codex CLI) build
    /// the visible text from the delta events; the .done frames alone are not
    /// enough to render it.
    fn message_item_events(&mut self, text: &str) -> Vec<u8> {
        let oi = self.next_output_index();
        let item_id = message_item_id(&self.req_id, oi);
        let mut out = Vec::new();
        out.extend_from_slice(&self.evt(
            "response.output_item.added",
            obj(vec![
                ("output_index", num(oi)),
                (
                    "item",
                    Value::Object(obj(vec![
                        ("type", s("message")),
                        ("id", s(item_id.clone())),
                        ("status", s("in_progress")),
                        ("role", s("assistant")),
                        ("content", empty_arr()),
                    ])),
                ),
            ]),
        ));
        out.extend_from_slice(&self.evt(
            "response.content_part.added",
            obj(vec![
                ("item_id", s(item_id.clone())),
                ("output_index", num(oi)),
                ("content_index", num(0)),
                (
                    "part",
                    Value::Object(obj(vec![
                        ("type", s("output_text")),
                        ("text", s("")),
                        ("annotations", empty_arr()),
                    ])),
                ),
            ]),
        ));
        out.extend_from_slice(&self.evt(
            "response.output_text.delta",
            obj(vec![
                ("item_id", s(item_id.clone())),
                ("output_index", num(oi)),
                ("content_index", num(0)),
                ("delta", s(text)),
            ]),
        ));
        out.extend_from_slice(&self.evt(
            "response.output_text.done",
            obj(vec![
                ("item_id", s(item_id.clone())),
                ("output_index", num(oi)),
                ("content_index", num(0)),
                ("text", s(text)),
            ]),
        ));
        out.extend_from_slice(&self.evt(
            "response.content_part.done",
            obj(vec![
                ("item_id", s(item_id.clone())),
                ("output_index", num(oi)),
                ("content_index", num(0)),
                (
                    "part",
                    Value::Object(obj(vec![
                        ("type", s("output_text")),
                        ("text", s(text)),
                        ("annotations", empty_arr()),
                    ])),
                ),
            ]),
        ));
        out.extend_from_slice(&self.item_done(oi, message_item(text, &self.req_id, Some(oi))));
        out
    }

    /// Port of `_close_item` — close the currently open output item (if any).
    pub fn close_item(&mut self) -> Vec<u8> {
        let kind = match self.item_open {
            Some(kind) => kind,
            None => return Vec::new(),
        };
        let idx = self.open_out;
        self.item_open = None;
        match kind {
            "message" => {
                let text = self.text_buf.concat();
                let item_id = message_item_id(&self.req_id, idx);
                let mut out = Vec::new();
                out.extend_from_slice(&self.evt(
                    "response.output_text.done",
                    obj(vec![
                        ("item_id", s(item_id.clone())),
                        ("output_index", num(idx)),
                        ("content_index", num(0)),
                        ("text", s(text.clone())),
                    ]),
                ));
                out.extend_from_slice(&self.evt(
                    "response.content_part.done",
                    obj(vec![
                        ("item_id", s(item_id)),
                        ("output_index", num(idx)),
                        ("content_index", num(0)),
                        (
                            "part",
                            Value::Object(obj(vec![
                                ("type", s("output_text")),
                                ("text", s(text.clone())),
                                ("annotations", empty_arr()),
                            ])),
                        ),
                    ]),
                ));
                out.extend_from_slice(
                    &self.item_done(idx, message_item(&text, &self.req_id, Some(idx))),
                );
                out
            }
            "thinking" => {
                let think = self.think_buf.concat();
                // The blob rides on the emitted item: Codex must replay it
                // on the next turn (AUDIT #355).
                let item = reasoning_item(&think, &self.req_id, idx, self.think_blob.as_deref());
                self.think_blob = None;
                let mut out = Vec::new();
                if !think.is_empty() {
                    let item_id = item.get("id").cloned().unwrap_or(Value::Null);
                    out.extend_from_slice(&self.evt(
                        "response.reasoning_summary_text.done",
                        obj(vec![
                            ("item_id", item_id),
                            ("output_index", num(idx)),
                            ("text", s(think)),
                        ]),
                    ));
                }
                out.extend_from_slice(&self.item_done(idx, item));
                out
            }
            // kind == "tool": delegate to close_tool, which POPS the entry
            // from self.tools: reading it in place would leave the tool
            // recorded as open, so the tool's own ToolCallClose later
            // re-emits a second output_item.done at the same output_index —
            // Codex CLI then counts a phantom tool call.
            _ => self
                .open_tool
                .map(|i| self.close_tool(i))
                .unwrap_or_default(),
        }
    }

    /// Port of `explain` — stable one-line state summary (round 204; see
    /// `streaming.machine.explain_encoder`).
    pub fn explain(&self) -> String {
        explain_encoder(
            self.item_open,
            &self.tools.keys().copied().collect::<Vec<i64>>(),
            self.deferred.len(),
            self.deferred_chars,
            self.tools.len(),
            self.usage.is_some(),
        )
    }

    /// Port of `feed` — one IR delta in, SSE frame bytes out (an EMPTY vec
    /// is the Python `None` return).
    pub fn feed(&mut self, d: &IRStreamDelta) -> Vec<u8> {
        match d {
            IRStreamDelta::StreamStart(_) => self.evt(
                "response.created",
                obj(vec![(
                    "response",
                    Value::Object(obj(vec![
                        ("id", s(format!("resp_{}", self.req_id))),
                        ("object", s("response")),
                        ("status", s("in_progress")),
                        ("model", s(self.model.clone())),
                        ("output", empty_arr()),
                    ])),
                )]),
            ),
            IRStreamDelta::TextDelta(t) => {
                // A text delta must never close an open tool item: close_item
                // POPS the tool, so its later args fragments would be dropped
                // and output_item.done would fire mid-stream (Codex CLI
                // counts a half-finished call). Buffer it instead and flush
                // it as its own item when the tool closes (AUDIT #367).
                if self.item_open == Some("tool") {
                    self.defer("text", &t.text, None);
                    return Vec::new();
                }
                let mut out = Vec::new();
                if self.item_open != Some("message") {
                    out.extend_from_slice(&self.close_item());
                    let oi = self.next_output_index();
                    let item_id = message_item_id(&self.req_id, oi);
                    out.extend_from_slice(&self.evt(
                        "response.output_item.added",
                        obj(vec![
                            ("output_index", num(oi)),
                            (
                                "item",
                                Value::Object(obj(vec![
                                    ("type", s("message")),
                                    ("id", s(item_id.clone())),
                                    ("status", s("in_progress")),
                                    ("role", s("assistant")),
                                    ("content", empty_arr()),
                                ])),
                            ),
                        ]),
                    ));
                    out.extend_from_slice(&self.evt(
                        "response.content_part.added",
                        obj(vec![
                            ("item_id", s(item_id)),
                            ("output_index", num(oi)),
                            ("content_index", num(0)),
                            (
                                "part",
                                Value::Object(obj(vec![
                                    ("type", s("output_text")),
                                    ("text", s("")),
                                    ("annotations", empty_arr()),
                                ])),
                            ),
                        ]),
                    ));
                    self.item_open = Some("message");
                    self.text_buf = Vec::new();
                }
                self.text_buf.push(t.text.clone());
                let item_id = message_item_id(&self.req_id, self.open_out);
                out.extend_from_slice(&self.evt(
                    "response.output_text.delta",
                    obj(vec![
                        ("item_id", s(item_id)),
                        ("output_index", num(self.open_out)),
                        ("content_index", num(0)),
                        ("delta", s(t.text.clone())),
                    ]),
                ));
                out
            }
            IRStreamDelta::ThinkingDelta(t) => {
                // A blob-only delta carries no summary text but DOES carry
                // the opaque encrypted_content the next turn must replay, so
                // it must not be dropped (AUDIT #355). The blob alone is
                // enough to open a reasoning item.
                if t.text.is_empty() && t.encrypted_content.as_deref().is_none_or(|b| b.is_empty())
                {
                    return Vec::new(); // signature-only delta: no Responses representation
                }
                // Same interleave policy as TextDelta: never close an open
                // tool item from a thinking delta; buffer rather than drop
                // (AUDIT #367). The blob rides the deferred entry itself:
                // think_blob is consumed by close_item, which the flush
                // bypasses (AUDIT #355's interleave hole).
                if self.item_open == Some("tool") {
                    self.defer("thinking", &t.text, t.encrypted_content.as_deref());
                    return Vec::new();
                }
                let mut out = Vec::new();
                if self.item_open != Some("thinking") {
                    out.extend_from_slice(&self.close_item());
                    let oi = self.next_output_index();
                    let item_id = format!("rs_{}_{oi}", self.req_id);
                    out.extend_from_slice(&self.evt(
                        "response.output_item.added",
                        obj(vec![
                            ("output_index", num(oi)),
                            (
                                "item",
                                Value::Object(obj(vec![
                                    ("type", s("reasoning")),
                                    ("id", s(item_id)),
                                    ("summary", empty_arr()),
                                ])),
                            ),
                        ]),
                    ));
                    self.item_open = Some("thinking");
                    self.think_buf = Vec::new();
                    self.think_blob = None;
                }
                self.think_buf.push(t.text.clone());
                if let Some(blob) = t.encrypted_content.as_deref() {
                    if !blob.is_empty() {
                        self.think_blob = Some(blob.to_string());
                    }
                }
                if t.text.is_empty() {
                    // Blob-only: the item is opened, nothing to stream yet.
                    return out;
                }
                let item_id = format!("rs_{}_{oi}", self.req_id, oi = self.open_out);
                out.extend_from_slice(&self.evt(
                    "response.reasoning_summary_text.delta",
                    obj(vec![
                        ("item_id", s(item_id)),
                        ("output_index", num(self.open_out)),
                        ("delta", s(t.text.clone())),
                    ]),
                ));
                out
            }
            IRStreamDelta::LogprobsDelta(lp) => {
                // Per-token logprobs (streaming half of AUDIT #326): no
                // per-token event exists on this surface, so the frames MERGE
                // here for the terminal response.completed payload — keeping
                // only the last handed the caller logprobs for the final
                // token alone (round 213).
                if let Some(new) = lp.logprobs.as_ref() {
                    if !new.is_empty() {
                        // The crate's merge_logprobs is None-in/None-out; the
                        // Python twin initializes the accumulator on the
                        // first frame (`if not acc: return new`), so seed an
                        // empty map for the first frame.
                        let base = self.logprobs.clone().unwrap_or_default();
                        self.logprobs = dl::merge_logprobs(Some(base), Some(new));
                    }
                }
                Vec::new()
            }
            IRStreamDelta::ToolCallOpen(d) => {
                let mut out = Vec::new();
                // Only close the open item if it's a message/thinking —
                // parallel tool calls are siblings, not sequential; don't
                // prematurely close an already-open tool.
                if self.item_open.is_some() && self.item_open != Some("tool") {
                    out.extend_from_slice(&self.close_item());
                }
                let n = d.index;
                // A repeat Open on an index that is STILL open supersedes it,
                // and the insert below is about to overwrite `tools[n]` — so
                // the superseded item could never be output_item.done, and
                // the client saw an item that was added and never completed
                // while the output index ran on. Close it first (round 176,
                // the encoder half).
                out.extend_from_slice(&self.close_tool(n));
                let oi = self.next_output_index();
                self.order_counter += 1;
                self.tools.insert(
                    n,
                    ToolCallState {
                        index: n,
                        name: d.name.clone(),
                        call_id: d.id.clone(),
                        args: Vec::new(),
                        output_index: oi,
                        builtin: d.builtin.clone(),
                        order: self.order_counter,
                    },
                );
                self.open_tool = Some(n);
                // A1 carve-out: hosted builtin calls open as self-contained
                // items (replay-safe: no separate result item exists in this
                // protocol). A tool search opens as its own item type, not a
                // web search.
                let item = if d.builtin.is_some() {
                    let item_id = self.hosted_item_id(n, &d.id, d.builtin.as_deref());
                    if builtin_is_tool_search(d.builtin.as_deref()) {
                        obj(vec![
                            ("type", s("tool_search_call")),
                            ("id", s(item_id)),
                            ("status", s("in_progress")),
                            ("execution", s("server")),
                            ("call_id", Value::Null),
                            ("arguments", empty_obj()),
                        ])
                    } else {
                        obj(vec![
                            ("type", s("web_search_call")),
                            ("id", s(item_id)),
                            ("status", s("in_progress")),
                            (
                                "action",
                                Value::Object(obj(vec![("type", s("search")), ("query", s(""))])),
                            ),
                        ])
                    }
                } else {
                    // Keyed on the OUTPUT INDEX so the streamed id matches
                    // the non-streaming twin's (AUDIT #356).
                    function_call_item(&format!("fc_{}_{oi}", self.req_id), &d.id, &d.name, "")
                };
                out.extend_from_slice(&self.evt(
                    "response.output_item.added",
                    obj(vec![
                        ("output_index", num(oi)),
                        ("item", Value::Object(item)),
                    ]),
                ));
                self.item_open = Some("tool");
                out
            }
            IRStreamDelta::ToolCallArgsDelta(d) => {
                let builtin_open = match self.tools.get(&d.index) {
                    None => {
                        // No Open preceded this ArgsDelta: the IR contract
                        // forbids it, and synthesizing an entry would collide
                        // with the currently open item's output_index. Drop
                        // the fragment (mirrors the Anthropic encoder's
                        // defensive drop).
                        return Vec::new();
                    }
                    Some(t) => t.builtin.as_deref().is_some_and(|b| !b.is_empty()),
                };
                // Accumulate even for builtins — the close-time
                // builtin_query read needs the buffer — but emit no frame:
                // the item opened as a self-contained web_search_call, so a
                // function_call_arguments frame would reference a phantom
                // fc_<req>_<n> id that never had an output_item.added.
                if let Some(t) = self.tools.get_mut(&d.index) {
                    t.args.push(d.args_fragment.clone());
                }
                if builtin_open {
                    return Vec::new();
                }
                self.open_tool = Some(d.index);
                let output_index = self
                    .tools
                    .get(&d.index)
                    .map(|t| t.output_index)
                    .unwrap_or(0);
                self.evt(
                    "response.function_call_arguments.delta",
                    obj(vec![
                        ("item_id", s(format!("fc_{}_{output_index}", self.req_id))),
                        ("output_index", num(output_index)),
                        ("delta", s(d.args_fragment.clone())),
                    ]),
                )
            }
            IRStreamDelta::ToolCallClose(d) => self.close_tool(d.index),
            IRStreamDelta::UsageFinal(u) => {
                // May repeat and may precede the last content delta —
                // buffered last-write-wins (the streaming contract).
                self.usage = Some(u.clone());
                Vec::new()
            }
            IRStreamDelta::Finish(f) => {
                self.stop = f.stop_reason_or_default();
                // AUDIT #497, streaming half: the sequence must reach the
                // client, not just the reason that something matched.
                self.stop_seq = f.stop_sequence.clone();
                Vec::new()
            }
            IRStreamDelta::StreamEnd => {
                // The caller emits response.completed via completed() after
                // the loop.
                self.close_item()
            }
            IRStreamDelta::StreamError(e) => {
                // Close every open output item before the failure, exactly as
                // the success path does in completed() (AUDIT #111). Without
                // this a client that already saw output_item.added never gets
                // the matching output_item.done and the item stays
                // in_progress forever (the Anthropic encoder closes its blocks
                // on the same path, AUDIT #212's sibling asymmetry).
                let mut closing = self.close_item();
                for idx in self.tools.keys().copied().collect::<Vec<i64>>() {
                    closing.extend_from_slice(&self.close_tool(idx));
                }
                let resp = obj(vec![
                    ("id", s(format!("resp_{}", self.req_id))),
                    ("status", s("failed")),
                    (
                        "error",
                        Value::Object(obj(vec![
                            // Same classification as the sync path's
                            // error_body, not a hardcoded api_error: a
                            // mid-stream 429/529/timeout says what it is
                            // (AUDIT #478).
                            ("code", s(dl::stream_error_type(e))),
                            ("message", s(e.message.clone())),
                        ])),
                    ),
                ]);
                closing.extend_from_slice(&self.evt(
                    "response.failed",
                    obj(vec![("response", Value::Object(resp))]),
                ));
                closing
            }
            // ServerToolResultDelta has no Responses representation.
            _ => Vec::new(),
        }
    }

    /// Port of `_terminal_response` — the terminal response object (dict form
    /// of the completed frame), extracted so the store path can persist
    /// exactly what the client saw on the wire without re-deriving it from
    /// accumulators (round 195: the old rebuild collapsed interleaved text
    /// into one message item, minted `msg_<req>` instead of the `msg_<req>_N`
    /// the stream used, and dropped the encrypted reasoning blob).
    pub fn terminal_response(&self) -> Map<String, Value> {
        let u = self.usage.clone().unwrap_or_default();
        // Usage convention re-base (the sync twin's rule): OpenAI totals the
        // prompt INCLUDING cached tokens; an Anthropic-shaped upstream reports
        // input_tokens EXCLUSIVE of cache reads.
        let prompt_incl = tr::inclusive_prompt(u.prompt, u.cached, u.cached_in_prompt);
        let mut resp = response_obj(
            &self.model,
            &self.req_id,
            self.stop.as_str(),
            self.output.clone(),
            Value::Object(usage_obj(prompt_incl, u.output, u.cached, u.reasoning)),
            None,
        );
        // The matched stop sequence (AUDIT #497): the terminal object is
        // where a Responses client reads it.
        if let Some(seq) = self.stop_seq.as_deref() {
            if !seq.is_empty() {
                resp.insert("stop_sequence".to_string(), s(seq));
            }
        }
        // Streaming logprobs (AUDIT #326): no per-token event exists on this
        // surface, so the collected tokens ride the terminal object — the same
        // key the sync path emits.
        if let Some(logprobs) = &self.logprobs {
            resp.insert("logprobs".to_string(), Value::Object(logprobs.clone()));
        }
        resp
    }

    /// Port of `rebuild_stored_payload` — rebuild the terminal response object
    /// from the IR deltas of one turn. Runs the deltas through a fresh
    /// encoder, so the stored copy is byte-identical to the live stream's
    /// terminal object — same item ids, same interleaving (tool-bracketed
    /// text stays split), same encrypted reasoning blob.
    pub fn rebuild_stored_payload(
        model: impl Into<String>,
        req_id: impl Into<String>,
        deltas: &[IRStreamDelta],
    ) -> Map<String, Value> {
        let mut enc = ResponsesStreamEncoder::new(model, req_id);
        for d in deltas {
            enc.feed(d);
        }
        // Close any item the delta sequence left open, mirroring completed().
        enc.close_item();
        for idx in enc.tools.keys().copied().collect::<Vec<i64>>() {
            enc.close_tool(idx);
        }
        enc.terminal_response()
    }

    /// Port of `_completed` — the terminal frame (`response.completed` or
    /// `response.incomplete`). A legal stream always closes the currently
    /// open output item before the terminal event, even when the last delta
    /// left one open. Parallel tool calls are siblings, not sequential: an
    /// adapter may end the stream with several function_call items still
    /// open; close_tool POPS its entry, so every remaining index needs an
    /// explicit close or the client never sees that call's output_item.done
    /// and it is missing from the terminal payload (AUDIT #111).
    ///
    /// Truncation is a DISTINCT terminal event (response.incomplete) with
    /// status "incomplete" + incomplete_details. The test must be the SAME
    /// table response_obj keys the payload's status off: `length` is not the
    /// only incomplete stop, and keying the event type on it alone emitted
    /// response.completed wrapping a payload that said "status":
    /// "incomplete" for a content-filtered turn (AUDIT #477).
    pub fn completed(&mut self) -> Vec<u8> {
        let mut closing = self.close_item();
        for idx in self.tools.keys().copied().collect::<Vec<i64>>() {
            closing.extend_from_slice(&self.close_tool(idx));
        }
        let incomplete = incomplete_reason(self.stop.as_str()).is_some();
        let etype = if incomplete {
            "response.incomplete"
        } else {
            "response.completed"
        };
        closing.extend_from_slice(&self.evt(
            etype,
            obj(vec![("response", Value::Object(self.terminal_response()))]),
        ));
        closing
    }
}

/// Port of `error_body` — render a `WiwiError` in the Responses dialect's
/// shape. (The `status` parameter is part of the codec's uniform signature;
/// the Responses error body does not carry it.)
pub fn error_body(_status: u16, etype: &str, message: &str) -> Map<String, Value> {
    obj(vec![(
        "error",
        Value::Object(obj(vec![
            ("message", s(message)),
            ("type", s(etype)),
            ("code", s(etype)),
            ("param", Value::Null),
        ])),
    )])
}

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

// ---------------------------------------------------------------------------
// tests — the Python codec contracts, ported inline
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_capture::{capture_events, CapturedEvent};
    use serde_json::json;
    use wiwi_streaming::deltas::*;

    // -- helpers ---------------------------------------------------------

    fn m(v: serde_json::Value) -> Map<String, Value> {
        serde_json::from_value(v).unwrap()
    }

    /// The Python tests' `_events`: one JSON object per `data: ` line.
    fn events(raw: &[u8]) -> Vec<Map<String, Value>> {
        std::str::from_utf8(raw)
            .unwrap_or_default()
            .split('\n')
            .filter_map(|line| {
                let data = line.strip_prefix("data: ")?;
                serde_json::from_str::<Map<String, Value>>(data).ok()
            })
            .collect()
    }

    fn ev_types(raw: &[u8]) -> Vec<String> {
        events(raw)
            .into_iter()
            .filter_map(|e| e.get("type").and_then(Value::as_str).map(String::from))
            .collect()
    }

    /// Drive the encoder the way `server/app.py` does: feed, then the
    /// terminal event.
    fn run(deltas: &[IRStreamDelta]) -> Vec<u8> {
        let mut enc = ResponsesStreamEncoder::new("m", "R");
        let mut out = Vec::new();
        for d in deltas {
            out.extend_from_slice(&enc.feed(d));
        }
        out.extend_from_slice(&enc.completed());
        out
    }

    fn start() -> IRStreamDelta {
        IRStreamDelta::StreamStart(StreamStart {
            model: "m".into(),
            ..Default::default()
        })
    }
    fn td(text: &str) -> IRStreamDelta {
        IRStreamDelta::TextDelta(TextDelta { text: text.into() })
    }
    fn th(text: &str) -> IRStreamDelta {
        IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: text.into(),
            ..Default::default()
        })
    }
    fn th_blob(text: &str, blob: &str) -> IRStreamDelta {
        IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: text.into(),
            encrypted_content: Some(blob.into()),
            ..Default::default()
        })
    }
    fn open(index: i64, id: &str, name: &str) -> IRStreamDelta {
        IRStreamDelta::ToolCallOpen(ToolCallOpen {
            index,
            id: id.into(),
            name: name.into(),
            builtin: None,
            block_type: Default::default(),
        })
    }
    fn open_builtin(index: i64, id: &str, name: &str, builtin: &str) -> IRStreamDelta {
        IRStreamDelta::ToolCallOpen(ToolCallOpen {
            index,
            id: id.into(),
            name: name.into(),
            builtin: Some(builtin.into()),
            block_type: ir::ToolUseBlockType::ServerToolUse,
        })
    }
    fn args(index: i64, frag: &str) -> IRStreamDelta {
        IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
            index,
            args_fragment: frag.into(),
        })
    }
    fn close(index: i64) -> IRStreamDelta {
        IRStreamDelta::ToolCallClose(ToolCallClose { index })
    }
    fn finish(stop: ir::StopReason) -> IRStreamDelta {
        IRStreamDelta::Finish(Finish {
            stop_reason: Some(stop),
            stop_sequence: None,
        })
    }
    fn text_part(p: &ir::Part) -> &str {
        match p {
            ir::Part::Text(t) => &t.text,
            _ => panic!("expected a text part"),
        }
    }

    // -- decode: silent-drop logging (round 238 twin) ----------------------

    /// Events whose tracing message equals `name`, in emission order.
    fn logged<'e>(events: &'e [CapturedEvent], name: &str) -> Vec<&'e CapturedEvent> {
        events.iter().filter(|e| e.message == name).collect()
    }

    /// The Python probe corpus for the drop ladder: one body touching every
    /// silent-drop site. Field values mirror wiwi/wire/openai_responses.py
    /// (block_type="image"/"input_file" plus reason=...; field-less
    /// responses_malformed_* events).
    #[test]
    fn responses_decode_drop_ladder_is_logged() {
        let body = m(json!({
            "model": "m",
            "input": [
                7,
                {"type": "banana"},
                {"type": "message", "role": "user", "content": [
                    7,
                    {"type": "input_image", "image_url": 7},
                    {"type": "input_image", "image_url": {"url": 7}},
                    {"type": "input_image", "image_url": {"url": ""}},
                    {"type": "input_image", "image_url": {"url": "data:image/png;base64,"}},
                    {"type": "input_file", "file_data": 5},
                    {"type": "input_file"},
                    {"type": "input_file", "file_data": "data:application/pdf;base64,"},
                    {"type": "input_audio", "input_audio": {"data": ""}},
                    {"type": "future_block"},
                ]},
            ],
            "tools": [7],
            "tool_choice": "banana",
            "text": {"format": {"type": "grammar"}},
        }));
        let (events, req) = capture_events(|| decode_request(&body, None).unwrap());
        assert_eq!(req.messages.len(), 1);
        let seq: Vec<&str> = events.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            seq,
            vec![
                "responses_malformed_input_item",
                "responses_unsupported_input_item",
                "responses_malformed_content_block",
                "responses_unsupported_content_block", // image x4
                "responses_unsupported_content_block",
                "responses_unsupported_content_block",
                "responses_unsupported_content_block",
                "responses_unsupported_content_block", // input_file x3
                "responses_unsupported_content_block",
                "responses_unsupported_content_block",
                "responses_unsupported_content_block", // input_audio, future_block
                "responses_unsupported_content_block",
                "responses_malformed_tool_skipped",
                "responses_unknown_tool_choice",
                "responses_unsupported_response_format",
            ]
        );
        // Four truthy non-string image_url values all log image/malformed_url.
        let img: Vec<_> = logged(&events, "responses_unsupported_content_block")
            .into_iter()
            .filter(|e| e.field("reason") == Some("malformed_url"))
            .collect();
        assert_eq!(img.len(), 4);
        assert!(img.iter().all(|e| e.field("block_type") == Some("image")));
        // Documents: two no_payload then one empty_data_url, all input_file.
        let docs: Vec<_> = logged(&events, "responses_unsupported_content_block")
            .into_iter()
            .filter(|e| e.field("block_type") == Some("input_file"))
            .collect();
        assert_eq!(docs.len(), 3);
        let reasons: Vec<Option<&str>> = docs.iter().map(|e| e.field("reason")).collect();
        assert_eq!(
            reasons,
            vec![
                Some("no_payload"),
                Some("no_payload"),
                Some("empty_data_url")
            ]
        );
        // The pre-existing audio/unknown-ctype arms fire WITHOUT a reason.
        for bt in ["input_audio", "future_block"] {
            let hits: Vec<_> = logged(&events, "responses_unsupported_content_block")
                .into_iter()
                .filter(|e| e.field("block_type") == Some(bt))
                .collect();
            assert_eq!(hits.len(), 1, "block_type {bt}");
            assert!(hits[0].field("reason").is_none(), "block_type {bt}");
        }
        let warn = logged(&events, "responses_unsupported_input_item");
        assert_eq!(warn.len(), 1);
        assert!(warn[0].field("item_type").unwrap().contains("banana"));
        for name in [
            "responses_malformed_input_item",
            "responses_malformed_content_block",
            "responses_malformed_tool_skipped",
            "responses_unknown_tool_choice",
        ] {
            assert_eq!(logged(&events, name).len(), 1, "{name}");
        }
        let rf = logged(&events, "responses_unsupported_response_format");
        assert_eq!(rf.len(), 1);
        assert!(rf[0].field("format_type").unwrap().contains("grammar"));
    }

    #[test]
    fn responses_image_url_drop_reasons_match_python() {
        let body = m(json!({
            "model": "m",
            "input": [{"type": "message", "role": "user", "content": [
                {"type": "input_image"},
                {"type": "input_image", "image_url": ""},
                {"type": "input_image", "image_url": "data:image/png;base64,"},
                {"type": "input_image", "image_url": "https://x/y.png"},
            ]}],
        }));
        let (events, req) = capture_events(|| decode_request(&body, None).unwrap());
        assert_eq!(req.messages.len(), 1);
        assert_eq!(req.messages[0].parts.len(), 1);
        assert!(matches!(req.messages[0].parts[0], ir::Part::Image(_)));
        let hits = logged(&events, "responses_unsupported_content_block");
        let reasons: Vec<Option<&str>> = hits.iter().map(|e| e.field("reason")).collect();
        assert_eq!(
            reasons,
            vec![Some("empty_url"), Some("empty_url"), Some("empty_data_url")]
        );
        assert!(hits.iter().all(|e| e.field("block_type") == Some("image")));
    }

    #[test]
    fn responses_function_call_output_image_drops_are_logged() {
        let body = m(json!({
            "model": "m",
            "input": [{"type": "function_call_output", "call_id": "call_1", "output": [
                7,
                {"type": "input_image", "image_url": 7},
                {"type": "input_image", "image_url": "data:image/png;base64,"},
                {"type": "input_image"},
            ]}],
        }));
        let (events, req) = capture_events(|| decode_request(&body, None).unwrap());
        assert_eq!(req.messages.len(), 1);
        let seq: Vec<&str> = events.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            seq,
            vec![
                "responses_malformed_content_block",
                "responses_unsupported_content_block",
                "responses_unsupported_content_block",
                "responses_unsupported_content_block",
            ]
        );
        let reasons: Vec<Option<&str>> = events[1..].iter().map(|e| e.field("reason")).collect();
        assert_eq!(
            reasons,
            vec![
                Some("malformed_url"),
                Some("empty_data_url"),
                Some("empty_url")
            ]
        );
        assert!(events[1..]
            .iter()
            .all(|e| e.field("block_type") == Some("image")));
    }

    // -- decode: shape ---------------------------------------------------

    #[test]
    fn responses_decode_stateless() {
        // test_codecs.py::test_responses_decode_stateless
        let req = decode_request(
            &m(json!({
                "model": "claude-sonnet",
                "instructions": "be terse",
                "input": [{"type": "message", "role": "user",
                           "content": [{"type": "input_text", "text": "hi"}]}],
                "tools": [{"type": "function", "name": "f", "description": "",
                           "parameters": {"type": "object"}}],
            })),
            None,
        )
        .unwrap();
        assert_eq!(text_part(&req.messages[0].parts[0]), "be terse");
        assert_eq!(req.messages[0].role, ir::Role::System);
        assert_eq!(text_part(&req.messages[1].parts[0]), "hi");
        assert_eq!(req.tools[0].name, "f");
        assert!(!req.stream);
    }

    #[test]
    fn responses_string_input_is_one_user_message() {
        let req = decode_request(&m(json!({"model": "m", "input": "hi"})), None).unwrap();
        assert_eq!(req.messages.len(), 1);
        assert_eq!(req.messages[0].role, ir::Role::User);
        assert_eq!(text_part(&req.messages[0].parts[0]), "hi");
    }

    #[test]
    fn responses_malformed_input_is_rejected() {
        // AUDIT #352: the gateway must not bill for an empty prompt.
        for bad in [json!({"q": 1}), json!(123), json!(true)] {
            let e = decode_request(&m(json!({"model": "m", "input": bad})), None).unwrap_err();
            assert!(e.0.contains("input"), "{e:?}");
        }
    }

    #[test]
    fn responses_missing_input_means_empty() {
        let req = decode_request(&m(json!({"model": "m"})), None).unwrap();
        assert!(req.messages.is_empty());
    }

    #[test]
    fn responses_rejects_unknown_previous_response_id() {
        // test_codecs.py: without previous_output the id cannot resolve.
        let e = decode_request(
            &m(json!({"model": "x", "previous_response_id": "resp_old", "input": []})),
            None,
        )
        .unwrap_err();
        assert!(e.0.contains("previous_response_id"));
        // A falsy id (empty string) is not a reference: no error.
        decode_request(
            &m(json!({"model": "x", "previous_response_id": "", "input": "hi"})),
            None,
        )
        .unwrap();
    }

    #[test]
    fn responses_previous_output_is_decoded_into_history() {
        // test_codecs.py::test_responses_previous_output_is_decoded_into_history
        let out = json!([
            {"type": "message", "id": "msg_1", "role": "assistant",
             "content": [{"type": "output_text", "text": "prior answer"}]},
            {"type": "function_call", "id": "fc_1", "call_id": "call_1",
             "name": "lookup", "arguments": "{\"q\": 1}"},
        ]);
        // `previous_output` is the stored response's ITEMS list (its `output`
        // array), not one wrapper item around it.
        let items = out.as_array().expect("output items");
        let req = decode_request(
            &m(json!({"model": "x", "previous_response_id": "resp_old", "input": "next"})),
            Some(items.as_slice()),
        )
        .unwrap();
        assert_eq!(text_part(&req.messages[0].parts[0]), "prior answer");
        let names: Vec<&str> = req
            .messages
            .iter()
            .filter_map(|msg| match msg.parts.first() {
                Some(ir::Part::ToolUse(t)) => Some(t.name.as_str()),
                _ => None,
            })
            .collect();
        assert!(names.contains(&"lookup"), "{names:?}");
        // The caller's string input is the continuation, after the history.
        let last = req.messages.last().unwrap();
        assert_eq!(text_part(&last.parts[0]), "next");
        assert_eq!(last.role, ir::Role::User);
    }

    #[test]
    fn with_history_merges_string_and_list_input() {
        // test_codecs.py::test_with_history_merges_a_string_and_a_list_input
        let prev = json!([{"type": "message", "role": "assistant",
                           "content": [{"type": "output_text", "text": "a"}]}]);
        let body = with_history(
            &m(json!({"model": "x", "previous_response_id": "resp_1", "input": "b"})),
            prev.as_array().unwrap(),
            None,
        );
        let input = body.get("input").unwrap().as_array().unwrap();
        assert_eq!(input[0], prev[0]);
        assert_eq!(input[1].get("content"), Some(&json!("b")));
        assert!(!body.contains_key("previous_response_id"));
        let body2 = with_history(
            &m(json!({"model": "x", "input": [{"type": "message"}]})),
            prev.as_array().unwrap(),
            None,
        );
        assert_eq!(body2.get("input").unwrap().as_array().unwrap().len(), 2);
        // previous_input is prepended BEFORE the previous turn's output
        // (AUDIT #350).
        let body3 = with_history(
            &m(json!({"model": "x", "input": "b"})),
            prev.as_array().unwrap(),
            Some(&[json!({"type": "message", "role": "user", "content": "a"})]),
        );
        let input3 = body3.get("input").unwrap().as_array().unwrap();
        assert_eq!(input3.len(), 3);
        assert_eq!(input3[0].get("role"), Some(&json!("user")));
        assert_eq!(input3[2].get("content"), Some(&json!("b")));
    }

    #[test]
    fn with_history_leaves_malformed_input_alone() {
        // round 182 W7: the caller's turn must reach decode_request's own
        // rejection (AUDIT #352), not be silently replaced by the history.
        let prev = json!([{"type": "message", "role": "assistant", "content": "a"}]);
        let body = with_history(
            &m(json!({"model": "x", "input": {"q": 1}})),
            prev.as_array().unwrap(),
            None,
        );
        assert_eq!(body.get("input"), Some(&json!({"q": 1})));
    }

    // -- decode: item kinds ----------------------------------------------

    #[test]
    fn function_call_output_missing_call_id_rejected() {
        // round 118 (AUDIT #331): a result with no call_id cannot be paired.
        let e = decode_request(
            &m(json!({"model": "m", "input": [{"type": "function_call_output", "output": "ok"}]})),
            None,
        )
        .unwrap_err();
        assert!(e.0.contains("call_id"));
        let e = decode_request(
            &m(json!({"model": "m", "input": [
                {"type": "function_call_output", "call_id": "", "output": "ok"}]})),
            None,
        )
        .unwrap_err();
        assert!(e.0.contains("call_id"));
    }

    #[test]
    fn function_call_output_valid_id_accepted() {
        let req = decode_request(
            &m(json!({"model": "m", "input": [
                {"type": "function_call_output", "call_id": "call_1", "output": "ok"}]})),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolResult(t) => {
                assert_eq!(t.tool_use_id, "call_1");
                assert_eq!(t.content, "ok");
            }
            p => panic!("expected tool result, got {p:?}"),
        }
    }

    #[test]
    fn function_call_output_images_ride_the_result() {
        let req = decode_request(
            &m(json!({"model": "m", "input": [{
            "type": "function_call_output", "call_id": "c1",
            "output": [
                {"type": "input_image", "image_url": "https://x/y.png"},
                {"type": "text", "text": "caption"},
                {"type": "computer_screenshot", "file_data": "data:image/png;base64,QQ=="},
            ]}]})),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolResult(t) => {
                assert_eq!(t.images.len(), 2);
                assert_eq!(t.images[0].url.as_deref(), Some("https://x/y.png"));
                assert_eq!(t.images[1].b64.as_deref(), Some("QQ=="));
                // Text blocks flatten into the content string.
                assert_eq!(t.content, "caption");
            }
            p => panic!("expected tool result, got {p:?}"),
        }
    }

    #[test]
    fn function_call_missing_call_id_rejected() {
        // AUDIT #368: a call with no id can never be paired with a result.
        let e = decode_request(
            &m(json!({"model": "m", "input": [
                {"type": "function_call", "name": "f", "arguments": "{}"}]})),
            None,
        )
        .unwrap_err();
        assert!(e.0.contains("call_id"));
    }

    #[test]
    fn function_call_args_as_object_gateway_shape() {
        // Some gateways emit the arguments as a JSON object, not a string.
        let req = decode_request(
            &m(json!({"model": "m", "input": [
                {"type": "function_call", "call_id": "call_1", "name": "lookup",
                 "arguments": {"q": 1}}]})),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolUse(t) => {
                assert_eq!(t.id, "call_1");
                assert_eq!(t.name, "lookup");
                assert_eq!(t.args.get("q"), Some(&json!(1)));
                // raw_args carries the re-serialized string form.
                assert_eq!(t.raw_args.as_deref(), Some("{\"q\":1}"));
            }
            p => panic!("expected tool use, got {p:?}"),
        }
    }

    #[test]
    fn function_call_truncated_args_repaired() {
        // A client replaying history may send arguments the upstream stream
        // never closed; parse them rather than dropping the whole call.
        let req = decode_request(
            &m(json!({"model": "m", "input": [
                {"type": "function_call", "call_id": "call_1", "name": "f",
                 "arguments": "{\"city\": \"San Fran"}]})),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolUse(t) => {
                assert_eq!(t.args.get("city"), Some(&json!("San Fran")));
            }
            p => panic!("expected tool use, got {p:?}"),
        }
    }

    #[test]
    fn function_call_truthy_non_string_args_become_empty_object() {
        // AUDIT #184/#124: 5/true/["a"] is not a JSON argument string.
        for bad in [json!(5), json!(true), json!(["a"]), json!(null)] {
            let req = decode_request(
                &m(json!({"model": "m", "input": [
                    {"type": "function_call", "call_id": "c", "name": "f",
                     "arguments": bad}]})),
                None,
            )
            .unwrap();
            match &req.messages[0].parts[0] {
                ir::Part::ToolUse(t) => assert!(t.args.is_empty(), "{:?}", t.args),
                p => panic!("expected tool use, got {p:?}"),
            }
        }
    }

    #[test]
    fn function_call_non_string_name_coerced() {
        // AUDIT #184/#186: the IR field is typed str; junk becomes "".
        let req = decode_request(
            &m(json!({"model": "m", "input": [
                {"type": "function_call", "call_id": "c", "name": 5,
                 "arguments": "{}"}]})),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolUse(t) => assert_eq!(t.name, ""),
            p => panic!("expected tool use, got {p:?}"),
        }
    }

    #[test]
    fn reasoning_item_carries_encrypted_content() {
        // round 162 (AUDIT #355): the blob must survive decode → IR.
        let req = decode_request(
            &m(json!({"model": "gpt-test", "input": [{
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "plan"}],
                "encrypted_content": "BLOB-123"}]})),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::Thinking(t) => {
                assert_eq!(t.text, "plan");
                assert_eq!(t.encrypted_content.as_deref(), Some("BLOB-123"));
            }
            p => panic!("expected thinking, got {p:?}"),
        }
    }

    #[test]
    fn reasoning_blob_only_still_emits_and_empty_decodes_to_nothing() {
        let req = decode_request(
            &m(json!({"model": "m", "input": [{
                "type": "reasoning", "summary": [], "encrypted_content": "BLOB"}]})),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::Thinking(t) => {
                assert_eq!(t.text, "");
                assert_eq!(t.encrypted_content.as_deref(), Some("BLOB"));
            }
            p => panic!("expected thinking, got {p:?}"),
        }
        // No text and no blob: nothing to replay, no message.
        let req = decode_request(
            &m(json!({"model": "m", "input": [{"type": "reasoning", "summary": []}]})),
            None,
        )
        .unwrap();
        assert!(req.messages.is_empty());
    }

    #[test]
    fn reasoning_summary_flattens_and_skips_junk() {
        let req = decode_request(
            &m(json!({"model": "m", "input": [{
            "type": "reasoning",
            "summary": [
                {"type": "summary_text", "text": "step one"},
                {"text": "step two"},       // type-less entry still has text
                {"type": "summary_text", "text": 7},  // non-string text: skipped
                "junk",                     // non-dict entry: skipped
            ]}]})),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::Thinking(t) => assert_eq!(t.text, "step one step two"),
            p => panic!("expected thinking, got {p:?}"),
        }
        // A non-list summary flattens to nothing.
        let req = decode_request(
            &m(json!({"model": "m", "input": [{
                "type": "reasoning", "summary": "all done"}]})),
            None,
        )
        .unwrap();
        assert!(req.messages.is_empty());
    }

    #[test]
    fn web_search_call_decodes_as_hosted_call() {
        // round 196 (AUDIT #575): hosted-call replay decodes, not drops.
        let req = decode_request(
            &m(json!({"model": "gpt-x", "input": [{
                "type": "web_search_call", "id": "ws_1", "status": "completed",
                "action": {"type": "search", "query": "wiwi proxy"}}]})),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolUse(t) => {
                assert_eq!(t.id, "ws_1");
                assert_eq!(t.name, "web_search");
                assert_eq!(t.builtin.as_deref(), Some("web_search"));
                assert_eq!(t.block_type, ir::ToolUseBlockType::ServerToolUse);
                assert_eq!(t.args.get("query"), Some(&json!("wiwi proxy")));
            }
            p => panic!("expected hosted tool use, got {p:?}"),
        }
    }

    #[test]
    fn tool_search_call_decodes_as_bm25_owner() {
        // round 196: the call_id is preferred over the id when present, and
        // bm25 owns the shared tool_search wire type (round trip lands back
        // on tool_search_call).
        let req = decode_request(
            &m(json!({"model": "gpt-x", "input": [{
                "type": "tool_search_call", "id": "ts_1", "call_id": "call_1",
                "status": "completed", "execution": "server",
                "arguments": {"query": "weather api"}}]})),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolUse(t) => {
                assert_eq!(t.id, "call_1");
                assert_eq!(t.name, "tool_search_bm25");
                assert_eq!(t.builtin.as_deref(), Some("tool_search_bm25"));
                assert_eq!(t.args.get("query"), Some(&json!("weather api")));
            }
            p => panic!("expected hosted tool use, got {p:?}"),
        }
    }

    #[test]
    fn hosted_call_without_id_is_dropped() {
        // An id-less hosted call pairs with nothing; drop, don't mint.
        let req = decode_request(
            &m(json!({"model": "m", "input": [
                {"type": "web_search_call", "action": {"query": "x"}}]})),
            None,
        )
        .unwrap();
        assert!(req.messages.is_empty());
    }

    #[test]
    fn input_file_file_id_reaches_the_ir_as_a_document() {
        // round 198 (AUDIT #583): file_id decodes, not disappears.
        let req = decode_request(
            &m(json!({"model": "gpt", "input": [{
            "role": "user", "content": [
                {"type": "input_text", "text": "summarize this PDF"},
                {"type": "input_file", "file_id": "file-123", "filename": "spec.pdf"},
            ]}]})),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[1] {
            ir::Part::Document(d) => {
                assert_eq!(d.file_id.as_deref(), Some("file-123"));
                assert_eq!(d.name.as_deref(), Some("spec.pdf"));
            }
            p => panic!("expected document, got {p:?}"),
        }
    }

    #[test]
    fn input_file_data_url_decodes() {
        let req = decode_request(
            &m(json!({"model": "gpt", "input": [{
            "role": "user", "content": [
                {"type": "input_file", "file_data": "data:application/pdf;base64,QQ==",
                 "filename": "a.pdf"},
                {"type": "input_file", "file_url": "https://e.com/a.pdf", "filename": 5},
            ]}]})),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::Document(d) => {
                assert_eq!(d.b64.as_deref(), Some("QQ=="));
                assert_eq!(d.mime, "application/pdf");
                assert_eq!(d.name.as_deref(), Some("a.pdf"));
            }
            p => panic!("expected document, got {p:?}"),
        }
        // A non-string filename becomes absent (AUDIT #184); a junk ref is
        // skipped rather than 500-ing.
        match &req.messages[0].parts[1] {
            ir::Part::Document(d) => {
                assert_eq!(d.url.as_deref(), Some("https://e.com/a.pdf"));
                assert_eq!(d.name, None);
            }
            p => panic!("expected document, got {p:?}"),
        }
    }

    #[test]
    fn image_blocks_decode_data_url_remote_and_file_id() {
        let req = decode_request(
            &m(json!({"model": "m", "input": [{
            "role": "user", "content": [
                {"type": "input_image", "image_url": "data:image/jpeg;base64,AA"},
                {"type": "input_image", "image_url": "https://x/y.png"},
                {"type": "input_image", "file_id": "file-img"},
                {"type": "input_image", "image_url": ""},
                {"type": "input_image", "image_url": {"url": "nope"}},
            ]}]})),
            None,
        )
        .unwrap();
        let parts = &req.messages[0].parts;
        assert_eq!(parts.len(), 3); // empty url (AUDIT #168) and junk skipped
        match (&parts[0], &parts[1], &parts[2]) {
            (ir::Part::Image(a), ir::Part::Image(b), ir::Part::Image(c)) => {
                assert_eq!(a.b64.as_deref(), Some("AA"));
                assert_eq!(a.mime, "image/jpeg");
                assert_eq!(b.url.as_deref(), Some("https://x/y.png"));
                assert_eq!(c.file_id.as_deref(), Some("file-img"));
            }
            p => panic!("expected images, got {p:?}"),
        }
    }

    #[test]
    fn input_audio_format_guard() {
        // round 206 (AUDIT #599): a truthy non-string format must not become
        // audio/5 on the IR.
        let req = decode_request(
            &m(
                json!({"model": "gpt-4o", "input": [{"type": "message", "role": "user",
                "content": [{"type": "input_audio",
                             "input_audio": {"data": "AAAA", "format": 5}}]}]}),
            ),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::Audio(a) => assert_eq!(a.mime, "audio/wav"),
            p => panic!("expected audio, got {p:?}"),
        }
        let req = decode_request(
            &m(
                json!({"model": "gpt-4o", "input": [{"type": "message", "role": "user",
                "content": [{"type": "input_audio",
                             "input_audio": {"data": "AAAA", "format": "mp3"}}]}]}),
            ),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::Audio(a) => assert_eq!(a.mime, "audio/mp3"),
            p => panic!("expected audio, got {p:?}"),
        }
        // Empty/junk data: skipped with a debug log, not a 500.
        let req = decode_request(
            &m(
                json!({"model": "gpt-4o", "input": [{"type": "message", "role": "user",
                "content": [{"type": "input_audio", "input_audio": {"data": ""}}]}]}),
            ),
            None,
        )
        .unwrap();
        assert!(req.messages[0].parts.is_empty());
    }

    #[test]
    fn text_block_non_string_text_is_coerced() {
        // AUDIT #184: junk text becomes "", not a 500 on the estimator path.
        let req = decode_request(
            &m(
                json!({"model": "m", "input": [{"type": "message", "role": "user",
                "content": [{"type": "input_text", "text": 5}]}]}),
            ),
            None,
        )
        .unwrap();
        assert_eq!(text_part(&req.messages[0].parts[0]), "");
        // An assistant output_text block defaults the type when missing.
        let req = decode_request(
            &m(
                json!({"model": "m", "input": [{"type": "message", "role": "assistant",
                "content": [{"text": "hello"}]}]}),
            ),
            None,
        )
        .unwrap();
        assert_eq!(text_part(&req.messages[0].parts[0]), "hello");
        assert_eq!(req.messages[0].role, ir::Role::Assistant);
    }

    #[test]
    fn unsupported_item_is_skipped_with_a_warning() {
        // computer_call / mcp_call / a null type: warn, don't reject.
        let req = decode_request(
            &m(json!({"model": "m", "input": [
                {"type": "computer_call", "action": {}},
                {"type": null},
                "not-an-object",
                {"type": "message", "role": "user", "content": "hi"}]})),
            None,
        )
        .unwrap();
        assert_eq!(req.messages.len(), 1);
    }

    // -- decode: tools / params / extras ---------------------------------

    #[test]
    fn function_tool_decode_coerces_and_guards() {
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi", "tools": [
                {"type": "function", "name": "f", "description": "d",
                 "parameters": {"type": "object"}, "strict": true,
                 "defer_loading": true}]})),
            None,
        )
        .unwrap();
        let t = &req.tools[0];
        assert_eq!(t.name, "f");
        assert_eq!(t.description, "d");
        assert_eq!(t.parameters_json_schema.get("type"), Some(&json!("object")));
        assert_eq!(t.strict, Some(true));
        assert_eq!(t.defer_loading, Some(true));
        // A junk schema is coerced to the empty-object default (AUDIT #124's
        // class); a junk name/description to "" (AUDIT #184/#186).
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi", "tools": [
                {"type": "function", "name": null, "description": 5,
                 "parameters": "oops", "strict": "yes"}]})),
            None,
        )
        .unwrap();
        let t = &req.tools[0];
        assert_eq!(t.name, "");
        assert_eq!(t.description, "");
        assert_eq!(t.parameters_json_schema.get("type"), Some(&json!("object")));
        // round 213: strict typed wrong is dropped, not forwarded.
        assert_eq!(t.strict, None);
    }

    #[test]
    fn hosted_tool_filters_collapse_into_config() {
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi", "tools": [
                {"type": "web_search", "search_context_size": "medium",
                 "filters": {"allowed_domains": ["a.com"], "blocked_domains": ["b.net"]}}]})),
            None,
        )
        .unwrap();
        let t = &req.tools[0];
        assert_eq!(t.builtin.as_deref(), Some("web_search"));
        let cfg = t.builtin_config.as_ref().unwrap();
        assert_eq!(cfg.get("search_context_size"), Some(&json!("medium")));
        assert_eq!(cfg.get("allowed_domains"), Some(&json!(["a.com"])));
        assert_eq!(cfg.get("blocked_domains"), Some(&json!(["b.net"])));
    }

    #[test]
    fn unknown_hosted_tool_keeps_wire_type_and_surface() {
        // round 179: the raw spelling rides builtin_config so the surface
        // that owns it can re-emit it verbatim.
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi", "tools": [
                {"type": "file_search", "name": "files"}]})),
            None,
        )
        .unwrap();
        let t = &req.tools[0];
        assert_eq!(t.name, "files");
        assert_eq!(t.builtin.as_deref(), Some("file_search"));
        let cfg = t.builtin_config.as_ref().unwrap();
        assert_eq!(cfg.get(bt::WIRE_TYPE_KEY), Some(&json!("file_search")));
        assert_eq!(
            cfg.get(bt::WIRE_SURFACE_KEY),
            Some(&json!("openai_responses"))
        );
        // passthrough is surface-gated: only openai_responses re-emits it.
        assert_eq!(
            bt::passthrough_wire_type("openai_responses", Some(cfg)),
            Some("file_search".to_string())
        );
        assert_eq!(bt::passthrough_wire_type("anthropic", Some(cfg)), None);
    }

    #[test]
    fn tools_must_be_a_list() {
        let e = decode_request(
            &m(json!({"model": "m", "input": "hi", "tools": {"a": 1}})),
            None,
        )
        .unwrap_err();
        assert!(e.0.contains("tools"));
        // null tools means none; non-dict entries are skipped.
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi", "tools": null})),
            None,
        )
        .unwrap();
        assert!(req.tools.is_empty());
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi", "tools": ["junk", {"type": "function", "name": "f"}]})),
            None,
        )
        .unwrap();
        assert_eq!(req.tools.len(), 1);
    }

    #[test]
    fn tool_choice_decode() {
        let dec = |v| {
            decode_request(
                &m(json!({"model": "m", "input": "hi", "tool_choice": v})),
                None,
            )
            .unwrap()
            .tool_choice
        };
        assert_eq!(dec(json!("auto")), Some(ir::ToolChoice::Auto));
        assert_eq!(dec(json!("none")), Some(ir::ToolChoice::None));
        assert_eq!(dec(json!("required")), Some(ir::ToolChoice::Required));
        assert_eq!(
            dec(json!({"type": "function", "name": "f"})),
            Some(ir::ToolChoice::Named("f".into()))
        );
        // A non-string name is coerced like a missing one (AUDIT #184/#186).
        assert_eq!(
            dec(json!({"type": "function", "name": 5})),
            Some(ir::ToolChoice::Named("".into()))
        );
        // Named HOSTED tool choice is preserved, not dropped.
        assert_eq!(
            dec(json!({"type": "web_search"})),
            Some(ir::ToolChoice::Named("web_search".into()))
        );
        // 2025 allowed_tools form: only the mode survives.
        assert_eq!(
            dec(json!({"type": "allowed_tools", "mode": "required"})),
            Some(ir::ToolChoice::Required)
        );
        assert_eq!(
            dec(json!({"type": "allowed_tools", "mode": "auto"})),
            Some(ir::ToolChoice::Auto)
        );
        assert_eq!(dec(json!("junk")), None);
        assert_eq!(dec(json!({"type": 5})), None);
        assert_eq!(dec(json!(null)), None);
    }

    #[test]
    fn gen_params_are_coerced_at_the_boundary() {
        let req = decode_request(
            &m(json!({
                "model": "m", "input": "hi",
                "temperature": 0.5, "top_p": 0.9,
                "max_output_tokens": 4096, "seed": 7, "top_k": 40,
                "stop": ["END", "STOP"], "parallel_tool_calls": false,
                "reasoning": {"effort": "high", "summary": "detailed"},
            })),
            None,
        )
        .unwrap();
        let g = &req.gen_params;
        assert_eq!(g.temperature, Some(0.5));
        assert_eq!(g.top_p, Some(0.9));
        assert_eq!(g.max_tokens, Some(4096));
        assert_eq!(g.seed, Some(7));
        assert_eq!(g.top_k, Some(40));
        assert_eq!(g.stop, vec!["END".to_string(), "STOP".to_string()]);
        assert_eq!(g.parallel_tool_calls, Some(false));
        assert_eq!(g.disable_parallel_tool_use, Some(true));
        assert_eq!(g.reasoning_effort.as_deref(), Some("high"));
        // A bare string stop is ONE sequence (AUDIT #127); junk is dropped
        // (AUDIT #185); a non-int top_k / max_output_tokens is dropped
        // (AUDIT #187/#83).
        let req = decode_request(
            &m(
                json!({"model": "m", "input": "hi", "stop": "END", "top_k": "40",
                       "max_output_tokens": "x", "seed": true, "temperature": "warm",
                       "parallel_tool_calls": 0}),
            ),
            None,
        )
        .unwrap();
        let g = &req.gen_params;
        assert_eq!(g.stop, vec!["END".to_string()]);
        assert_eq!(g.top_k, None);
        assert_eq!(g.max_tokens, None);
        assert_eq!(g.seed, None);
        assert_eq!(g.temperature, None);
        assert_eq!(g.parallel_tool_calls, None);
        assert_eq!(g.disable_parallel_tool_use, None);
        // AUDIT #351: a non-string effort is dropped, not forwarded.
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi", "reasoning": {"effort": ["high"]}})),
            None,
        )
        .unwrap();
        assert_eq!(req.gen_params.reasoning_effort, None);
    }

    #[test]
    fn text_verbosity_and_reasoning_summary_ride_extras() {
        // round 120 (AUDIT #369).
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi",
                       "text": {"verbosity": "low", "format": {"type": "json_object"}}})),
            None,
        )
        .unwrap();
        assert_eq!(req.extras.get("verbosity"), Some(&json!("low")));
        assert!(req.gen_params.response_format.is_some());
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi", "reasoning": {"summary": "detailed"}})),
            None,
        )
        .unwrap();
        assert_eq!(
            req.extras.get("reasoning_summary"),
            Some(&json!("detailed"))
        );
        // A junk verbosity/summary is dropped, not forwarded.
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi",
                       "text": {"verbosity": 5}, "reasoning": {"summary": ""}})),
            None,
        )
        .unwrap();
        assert!(req.extras.get("verbosity").is_none());
        assert!(req.extras.get("reasoning_summary").is_none());
    }

    #[test]
    fn extras_carry_unknown_keys_only() {
        // Unmapped Responses params (prompt_cache_key, store, metadata, ...)
        // ride extras so the openai adapter can forward them upstream.
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi", "prompt_cache_key": "k",
                       "store": false, "metadata": {"a": "b"}})),
            None,
        )
        .unwrap();
        assert_eq!(req.extras.get("prompt_cache_key"), Some(&json!("k")));
        assert_eq!(req.extras.get("store"), Some(&json!(false)));
        assert_eq!(req.extras.get("metadata"), Some(&json!({"a": "b"})));
        // A typed-wrong value is None-dropped (AUDIT #629).
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi",
                       "prompt_cache_key": "k", "metadata": {"a": 1}})),
            None,
        )
        .unwrap();
        assert_eq!(req.extras.get("prompt_cache_key"), Some(&json!("k")));
        assert!(!req.extras.contains_key("metadata"));
        for known in ["model", "input", "tools", "text", "reasoning", "stream"] {
            assert!(
                !req.extras.contains_key(known),
                "{known} must be denylisted"
            );
        }
    }

    #[test]
    fn stream_flag_is_a_wire_bool() {
        // round 213: only `true` and `1` stream.
        for (v, want) in [
            (json!(true), true),
            (json!(1), true),
            (json!("true"), false),
            (json!(0), false),
            (json!(null), false),
        ] {
            let req = decode_request(&m(json!({"model": "m", "input": "hi", "stream": v})), None)
                .unwrap();
            assert_eq!(req.stream, want, "{v}");
        }
    }

    #[test]
    fn response_format_decode_guards() {
        let dec = |v| {
            decode_request(&m(json!({"model": "m", "input": "hi", "text": v})), None)
                .unwrap()
                .gen_params
                .response_format
        };
        match dec(json!({"format": {"type": "json_schema", "name": "s",
                                      "schema": {"type": "object"}, "strict": true}}))
        {
            Some(ir::ResponseFormat::JsonSchema { name, strict, .. }) => {
                assert_eq!(name.as_deref(), Some("s"));
                assert_eq!(strict, Some(true));
            }
            other => panic!("expected json_schema, got {other:?}"),
        }
        // A junk schema is coerced (AUDIT #359); junk name/strict dropped
        // (round 213 / AUDIT #184).
        match dec(json!({"format": {"type": "json_schema", "name": 5,
                                     "schema": "oops", "strict": "yes"}}))
        {
            Some(ir::ResponseFormat::JsonSchema {
                json_schema,
                name,
                strict,
            }) => {
                assert_eq!(json_schema.get("type"), Some(&json!("object")));
                assert_eq!(name, None);
                assert_eq!(strict, None);
            }
            other => panic!("expected json_schema, got {other:?}"),
        }
        assert!(matches!(
            dec(json!({"format": {"type": "json_object"}})),
            Some(ir::ResponseFormat::JsonObject)
        ));
        // AUDIT #100: a non-dict format is unset, not a 500.
        assert_eq!(dec(json!({"format": "text"})), None);
        assert_eq!(dec(json!({"format": null})), None);
        assert_eq!(dec(json!("text")), None);
        assert_eq!(dec(json!(null)), None);
    }

    #[test]
    fn item_text_shapes() {
        let t = |v| item_text(&m(json!({"output": v})));
        assert_eq!(t(json!("plain")), "plain");
        assert_eq!(t(json!(null)), "");
        assert_eq!(
            t(json!([{"type": "output_text", "text": "a"},
                     {"type": "text", "text": "b"},
                     {"type": "input_text", "text": "c"},   // not an output block
                     {"text": 7},                          // non-string text
                     "junk"])),
            "a b"
        );
        // A list with no readable text falls back to the JSON dump; any other
        // payload rides as its JSON dump.
        assert_eq!(t(json!([1, 2])), "[1,2]");
        assert_eq!(t(json!({"k": 1})), "{\"k\":1}");
    }

    #[test]
    fn item_images_needs_a_list_output() {
        assert!(item_images(&m(json!({"output": "text"}))).is_empty());
        assert!(item_images(&m(json!({}))).is_empty());
    }

    // -- encode_response --------------------------------------------------

    fn turn(text: &str) -> ir::AssistantTurn {
        ir::AssistantTurn {
            text: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn encode_response_shape() {
        let mut t = turn("hello");
        t.usage.prompt_tokens = 3;
        t.usage.completion_tokens = 2;
        let out = encode_response(&t, "gpt-4o", "r1");
        assert_eq!(out.get("id"), Some(&json!("resp_r1")));
        assert_eq!(out.get("object"), Some(&json!("response")));
        assert!(
            out.get("created_at").is_some(),
            "sync path stamps created_at"
        );
        assert_eq!(out.get("status"), Some(&json!("completed")));
        assert_eq!(out.get("model"), Some(&json!("gpt-4o")));
        let output = out.get("output").unwrap().as_array().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].get("type"), Some(&json!("message")));
        assert_eq!(output[0].get("id"), Some(&json!("msg_r1")));
        assert_eq!(output[0]["content"][0]["text"], "hello");
        assert_eq!(
            out.get("usage"),
            Some(&json!({
                "input_tokens": 3, "output_tokens": 2, "total_tokens": 5,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens_details": {"reasoning_tokens": 0},
            }))
        );
        assert!(out.get("incomplete_details").is_none());
    }

    #[test]
    fn sync_item_ids_follow_one_counter() {
        // One counter across thinking/message/tool items: a function_call's
        // item id depends on how many items preceded it (AUDIT #356's sync
        // half is the reference shape).
        let mut t = turn("hello");
        t.thinking = vec![ir::ThinkingPart {
            text: "plan".into(),
            ..Default::default()
        }];
        t.tool_calls = vec![ir::ToolUsePart::new("call_abc", "f", Map::new())];
        let out = encode_response(&t, "m", "r1");
        let output = out.get("output").unwrap().as_array().unwrap();
        let ids: Vec<&str> = output
            .iter()
            .map(|i| i.get("id").and_then(Value::as_str).unwrap())
            .collect();
        assert_eq!(ids, vec!["rs_r1_0", "msg_r1", "fc_r1_2"]);
        assert_eq!(output[2].get("call_id"), Some(&json!("call_abc")));
        assert_eq!(output[2].get("arguments"), Some(&json!("{}")));
    }

    #[test]
    fn reasoning_only_turn_emits_no_empty_message() {
        // round 213 (AUDIT #611): a reasoning-only sync turn carries no
        // placeholder message.
        let mut t = turn("");
        t.thinking = vec![ir::ThinkingPart {
            text: "plan".into(),
            ..Default::default()
        }];
        let out = encode_response(&t, "m", "r");
        let types: Vec<&str> = out
            .get("output")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, vec!["reasoning"]);
        // With text, the message rides along.
        let mut t = turn("answer");
        t.thinking = vec![ir::ThinkingPart {
            text: "plan".into(),
            ..Default::default()
        }];
        let out = encode_response(&t, "m", "r");
        let types: Vec<&str> = out
            .get("output")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, vec!["reasoning", "message"]);
        // Empty turn: an (empty) message — the client needs output to read.
        let out = encode_response(&turn(""), "m", "r");
        let types: Vec<&str> = out
            .get("output")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, vec!["message"]);
        // Tool-only turn: the function_call item, no message.
        let mut t = turn("");
        t.tool_calls = vec![ir::ToolUsePart::new("c1", "f", Map::new())];
        let out = encode_response(&t, "m", "r");
        let types: Vec<&str> = out
            .get("output")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, vec!["function_call"]);
    }

    #[test]
    fn refusal_becomes_its_own_content_part() {
        // round 214 (AUDIT #618).
        let mut t = turn("no");
        t.refusal = Some("no".into());
        let out = encode_response(&t, "m", "r");
        let msg = out
            .get("output")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["type"] == "message")
            .unwrap();
        assert_eq!(
            msg.get("content"),
            Some(&json!([{"type": "refusal", "refusal": "no"}]))
        );
        // When text and refusal differ, both ride.
        let mut t = turn("partial");
        t.refusal = Some("can't finish".into());
        let out = encode_response(&t, "m", "r");
        let msg = out
            .get("output")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["type"] == "message")
            .unwrap();
        let content = msg.get("content").unwrap().as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[1].get("type"), Some(&json!("refusal")));
    }

    #[test]
    fn stop_sequence_and_logprobs_reach_the_caller() {
        // round 164 (AUDIT #497/#326).
        let mut t = turn("a");
        t.stop_reason = ir::StopReason::StopSequence;
        t.stop_sequence = Some("END".into());
        let out = encode_response(&t, "m", "req-164");
        assert_eq!(out.get("stop_sequence"), Some(&json!("END")));
        // No sequence: no key.
        let out = encode_response(&turn("a"), "m", "r");
        assert!(!out.contains_key("stop_sequence"));
        // logprobs: None means absent; an empty dict is emitted verbatim.
        let mut t = turn("a");
        t.logprobs = Some(m(json!({"content": [{"token": "a"}]})));
        let out = encode_response(&t, "m", "r");
        assert_eq!(
            out.get("logprobs"),
            Some(&json!({"content": [{"token": "a"}]}))
        );
        let out = encode_response(&turn("a"), "m", "r");
        assert!(!out.contains_key("logprobs"));
    }

    #[test]
    fn usage_rebase_conventions() {
        // round 213: None — emit verbatim; Some(false) (Anthropic-shaped
        // upstream) — cached is added into the inclusive total.
        let mut t = turn("x");
        t.usage.prompt_tokens = 120;
        t.usage.completion_tokens = 5;
        t.usage.cached_tokens = 100;
        t.usage.cached_in_prompt = None;
        let out = encode_response(&t, "m", "r");
        assert_eq!(out["usage"]["input_tokens"], 120);
        assert_eq!(out["usage"]["input_tokens_details"]["cached_tokens"], 100);
        t.usage.cached_in_prompt = Some(false);
        let out = encode_response(&t, "m", "r");
        assert_eq!(out["usage"]["input_tokens"], 220);
        t.usage.prompt_tokens = 140;
        t.usage.cached_in_prompt = Some(true);
        let out = encode_response(&t, "m", "r");
        assert_eq!(out["usage"]["input_tokens"], 140);
    }

    #[test]
    fn incomplete_reason_table() {
        // round 162 (AUDIT #358): context overflow / paused turn / length /
        // content_filter are all incomplete; a normal stop is completed.
        for (stop, detail) in [
            ("length", "max_output_tokens"),
            ("content_filter", "content_filter"),
            ("context_window_exceeded", "max_output_tokens"),
            ("pause_turn", "pause_turn"),
        ] {
            let resp = response_obj("m", "r1", stop, Vec::new(), Value::Null, None);
            assert_eq!(resp.get("status"), Some(&json!("incomplete")), "{stop}");
            assert_eq!(
                resp.get("incomplete_details"),
                Some(&json!({"reason": detail})),
                "{stop}"
            );
        }
        let resp = response_obj("m", "r1", "stop", Vec::new(), Value::Null, None);
        assert_eq!(resp.get("status"), Some(&json!("completed")));
        assert!(!resp.contains_key("incomplete_details"));
        // Key order: id, object, [created_at], status, model, output, usage.
        let resp = response_obj("m", "r1", "stop", Vec::new(), empty_obj(), Some(5));
        let keys: Vec<&str> = resp.keys().map(|k| k.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "id",
                "object",
                "created_at",
                "status",
                "model",
                "output",
                "usage"
            ]
        );
    }

    #[test]
    fn hosted_tool_calls_render_as_hosted_items() {
        // round 196 I2: the sync encoder re-emits the same hosted item keyed
        // off the builtin flag (AUDIT #156), not a phantom function call.
        let mut t = turn("");
        let mut web = ir::ToolUsePart::new("ws_1", "web_search", Map::new());
        web.args.insert("query".into(), json!("wiwi proxy"));
        web.builtin = Some("web_search".into());
        web.block_type = ir::ToolUseBlockType::ServerToolUse;
        let mut ts = ir::ToolUsePart::new("ts_1", "tool_search_bm25", Map::new());
        ts.args.insert("query".into(), json!("weather"));
        ts.builtin = Some("tool_search_bm25".into());
        t.tool_calls = vec![web, ts];
        let out = encode_response(&t, "gpt-x", "r196");
        let output = out.get("output").unwrap().as_array().unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[0].get("type"), Some(&json!("web_search_call")));
        assert_eq!(output[0]["action"]["query"], "wiwi proxy");
        assert_eq!(output[1].get("type"), Some(&json!("tool_search_call")));
        assert_eq!(output[1]["arguments"]["query"], "weather");
    }

    #[test]
    fn reasoning_item_builder_only_grows_a_blob_when_present() {
        // round 162 (AUDIT #355).
        let item = reasoning_item("plan", "req1", 0, Some("BLOB-123"));
        assert_eq!(item.get("encrypted_content"), Some(&json!("BLOB-123")));
        let item = reasoning_item("plan", "req1", 0, None);
        assert!(!item.contains_key("encrypted_content"));
        assert_eq!(item.get("id"), Some(&json!("rs_req1_0")));
        assert_eq!(item["summary"][0]["type"], "summary_text");
    }

    #[test]
    fn error_body_shape() {
        let out = error_body(429, "rate_limit_error", "Slow down");
        assert_eq!(
            out.get("error"),
            Some(&json!({"message": "Slow down", "type": "rate_limit_error",
                          "code": "rate_limit_error", "param": null}))
        );
    }

    // -- stream encoder: text / reasoning ---------------------------------

    #[test]
    fn created_frame_shape() {
        let mut enc = ResponsesStreamEncoder::new("gpt-4o", "r1");
        let raw = enc.feed(&start());
        let ev = &events(&raw)[0];
        assert_eq!(ev.get("type"), Some(&json!("response.created")));
        assert_eq!(ev.get("sequence_number"), Some(&json!(0)));
        let resp = ev.get("response").unwrap();
        assert_eq!(resp.get("id"), Some(&json!("resp_r1")));
        assert_eq!(resp.get("object"), Some(&json!("response")));
        assert_eq!(resp.get("status"), Some(&json!("in_progress")));
        assert_eq!(resp.get("model"), Some(&json!("gpt-4o")));
        assert_eq!(resp.get("output"), Some(&json!([])));
    }

    #[test]
    fn output_index_increments_per_item() {
        // round 2 (M5): distinct output_index per item.
        let mut enc = ResponsesStreamEncoder::new("m", "abc");
        let mut raw = Vec::new();
        for d in [
            start(),
            td("hi"),
            close(0),
            open(0, "c1", "f"),
            args(0, "{}"),
            close(0),
        ] {
            raw.extend_from_slice(&enc.feed(&d));
        }
        let added: Vec<i64> = events(&raw)
            .into_iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some("response.output_item.added"))
            .map(|e| e.get("output_index").and_then(Value::as_i64).unwrap())
            .collect();
        assert_eq!(added, vec![0, 1]);
    }

    #[test]
    fn message_stream_lifecycle() {
        let mut enc = ResponsesStreamEncoder::new("m", "r1");
        let mut raw = Vec::new();
        for d in [
            start(),
            td("he"),
            td("llo"),
            finish(ir::StopReason::Stop),
            IRStreamDelta::StreamEnd,
        ] {
            raw.extend_from_slice(&enc.feed(&d));
        }
        raw.extend_from_slice(&enc.completed());
        let types = ev_types(&raw);
        assert_eq!(types[0], "response.created");
        assert_eq!(types[1], "response.output_item.added");
        assert_eq!(types[2], "response.content_part.added");
        assert_eq!(types[3], "response.output_text.delta");
        assert_eq!(types[4], "response.output_text.delta"); // one per chunk
        assert_eq!(types[5], "response.output_text.done");
        assert_eq!(types[6], "response.content_part.done");
        assert_eq!(types[7], "response.output_item.done");
        assert_eq!(types[8], "response.completed");
        // The message item accumulates: one delta per chunk, one done.
        let deltas: Vec<String> = events(&raw)
            .iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some("response.output_text.delta"))
            .map(|e| e.get("delta").and_then(Value::as_str).unwrap().to_string())
            .collect();
        assert_eq!(deltas, vec!["he", "llo"]);
        // text_buf is a LIST of pieces joined once at close (round 10).
        let text: String = enc.text_buf.concat();
        assert_eq!(text, "hello");
    }

    #[test]
    fn thinking_stream_emits_reasoning_item_with_blob() {
        // round 162 (AUDIT #355): the blob rides on the emitted item.
        let mut enc = ResponsesStreamEncoder::new("m", "r1");
        let mut raw = Vec::new();
        for d in [
            start(),
            th_blob("hmm", "BLOB"),
            finish(ir::StopReason::Stop),
            IRStreamDelta::StreamEnd,
        ] {
            raw.extend_from_slice(&enc.feed(&d));
        }
        raw.extend_from_slice(&enc.completed());
        let blob = String::from_utf8(raw.clone()).unwrap();
        assert!(blob.contains("response.reasoning_summary_text.delta"));
        assert!(blob.contains("BLOB"));
        let done = events(&raw)
            .into_iter()
            .find(|e| e.get("type").and_then(Value::as_str) == Some("response.output_item.done"))
            .unwrap();
        assert_eq!(done["item"]["type"], "reasoning");
        assert_eq!(done["item"]["encrypted_content"], "BLOB");
    }

    #[test]
    fn blob_only_thinking_opens_the_item_without_a_delta() {
        let mut enc = ResponsesStreamEncoder::new("m", "r1");
        let mut raw = enc.feed(&start());
        raw.extend_from_slice(&enc.feed(&th_blob("", "ONLY")));
        let types = ev_types(&raw);
        assert_eq!(
            types,
            vec!["response.created", "response.output_item.added"]
        );
        // A signature-only delta (no text, no blob) has no representation.
        let raw2 = enc.feed(&IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: String::new(),
            signature: Some("SIG".into()),
            ..Default::default()
        }));
        assert!(raw2.is_empty());
    }

    // -- stream encoder: tool calls ----------------------------------------

    #[test]
    fn tool_call_lifecycle_and_colons() {
        // test_bugfix_round5: colons in tool name/ID must not break anything.
        let mut enc = ResponsesStreamEncoder::new("model", "req123");
        let mut raw = Vec::new();
        for d in [
            start(),
            open(0, "call_abc", "search:web"),
            args(0, r#"{"q":"test"}"#),
            close(0),
        ] {
            raw.extend_from_slice(&enc.feed(&d));
        }
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(text.contains("search:web"));
        let evs = events(&raw);
        let added = evs
            .iter()
            .find(|e| e["type"] == "response.output_item.added")
            .unwrap();
        assert_eq!(added["item"]["type"], "function_call");
        assert_eq!(added["item"]["arguments"], "");
        let argd = evs
            .iter()
            .find(|e| e["type"] == "response.function_call_arguments.delta")
            .unwrap();
        assert_eq!(argd["delta"], r#"{"q":"test"}"#);
        let done = evs
            .iter()
            .find(|e| e["type"] == "response.function_call_arguments.done")
            .unwrap();
        assert_eq!(done["arguments"], r#"{"q":"test"}"#);
        let item_done = evs
            .iter()
            .find(|e| e["type"] == "response.output_item.done")
            .unwrap();
        assert_eq!(item_done["item"]["name"], "search:web");
        assert_eq!(item_done["item"]["call_id"], "call_abc");
        // The streamed id keys on the OUTPUT INDEX (fc_<req>_<output_index>).
        assert_eq!(item_done["item"]["id"], "fc_req123_0");
        // An id with colons is preserved.
        let mut enc2 = ResponsesStreamEncoder::new("model", "req456");
        enc2.feed(&start());
        enc2.feed(&open(2, "my:id:1", "tool:with:colons"));
        enc2.feed(&args(2, r#"{"x":1}"#));
        let chunk = enc2.feed(&close(2));
        let text = String::from_utf8(chunk).unwrap();
        assert!(text.contains("tool:with:colons"));
        assert!(text.contains("my:id:1"));
    }

    #[test]
    fn args_buf_is_a_list_of_fragments_per_encoder() {
        // round 182 W6 + test_bugfix_round5: per-index fragment lists, joined
        // once at close (never quadratic string +=).
        let fragments = [r#"{"a""#, r#": 1, "b""#, r#": [1, 2, 3]}"#];
        let mut enc = ResponsesStreamEncoder::new("gpt-5", "req1");
        enc.feed(&start());
        enc.feed(&open(0, "call_1", "f"));
        for frag in fragments {
            enc.feed(&args(0, frag));
        }
        assert_eq!(enc.tools.get(&0).unwrap().args, fragments);
        // Two encoders never share state.
        let mut enc2 = ResponsesStreamEncoder::new("m", "r2");
        enc2.feed(&start());
        assert!(enc2.tools.is_empty());
        let raw = enc.feed(&close(0));
        let done = events(&raw)
            .into_iter()
            .find(|e| e.get("type").and_then(Value::as_str) == Some("response.output_item.done"))
            .unwrap();
        let parsed: Map<String, Value> =
            serde_json::from_str(done["item"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(parsed.get("a"), Some(&json!(1)));
        assert_eq!(parsed.get("b"), Some(&json!([1, 2, 3])));
    }

    #[test]
    fn repeat_open_supersedes_and_completes_both_items() {
        // round 176: the superseded item gets its output_item.done.
        let mut enc = ResponsesStreamEncoder::new("m", "r");
        let mut raw = Vec::new();
        for d in [
            start(),
            open(0, "a", "f1"),
            args(0, r#"{"x":1}"#),
            open(0, "b", "f2"), // index reuse supersedes the first call
            args(0, r#"{"y":2}"#),
            close(0),
            IRStreamDelta::StreamEnd,
        ] {
            raw.extend_from_slice(&enc.feed(&d));
        }
        let evs = events(&raw);
        let added: Vec<&str> = evs
            .iter()
            .filter(|e| e["type"] == "response.output_item.added")
            .map(|e| e["item"]["id"].as_str().unwrap())
            .collect();
        let done: Vec<&str> = evs
            .iter()
            .filter(|e| e["type"] == "response.output_item.done")
            .map(|e| e["item"]["id"].as_str().unwrap())
            .collect();
        assert_eq!(added.len(), 2);
        assert_eq!(done.len(), 2, "{added:?} added, {done:?} done");
        assert_eq!(added, done);
    }

    #[test]
    fn args_delta_for_unknown_index_is_dropped() {
        // The IR contract forbids an ArgsDelta without an Open; the encoder
        // drops the fragment rather than synthesizing a colliding entry.
        let mut enc = ResponsesStreamEncoder::new("m", "r");
        enc.feed(&start());
        let raw = enc.feed(&args(3, "{\"a\":"));
        assert!(raw.is_empty());
        assert!(enc.tools.is_empty());
    }

    // -- stream encoder: deferred content (AUDIT #367 family) --------------

    #[test]
    fn deferred_text_around_a_tool_call() {
        // round 120 (AUDIT #367): text arriving while a tool item is open is
        // buffered and flushed as its own item, in arrival order.
        let mut enc = ResponsesStreamEncoder::new("m", "r1");
        let mut raw = Vec::new();
        for d in [
            start(),
            td("BEFORE"),
            open(0, "c1", "f"),
            td("DURING"),
            args(0, "{}"),
            close(0),
            td("AFTER"),
            finish(ir::StopReason::ToolCall),
            IRStreamDelta::StreamEnd,
        ] {
            raw.extend_from_slice(&enc.feed(&d));
        }
        let deltas: Vec<String> = events(&raw)
            .iter()
            .filter(|e| e["type"] == "response.output_text.delta")
            .map(|e| e["delta"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(deltas, vec!["BEFORE", "DURING", "AFTER"]);
    }

    #[test]
    fn deferred_thinking_around_a_tool_call() {
        // round 120: ThinkingDelta during an open tool is buffered, not lost.
        let mut enc = ResponsesStreamEncoder::new("m", "r1");
        let mut raw = Vec::new();
        for d in [
            start(),
            th("PLAN-A"),
            open(0, "c1", "f"),
            th("PLAN-B"),
            args(0, "{}"),
            close(0),
            finish(ir::StopReason::ToolCall),
            IRStreamDelta::StreamEnd,
        ] {
            raw.extend_from_slice(&enc.feed(&d));
        }
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(text.contains("PLAN-B"), "interleaved thinking lost");
    }

    #[test]
    fn deferred_text_waits_for_parallel_sibling() {
        // round 120/round 200: a message item must not land between two open
        // tools' done events.
        let mut enc = ResponsesStreamEncoder::new("m", "r1");
        let mut raw = Vec::new();
        for d in [
            start(),
            open(0, "c0", "f0"),
            open(1, "c1", "f1"),
            td("MID"),
            close(0),
            close(1),
            IRStreamDelta::StreamEnd,
        ] {
            raw.extend_from_slice(&enc.feed(&d));
        }
        let done: Vec<String> = events(&raw)
            .iter()
            .filter(|e| e["type"] == "response.output_item.done")
            .map(|e| e["item"]["type"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(done, vec!["function_call", "function_call", "message"]);
        // Text arriving after one sibling closed but with another still open
        // also waits (round 200).
        let mut enc = ResponsesStreamEncoder::new("m", "r200");
        let mut raw = Vec::new();
        for d in [
            start(),
            open(0, "a", "alpha"),
            open(1, "b", "beta"),
            close(1),
            td("after"),
        ] {
            raw.extend_from_slice(&enc.feed(&d));
        }
        assert!(!raw.windows(6).any(|w| w == b"after"));
        assert_eq!(enc.item_open, Some("tool"));
    }

    #[test]
    fn stream_end_closes_last_tool_before_message_done() {
        // round 200 (AUDIT #589): StreamEnd closes the remaining sibling
        // before flushing the deferred message.
        let mut enc = ResponsesStreamEncoder::new("m", "r200");
        let mut raw = Vec::new();
        for d in [
            start(),
            open(0, "a", "alpha"),
            open(1, "b", "beta"),
            close(1),
            td("after-current-close"),
            args(0, r#"{"a":1}"#),
            IRStreamDelta::StreamEnd,
        ] {
            raw.extend_from_slice(&enc.feed(&d));
        }
        let done: Vec<(i64, String)> = events(&raw)
            .into_iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some("response.output_item.done"))
            .map(|e| {
                (
                    e.get("output_index").and_then(Value::as_i64).unwrap(),
                    e.get("item")
                        .unwrap()
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap()
                        .to_string(),
                )
            })
            .collect();
        let indexes: Vec<i64> = done.iter().map(|(i, _)| *i).collect();
        assert_eq!(indexes, vec![1, 0, 2]);
        assert_eq!(done.last().unwrap().1, "message");
        assert_eq!(enc.item_open, None);
    }

    #[test]
    fn deferred_text_coalesces_adjacent_chunks() {
        // round 154 (AUDIT #375): same-kind runs coalesce into ONE item.
        let raw = run(&[start(), open(0, "c1", "fn"), td("AAA"), td("BBB"), close(0)]);
        let msgs: Vec<String> = events(&raw)
            .into_iter()
            .filter(|e| {
                e.get("type").and_then(Value::as_str) == Some("response.output_item.done")
                    && e["item"]["type"] == "message"
            })
            .map(|e| {
                e["item"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(msgs, vec!["AAABBB"]);
    }

    #[test]
    fn deferred_kind_change_splits_items_with_unique_ids() {
        // round 154: text→thinking is two items; ids must never repeat.
        let raw = run(&[
            start(),
            open(0, "c1", "fn"),
            td("AAA"),
            th("TTT"),
            td("BBB"),
            close(0),
        ]);
        let done_items: Vec<Value> = events(&raw)
            .into_iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some("response.output_item.done"))
            .map(|e| e.get("item").unwrap().clone())
            .collect();
        let msgs: Vec<&str> = done_items
            .iter()
            .filter(|i| i.get("type").and_then(Value::as_str) == Some("message"))
            .map(|i| i["content"][0]["text"].as_str().unwrap())
            .collect();
        assert_eq!(msgs, vec!["AAA", "BBB"]);
        assert_eq!(
            done_items
                .iter()
                .filter(|i| i["type"] == "reasoning")
                .count(),
            1
        );
        let ids: Vec<&str> = done_items
            .iter()
            .map(|i| i["id"].as_str().unwrap())
            .collect();
        let unique: std::collections::HashSet<&str> = ids.iter().copied().collect();
        assert_eq!(
            ids.len(),
            unique.len(),
            "duplicate output item ids: {ids:?}"
        );
        // The added and done ids agree (an item that never closes is a
        // truncated call from the client's point of view).
        let added: Vec<String> = events(&raw)
            .into_iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some("response.output_item.added"))
            .map(|e| e["item"]["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(added, ids.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    }

    #[test]
    fn deferred_content_reaches_completed_output() {
        // round 120: flushed items ride the terminal output array, and the
        // deferred text arrives as an output_text.delta clients can render.
        let raw = run(&[
            start(),
            open(0, "c0", "f"),
            th("WHY"),
            td("SAY"),
            close(0),
            finish(ir::StopReason::ToolCall),
            IRStreamDelta::UsageFinal(UsageFinal {
                prompt: 1,
                output: 1,
                ..Default::default()
            }),
            IRStreamDelta::StreamEnd,
        ]);
        let deltas: Vec<String> = events(&raw)
            .iter()
            .filter(|e| e["type"] == "response.output_text.delta")
            .map(|e| e["delta"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(deltas, vec!["SAY"]);
        let completed = events(&raw)
            .into_iter()
            .find(|e| e.get("type").and_then(Value::as_str) == Some("response.completed"))
            .unwrap();
        let kinds: Vec<&str> = completed["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, vec!["function_call", "reasoning", "message"]);
    }

    #[test]
    fn defer_cap_keeps_the_newest_content() {
        // round 154 (AUDIT #376): an oversized chunk is trimmed to its newest
        // tail, never dropped whole, and never empties prior content.
        let cap = MAX_DEFERRED_CHARS;
        let mut enc = ResponsesStreamEncoder::new("m", "R");
        enc.defer("text", &"Z".repeat(cap + 5000), None);
        assert_eq!(enc.deferred_chars, cap);
        let retained: String = enc.deferred.iter().map(|e| e.text.clone()).collect();
        assert_eq!(retained.len(), cap);
        assert_eq!(retained, "Z".repeat(cap));

        let mut enc = ResponsesStreamEncoder::new("m", "R");
        enc.defer("text", "KEEP", None);
        enc.defer("text", &"Y".repeat(cap + 10), None);
        assert!(
            !enc.deferred.is_empty(),
            "oversized chunk emptied the buffer"
        );
        assert_eq!(enc.deferred_chars, cap);
        let joined: String = enc.deferred.iter().map(|e| e.text.clone()).collect();
        assert_eq!(
            joined,
            "Y".repeat(cap),
            "newest content must win inside the cap"
        );

        // Normal eviction is from the head, and the boundary entry keeps its
        // tail.
        let mut enc = ResponsesStreamEncoder::new("m", "R");
        enc.defer("text", &"A".repeat(cap), None);
        enc.defer("text", "B", None);
        assert_eq!(enc.deferred_chars, cap);
        let joined: String = enc.deferred.iter().map(|e| e.text.clone()).collect();
        assert_eq!(joined, format!("{}B", "A".repeat(cap - 1)));

        // Invariant across assorted chunk sizes.
        let mut enc = ResponsesStreamEncoder::new("m", "R");
        for n in [10, cap / 2, cap + 1, 3, cap * 2] {
            enc.defer("text", &"x".repeat(n), None);
            assert!(enc.deferred_chars <= cap, "cap exceeded at n={n}");
            assert_eq!(
                enc.deferred_chars,
                enc.deferred
                    .iter()
                    .map(|e| e.text.chars().count())
                    .sum::<usize>()
            );
        }
    }

    // -- stream encoder: hosted builtin calls ------------------------------

    #[test]
    fn builtin_close_flushes_deferred_text() {
        // round 154 (AUDIT #374): text written while a hosted tool call is
        // open reaches the client.
        let raw = run(&[
            start(),
            open_builtin(0, "w1", "web_search", "web_search"),
            td("SEARCHING"),
            args(0, r#"{"query": "x"}"#),
            close(0),
        ]);
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(
            text.contains("SEARCHING"),
            "deferred text dropped on the builtin close path"
        );
        let msgs: Vec<String> = events(&raw)
            .into_iter()
            .filter(|e| {
                e.get("type").and_then(Value::as_str) == Some("response.output_item.done")
                    && e["item"]["type"] == "message"
            })
            .map(|e| {
                e["item"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(msgs, vec!["SEARCHING"]);
    }

    #[test]
    fn builtin_flush_waits_for_parallel_sibling() {
        // round 154: with a second tool still open the flush must wait.
        let mut enc = ResponsesStreamEncoder::new("m", "R");
        let mut out = Vec::new();
        for d in [
            start(),
            open_builtin(0, "w1", "web_search", "web_search"),
            open(1, "c1", "fn"),
            td("NARRATIVE"),
        ] {
            out.extend_from_slice(&enc.feed(&d));
        }
        out.extend_from_slice(&enc.feed(&close(0)));
        assert!(
            !out.windows(9).any(|w| w == b"NARRATIVE"),
            "flushed while a sibling was open"
        );
        out.extend_from_slice(&enc.feed(&close(1)));
        assert!(
            out.windows(9).any(|w| w == b"NARRATIVE"),
            "never flushed after the last close"
        );
    }

    #[test]
    fn hosted_tool_search_uses_one_id_in_added_and_done() {
        // round 182 (W5): the done half used to mint ws_ where the added half
        // minted ts_ — two items where the server had one.
        let mut enc = ResponsesStreamEncoder::new("gpt-5", "req1");
        let mut raw = Vec::new();
        for d in [
            start(),
            open_builtin(0, "", "tool_search", "tool_search_bm25"),
            args(0, r#"{"query":"rust"}"#),
            close(0),
        ] {
            raw.extend_from_slice(&enc.feed(&d));
        }
        let evs = events(&raw);
        let added = evs
            .iter()
            .find(|e| e["type"] == "response.output_item.added")
            .unwrap();
        let done = evs
            .iter()
            .find(|e| e["type"] == "response.output_item.done")
            .unwrap();
        assert_eq!(added["item"]["id"], "ts_req1_0");
        assert_eq!(done["item"]["id"], "ts_req1_0");
        assert_eq!(added["item"]["type"], "tool_search_call");
        assert_eq!(done["item"]["type"], "tool_search_call");
        // The query was extracted from the accumulated raw argument string.
        assert_eq!(done["item"]["arguments"]["query"], "rust");
        // No arguments frame referenced a phantom fc_ item.
        assert!(!raw.windows(5).any(|w| w == b"fc_re"));
    }

    #[test]
    fn web_search_hosted_stream_round_trip() {
        // round 196: a hosted search turn re-encodes as its own item type.
        let raw = run(&[
            start(),
            open_builtin(0, "ws_1", "web_search", "web_search"),
            args(0, r#"{"query": "wiwi proxy"}"#),
            close(0),
            IRStreamDelta::UsageFinal(UsageFinal {
                prompt: 1,
                output: 1,
                ..Default::default()
            }),
            finish(ir::StopReason::ToolCall),
            IRStreamDelta::StreamEnd,
        ]);
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(text.contains("web_search_call"));
        assert!(text.contains("wiwi proxy"));
        let done = events(&raw)
            .into_iter()
            .find(|e| e["type"] == "response.output_item.done")
            .unwrap();
        assert_eq!(done["item"]["id"], "ws_1");
        assert_eq!(done["item"]["action"]["query"], "wiwi proxy");
    }

    #[test]
    fn deferred_blob_only_thinking_survives_the_flush() {
        // round 172 (AUDIT #355's interleave hole): no text at all, the blob
        // alone must still open a reasoning item when flushed.
        let raw = run(&[
            start(),
            open(0, "c1", "get"),
            th_blob("", "ONLYBLOB"),
            close(0),
            finish(ir::StopReason::ToolCall),
        ]);
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(text.contains("ONLYBLOB"));
    }

    // -- stream encoder: terminal frames ------------------------------------

    #[test]
    fn terminal_output_array_is_in_output_index_order() {
        // round 162 (AUDIT #357): parallel closes may arrive in any order;
        // the terminal output array follows the added order, not close order.
        let mut enc = ResponsesStreamEncoder::new("m", "r2");
        let mut raw = Vec::new();
        for d in [
            start(),
            open(0, "c1", "f1"),
            open(1, "c2", "f2"),
            args(0, "{}"),
            args(1, "{}"),
            close(1), // closed FIRST
            close(0),
            IRStreamDelta::UsageFinal(UsageFinal::default()),
            finish(ir::StopReason::ToolCall),
            IRStreamDelta::StreamEnd,
        ] {
            raw.extend_from_slice(&enc.feed(&d));
        }
        let added: Vec<String> = events(&raw)
            .into_iter()
            .filter(|e| e["type"] == "response.output_item.added")
            .map(|e| e["item"]["id"].as_str().unwrap().to_string())
            .collect();
        let terminal: Vec<String> = enc
            .output
            .iter()
            .map(|i| i.get("id").and_then(Value::as_str).unwrap().to_string())
            .collect();
        assert_eq!(terminal, added);
        assert_eq!(added, vec!["fc_r2_0", "fc_r2_1"]);
    }

    #[test]
    fn terminal_event_matches_its_own_payload() {
        // round 158 (AUDIT #477): the event type and the payload's status are
        // the same fact — a content-filtered turn is response.incomplete.
        for (stop, event, status) in [
            (
                ir::StopReason::ContentFilter,
                "response.incomplete",
                "incomplete",
            ),
            (ir::StopReason::Length, "response.incomplete", "incomplete"),
            (
                ir::StopReason::PauseTurn,
                "response.incomplete",
                "incomplete",
            ),
            (
                ir::StopReason::ContextWindowExceeded,
                "response.incomplete",
                "incomplete",
            ),
            (ir::StopReason::Stop, "response.completed", "completed"),
        ] {
            let mut enc = ResponsesStreamEncoder::new("gpt-4o", "r1");
            let mut blob = Vec::new();
            for d in [
                start(),
                td("part"),
                IRStreamDelta::UsageFinal(UsageFinal {
                    prompt: 1,
                    output: 1,
                    ..Default::default()
                }),
                finish(stop),
            ] {
                blob.extend_from_slice(&enc.feed(&d));
            }
            blob.extend_from_slice(&enc.completed());
            let text = String::from_utf8(blob).unwrap();
            assert!(
                text.contains(event),
                "expected {event} for {stop:?}: {text}"
            );
            assert!(text
                .replace(' ', "")
                .contains(&format!("\"status\":\"{status}\"")));
            let other = if event == "response.incomplete" {
                "response.completed"
            } else {
                "response.incomplete"
            };
            assert!(
                !text.contains(other),
                "{other} must not appear for {stop:?}"
            );
        }
    }

    #[test]
    fn completed_is_emitted_exactly_once() {
        // test_audit_fixes: exactly one terminal event per stream.
        let mut enc = ResponsesStreamEncoder::new("m", "abc");
        let mut blob = Vec::new();
        for d in [
            start(),
            td("hi"),
            IRStreamDelta::UsageFinal(UsageFinal {
                prompt: 3,
                output: 1,
                ..Default::default()
            }),
            finish(ir::StopReason::Stop),
            IRStreamDelta::StreamEnd,
        ] {
            blob.extend_from_slice(&enc.feed(&d));
        }
        blob.extend_from_slice(&enc.completed());
        let text = String::from_utf8(blob).unwrap();
        assert_eq!(text.matches("response.completed").count(), 1);
    }

    #[test]
    fn stream_error_frame_carries_the_classification_and_closes_items() {
        // round 158 (AUDIT #478): a mid-stream failure says what it is, and
        // every open item is closed first (AUDIT #111).
        let mut enc = ResponsesStreamEncoder::new("gpt-4o", "r1");
        enc.feed(&start());
        enc.feed(&open(0, "c1", "f"));
        enc.feed(&args(0, "{\"a\""));
        let frame = enc.feed(&IRStreamDelta::StreamError(StreamError {
            message: "Overloaded".into(),
            kind: "status".into(),
            status: Some(529),
            etype: Some("overloaded_error".into()),
        }));
        let text = String::from_utf8(frame.clone()).unwrap();
        assert!(text.contains("overloaded_error"), "{text}");
        assert!(!text.contains("api_error"), "{text}");
        // The open tool got its done event before the failure.
        let types = ev_types(&frame);
        assert_eq!(
            types,
            vec![
                "response.function_call_arguments.done",
                "response.output_item.done",
                "response.failed",
            ]
        );
        let failed = events(&frame)
            .into_iter()
            .find(|e| e["type"] == "response.failed")
            .unwrap();
        assert_eq!(failed["response"]["status"], "failed");
        assert_eq!(failed["response"]["error"]["code"], "overloaded_error");
        assert_eq!(failed["response"]["error"]["message"], "Overloaded");
        // A plain 429 mid-stream is classified too (no etype).
        let mut enc = ResponsesStreamEncoder::new("m", "r");
        enc.feed(&start());
        let frame = enc.feed(&IRStreamDelta::StreamError(StreamError {
            message: "Slow".into(),
            kind: "status".into(),
            status: Some(429),
            ..Default::default()
        }));
        assert!(String::from_utf8_lossy(&frame).contains("rate_limit_error"));
    }

    #[test]
    fn usage_is_buffered_last_write_wins() {
        // The streaming contract: UsageFinal may repeat and may precede the
        // last content delta — the terminal frame carries the last one.
        let raw = run(&[
            start(),
            IRStreamDelta::UsageFinal(UsageFinal {
                prompt: 10,
                output: 2,
                ..Default::default()
            }),
            td("x"),
            IRStreamDelta::UsageFinal(UsageFinal {
                prompt: 12,
                output: 4,
                ..Default::default()
            }),
            finish(ir::StopReason::Stop),
            IRStreamDelta::StreamEnd,
        ]);
        let completed = events(&raw)
            .into_iter()
            .find(|e| e.get("type").and_then(Value::as_str) == Some("response.completed"))
            .unwrap();
        assert_eq!(completed["response"]["usage"]["input_tokens"], 12);
        assert_eq!(completed["response"]["usage"]["output_tokens"], 4);
        assert_eq!(completed["response"]["usage"]["total_tokens"], 16);
    }

    #[test]
    fn stream_usage_convention_is_rebased_like_the_sync_twin() {
        // round 213: None → verbatim; Some(false) → cached added in.
        let mk = |cip: Option<bool>| {
            run(&[
                start(),
                IRStreamDelta::UsageFinal(UsageFinal {
                    prompt: 120,
                    cached: 100,
                    output: 5,
                    cached_in_prompt: cip,
                    ..Default::default()
                }),
                finish(ir::StopReason::Stop),
                IRStreamDelta::StreamEnd,
            ])
        };
        let flat = |raw: Vec<u8>| String::from_utf8(raw.clone()).unwrap().replace(' ', "");
        assert!(flat(mk(None)).contains("\"input_tokens\":120"));
        assert!(flat(mk(Some(false))).contains("\"input_tokens\":220"));
        assert!(flat(mk(Some(true))).contains("\"input_tokens\":120"));
    }

    #[test]
    fn logprobs_merge_across_frames_and_absent_means_no_field() {
        // round 213: frames MERGE; round 172: no logprobs → no phantom field.
        let raw = run(&[
            start(),
            IRStreamDelta::LogprobsDelta(LogprobsDelta {
                logprobs: Some(m(json!({"content": [{"token": "hello", "logprob": -0.1}]}))),
            }),
            IRStreamDelta::LogprobsDelta(LogprobsDelta {
                logprobs: Some(m(
                    json!({"content": [{"token": " world", "logprob": -0.2}]}),
                )),
            }),
            finish(ir::StopReason::Stop),
            IRStreamDelta::StreamEnd,
        ]);
        let completed = events(&raw)
            .into_iter()
            .find(|e| e["type"] == "response.completed")
            .unwrap();
        assert_eq!(
            completed["response"]["logprobs"],
            json!({"content": [
                {"token": "hello", "logprob": -0.1},
                {"token": " world", "logprob": -0.2},
            ]})
        );
        // Without any LogprobsDelta the terminal object grows no field.
        let raw = run(&[
            start(),
            td("x"),
            finish(ir::StopReason::Stop),
            IRStreamDelta::StreamEnd,
        ]);
        let completed = events(&raw)
            .into_iter()
            .find(|e| e["type"] == "response.completed")
            .unwrap();
        assert!(completed["response"].get("logprobs").is_none());
    }

    #[test]
    fn stop_sequence_reaches_the_terminal_object() {
        // round 172 (AUDIT #497, streaming half).
        let mut enc = ResponsesStreamEncoder::new("m", "r1");
        for d in [
            start(),
            td("hi"),
            IRStreamDelta::Finish(Finish {
                stop_reason: Some(ir::StopReason::StopSequence),
                stop_sequence: Some("END".into()),
            }),
        ] {
            enc.feed(&d);
        }
        let tail = enc.completed();
        let flat = String::from_utf8(tail.clone()).unwrap().replace(' ', "");
        assert!(flat.contains("\"stop_sequence\":\"END\""));
    }

    #[test]
    fn streamed_and_sync_tool_item_ids_match() {
        // round 162 (AUDIT #356): the same turn carries the same tool id on
        // both paths — the streamed id keys on the OUTPUT INDEX.
        let mut enc = ResponsesStreamEncoder::new("m", "r1");
        let mut raw = Vec::new();
        for d in [
            start(),
            td("hi"),
            open(0, "call_abc", "f"),
            args(0, "{\"a\":1}"),
            close(0),
            IRStreamDelta::UsageFinal(UsageFinal::default()),
            finish(ir::StopReason::ToolCall),
            IRStreamDelta::StreamEnd,
        ] {
            raw.extend_from_slice(&enc.feed(&d));
        }
        let stream_ids: Vec<String> = events(&raw)
            .into_iter()
            .filter(|e| {
                e["type"] == "response.output_item.added" && e["item"]["type"] == "function_call"
            })
            .map(|e| e["item"]["id"].as_str().unwrap().to_string())
            .collect();
        let mut t = ir::AssistantTurn {
            text: "hi".into(),
            tool_calls: vec![ir::ToolUsePart::new("call_abc", "f", m(json!({"a": 1})))],
            stop_reason: ir::StopReason::ToolCall,
            ..Default::default()
        };
        t.usage.prompt_tokens = 1;
        t.usage.completion_tokens = 1;
        let body = encode_response(&t, "m", "r1");
        let sync_ids: Vec<String> = body
            .get("output")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call"))
            .filter_map(|i| i.get("id").and_then(Value::as_str).map(String::from))
            .collect();
        assert_eq!(
            stream_ids, sync_ids,
            "stream minted {stream_ids:?}, sync minted {sync_ids:?}"
        );
    }

    #[test]
    fn rebuild_stored_payload_matches_the_live_terminal_object() {
        // round 195: the stored copy is byte-identical to the live terminal
        // object — same ids, same interleaving, same blob.
        let deltas = vec![
            start(),
            td("before"),
            open(0, "c1", "f"),
            args(0, "{}"),
            close(0),
            td("after"),
            IRStreamDelta::UsageFinal(UsageFinal {
                prompt: 1,
                output: 1,
                ..Default::default()
            }),
            finish(ir::StopReason::Stop),
            IRStreamDelta::StreamEnd,
        ];
        let mut enc = ResponsesStreamEncoder::new("m", "r195");
        let mut raw = Vec::new();
        for d in &deltas {
            raw.extend_from_slice(&enc.feed(d));
        }
        raw.extend_from_slice(&enc.completed());
        let live = events(&raw)
            .into_iter()
            .find(|e| e["type"] == "response.completed")
            .unwrap()
            .get("response")
            .unwrap()
            .clone();
        let stored = ResponsesStreamEncoder::rebuild_stored_payload("m", "r195", &deltas);
        assert_eq!(Value::Object(stored.clone()), live);
        let types: Vec<&str> = stored["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, vec!["message", "function_call", "message"]);
        assert_eq!(stored["output"][0]["id"], "msg_r195_0");
        assert_eq!(stored["output"][2]["id"], "msg_r195_2");
    }

    #[test]
    fn rebuild_stored_payload_keeps_the_encrypted_blob() {
        // round 195 / AUDIT #355: the blob survives the streamed→stored
        // round trip, including when the reasoning was deferred behind a tool.
        let deltas = vec![
            start(),
            th_blob("hmm", "blob1"),
            td("answer"),
            IRStreamDelta::UsageFinal(UsageFinal {
                prompt: 1,
                output: 1,
                ..Default::default()
            }),
            finish(ir::StopReason::Stop),
            IRStreamDelta::StreamEnd,
        ];
        let stored = ResponsesStreamEncoder::rebuild_stored_payload("m", "r195b", &deltas);
        let reasoning = stored["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["type"] == "reasoning")
            .unwrap();
        assert_eq!(reasoning["encrypted_content"], "blob1");
        // The deferred-behind-a-tool variant (AUDIT #355's interleave hole).
        let deltas = vec![
            start(),
            open(0, "c1", "get"),
            th_blob("", "ONLYBLOB"),
            close(0),
            finish(ir::StopReason::ToolCall),
            IRStreamDelta::StreamEnd,
        ];
        let stored = ResponsesStreamEncoder::rebuild_stored_payload("m", "r195c", &deltas);
        let text = serde_json::to_string(&stored).unwrap();
        assert!(text.contains("ONLYBLOB"));
    }

    #[test]
    fn stored_payload_carries_the_merged_logprobs() {
        // round 213: the stored payload inherits the merge fix.
        let stored = ResponsesStreamEncoder::rebuild_stored_payload(
            "m",
            "r",
            &[
                start(),
                IRStreamDelta::LogprobsDelta(LogprobsDelta {
                    logprobs: Some(m(json!({"content": [{"token": "a"}]}))),
                }),
                IRStreamDelta::LogprobsDelta(LogprobsDelta {
                    logprobs: Some(m(json!({"content": [{"token": "b"}]}))),
                }),
                finish(ir::StopReason::Stop),
                IRStreamDelta::StreamEnd,
            ],
        );
        let tokens: Vec<&str> = stored["logprobs"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["token"].as_str().unwrap())
            .collect();
        assert_eq!(tokens, vec!["a", "b"]);
    }

    #[test]
    fn explain_is_a_stable_one_line_summary() {
        // round 204: every encoder shares one state vocabulary.
        let enc = ResponsesStreamEncoder::new("m", "r");
        let out = enc.explain();
        assert!(!out.is_empty());
        assert!(out.contains("open=none"), "{out}");
        assert!(out.contains("usage=none"), "{out}");
        let mut enc = ResponsesStreamEncoder::new("m", "r");
        for d in [
            start(),
            open(0, "a", "alpha"),
            open(1, "b", "beta"),
            td("held"),
        ] {
            enc.feed(&d);
        }
        let out = enc.explain();
        assert!(out.contains("open=tool"), "{out}");
        assert!(out.contains("tool_calls=2"), "{out}");
        assert!(out.contains("open_tools=[0, 1]"), "{out}");
        assert!(out.contains("deferred=1item/4ch"), "{out}");
    }

    #[test]
    fn buffers_are_piece_lists_that_reset_between_blocks() {
        // round 10: the accumulators are lists (join once at close), and the
        // thinking buffer resets between blocks.
        let mut enc = ResponsesStreamEncoder::new("m", "r");
        enc.feed(&start());
        for i in 0..500 {
            enc.feed(&td(&format!("piece{i} ")));
        }
        let joined: String = enc.text_buf.concat();
        let expect: String = (0..500).map(|i| format!("piece{i} ")).collect();
        assert_eq!(joined, expect);
        enc.feed(&th("think-a"));
        assert_eq!(enc.think_buf.concat(), "think-a");
        enc.feed(&td("text"));
        enc.feed(&th("think-b"));
        assert_eq!(enc.think_buf.concat(), "think-b");
    }

    #[test]
    fn typed_passthrough_is_filtered_and_valid_values_ride() {
        let req = decode_request(
            &m(json!({
                "model": "m", "input": "hi",
                "user": 7,
                "store": "yes",
                "top_logprobs": true,
                "metadata": {"a": 1},
                "context_management": {},
                "background_options": [],
                "zqx": 3
            })),
            None,
        )
        .unwrap();
        for field in [
            "user",
            "store",
            "top_logprobs",
            "metadata",
            "context_management",
            "background_options",
        ] {
            assert!(!req.extras.contains_key(field), "{field}");
        }
        assert_eq!(req.extras.get("zqx"), Some(&json!(3)));

        let req = decode_request(
            &m(json!({
                "model": "m", "input": "hi",
                "user": "u",
                "store": false,
                "top_logprobs": 2,
                "metadata": {"a": "b"},
                "context_management": [],
                "background_options": {}
            })),
            None,
        )
        .unwrap();
        for field in [
            "user",
            "store",
            "top_logprobs",
            "metadata",
            "context_management",
            "background_options",
        ] {
            assert!(req.extras.contains_key(field), "{field}");
        }
        // The flattened forms are added after the drop, and only for strings.
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi", "text": {"verbosity": 7}})),
            None,
        )
        .unwrap();
        assert!(!req.extras.contains_key("verbosity"));
    }

    #[test]
    fn output_token_cap_has_a_range() {
        let err = decode_request(
            &m(json!({"model": "m", "input": "hi", "max_output_tokens": -1})),
            None,
        )
        .unwrap_err();
        assert!(err.0.contains("must not be negative"), "{}", err.0);
        let err = decode_request(
            &m(json!({
                "model": "m", "input": "hi", "max_output_tokens": 2147483648i64
            })),
            None,
        )
        .unwrap_err();
        assert!(err.0.contains("must be no greater than"), "{}", err.0);
        let req = decode_request(
            &m(json!({"model": "m", "input": "hi", "max_output_tokens": 0})),
            None,
        )
        .unwrap();
        assert_eq!(req.gen_params.max_tokens, Some(0));
    }

    #[test]
    fn typeless_tool_is_decoded_as_function() {
        let req = decode_request(
            &m(json!({
                "model": "m", "input": "hi",
                "tools": [{
                    "name": "foo", "description": "d",
                    "parameters": {"type": "object", "properties": {"x": {"type": "string"}}}
                }]
            })),
            None,
        )
        .unwrap();
        let tool = &req.tools[0];
        assert_eq!(tool.name, "foo");
        assert_eq!(tool.description, "d");
        assert!(tool.builtin.is_none());
        assert_eq!(
            tool.parameters_json_schema["properties"]["x"]["type"],
            json!("string")
        );
    }

    #[test]
    fn builtin_query_is_coerced_to_string() {
        let item = builtin_call_item("id", &json!(5), Some("web_search"));
        assert_eq!(item["action"]["query"], json!(""));
        let item = builtin_call_item("id", &json!("weather"), Some("web_search"));
        assert_eq!(item["action"]["query"], json!("weather"));
    }

    #[test]
    fn empty_data_url_payloads_are_skipped() {
        assert!(decode_image(&json!("data:image/png;base64,")).is_none());
        assert!(decode_document(&m(json!({
            "file_data": "data:application/pdf;base64,"
        })))
        .is_none());
        assert!(decode_image(&json!("data:image/png;base64,QQ==")).is_some());
    }

    #[test]
    fn deferred_blob_entries_count_toward_cap() {
        let mut enc = ResponsesStreamEncoder::new("m", "r");
        enc.feed(&open(0, "id", "f"));
        let blob = "b".repeat(10_000);
        for _ in 0..20 {
            enc.feed(&IRStreamDelta::ThinkingDelta(ThinkingDelta {
                text: "".into(),
                encrypted_content: Some(blob.clone()),
                ..Default::default()
            }));
        }
        assert!(enc.deferred_chars <= MAX_DEFERRED_CHARS);
        assert!(enc.deferred.len() <= MAX_DEFERRED_CHARS / blob.len() + 1);
    }

    #[test]
    fn hosted_tool_decode_keeps_object_parameters_schema_default() {
        // Python `ir.Tool(name=..., builtin=..., builtin_config=...)` uses the
        // dataclass default `parameters_json_schema={"type": "object"}`.
        let req = decode_request(
            &m(json!({
                "model": "m",
                "input": "hi",
                "tools": [
                    {"type": "web_search"},
                    {"type": "file_search"},
                    {"type": "code_interpreter"}
                ]
            })),
            None,
        )
        .unwrap();
        assert_eq!(req.tools.len(), 3);
        for t in &req.tools {
            assert_eq!(t.parameters_json_schema, m(json!({"type": "object"})));
        }
    }

    #[test]
    fn builtin_is_tool_search_recognizes_bare_anthropic_stems() {
        assert!(builtin_is_tool_search(Some("tool_search_tool_regex")));
        assert!(builtin_is_tool_search(Some("tool_search_tool_bm25")));
        assert!(builtin_is_tool_search(Some("tool_search_regex")));
        assert!(!builtin_is_tool_search(Some("web_search")));
        assert!(!builtin_is_tool_search(Some("")));
    }

    #[test]
    fn query_from_args_falls_back_to_pattern_only_for_tool_search() {
        let args = m(json!({"pattern": "foo.*"}));
        assert_eq!(query_from_args(&args, true), "foo.*");
        assert_eq!(query_from_args(&args, false), "");
        assert_eq!(
            builtin_query_for(r#"{"pattern":"bar.*"}"#, true),
            json!("bar.*")
        );
        assert_eq!(builtin_query(r#"{"pattern":"bar.*"}"#), json!(""));
        let non_str_q = m(json!({"query": 5, "pattern": "p"}));
        assert_eq!(query_from_args(&non_str_q, true), "p");
        let bad_both = m(json!({"query": null, "pattern": 3}));
        assert_eq!(query_from_args(&bad_both, true), "");
    }

    #[test]
    fn tool_search_pattern_fallback_reaches_sync_and_stream_items() {
        // Sync: builtin tool_search with {"pattern": ...} args.
        let mut turn = turn("");
        turn.tool_calls.push(ir::ToolUsePart {
            id: "call_1".into(),
            name: "tool_search".into(),
            args: m(json!({"pattern": "read_file.*"})),
            builtin: Some("tool_search_regex".into()),
            ..Default::default()
        });
        let resp = encode_response(&turn, "m", "R");
        assert_eq!(resp["output"][0]["type"], json!("tool_search_call"));
        assert_eq!(
            resp["output"][0]["arguments"]["query"],
            json!("read_file.*")
        );

        // Stream: args streamed as fragments then closed on ToolCallClose.
        let raw = run(&[
            open_builtin(0, "s0", "s", "tool_search_tool_regex"),
            args(0, r#"{"pattern":"grep"#),
            args(0, r#""}"#),
            close(0),
        ]);
        let evs = events(&raw);
        let done_item = evs
            .iter()
            .filter(|e| e["type"] == json!("response.output_item.done"))
            .map(|e| &e["item"])
            .next()
            .expect("item.done emitted");
        assert_eq!(done_item["type"], json!("tool_search_call"));
        assert_eq!(done_item["arguments"]["query"], json!("grep"));
    }
}
