//! Port of `wiwi/wire/anthropic_messages.py` — the Anthropic Messages wire
//! codec: `/v1/messages` decode + SSE encode (fsm_anthropic).
//!
//! Three public surfaces, mirroring the Python module:
//! * [`decode_request`] — Messages body → IR [`ir::Request`]
//! * [`AnthropicStreamEncoder`] — IR deltas → Anthropic SSE events
//! * [`encode_response`] / [`error_body`] — a complete turn / an error, in
//!   the Messages dialect shape
//!
//! Porting notes:
//! * Python `dict[str, Any]` → `serde_json::Map<String, Value>`; `Any` →
//!   `serde_json::Value`. Bodies are built in the Python's key order
//!   (serde_json `preserve_order` is on), so frames are byte-compatible with
//!   the Python's `orjson` output (compact JSON).
//! * Python's `structlog` → `tracing`. Python's truthiness (`bool(x)`,
//!   `x or {}`) is a wire semantic and is ported as [`py_truthy`].
//! * The Python `_text_delta`/`_think_delta`/… per-delta dict skeletons are a
//!   CPython allocation trick (reuse one dict, mutate two keys); in Rust each
//!   frame is built fresh and serialized once, which is already allocation
//!   -minimal for serde_json, so the skeleton fields are not ported.

use parking_lot::Mutex;
use std::collections::{BTreeMap, HashSet, VecDeque};

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::{builtin_tools as bt, translation as tr};
use wiwi_streaming::deltas as dl;
use wiwi_streaming::{explain_encoder, sse_frame};

use crate::common::{str_or_empty, DialectError};

/// Cap on text/thinking buffered while a tool_use block is open (see
/// [`AnthropicStreamEncoder::deferred`]). Anthropic content blocks are
/// strictly sequential, so interleaved text cannot be emitted inline and must
/// be held — but a stream that interleaves unboundedly behind one long-open
/// tool block would grow the buffer without limit. Same unbounded-growth
/// class that `MAX_TOOL_ARGS_BYTES` (streaming/validation.py) and the
/// coalescer's `max_bytes` already guard. On overflow the OLDEST entries are
/// dropped, keeping the most recent content — what the model is saying now is
/// what the client still needs.
///
/// Counted in chars (`len()`), matching the Python's `_deferred_chars`.
pub const MAX_DEFERRED_CHARS: usize = 256 * 1024;

// ---------------------------------------------------------------------------
// small wire-semantics helpers
// ---------------------------------------------------------------------------

/// Python truthiness for a decoded JSON value — `bool(x)` and the `x or y`
/// idiom. `None`/`false`/`0`/`""`/`[]`/`{}` are falsy; everything else (a
/// non-empty string, a junk number) is truthy. Several decode guards key on
/// it (`tool_choice or {}`, `is_error=bool(...)`).
fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Coerce a decoded `cache_control` value onto the IR's `CacheControl`
/// (`Option<Map>`). The Python forwards the raw value verbatim; the Rust IR
/// type can only hold an object, so junk degrades to `None` (the Rust
/// type-system convention — a malformed marker is dropped, never mangled).
fn cache_control_of(v: Option<&Value>) -> ir::CacheControl {
    v.and_then(|v| v.as_object()).cloned()
}

/// Port of the max_tokens / budget_tokens ladder — NOT `ir::coerce_int`
/// (AUDIT #83/#325): this ladder deliberately accepts digit strings
/// (`"77"` → 77) and whole floats (`2048.0` → 2048), which `coerce_int`
/// rejects. The divergence is recorded in AUDIT #325 and is a product call,
/// not a cleanup — unifying the two would change this codec's wire behaviour.
fn coerce_int_ladder(raw: &Value) -> Option<i64> {
    match raw {
        // `isinstance(True, int)` is True in Python; the bool check runs first.
        Value::Bool(_) => None,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else {
                match n.as_f64() {
                    // `.is_integer()` on a float.
                    Some(f) if f.fract() == 0.0 && f.is_finite() => Some(f as i64),
                    _ => None,
                }
            }
        }
        // Python `s.strip().isdigit()` then `int(s)` (int tolerates the
        // surrounding whitespace). ASCII digits only: Unicode digit
        // oddities (²) are junk, not numbers.
        Value::String(s) => {
            let t = s.trim();
            if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
                // Python int() is arbitrary-precision: a digit string past
                // i64::MAX is still a huge positive int (so check_output_cap
                // rejects it for max_tokens, and thinking_budget_to_effort
                // maps it to "xhigh" and leaves thinking_type="enabled").
                // Saturating to i64::MAX preserves both outcomes on an i64 IR.
                Some(t.parse::<i64>().unwrap_or(i64::MAX))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Canonical builtin for an Anthropic wire tool type — wraps
/// `bt::canonical_for` with the exact family-stem match of
/// `builtin_tools.py:canonical_for` (AUDIT #691, UPDATE.md Round 235:
/// `tool_search_tool_bm25` / `tool_search_tool_regex` without the version
/// suffix are stems, not `stem_` prefixes). Same local guard in
/// `openai_responses.rs`; the shared `wiwi-ir` helper itself is untouched.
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

/// The last `keep` chars of `s` (Python `t[-room:]`).
fn tail_chars(s: &str, keep: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    let start = chars.len().saturating_sub(keep);
    chars[start..].iter().collect()
}

/// Python stdlib `json.dumps` with default options: `", "` / `": "` separators
/// and `ensure_ascii=True` (escapes non-ASCII, DEL, and control chars, with
/// UTF-16 surrogate pairs for astral code points). The Messages decoder uses
/// stdlib `json.dumps` (not orjson) when rendering `tool_reference` /
/// `search_result` / `container_upload` blocks and non-text `tool_result`
/// payloads to text, so the IR text must match character-for-character.
fn py_json_dumps(v: &Value) -> String {
    let mut out = String::new();
    write_py_json(v, &mut out);
    out
}

fn write_py_json(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if n.is_f64() {
                out.push_str(&py_float_repr(n.as_f64().unwrap_or(0.0)));
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_py_json_str(s, out),
        Value::Array(a) => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json(item, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, val)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json_str(k, out);
                out.push_str(": ");
                write_py_json(val, out);
            }
            out.push('}');
        }
    }
}

/// Format an f64 the way CPython's `repr`/`json.dumps` does: shortest round-
/// trip digits (ryu already computes those), fixed notation when the decimal
/// point position `decpt` is in `-3..=16`, scientific otherwise with at
/// least two exponent digits (`1e-07`, not `1e-7`).
fn py_float_repr(f: f64) -> String {
    if f == 0.0 {
        return if f.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
    }
    let raw = serde_json::Number::from_f64(f)
        .map(|n| n.to_string())
        .unwrap_or_else(|| format!("{f}"));
    let (neg, body) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest.to_string()),
        None => (false, raw),
    };
    let (mant, exp): (&str, i32) = match body.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().unwrap_or(0)),
        None => (body.as_str(), 0),
    };
    let mut point_pos: i32 = match mant.find('.') {
        Some(dot) => dot as i32,
        None => mant.len() as i32,
    } + exp;
    let all_digits: String = mant.chars().filter(|c| *c != '.').collect();
    let trimmed_lead = all_digits.trim_start_matches('0');
    point_pos -= (all_digits.len() - trimmed_lead.len()) as i32;
    let digits = trimmed_lead.trim_end_matches('0');
    if digits.is_empty() {
        return if neg { "-0.0" } else { "0.0" }.to_string();
    }
    let nd = digits.len() as i32;
    let decpt = point_pos;
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if decpt <= -4 || decpt > 16 {
        out.push(digits.as_bytes()[0] as char);
        if nd > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let exp10 = decpt - 1;
        out.push('e');
        out.push(if exp10 < 0 { '-' } else { '+' });
        let mag = exp10.unsigned_abs();
        if mag < 10 {
            out.push('0');
        }
        out.push_str(&mag.to_string());
    } else if decpt <= 0 {
        out.push_str("0.");
        for _ in 0..(-decpt) {
            out.push('0');
        }
        out.push_str(digits);
    } else if decpt >= nd {
        out.push_str(digits);
        for _ in 0..(decpt - nd) {
            out.push('0');
        }
        out.push_str(".0");
    } else {
        out.push_str(&digits[..decpt as usize]);
        out.push('.');
        out.push_str(&digits[decpt as usize..]);
    }
    out
}

fn write_py_json_str(s: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (' '..='~').contains(&c) => out.push(c),
            c => {
                let code = c as u32;
                if code <= 0xFFFF {
                    out.push_str("\\u");
                    for shift in [12, 8, 4, 0] {
                        out.push(HEX[(code >> shift) as usize & 0xF] as char);
                    }
                } else {
                    let v = code - 0x10000;
                    let hi = 0xD800 + (v >> 10);
                    let lo = 0xDC00 + (v & 0x3FF);
                    for unit in [hi, lo] {
                        out.push_str("\\u");
                        for shift in [12, 8, 4, 0] {
                            out.push(HEX[(unit >> shift) as usize & 0xF] as char);
                        }
                    }
                }
            }
        }
    }
    out.push('"');
}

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
                    tracing::debug!(
                        block_type = ?b.get("type"),
                        "anthropic_unsupported_system_block"
                    );
                    continue;
                };
                if b.get("type").and_then(|v| v.as_str()) != Some("text") {
                    // A non-text system block has no IR part and was
                    // filtered out silently before; log the drop so it is
                    // visible in a proxy log (round 238).
                    tracing::debug!(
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
            tracing::debug!("anthropic_malformed_message_skipped");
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
                        tracing::debug!(reason = "malformed", "anthropic_malformed_content_block");
                        continue; // malformed block: skip rather than 500 on .get
                    };
                    let Some(btype) = b.get("type").and_then(|v| v.as_str()) else {
                        // Missing (or non-string) type: no branch below
                        // matches it, and the `*_tool_result` arm calls
                        // .endswith on it — which raised AttributeError and
                        // turned one junk block into a gateway 500. Skip like
                        // the guard above.
                        tracing::debug!(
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
            tracing::debug!(role = role, "anthropic_empty_message_dropped");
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
            tracing::debug!(reason = "malformed", "anthropic_malformed_tool_skipped");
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
                tracing::debug!(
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
                        tracing::debug!(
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
                        tracing::debug!(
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
                        tracing::debug!(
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
                    tracing::debug!(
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
                        tracing::debug!(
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
                                    tracing::debug!(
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
                                    tracing::debug!(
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
                                    tracing::debug!(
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
            tracing::debug!(block_type = btype, "anthropic_unsupported_content_block");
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
                tracing::debug!(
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
            tracing::debug!(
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
    tracing::debug!(dropped = ?new, "anthropic_params_unmodelled");
}

// ---------------------------------------------------------------------------
// stop-reason vocabulary
// ---------------------------------------------------------------------------

/// Port of `_STOP_REASON_OUT` — IR StopReason → Anthropic stop_reason. The IR
/// carries Anthropic's own vocabulary (pause_turn, stop_sequence,
/// context_window_exceeded, compaction), so those round-trip unchanged; the
/// remaining IR values come from the narrower dialects and map onto their
/// closest Anthropic spelling. The counterpart for the OpenAI
/// finish_reason vocabulary is `tr::ir_to_openai_finish` — the two must stay
/// inverses of each other, and the Anthropic adapter's `_STOP_REASON_IN` is
/// the inverse of this map.
pub fn stop_reason_out(stop_reason: &str) -> &'static str {
    match stop_reason {
        "stop" => "end_turn",
        "length" => "max_tokens",
        "tool_call" => "tool_use",
        "content_filter" => "refusal",
        "pause_turn" => "pause_turn",
        "stop_sequence" => "stop_sequence",
        "context_window_exceeded" => "model_context_window_exceeded",
        "compaction" => "compaction",
        _ => "end_turn",
    }
}

// ---------------------------------------------------------------------------
// encode_response
// ---------------------------------------------------------------------------

/// Port of `encode_response` — a complete IR turn → a Messages response body.
///
/// The Python takes a `RequestContext` first argument that this function
/// never reads (its own tests pass `None`), so the Rust port drops it.
pub fn encode_response(turn: &ir::AssistantTurn, model: &str, req_id: &str) -> Map<String, Value> {
    let mut content: Vec<Value> = Vec::new();
    // Provider-executed result blocks, grouped by the call they answer so
    // each one lands directly after its `server_tool_use` (the order the API
    // itself emits). Blocks whose id matches no call stay in the leftover
    // pass below rather than being dropped. A Vec of pairs (not a map):
    // first-seen order is what the leftover pass must preserve.
    let mut blocks_by_call: Vec<(String, Vec<Value>)> = Vec::new();
    for blk in &turn.server_blocks {
        let tid = blk
            .get("tool_use_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let Some(tid) = tid else { continue };
        match blocks_by_call.iter_mut().find(|(k, _)| k == tid) {
            Some(slot) => slot.1.push(blk.clone()),
            None => blocks_by_call.push((tid.to_string(), vec![blk.clone()])),
        }
    }
    for t in &turn.thinking {
        if t.block_type == ir::ThinkingBlockType::RedactedThinking {
            // Encrypted thinking must be re-emitted verbatim: the client
            // replays this content on the next turn, and a blob rendered as
            // an empty, unsigned `thinking` block is 400-bait upstream. The
            // streaming encoder has had this branch since #103; the sync path
            // was the missing mirror (AUDIT #125).
            content.push(json!({
                "type": "redacted_thinking",
                "data": t.data.as_deref().unwrap_or(""),
            }));
            continue;
        }
        let mut tb = Map::new();
        tb.insert("type".to_string(), json!("thinking"));
        tb.insert("thinking".to_string(), json!(t.text));
        // Python `if t.signature:` — an empty-string signature is omitted.
        if let Some(sig) = t.signature.as_deref().filter(|s| !s.is_empty()) {
            tb.insert("signature".to_string(), json!(sig));
        }
        content.push(Value::Object(tb));
    }
    if !turn.text.is_empty() {
        content.push(json!({"type": "text", "text": turn.text}));
    }
    // Python snapshots `_result_ids = set(_blocks_by_call)` BEFORE the loop:
    // membership is tested against the original id set while blocks are
    // popped one call at a time (a repeated call id still emits its call
    // block, just with no remaining result blocks to append).
    let result_ids: HashSet<String> = blocks_by_call.iter().map(|(k, _)| k.clone()).collect();
    for t in &turn.tool_calls {
        // A1: a provider-hosted call with NO result block to pair it with is
        // suppressed — the client would try to execute a phantom function,
        // and an unpaired server_tool_use in replayed history is rejected by
        // Anthropic. A call whose result IS present is emitted as
        // `server_tool_use` and followed by that result, which is the shape
        // the API itself produces. Keyed on the `builtin` flag, NOT the tool
        // name: a caller may legitimately define a function tool called
        // `web_search`, and a name match deleted that real call from the
        // response entirely (AUDIT #156).
        if t.builtin.is_some() {
            if !t.id.is_empty() && result_ids.contains(t.id.as_str()) {
                content.push(json!({
                    "type": t.block_type.as_str(),
                    "id": t.id,
                    "name": t.name,
                    "input": t.args,
                }));
                if let Some(pos) = blocks_by_call.iter().position(|(k, _)| k == &t.id) {
                    let (_, blocks) = blocks_by_call.remove(pos);
                    content.extend(blocks);
                }
            }
            continue;
        }
        content.push(json!({
            "type": "tool_use",
            "id": t.id,
            "name": t.name,
            "input": t.args,
        }));
    }
    // Results whose call the upstream never streamed (or that arrived after
    // the call list was built) still belong in the turn: dropping them would
    // lose the search hits the model needs to answer.
    for (_, leftover) in &blocks_by_call {
        content.extend(leftover.iter().cloned());
    }
    if content.is_empty() {
        content.push(json!({"type": "text", "text": ""}));
    }
    let u = &turn.usage;
    let mut sr = stop_reason_out(turn.stop_reason.as_str());
    // Tool-turn validity (tr::tool_call_finish_is_valid): a tool_use
    // stop_reason needs a tool block behind it, and a paired
    // `server_tool_use` IS such a block — the provider ran the tool, but the
    // turn is still a tool turn and Anthropic's upstream reports tool_use for
    // it. Counting only `tool_use` blocks downgraded a complete hosted-tool
    // turn to end_turn here, exactly as the streaming encoder did before the
    // same fix.
    let tool_blocks = content
        .iter()
        .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_use"))
        .count();
    let server_blocks = content
        .iter()
        .filter(|b| {
            matches!(
                b.get("type").and_then(|v| v.as_str()),
                Some("server_tool_use") | Some("mcp_tool_use")
            )
        })
        .count();
    if !tr::tool_call_finish_is_valid(turn.stop_reason.as_str(), tool_blocks, server_blocks) {
        sr = "end_turn";
    }
    // Usage convention re-base: the Messages API's `input_tokens` EXCLUDES
    // cache reads, but an OpenAI-shaped upstream totals the prompt INCLUDING
    // them (cached_in_prompt=True). Emitting that verbatim made a Claude Code
    // context meter count the cached tokens twice — over by exactly the
    // cached amount on every turn after the first.
    let input_excl = tr::exclusive_prompt(u.prompt_tokens, u.cached_tokens, u.cached_in_prompt);
    let mut usage = Map::new();
    usage.insert("input_tokens".to_string(), json!(input_excl));
    usage.insert("output_tokens".to_string(), json!(u.completion_tokens));
    usage.insert(
        "cache_read_input_tokens".to_string(),
        json!(u.cached_tokens),
    );
    usage.insert(
        "cache_creation_input_tokens".to_string(),
        json!(u.cache_creation_tokens),
    );
    usage.insert(
        "output_tokens_details".to_string(),
        if u.reasoning_tokens != 0 {
            json!({"thinking_tokens": u.reasoning_tokens})
        } else {
            json!({})
        },
    );
    let mut body = Map::new();
    body.insert("id".to_string(), json!(format!("msg_{req_id}")));
    body.insert("type".to_string(), json!("message"));
    body.insert("role".to_string(), json!("assistant"));
    body.insert("model".to_string(), json!(model));
    body.insert("content".to_string(), Value::Array(content));
    body.insert("stop_reason".to_string(), json!(sr));
    body.insert("stop_sequence".to_string(), json!(turn.stop_sequence));
    body.insert("usage".to_string(), Value::Object(usage));
    body
}

// ---------------------------------------------------------------------------
// AnthropicStreamEncoder
// ---------------------------------------------------------------------------

/// A provider-hosted call buffered on [`AnthropicStreamEncoder`] awaiting its
/// result block (the Python's `_server_calls` dict values).
#[derive(Debug, Clone)]
struct ServerCall {
    id: String,
    name: String,
    block_type: String,
    /// Raw argument fragments, concatenated once on emit (the same
    /// list-join shape the gateway pump uses — linear, not quadratic).
    args: Vec<String>,
}

/// The kind of an entry in the deferred-interleaved-content buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeferredKind {
    Text,
    Thinking,
    RedactedThinking,
}

impl DeferredKind {
    fn as_str(self) -> &'static str {
        match self {
            DeferredKind::Text => "text",
            DeferredKind::Thinking => "thinking",
            DeferredKind::RedactedThinking => "redacted_thinking",
        }
    }
}

/// One buffered interleaved-content record (the Python's
/// `("text"|"thinking"|"redacted_thinking", text, signature)` tuples).
#[derive(Debug, Clone)]
struct DeferredEntry {
    kind: DeferredKind,
    text: String,
    sig: Option<String>,
}

/// Port of `AnthropicStreamEncoder` — IR deltas → Anthropic SSE events
/// (docs/CORE.md §7.2 fsm_anthropic).
///
/// Streaming contract (binding): this encoder NEVER defends against an
/// illegal delta sequence — the adapters guarantee legality. `UsageFinal`
/// may repeat and may precede the last content delta: it is buffered
/// last-write-wins and emitted once from [`AnthropicStreamEncoder::final_frame`].
/// Parallel tool calls are siblings: several indices may be open at once
/// and the block-index bookkeeping routes each fragment to its own block.
#[derive(Debug)]
pub struct AnthropicStreamEncoder {
    pub model: String,
    pub req_id: String,
    block_idx: i64,
    /// "text" | "thinking" | "tool" — the currently open content block kind.
    open_block: Option<&'static str>,
    /// Map from IR tool index to Anthropic content block index, so
    /// interleaved parallel tool calls route args to the right block.
    tool_blocks: BTreeMap<i64, i64>,
    /// Insertion order of keys currently in `tool_blocks` — Python's dict
    /// iteration order for `next(iter(self._tool_blocks))` (`_open_tool`).
    tool_order: Vec<i64>,
    open_tool: Option<i64>,
    /// Tool-turn validity: tracks what this turn actually emitted, so the
    /// Finish arm can ask `tool_call_finish_is_valid` whether a `tool_use`
    /// stop_reason has anything behind it. Both counts are needed —
    /// Anthropic's own upstream reports `tool_use` for a turn made of
    /// provider-hosted calls, and `emit_server_call` is the only place those
    /// reach the client, so a flag set solely in the client-dispatched path
    /// (the old `_saw_tool_use`) downgraded a complete server-tool turn to
    /// `end_turn`.
    saw_tool_use: bool,
    saw_server_call: bool,
    /// Provider-executed calls awaiting their result block, keyed by IR
    /// index. Held rather than emitted so a call whose result never arrives
    /// is dropped (unpaired `server_tool_use` is rejected on replay) while
    /// a complete search turn is passed through with its results.
    server_calls: BTreeMap<i64, ServerCall>,
    /// Signature seen while no thinking block is open (cross-provider
    /// quirk); flushed into the next thinking block right before it closes.
    pending_sig: Option<String>,
    /// True while the OPEN thinking block has already received its
    /// signature. Anthropic signs a block at its end, so this is the block
    /// boundary the encoder can see: the adapter forwards no
    /// `content_block_stop` for thinking blocks, and without this flag a
    /// second signed block was appended to the first.
    signed_open_think: bool,
    /// Block index of the most recent thinking block, so a late pending
    /// signature stamps the RIGHT block — never a later thinking block.
    last_think_idx: Option<i64>,
    usage: Option<dl::UsageFinal>,
    stop: &'static str,
    stop_seq: Option<String>,
    /// Usage-convention state for the re-base in message_start/message_delta:
    /// True when the upstream's prompt total INCLUDES cached tokens (the
    /// OpenAI convention). None = unknown; the re-base is a no-op then,
    /// matching the gateway's wire-shape fallback.
    cached_in_prompt: Option<bool>,
    /// Text/thinking that arrived while a tool_use block was open. Anthropic
    /// content blocks are strictly sequential, so such content cannot be
    /// emitted inline — but it must not be discarded either: it is part of
    /// the answer and the client replays it on the next turn. Buffer it and
    /// emit it as its own block as soon as the tool block closes (AUDIT
    /// #156). A VecDeque (not a Vec): eviction is from the FRONT, and a
    /// Vec's `remove(0)` is O(n) (AUDIT #335).
    deferred: VecDeque<DeferredEntry>,
    /// Running total for `deferred`, tracked incrementally rather than
    /// re-summed: the cap bounds total size, and re-summing on every append
    /// made filling the buffer quadratic (AUDIT #335).
    deferred_chars: usize,
}

impl AnthropicStreamEncoder {
    pub fn new(model: impl Into<String>, req_id: impl Into<String>) -> Self {
        AnthropicStreamEncoder {
            model: model.into(),
            req_id: req_id.into(),
            block_idx: 0,
            open_block: None,
            tool_blocks: BTreeMap::new(),
            tool_order: Vec::new(),
            open_tool: None,
            saw_tool_use: false,
            saw_server_call: false,
            server_calls: BTreeMap::new(),
            pending_sig: None,
            signed_open_think: false,
            last_think_idx: None,
            usage: None,
            stop: "end_turn",
            stop_seq: None,
            cached_in_prompt: None,
            deferred: VecDeque::new(),
            deferred_chars: 0,
        }
    }

    fn evt(&self, event: &str, payload: Value) -> Vec<u8> {
        sse_frame(
            event,
            &serde_json::to_vec(&payload).unwrap_or_default(),
            None,
        )
    }

    /// Close the currently open block (the Python's no-argument
    /// `_close_block`).
    fn close_block(&mut self) -> Vec<u8> {
        let Some(kind) = self.open_block else {
            return Vec::new();
        };
        let mut idx = self.block_idx - 1;
        if kind == "tool" {
            if let Some(ot) = self.open_tool {
                idx = self
                    .tool_blocks
                    .get(&ot)
                    .copied()
                    .unwrap_or(self.block_idx - 1);
                self.tool_blocks.remove(&ot);
                self.tool_order.retain(|k| *k != ot);
                self.open_tool = None;
            }
        }
        self.open_block = None;
        let mut out = Vec::new();
        if kind == "thinking" {
            self.last_think_idx = Some(idx);
            if let Some(sig) = self.pending_sig.take().filter(|s| !s.is_empty()) {
                out.extend(self.evt(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta", "index": idx,
                        "delta": {"type": "signature_delta", "signature": sig}
                    }),
                ));
            }
            self.signed_open_think = false;
        }
        out.extend(self.evt(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": idx}),
        ));
        out
    }

    /// Close a specific tool's content block by IR index (parallel-safe) —
    /// the Python's `_close_block(tool_index=...)`.
    fn close_tool_block(&mut self, tool_index: i64) -> Vec<u8> {
        let Some(idx) = self.tool_blocks.remove(&tool_index) else {
            return Vec::new();
        };
        self.tool_order.retain(|k| *k != tool_index);
        if self.open_tool == Some(tool_index) {
            // A sibling may still be open. Keep the shared state in tool
            // mode so text/thinking defers until the LAST tool closes
            // (AUDIT #589). The remaining index identifies the tool whose
            // block the no-argument close must close next (Python dict
            // insertion order: `next(iter(self._tool_blocks), None)`).
            self.open_block = if self.tool_blocks.is_empty() {
                None
            } else {
                Some("tool")
            };
            self.open_tool = self.tool_order.iter().copied().next();
        }
        self.evt(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": idx}),
        )
    }

    /// Emit buffered interleaved text/thinking as their own blocks.
    ///
    /// Only safe to call when no tool block is open: the buffer exists
    /// precisely because a tool block was in the way. Runs of the same kind
    /// coalesce into one block, so text-then-thinking yields two blocks and
    /// thinking-then-text yields two, matching how the real API interleaves
    /// content around a tool call.
    ///
    /// A thinking run additionally ends at each signature: the signature is
    /// the block's closing marker (Anthropic signs at block end), so two
    /// signed blocks buffered behind one tool call must come out as two
    /// blocks, each with its own signature — not one block whose first
    /// signature was overwritten by the second.
    fn flush_deferred(&mut self) -> Vec<u8> {
        if self.deferred.is_empty() {
            return Vec::new();
        }
        let entries: Vec<DeferredEntry> = self.deferred.drain(..).collect();
        let mut out = Vec::new();
        for e in entries {
            if e.kind == DeferredKind::RedactedThinking {
                // Self-contained: start + data + stop. Never left open, and
                // never coalesced with a neighbour — it defers only to keep
                // its arrival order behind the tool group that blocked it.
                out.extend(self.close_block());
                out.extend(self.evt(
                    "content_block_start",
                    json!({
                        "type": "content_block_start", "index": self.block_idx,
                        "content_block": {"type": "redacted_thinking", "data": e.text}
                    }),
                ));
                out.extend(self.evt(
                    "content_block_stop",
                    json!({"type": "content_block_stop", "index": self.block_idx}),
                ));
                self.block_idx += 1;
                continue;
            }
            let kind = e.kind.as_str();
            let opens_new = self.open_block != Some(kind)
                || (e.kind == DeferredKind::Thinking && self.signed_open_think);
            if opens_new {
                out.extend(self.close_block());
                let content_block = if e.kind == DeferredKind::Thinking {
                    json!({"type": "thinking", "thinking": ""})
                } else {
                    json!({"type": "text", "text": ""})
                };
                out.extend(self.evt(
                    "content_block_start",
                    json!({
                        "type": "content_block_start", "index": self.block_idx,
                        "content_block": content_block
                    }),
                ));
                self.open_block = Some(kind);
                self.signed_open_think = false;
                self.block_idx += 1;
            }
            if e.kind == DeferredKind::Thinking {
                out.extend(self.evt(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta", "index": self.block_idx - 1,
                        "delta": {"type": "thinking_delta", "thinking": e.text}
                    }),
                ));
                if let Some(sig) = e.sig.filter(|s| !s.is_empty()) {
                    self.pending_sig = Some(sig);
                    self.signed_open_think = true;
                }
            } else {
                out.extend(self.evt(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta", "index": self.block_idx - 1,
                        "delta": {"type": "text_delta", "text": e.text}
                    }),
                ));
            }
        }
        self.deferred_chars = 0;
        out
    }

    /// Pop the buffered provider call that `block` answers, if any.
    ///
    /// Matching is by `tool_use_id` first (authoritative), falling back to
    /// the single remaining buffered call when the result names an id the
    /// adapter never saw — an upstream that omitted the call's id still gets
    /// its result emitted rather than dropped.
    fn take_server_call(&mut self, block: &Map<String, Value>) -> Option<ServerCall> {
        let tid = block
            .get("tool_use_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        if let Some(tid) = tid {
            if let Some(k) = self
                .server_calls
                .iter()
                .find(|(_, c)| c.id == tid)
                .map(|(k, _)| *k)
            {
                return self.server_calls.remove(&k);
            }
        }
        // No buffered call matched. Fall back to the single remaining call
        // when EITHER the result names no id OR it names one the adapter
        // never saw: an upstream that rewrites/drops the id still needs its
        // call emitted, or the result ships UNPAIRED — the exact shape the
        // buffering exists to prevent, and one Anthropic rejects on replay.
        // (The previous form guarded only on `not tid`, so an id mismatch
        // emitted the result while silently dropping its call at
        // final_frame.) With several calls buffered there is no safe guess,
        // so the id MUST match.
        if self.server_calls.len() == 1 {
            return self.server_calls.pop_first().map(|(_, v)| v);
        }
        None
    }

    /// Buffer interleaved content, evicting the oldest past the cap.
    ///
    /// See [`MAX_DEFERRED_CHARS`]. Evicts from the front so the newest
    /// content survives, and trims the boundary entry from its head rather
    /// than dropping it whole — so the buffer always ends up within the cap,
    /// even when a single delta is itself larger than the cap.
    fn defer(&mut self, kind: DeferredKind, text: String, sig: Option<String>) {
        if text.is_empty() && sig.as_deref().unwrap_or("").is_empty() {
            return;
        }
        let text_len = text.chars().count();
        let sig_len = sig.as_ref().map_or(0, |s| s.chars().count());
        self.deferred.push_back(DeferredEntry { kind, text, sig });
        // Charge the signature too: it is carried in memory like the text and
        // an unbounded run of signature-only entries would otherwise bypass
        // the cap entirely (the AUDIT #219 growth class). Counted in chars
        // like Python's `len()`.
        let mut total = self.deferred_chars + text_len + sig_len;
        while total > MAX_DEFERRED_CHARS && !self.deferred.is_empty() {
            let Some(popped) = self.deferred.pop_front() else {
                break;
            };
            let popped_sig_len = popped.sig.as_ref().map_or(0, |s| s.chars().count());
            total -= popped.text.chars().count() + popped_sig_len;
            if total < MAX_DEFERRED_CHARS {
                // This pop overshot the cap: put back the entry's TAIL (the
                // newest part of it) so the buffer lands within the cap
                // instead of losing content it had room for. The signature is
                // opaque and cannot be trimmed; keep it only if it fits whole.
                let mut room = MAX_DEFERRED_CHARS - total;
                let mut keep_sig = popped.sig;
                if let Some(s) = &keep_sig {
                    let slen = s.chars().count();
                    if slen > room {
                        keep_sig = None;
                    } else {
                        room -= slen;
                    }
                }
                let tail = if room > 0 && !popped.text.is_empty() {
                    tail_chars(&popped.text, room)
                } else {
                    String::new()
                };
                let kept_sig_len = keep_sig.as_ref().map_or(0, |s| s.chars().count());
                if !tail.is_empty() || keep_sig.is_some() {
                    total += tail.chars().count() + kept_sig_len;
                    self.deferred.push_front(DeferredEntry {
                        kind: popped.kind,
                        text: tail,
                        sig: keep_sig,
                    });
                }
                break;
            }
        }
        self.deferred_chars = total;
    }

    /// Flush buffered interleaved content AND close the block it opened.
    ///
    /// `flush_deferred` deliberately leaves its last block open (a later
    /// text/thinking delta continues in it, and `final_frame` stops it). A
    /// caller about to emit a WHOLE block of its own must not inherit that
    /// state: the block would never be stopped, and the new block's start
    /// would reuse the open block's index — one index with two stops and one
    /// with none (AUDIT #178).
    fn drain_deferred(&mut self) -> Vec<u8> {
        if self.deferred.is_empty() {
            return Vec::new();
        }
        let mut out = self.flush_deferred();
        out.extend(self.close_block());
        out
    }

    /// Emit a buffered provider call as a complete content block.
    ///
    /// Delivered whole (the adapter buffers its args), so it opens, carries
    /// its input, and closes in one frame. Emitted as `server_tool_use` (or
    /// the original `mcp_tool_use` spelling) rather than `tool_use`: the
    /// client must not try to execute it, and the API requires the result
    /// that follows to be paired with the same type.
    fn emit_server_call(&mut self, call: ServerCall) -> Vec<u8> {
        let mut out = Vec::new();
        if self.open_block.is_some() {
            out.extend(self.close_block());
        }
        // Deferred content drains BEFORE the call's own block opens: draining
        // opens a text/thinking block and bumps `block_idx`, so leaving it
        // open made the start/stop below reuse that block's index and left
        // it unstopped (AUDIT #178).
        out.extend(self.drain_deferred());
        let raw = call.args.concat();
        // This call reached the client, so the turn is a tool turn even if no
        // client-dispatched tool_use ever opened: the Finish arm keys off this.
        self.saw_server_call = true;
        out.extend(self.evt(
            "content_block_start",
            json!({
                "type": "content_block_start", "index": self.block_idx,
                "content_block": {
                    "type": call.block_type, "id": call.id,
                    "name": call.name, "input": {}
                }
            }),
        ));
        if !raw.is_empty() {
            out.extend(self.evt(
                "content_block_delta",
                json!({
                    "type": "content_block_delta", "index": self.block_idx,
                    "delta": {"type": "input_json_delta", "partial_json": raw}
                }),
            ));
        }
        out.extend(self.evt(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": self.block_idx}),
        ));
        self.block_idx += 1;
        out
    }

    /// Emit a pending signature as a late delta against the last thinking
    /// block. Fires when a NEW thinking block opens while one is pending (the
    /// signature belongs to the earlier block) and at final_frame (otherwise
    /// it would be dropped). A late delta on a stopped block is tolerated by
    /// the Anthropic SDK and Claude Code — deltas dispatch by index — and
    /// beats dropping the signature, which hard-400s the next turn's
    /// thinking replay.
    fn flush_pending_sig(&mut self) -> Vec<u8> {
        if self.pending_sig.as_deref().is_none_or(str::is_empty) || self.last_think_idx.is_none() {
            return Vec::new();
        }
        let sig = self.pending_sig.take().expect("checked above");
        let idx = self.last_think_idx.expect("checked above");
        self.evt(
            "content_block_delta",
            json!({
                "type": "content_block_delta", "index": idx,
                "delta": {"type": "signature_delta", "signature": sig}
            }),
        )
    }

    /// Port of `feed` — one IR delta in, the SSE frames it produced (None
    /// when the delta emitted nothing).
    pub fn feed(&mut self, d: &dl::IRStreamDelta) -> Option<Vec<u8>> {
        match d {
            dl::IRStreamDelta::StreamStart(s) => {
                // Prompt/cache usage when the provider reports it up front
                // (Anthropic does). Claude Code reads this frame to size the
                // context window and decide when to auto-compact, so
                // emitting zeros left its meter pinned at 0% for the entire
                // session (AUDIT #156). Providers that report usage only at
                // the end leave these zero and the trailing message_delta
                // carries the totals.
                // Usage convention re-base (see the sync twin): the Messages
                // API's input_tokens EXCLUDES cache reads; an OpenAI-shaped
                // upstream's INCLUDES them. StreamStart carries no
                // convention flag (the Anthropic upstream is the only one
                // that reports here), so a known cached_in_prompt=True
                // re-bases; otherwise verbatim.
                let prompt0 = tr::exclusive_prompt(s.prompt, s.cached, self.cached_in_prompt);
                Some(self.evt(
                    "message_start",
                    json!({
                        "type": "message_start",
                        "message": {
                            "id": format!("msg_{}", self.req_id),
                            "type": "message",
                            "role": "assistant",
                            "model": self.model.clone(),
                            "content": [],
                            "stop_reason": null,
                            "stop_sequence": null,
                            "usage": {
                                "input_tokens": prompt0,
                                "output_tokens": 0,
                                "cache_read_input_tokens": s.cached,
                                "cache_creation_input_tokens": s.cache_creation
                            }
                        }
                    }),
                ))
            }
            dl::IRStreamDelta::TextDelta(t) => {
                // A text delta can never be emitted while a tool_use block is
                // open: Anthropic content blocks are strictly sequential, and
                // closing the tool block would lose its index mapping so a
                // later ToolCallArgsDelta would land on the text block
                // (Claude Code rejects "Content block is not a input_json
                // block"). Defer it instead of dropping it — the text is part
                // of the answer and the client replays it on the next turn,
                // so discarding it made the model's own prose invisible to
                // both the user and itself (AUDIT #156).
                if self.open_block == Some("tool") {
                    self.defer(DeferredKind::Text, t.text.clone(), None);
                    return None;
                }
                let mut out = Vec::new();
                if self.open_block != Some("text") {
                    out.extend(self.close_block());
                    out.extend(self.evt(
                        "content_block_start",
                        json!({
                            "type": "content_block_start", "index": self.block_idx,
                            "content_block": {"type": "text", "text": ""}
                        }),
                    ));
                    self.open_block = Some("text");
                    self.block_idx += 1;
                }
                out.extend(self.evt(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta", "index": self.block_idx - 1,
                        "delta": {"type": "text_delta", "text": t.text}
                    }),
                ));
                Some(out)
            }
            dl::IRStreamDelta::ThinkingDelta(t) => {
                if t.block_type.as_deref() == Some("redacted_thinking") {
                    // Anthropic redacted thinking: emit the opaque block
                    // verbatim so the client can replay it on the next turn.
                    // The blob must not be merged into a thinking/text block
                    // (AUDIT #103).
                    if self.open_block == Some("tool") {
                        // Behind an open tool group the redacted block defers
                        // like interleaved text: emitting it in place would
                        // close the tool's block mid-arguments, and its later
                        // fragments would land on no block at all. The flush
                        // emits it as its own self-contained block once the
                        // group closes.
                        self.defer(
                            DeferredKind::RedactedThinking,
                            t.data.clone().unwrap_or_default(),
                            None,
                        );
                        return None;
                    }
                    let mut out = Vec::new();
                    if self.open_block.is_some() {
                        out.extend(self.close_block());
                    }
                    let data = t.data.clone().unwrap_or_default();
                    out.extend(self.evt(
                        "content_block_start",
                        json!({
                            "type": "content_block_start", "index": self.block_idx,
                            "content_block": {"type": "redacted_thinking", "data": data}
                        }),
                    ));
                    self.block_idx += 1;
                    out.extend(self.evt(
                        "content_block_stop",
                        json!({"type": "content_block_stop", "index": self.block_idx - 1}),
                    ));
                    return Some(out);
                }
                if t.text.is_empty() && t.signature.as_deref().unwrap_or("").is_empty() {
                    // Empty thinking delta with no signature: do not open a
                    // thinking block (and emit an empty thinking_delta) for
                    // it; the Chat and Responses encoders already drop it.
                    return None;
                }
                // Anything else arriving behind an open tool block — thinking
                // text, or a signature on its own — belongs to the buffered
                // thinking run, not to a block the client has not seen open:
                // defer it with the run so the flush ends the run there,
                // exactly as the live path ends a signed block on the wire (a
                // signature-only delta never lands in `pending_sig` from
                // behind a tool group).
                if self.open_block == Some("tool") {
                    self.defer(DeferredKind::Thinking, t.text.clone(), t.signature.clone());
                    return None;
                }
                if t.text.is_empty() && t.signature.as_deref().is_some_and(|s| !s.is_empty()) {
                    let sig = t.signature.clone().expect("checked above");
                    if self.open_block == Some("thinking") {
                        let frame = self.evt(
                            "content_block_delta",
                            json!({
                                "type": "content_block_delta", "index": self.block_idx - 1,
                                "delta": {"type": "signature_delta", "signature": sig}
                            }),
                        );
                        // Anthropic sends `signature_delta` at a block's END,
                        // so the signature closes this thinking block: any
                        // further thinking text belongs to a NEW block.
                        // Recording it here is what the text arm below keys
                        // on — without it, two consecutive signed blocks
                        // fused into one and the second signature was
                        // stamped over text the first one signed, which
                        // Anthropic rejects on replay. `last_think_idx` is
                        // set for the same reason it is set in `close_block`:
                        // a later orphan signature must target this block.
                        self.signed_open_think = true;
                        self.last_think_idx = Some(self.block_idx - 1);
                        // The signature has now been emitted for this block:
                        // drop any one buffered by the text+signature shape,
                        // or the close would emit it a second time.
                        self.pending_sig = None;
                        return Some(frame);
                    }
                    // No thinking block open: buffer instead of stamping a
                    // signature onto a nonexistent (or wrong-type) block.
                    self.pending_sig = Some(sig);
                    return None;
                }
                let mut out = Vec::new();
                if self.open_block == Some("thinking") && self.signed_open_think {
                    // The open block already carries its signature (see
                    // above), so this text is a new block's. Close the signed
                    // one first — the same thing a `content_block_stop` would
                    // do, which the adapter deliberately does not forward
                    // for thinking blocks.
                    out.extend(self.close_block());
                }
                if self.open_block != Some("thinking") {
                    out.extend(self.close_block());
                    // A signature pending from a PREVIOUS thinking block
                    // belongs to that block, not this new one.
                    out.extend(self.flush_pending_sig());
                    out.extend(self.evt(
                        "content_block_start",
                        json!({
                            "type": "content_block_start", "index": self.block_idx,
                            "content_block": {"type": "thinking", "thinking": ""}
                        }),
                    ));
                    self.open_block = Some("thinking");
                    self.signed_open_think = false;
                    self.block_idx += 1;
                }
                out.extend(self.evt(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta", "index": self.block_idx - 1,
                        "delta": {"type": "thinking_delta", "thinking": t.text}
                    }),
                ));
                // Preserve signature if both text and signature arrived
                // together. A delta carrying both opens AND signs its block,
                // so the next thinking text starts a new one (OpenRouter's
                // per-part shape).
                // Python `if d.signature:` — truthiness, so `""` does not sign.
                if let Some(sig) = t.signature.as_deref().filter(|s| !s.is_empty()) {
                    self.pending_sig = Some(sig.to_string());
                    self.signed_open_think = true;
                }
                Some(out)
            }
            dl::IRStreamDelta::ToolCallOpen(t) => {
                // A provider-hosted call (web_search, tool_search, an MCP
                // tool) is BUFFERED, not suppressed: it is emitted only if
                // its result block arrives, because the API pairs them and
                // an unpaired `server_tool_use` in replayed history is
                // rejected. A stream that never delivers the result leaves
                // the buffer to be discarded at final_frame, which preserves
                // the old A1 behaviour for the half-trace case (AUDIT #156)
                // while no longer throwing away a complete search turn
                // (AUDIT #158).
                if t.builtin.is_some() {
                    self.server_calls.insert(
                        t.index,
                        ServerCall {
                            // `id` must be a string (the IR type already
                            // coerces; the Python did `str(d.id)` here for
                            // the non-str shape).
                            id: t.id.clone(),
                            name: t.name.clone(),
                            // `d.block_type or "server_tool_use"` — the IR
                            // enum is never falsy, so this is its spelling.
                            block_type: t.block_type.as_str().to_string(),
                            args: Vec::new(),
                        },
                    );
                    return None;
                }
                let mut out = Vec::new();
                // Only close the open block if it's text/thinking — parallel
                // tool calls are siblings, not sequential.
                if self.open_block.is_some() && self.open_block != Some("tool") {
                    out.extend(self.close_block());
                }
                // A repeat Open on an index that is STILL open supersedes it,
                // and the mapping below is about to be overwritten — so the
                // old `content_block_stop` could never be emitted, leaving a
                // `tool_use` block open for the rest of the message. The
                // adapters dispose of this case the same way upstream; close
                // the superseded block here first (round 176 fixed the
                // adapter half; this is the encoder half).
                out.extend(self.close_tool_block(t.index));
                // `id` must be a string (Claude Code rejects "string id"
                // style errors when a provider hands back an integer tool
                // id) — the IR type already guarantees it.
                out.extend(self.evt(
                    "content_block_start",
                    json!({
                        "type": "content_block_start", "index": self.block_idx,
                        "content_block": {
                            "type": "tool_use", "id": t.id, "name": t.name, "input": {}
                        }
                    }),
                ));
                self.saw_tool_use = true;
                self.tool_blocks.insert(t.index, self.block_idx);
                self.tool_order.retain(|k| *k != t.index);
                self.tool_order.push(t.index);
                self.open_tool = Some(t.index);
                self.open_block = Some("tool");
                self.block_idx += 1;
                Some(out)
            }
            dl::IRStreamDelta::ToolCallArgsDelta(t) => {
                if let Some(pending) = self.server_calls.get_mut(&t.index) {
                    pending.args.push(t.args_fragment.clone());
                    return None;
                }
                let Some(idx) = self.tool_blocks.get(&t.index).copied() else {
                    // No open tool_use block for this index. The IR contract
                    // guarantees ToolCallOpen precedes its ArgsDelta, so this
                    // only fires on a malformed stream. NEVER stamp
                    // input_json_delta onto a text/thinking block (Claude
                    // Code rejects that), so drop the fragment rather than
                    // corrupt the stream.
                    return None;
                };
                Some(self.evt(
                    "content_block_delta",
                    json!({
                        "type": "content_block_delta", "index": idx,
                        "delta": {"type": "input_json_delta", "partial_json": t.args_fragment}
                    }),
                ))
            }
            dl::IRStreamDelta::ToolCallClose(t) => {
                if self.server_calls.contains_key(&t.index) {
                    // Keep the buffered call: its result decides whether it
                    // is emitted at all.
                    return None;
                }
                let mut out = self.close_tool_block(t.index);
                // Interleaved text/thinking buffered while this tool was open
                // can now be emitted — but only once NO tool block is open, so
                // parallel siblings keep their consecutive indices and a
                // text block cannot land in the middle of the tool group
                // (AUDIT #156).
                //
                // The test is `tool_blocks` (the set of OPEN tool blocks),
                // not `open_block != "tool"`. `open_block` names only the
                // most RECENTLY opened block, so it reads None the moment
                // this close clears it — while a parallel sibling is still
                // registered in `tool_blocks`. The old guard therefore let
                // the buffer drain in the middle of the tool group, opening
                // a text block that a sibling tool block then had to wrap
                // (malformed: Anthropic content blocks are strictly
                // sequential). Mirrors the Responses encoder's
                // `if not self._tools` guard (AUDIT #367).
                if self.tool_blocks.is_empty() && !self.deferred.is_empty() {
                    out.extend(self.flush_deferred());
                }
                Some(out)
            }
            dl::IRStreamDelta::ServerToolResultDelta(t) => {
                // A provider-executed tool's result. Flush its buffered call
                // first so the pair is emitted in the order the API itself
                // produces, then the result as its own block. Both are
                // delivered whole, so each opens and closes in one frame —
                // but any text/thinking block must close first, and buffered
                // interleaved content must drain, because content blocks are
                // strictly sequential.
                let mut out = Vec::new();
                let taken = self.take_server_call(&t.block);
                let call_id = taken.as_ref().map(|c| c.id.clone());
                if let Some(call) = taken {
                    out.extend(self.emit_server_call(call));
                }
                if self.open_block.is_some() {
                    out.extend(self.close_block());
                }
                // Same hazard as `emit_server_call` (AUDIT #178): flushing
                // leaves the text/thinking block it opened still open, so the
                // result block below would reuse its index and leave it
                // unstopped.
                out.extend(self.drain_deferred());
                if let Some(call_id) = call_id {
                    // The single-call fallback above exists so a result naming
                    // an id the adapter never saw is still emitted *with* its
                    // call, rather than alone and unpaired. Shipping the two
                    // with DIFFERENT ids defeated that: the pair was
                    // internally inconsistent — the call's id on one block,
                    // the unrecognized id on its result — which is the
                    // unpaired-on-replay shape the buffering exists to
                    // prevent. Rewrite the result's id to the call it is
                    // actually paired with (AUDIT #479).
                    let mut block = t.block.clone();
                    if block.get("tool_use_id") != Some(&Value::String(call_id.clone())) {
                        block.insert("tool_use_id".to_string(), Value::String(call_id));
                    }
                    out.extend(self.evt(
                        "content_block_start",
                        json!({
                            "type": "content_block_start", "index": self.block_idx,
                            "content_block": block
                        }),
                    ));
                    out.extend(self.evt(
                        "content_block_stop",
                        json!({"type": "content_block_stop", "index": self.block_idx}),
                    ));
                    self.block_idx += 1;
                } else {
                    // No buffered call to pair this result with — either none
                    // was opened, or several are pending and the result's id
                    // names none of them (ambiguous). Emitting the result
                    // alone ships an UNPAIRED `*_tool_result` block, which is
                    // the exact shape the buffering exists to prevent and
                    // which Anthropic rejects when the client replays it on
                    // the next turn. Drop the RESULT BLOCK only; the
                    // block-sequencing bookkeeping above still ran, because
                    // the open text/thinking block must be closed and any
                    // deferred interleaved content drained exactly as it
                    // would be for a paired result (AUDIT #178) — the stream
                    // must stay well-formed even when a block is dropped.
                }
                Some(out)
            }
            dl::IRStreamDelta::UsageFinal(u) => {
                // Last-write-wins: the contract allows UsageFinal to repeat
                // and to precede the last content delta; the terminal frame
                // emits it once.
                self.usage = Some(u.clone());
                // Remember the convention so a LATER StreamStart on this same
                // encoder (a resumed/replayed attempt re-emits one) re-bases
                // too.
                if u.cached_in_prompt.is_some() {
                    self.cached_in_prompt = u.cached_in_prompt;
                }
                None
            }
            dl::IRStreamDelta::Finish(f) => {
                let sr_str = f.stop_reason_or_default().as_str();
                self.stop = stop_reason_out(sr_str);
                self.stop_seq = f.stop_sequence.clone();
                // Tool-turn validity (tr::tool_call_finish_is_valid): a
                // tool_use stop_reason is legal only when a tool block
                // actually reached the client. Both counts matter — a turn
                // made entirely of provider-hosted calls emits
                // `server_tool_use` blocks and the upstream reports tool_use
                // for it, so keying only on the client-dispatched flag
                // downgraded a complete search turn to end_turn and made
                // Claude Code treat a live tool turn as done.
                if !tr::tool_call_finish_is_valid(
                    sr_str,
                    self.saw_tool_use as usize,
                    self.saw_server_call as usize,
                ) {
                    self.stop = "end_turn";
                    // The matched sequence is only meaningful alongside
                    // stop_reason "stop_sequence"; leaving it set on a
                    // downgraded turn makes a client that branches on
                    // stop_sequence != null see a spurious match (AUDIT #156).
                    self.stop_seq = None;
                }
                None
            }
            dl::IRStreamDelta::StreamEnd => None, // caller emits message_delta (final_frame) then message_stop
            dl::IRStreamDelta::StreamError(e) => {
                // Close whatever is open BEFORE the error frame. A stream
                // that dies mid-text or mid-tool-args would otherwise leave a
                // content_block_start with no matching stop, so a client
                // that accumulates the SSE sees a tool_use block whose
                // `input` never finished parsing — the tool renders with
                // empty arguments (AUDIT #156). StreamError may terminate at
                // any point, so this is the last chance to make the emitted
                // stream well-formed.
                let mut out = self.close_block();
                let idxs: Vec<i64> = self.tool_blocks.keys().copied().collect();
                for idx in idxs {
                    out.extend(self.close_tool_block(idx));
                }
                // The error frame is TERMINAL: nothing content-bearing may
                // follow it. The caller still calls final_frame() on this path
                // to end the stream well-formed (message_delta +
                // message_stop), and that flush emitted the buffered
                // interleaved text/thinking as FRESH content blocks *after*
                // the error — the client saw blocks 1..n, then
                // `event: error`, then more blocks and their stops. Drop the
                // buffer (and any unflushed thinking signature, which would
                // ride the same late flush) — round 182.
                self.deferred.clear();
                self.deferred_chars = 0;
                self.pending_sig = None;
                out.extend(self.evt(
                    "error",
                    json!({
                        "type": "error",
                        "error": {"type": stream_error_type(e), "message": e.message}
                    }),
                ));
                Some(out)
            }
            // The Python's dispatch chain has no arm for LogprobsDelta on
            // this surface; it falls through to `return None`.
            dl::IRStreamDelta::LogprobsDelta(_) => None,
        }
    }

    /// Stable one-line state summary (see `wiwi_streaming::explain_encoder`).
    pub fn explain(&self) -> String {
        let tools: Vec<i64> = self.tool_blocks.keys().copied().collect();
        explain_encoder(
            self.open_block,
            &tools,
            self.deferred.len(),
            self.deferred_chars,
            self.tool_blocks.len(),
            self.usage.is_some(),
        )
    }

    /// Port of `final_frame` — the terminal `message_delta` (plus every
    /// structural close the last delta left pending). The caller emits
    /// `message_stop` after it.
    pub fn final_frame(&mut self) -> Vec<u8> {
        // A legal stream always closes the currently open content block
        // before the terminating message_delta, even when the last delta
        // left one open.
        let mut out = self.close_block();
        // Parallel tool calls are siblings: an adapter may end the message
        // with several tool_use blocks still open (the Anthropic upstream
        // omits their content_block_stop). close_block() only closes the
        // *current* one, so every remaining registered index needs its own
        // stop or the client is left with a tool_use block that never
        // finishes (AUDIT #111).
        let idxs: Vec<i64> = self.tool_blocks.keys().copied().collect();
        for idx in idxs {
            out.extend(self.close_tool_block(idx));
        }
        // Content buffered while a tool block was open is emitted as its own
        // block so it lands inside the message rather than being lost (AUDIT
        // #156) — but ONLY after the whole tool group above has closed. The
        // flush used to run first, on the reasoning that flush_deferred
        // closes whatever it needs; that is exactly what breaks, because a
        // text block opened before the remaining tools closed and one of
        // them then wrapped it. Order matters: tool group closed, then the
        // deferred content.
        out.extend(self.flush_deferred());
        out.extend(self.close_block());
        // A signature still pending here has no later thinking block to ride
        // on: flush it as a late delta against the last thinking block rather
        // than dropping it (a dropped signature hard-400s the next turn's
        // replay).
        out.extend(self.flush_pending_sig());
        let u = self.usage.clone().unwrap_or_default();
        // Usage convention re-base (see the sync twin): Messages
        // input_tokens EXCLUDES cache reads; an OpenAI-shaped upstream's
        // INCLUDES them.
        let input_excl = tr::exclusive_prompt(u.prompt, u.cached, u.cached_in_prompt);
        out.extend(self.evt(
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": self.stop, "stop_sequence": self.stop_seq},
                "usage": {
                    "output_tokens": u.output,
                    "input_tokens": input_excl,
                    "cache_read_input_tokens": u.cached,
                    "cache_creation_input_tokens": u.cache_creation,
                    // The sync twin emits this and the streaming path did
                    // not, so a client metering thinking tokens read zero on
                    // streamed turns and the real count on non-streamed ones
                    // for the same request (AUDIT #398). Same
                    // `if u.reasoning else {}` shape as `encode_response`: a
                    // zero must not become a phantom `thinking_tokens: 0`.
                    "output_tokens_details": if u.reasoning != 0 {
                        json!({"thinking_tokens": u.reasoning})
                    } else {
                        json!({})
                    }
                }
            }),
        ));
        out
    }
}

// ---------------------------------------------------------------------------
// error rendering
// ---------------------------------------------------------------------------

/// Port of `_stream_error_type` — Anthropic error type for a mid-stream
/// failure.
///
/// Claude Code's retry/backoff branch keys on this. Reporting every
/// mid-stream failure as `api_error` presented an overloaded or rate-limited
/// upstream as an opaque error the client would not back off from, even
/// though the IR carried the real classification in
/// `StreamError.kind`/`etype` (AUDIT #156).
///
/// The classification itself lives in one place for every dialect
/// (`dl::stream_error_type`); only the spelling differs here, because
/// Anthropic names a timeout `timeout_error` where wiwi's own vocabulary
/// calls it `timeout` (AUDIT #478).
pub fn stream_error_type(d: &dl::StreamError) -> String {
    let etype = dl::stream_error_type(d);
    if let Some(mapped) = anthropic_error_type(&etype) {
        return mapped.to_string();
    }
    // Unknown vendor etype: with an observed status, render it exactly as the
    // sync error_body does (status vocabulary); without one, preserve the
    // vendor's own type rather than flattening it to api_error.
    if let Some(status) = d.status {
        return anthropic_type_by_status(status).to_string();
    }
    etype
}

/// wiwi's / Anthropic's vocabulary -> Anthropic's canonical spelling. Shared
/// by `error_body` and `stream_error_type` so the two surfaces cannot
/// disagree about the same failure.
fn anthropic_error_type(etype: &str) -> Option<&'static str> {
    Some(match etype {
        "authentication_error" => "authentication_error",
        "permission_error" => "permission_error",
        "rate_limit_error" => "rate_limit_error",
        "invalid_request_error" => "invalid_request_error",
        "not_found_error" => "not_found_error",
        "api_error" => "api_error",
        "service_unavailable" => "overloaded_error",
        "overloaded_error" => "overloaded_error",
        // Anthropic's own vocabulary, all of which Claude Code switches on.
        "billing_error" => "billing_error",
        "invalid_tool_use" => "invalid_tool_use",
        "request_too_large" => "request_too_large",
        "timeout_error" => "timeout_error",
        "api_connection_error" => "api_error",
        // wiwi's own vocabulary spells a timeout `timeout`
        // (`providers/base.py` returns `WiwiError(504, "timeout", …)`);
        // Anthropic spells the same failure `timeout_error`.
        "timeout" => "timeout_error",
        "budget_exceeded" => "permission_error",
        "context_window_exceeded" => "invalid_request_error",
        "content_policy_violation" => "invalid_request_error",
        _ => return None,
    })
}

/// Port of `_ANTHROPIC_TYPE_BY_STATUS` — fallback when the etype is one the
/// [`error_body`] table has never seen. Anthropic's own vocabulary is
/// recoverable from the status alone, which is what lets a vendor type wiwi
/// has not enumerated still render as something the client can act on. 529 is
/// Anthropic's overload signal and must NOT collapse into api_error: Claude
/// Code branches on it to back off (AUDIT #476).
fn anthropic_type_by_status(status: i64) -> &'static str {
    match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        // A timeout with no etype of its own — or one this table has never
        // seen — must still reach Claude Code as `timeout_error`. The status
        // is the only signal left, and `api_error` is not a failure the
        // client retries any differently from a broken deployment. The
        // streaming twin already reads 504 as a timeout
        // (`dl::stream_error_type`); this arm must agree (AUDIT #484).
        504 => "timeout_error",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

/// Port of `error_body` — an Anthropic-shaped error body.
///
/// `status` used to be accepted and never read, so the whole rendering
/// decision hung off a static `etype` table. That is what made an upstream
/// 529 unreportable: even once the classifier stopped collapsing it, the
/// encoder had no way to reach `overloaded_error` for an `etype` it did not
/// already know (AUDIT #476).
///
/// Precedence is deliberate: an etype the table recognises WINS over the
/// status, because the table carries wiwi's own vocabulary (`timeout`,
/// `budget_exceeded`, `context_window_exceeded`, …) which has no
/// one-status-one-answer mapping — a `budget_exceeded` arrives as a 402 and
/// must stay `permission_error`. The status arm is the fallback for
/// everything else, so a vendor type we have never seen still renders as the
/// most specific thing the status can tell us rather than a flat `api_error`.
///
/// This mirrors [`stream_error_type`], which classified the same failures
/// correctly on the streaming path — the two surfaces must not disagree
/// about what went wrong.
pub fn error_body(status: i64, etype: &str, message: &str, request_id: &str) -> Map<String, Value> {
    let mapped: &str =
        anthropic_error_type(etype).unwrap_or_else(|| anthropic_type_by_status(status));
    let mut err = Map::new();
    err.insert("type".to_string(), json!(mapped));
    err.insert("message".to_string(), json!(message));
    let mut body = Map::new();
    body.insert("type".to_string(), json!("error"));
    body.insert("error".to_string(), Value::Object(err));
    // The real API always echoes the request id in an error body, and Claude
    // Code surfaces it in bug reports; without it a user-reported failure
    // could not be tied to a wiwi request-log row (AUDIT #156).
    if !request_id.is_empty() {
        body.insert("request_id".to_string(), json!(request_id));
    }
    body
}

// ---------------------------------------------------------------------------
// tests — ports of the Python contracts (tests/test_codecs.py,
// test_fix_round24/111/127/156/158/176/200/213.py, test_audit_fixes.py)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiwi_streaming::deltas as dl;

    // -- helpers -------------------------------------------------------------

    fn map(v: Value) -> Map<String, Value> {
        serde_json::from_value(v).unwrap()
    }

    /// Decode a json! body into a Map and run decode_request.
    fn decode(v: Value) -> Result<ir::Request, DialectError> {
        decode_request(&map(v))
    }

    // -- tracing capture (round 238 / AUDIT #807) --------------------------

    use crate::test_capture::capture_events;

    #[test]
    fn anthropic_prologue_drops_are_logged() {
        // The prologue's Python events: a non-text system block, a non-dict
        // system block, a non-dict message entry, and the empty non-assistant
        // turn drop (round 238; sequence verified against
        // wiwi/wire/anthropic_messages.py).
        let (events, req) = capture_events(|| {
            decode(json!({
                "model": "m",
                "system": [{"type": "future_block"}, 7],
                "messages": ["junk", {"role": "user", "content": []}],
            }))
            .expect("well-formed body")
        });
        assert!(req.messages.is_empty(), "{:?}", req.messages);
        let names: Vec<&str> = events.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "anthropic_unsupported_system_block",
                "anthropic_unsupported_system_block",
                "anthropic_malformed_message_skipped",
                "anthropic_empty_message_dropped",
            ],
            "got: {events:?}"
        );
        assert!(events[0]
            .field("block_type")
            .is_some_and(|v| v.contains("future_block")));
        assert!(events[1]
            .field("block_type")
            .is_some_and(|v| v.contains("None")));
        assert!(events[3].field("role").is_some_and(|v| v.contains("user")));
    }

    #[test]
    fn anthropic_content_block_drops_are_logged() {
        // The block-decode ladder: malformed, malformed_type, then the
        // image/document source dispatch. A missing image source logs
        // unknown_source_type (Python's 'or {}' reaches the dispatch), a
        // truthy non-dict source logs malformed_source; the base64-empty and
        // file-no-file_id guards stay silent, as in Python (round 238).
        let (events, req) = capture_events(|| {
            decode(json!({
                "model": "m",
                "messages": [{"role": "user", "content": [
                    7,
                    {"type": 5},
                    {"type": "image", "source": 7},
                    {"type": "image"},
                    {"type": "image", "source": {"type": "url"}},
                    {"type": "image", "source": {"type": "base64", "data": ""}},
                    {"type": "image", "source": {"type": "file"}},
                    {"type": "document", "source": 7},
                    {"type": "document", "source": {"type": "base64"}},
                    {"type": "document", "source": {"type": "url"}},
                    {"type": "document", "source": {"type": "banana"}},
                    {"type": "future_block"},
                ]}],
            }))
            .expect("well-formed body")
        });
        // Every block dropped, so the turn itself is dropped too.
        assert!(req.messages.is_empty(), "{:?}", req.messages);
        let names: Vec<&str> = events.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "anthropic_malformed_content_block",
                "anthropic_malformed_content_block",
                "anthropic_unsupported_content_block",
                "anthropic_unsupported_content_block",
                "anthropic_unsupported_content_block",
                "anthropic_unsupported_content_block",
                "anthropic_unsupported_content_block",
                "anthropic_unsupported_content_block",
                "anthropic_unsupported_content_block",
                "anthropic_empty_message_dropped",
            ],
            "got: {events:?}"
        );
        assert_eq!(events[0].field("reason"), Some("malformed"));
        assert_eq!(events[1].field("reason"), Some("malformed_type"));
        for e in &events[2..5] {
            assert!(e.field("block_type").is_some_and(|v| v.contains("image")));
        }
        assert_eq!(events[2].field("reason"), Some("malformed_source"));
        assert_eq!(events[3].field("reason"), Some("unknown_source_type"));
        assert_eq!(events[4].field("reason"), Some("no_url"));
        for e in &events[5..8] {
            assert!(e
                .field("block_type")
                .is_some_and(|v| v.contains("document")));
        }
        assert_eq!(events[5].field("reason"), Some("no_payload"));
        assert_eq!(events[6].field("reason"), Some("no_url"));
        assert_eq!(events[7].field("reason"), Some("unknown_source_type"));
        assert!(events[8]
            .field("block_type")
            .is_some_and(|v| v.contains("future_block")));
        assert_eq!(events[8].field("reason"), None);
        assert!(events[9].field("role").is_some_and(|v| v.contains("user")));
    }

    #[test]
    fn anthropic_tool_result_and_tools_drops_are_logged() {
        // The tool_result inner image ladder and the tools-loop guards. The
        // base64-empty and unknown-source-type guards stay silent here
        // (Python's tool_result arm has no else), and the ToolResultPart
        // still decodes (round 238).
        let (events, req) = capture_events(|| {
            decode(json!({
                "model": "m",
                "messages": [{"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": [
                        7,
                        {"type": "image", "source": 7},
                        {"type": "image", "source": {"type": "url"}},
                        {"type": "image", "source": {"type": "file"}},
                        {"type": "image", "source": {"type": "base64", "data": ""}},
                        {"type": "image", "source": {"type": "banana"}}
                    ]}
                ]}],
                "tools": ["junk", {"type": 7}],
            }))
            .expect("well-formed body")
        });
        assert_eq!(req.messages.len(), 1, "{:?}", req.messages);
        let names: Vec<&str> = events.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "anthropic_unsupported_content_block",
                "anthropic_unsupported_content_block",
                "anthropic_unsupported_content_block",
                "anthropic_unsupported_content_block",
                "anthropic_malformed_tool_skipped",
                "anthropic_malformed_tool_skipped",
            ],
            "got: {events:?}"
        );
        let reasons: Vec<Option<&str>> = events[0..4].iter().map(|e| e.field("reason")).collect();
        assert_eq!(
            reasons,
            vec![
                Some("malformed"),
                Some("malformed_source"),
                Some("no_url"),
                Some("no_file_id"),
            ],
            "got: {events:?}"
        );
        for e in &events[0..4] {
            assert!(e
                .field("block_type")
                .is_some_and(|v| v.contains("tool_result")));
        }
        assert_eq!(events[4].field("reason"), Some("malformed"));
        assert_eq!(events[5].field("reason"), Some("malformed_type"));
    }

    /// Parse encoder output into (event, data) pairs.
    fn events(raw: &[u8]) -> Vec<(String, Value)> {
        let text = std::str::from_utf8(raw).unwrap_or("");
        text.split("\n\n")
            .filter(|f| !f.is_empty())
            .map(|frame| {
                let mut event = String::new();
                let mut data = String::new();
                for line in frame.lines() {
                    if let Some(e) = line.strip_prefix("event: ") {
                        event = e.to_string();
                    }
                    if let Some(d) = line.strip_prefix("data: ") {
                        data = d.to_string();
                    }
                }
                (event, serde_json::from_str(&data).unwrap_or(Value::Null))
            })
            .collect()
    }

    /// Feed deltas through the encoder and return its frames plus
    /// final_frame's — the way `server/app.py` drives it.
    fn run_stream(deltas: &[dl::IRStreamDelta]) -> Vec<(String, Value)> {
        let mut enc = AnthropicStreamEncoder::new("m", "r");
        let mut raw = Vec::new();
        for d in deltas {
            if let Some(chunk) = enc.feed(d) {
                raw.extend(chunk);
            }
        }
        raw.extend(enc.final_frame());
        events(&raw)
    }

    /// The compact `KIND idx [type]` trace of block lifecycle + delta events
    /// (the Python round-127 helper).
    fn block_trace(frames: &[(String, Value)]) -> Vec<String> {
        frames
            .iter()
            .filter_map(|(event, data)| match event.as_str() {
                "content_block_start" => Some(format!(
                    "OPEN {} {}",
                    data["index"],
                    data["content_block"]["type"].as_str().unwrap_or("?")
                )),
                "content_block_delta" => Some(format!(
                    "DELTA {} {}",
                    data["index"],
                    data["delta"]["type"].as_str().unwrap_or("?")
                )),
                "content_block_stop" => Some(format!("CLOSE {}", data["index"])),
                _ => None,
            })
            .collect()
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
            builtin: Some(name.to_string()),
            block_type: ir::ToolUseBlockType::ServerToolUse,
        })
    }

    // -- decode: system + messages --------------------------------------------

    #[test]
    fn decode_requires_a_model() {
        assert!(decode(json!({"messages": []})).is_err());
        assert!(decode(json!({"model": "", "messages": []})).is_err());
        assert!(decode(json!({"model": 5, "messages": []})).is_err());
    }

    #[test]
    fn decode_rejects_non_list_messages_and_tools() {
        assert!(decode(json!({"model": "m", "messages": "x"})).is_err());
        assert!(decode(json!({"model": "m", "messages": [], "tools": "x"})).is_err());
    }

    #[test]
    fn decode_system_string_and_block_list() {
        // test_codecs.py::test_anthropic_decode_system_and_tools
        let req = decode(json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 1024,
            "system": "be brief",
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "weather?",
                                              "cache_control": {"type": "ephemeral"}}]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_1",
                                                    "name": "get_weather",
                                                    "input": {"city": "SF"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_1",
                                              "content": "sunny"}]},
            ],
            "tools": [{"name": "get_weather", "description": "w",
                       "input_schema": {"type": "object"}}],
        }))
        .unwrap();
        assert_eq!(req.messages.len(), 4);
        assert_eq!(req.messages[0].role, ir::Role::System);
        match &req.messages[0].parts[0] {
            ir::Part::Text(t) => assert_eq!(t.text, "be brief"),
            other => panic!("system not text: {other:?}"),
        }
        match &req.messages[1].parts[0] {
            ir::Part::Text(t) => {
                assert_eq!(
                    t.cache_control.as_ref().unwrap().get("type"),
                    Some(&json!("ephemeral"))
                )
            }
            other => panic!("user not text: {other:?}"),
        }
        match &req.messages[2].parts[0] {
            ir::Part::ToolUse(t) => assert_eq!(t.name, "get_weather"),
            other => panic!("assistant not tool_use: {other:?}"),
        }
        match &req.messages[3].parts[0] {
            ir::Part::ToolResult(t) => assert_eq!(t.content, "sunny"),
            other => panic!("user not tool_result: {other:?}"),
        }
    }

    #[test]
    fn decode_system_block_list_only_text_blocks() {
        let req = decode(json!({
            "model": "m",
            "system": [
                {"type": "text", "text": "one", "cache_control": {"type": "ephemeral"}},
                {"type": "image", "source": {"type": "url", "url": "https://x"}},
                {"type": "text", "text": null},
                "junk",
            ],
            "messages": [],
        }))
        .unwrap();
        assert_eq!(req.messages.len(), 1);
        assert_eq!(req.messages[0].role, ir::Role::System);
        assert_eq!(req.messages[0].parts.len(), 2);
        match &req.messages[0].parts[1] {
            ir::Part::Text(t) => {
                assert_eq!(t.text, "");
                assert!(t.cache_control.is_none());
            }
            other => panic!("not text: {other:?}"),
        }
    }

    #[test]
    fn decode_string_content_becomes_one_text_part() {
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hello"}],
        }))
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::Text(t) => assert_eq!(t.text, "hello"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_assistant_content_null_is_kept() {
        // AUDIT #167: `content: null` must not collapse turn alternation.
        let req = decode(json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": null},
                {"role": "user", "content": "next"},
            ],
        }))
        .unwrap();
        assert_eq!(req.messages.len(), 3);
        assert_eq!(req.messages[1].role, ir::Role::Assistant);
        assert!(req.messages[1].parts.is_empty());
    }

    #[test]
    fn decode_mid_conversation_system_role_is_preserved() {
        // AUDIT #156: only `tool` folds into user.
        let req = decode(json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "q"},
                {"role": "system", "content": "steer"},
                {"role": "tool", "content": "payload"},
                {"role": 7, "content": "junk role"},
            ],
        }))
        .unwrap();
        assert_eq!(req.messages[1].role, ir::Role::System);
        assert_eq!(req.messages[2].role, ir::Role::User);
        assert_eq!(req.messages[3].role, ir::Role::User);
    }

    #[test]
    fn decode_malformed_blocks_are_skipped() {
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                "a bare string",
                5,
                {"text": "no type"},
                {"type": 7},
                {"type": "text", "text": "real"},
            ]}],
        }))
        .unwrap();
        assert_eq!(req.messages[0].parts.len(), 1);
        match &req.messages[0].parts[0] {
            ir::Part::Text(t) => assert_eq!(t.text, "real"),
            other => panic!("{other:?}"),
        }
    }

    // -- decode: block kinds ---------------------------------------------------

    #[test]
    fn decode_image_sources() {
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "data": "QQ=="}},
                {"type": "image", "source": {"type": "base64", "data": "QQ==",
                                              "media_type": null}},
                {"type": "image", "source": {"type": "base64", "data": "QQ==",
                                              "media_type": "image/jpeg"}},
                {"type": "image", "source": {"type": "base64", "data": ""}},
                {"type": "image", "source": {"type": "url", "url": "https://x/y.png"}},
                {"type": "image", "source": {"type": "url", "url": ""}},
                {"type": "image", "source": {"type": "file", "file_id": "file-1"}},
                {"type": "image", "source": "junk"},
                {"type": "image", "source": {"type": "file", "file_id": 7}},
            ]}],
        }))
        .unwrap();
        let parts = &req.messages[0].parts;
        // Python keeps five: three base64 arms, the url arm and the file arm
        // (the empty-data / empty-url / junk-source / non-string-file_id arms
        // are dropped).
        assert_eq!(parts.len(), 5, "junk arms drop: {parts:?}");
        match &parts[0] {
            ir::Part::Image(i) => {
                assert_eq!(i.b64.as_deref(), Some("QQ=="));
                assert_eq!(i.mime, "image/png"); // missing mime default
            }
            other => panic!("{other:?}"),
        }
        match &parts[1] {
            // AUDIT #187: explicit null media_type falls back to the default.
            ir::Part::Image(i) => assert_eq!(i.mime, "image/png"),
            other => panic!("{other:?}"),
        }
        match &parts[2] {
            ir::Part::Image(i) => assert_eq!(i.mime, "image/jpeg"),
            other => panic!("{other:?}"),
        }
        match &parts[3] {
            ir::Part::Image(i) => assert_eq!(i.url.as_deref(), Some("https://x/y.png")),
            other => panic!("{other:?}"),
        }
        // The fifth arm is the Files-API reference (the dedicated request
        // below pins its cache_control).
        match &parts[4] {
            ir::Part::Image(i) => assert_eq!(i.file_id.as_deref(), Some("file-1")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_image_file_source() {
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "file", "file_id": "file-1"},
                 "cache_control": {"type": "ephemeral"}}]},
            ],
        }))
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::Image(i) => {
                assert_eq!(i.file_id.as_deref(), Some("file-1"));
                assert_eq!(
                    i.cache_control.as_ref().unwrap().get("type"),
                    Some(&json!("ephemeral"))
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_document_sources_with_title_and_context_guards() {
        // AUDIT #184: junk title/context becomes absent, never forwarded.
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "document",
                 "source": {"type": "base64", "media_type": "application/pdf", "data": "QQ=="},
                 "title": 5, "context": ["a", "b"]}]},
            ],
        }))
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::Document(d) => {
                assert!(d.name.is_none(), "junk title stored: {:?}", d.name);
                assert!(d.context.is_none(), "junk context stored: {:?}", d.context);
                assert_eq!(d.b64.as_deref(), Some("QQ=="));
            }
            other => panic!("{other:?}"),
        }

        // Real metadata survives, and the url arm is guarded too.
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "url", "url": "https://x/doc.pdf"},
                 "title": "Q3 report", "context": "internal only"}]},
            ],
        }))
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::Document(d) => {
                assert_eq!(d.name.as_deref(), Some("Q3 report"));
                assert_eq!(d.context.as_deref(), Some("internal only"));
                assert_eq!(d.url.as_deref(), Some("https://x/doc.pdf"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_document_file_source() {
        // AUDIT #607/round 213: a Files-API document reference decodes.
        let req = decode(json!({
            "model": "claude-x", "max_tokens": 10,
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "summarize"},
                {"type": "document",
                 "source": {"type": "file", "file_id": "file-abc"},
                 "title": "spec.pdf", "cache_control": {"type": "ephemeral"}}]}]}))
        .unwrap();
        let parts = &req.messages[0].parts;
        assert_eq!(parts.len(), 2);
        match &parts[1] {
            ir::Part::Document(d) => {
                assert_eq!(d.file_id.as_deref(), Some("file-abc"));
                assert_eq!(d.name.as_deref(), Some("spec.pdf"));
                assert!(d.context.is_none());
                assert_eq!(
                    d.cache_control.as_ref().unwrap().get("type"),
                    Some(&json!("ephemeral"))
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_document_file_source_without_an_id_is_dropped() {
        for source in [
            json!({"type": "file"}),
            json!({"type": "file", "file_id": null}),
            json!({"type": "file", "file_id": ""}),
            json!({"type": "file", "file_id": 7}),
        ] {
            let req = decode(json!({
                "model": "claude-x", "max_tokens": 10,
                "messages": [{"role": "user", "content": [
                    {"type": "document", "source": source},
                    {"type": "text", "text": "describe"}]}]}))
            .unwrap();
            let texts: Vec<&str> = req.messages[0]
                .parts
                .iter()
                .filter_map(|p| match p {
                    ir::Part::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(texts, vec!["describe"], "source: {source}");
        }
    }

    #[test]
    fn decode_tool_use_missing_id_is_rejected() {
        // AUDIT #368.
        for id in [json!(null), json!(""), json!(5), json!(null)] {
            let err = decode(json!({
                "model": "m",
                "messages": [{"role": "assistant", "content": [
                    {"type": "tool_use", "id": id, "name": "f", "input": {}}]}]}))
            .is_err();
            assert!(err, "id {id:?} must be rejected");
        }
    }

    #[test]
    fn decode_tool_use_guards_name_and_input() {
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu_1", "name": null, "input": "raw string"}]}]}))
        .unwrap();
        match &req.messages[0].parts[0] {
            // AUDIT #186: explicit null name → "", not forwarded as null.
            ir::Part::ToolUse(t) => {
                assert_eq!(t.name, "");
                // A truthy non-dict input is junk: coerce to {}.
                assert!(t.args.is_empty());
                assert_eq!(t.block_type, ir::ToolUseBlockType::ToolUse);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_tool_use_keeps_cache_control() {
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu_1", "name": "f", "input": {},
                 "cache_control": {"type": "ephemeral"}}]}]}))
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolUse(t) => {
                assert_eq!(
                    t.cache_control.as_ref().unwrap().get("type"),
                    Some(&json!("ephemeral"))
                )
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_server_tool_use_id_guarded_but_type_kept() {
        // AUDIT #479: a non-str id normalizes to "" — never "None" on replay.
        for (btype, raw_id) in [("server_tool_use", json!(null)), ("mcp_tool_use", json!(5))] {
            let req = decode(json!({
                "model": "claude-x", "max_tokens": 16,
                "messages": [{"role": "assistant", "content": [
                    {"type": btype, "id": raw_id, "name": "web_search",
                     "input": {"query": "cats"}}]}]}))
            .unwrap();
            match &req.messages[0].parts[0] {
                ir::Part::ToolUse(t) => {
                    assert_eq!(t.id, "", "id {raw_id:?} reached the IR as {:?}", t.id);
                    // The block type is what keeps the paired result paired on
                    // replay, so the guard must not have cost the arm its
                    // other invariants (AUDIT #156).
                    assert_eq!(t.block_type.as_str(), btype);
                    assert_eq!(t.builtin.as_deref(), Some("web_search"));
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn decode_string_server_tool_use_id_is_preserved() {
        let req = decode(json!({
            "model": "claude-x", "max_tokens": 16,
            "messages": [{"role": "assistant", "content": [
                {"type": "server_tool_use", "id": "srvtoolu_1",
                 "name": "web_search", "input": {"query": "cats"}}]}]}))
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolUse(t) => assert_eq!(t.id, "srvtoolu_1"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_tool_result_block_type_replays() {
        // The server-tool result family keeps its spelling (AUDIT #156).
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "web_search_tool_result", "tool_use_id": "srv_1",
                 "content": [{"type": "text", "text": "found"}]}]}]}))
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolResult(t) => {
                assert_eq!(t.block_type, "web_search_tool_result");
                assert_eq!(t.content, "found");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_tool_result_missing_tool_use_id_is_rejected() {
        // AUDIT #331.
        assert!(decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "content": "x"}]}]}))
        .is_err());
        assert!(decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "", "content": "x"}]}]}))
        .is_err());
    }

    #[test]
    fn decode_tool_result_multimodal_content() {
        let req = decode(json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "tu_1", "is_error": "yes",
             "content": [
                {"type": "text", "text": "Found 1 tool."},
                {"type": "image", "source": {"type": "base64", "data": "QQ=="}},
                {"type": "tool_reference", "tool_name": "mcp__x"},
                "junk",
             ]}]}]}))
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolResult(t) => {
                assert_eq!(t.content, "Found 1 tool.");
                assert!(t.is_error, "truthy is_error string must read as true");
                assert_eq!(t.images.len(), 1);
                assert_eq!(t.images[0].b64.as_deref(), Some("QQ=="));
                assert_eq!(t.extra_blocks.len(), 1);
                assert_eq!(t.extra_blocks[0]["tool_name"], "mcp__x");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_tool_result_blocks_only_content_flattens_to_json() {
        // A result whose only payload IS the blocks flattens to "" for
        // block-less dialects, and the blocks ride extra_blocks verbatim.
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu_1",
                 "content": [{"type": "tool_reference", "tool_name": "x"}]}]}]}))
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolResult(t) => {
                // Python: `others` keeps the block (only image/input_image are
                // excluded) and stands in as the fallback text for dialects
                // with no block form, rendered with stdlib `json.dumps`.
                assert_eq!(
                    t.content,
                    r#"[{"type": "tool_reference", "tool_name": "x"}]"#
                );
                assert_eq!(t.extra_blocks.len(), 1);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_tool_result_content_shapes() {
        // str content, null content, scalar content.
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "a", "content": "plain"},
                {"type": "tool_result", "tool_use_id": "b", "content": null},
                {"type": "tool_result", "tool_use_id": "c", "content": 5}]}]}))
        .unwrap();
        let contents: Vec<&str> = req.messages[0]
            .parts
            .iter()
            .filter_map(|p| match p {
                ir::Part::ToolResult(t) => Some(t.content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(contents, vec!["plain", "", "5"]);
    }

    #[test]
    fn decode_thinking_and_redacted_blocks() {
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "assistant", "content": [
                {"type": "thinking", "thinking": "plan", "signature": "sig1"},
                {"type": "thinking", "thinking": null, "signature": 7},
                {"type": "redacted_thinking", "data": "BLOB"}]}]}))
        .unwrap();
        let parts = &req.messages[0].parts;
        match &parts[0] {
            ir::Part::Thinking(t) => {
                assert_eq!(t.text, "plan");
                assert_eq!(t.signature.as_deref(), Some("sig1"));
                assert_eq!(t.block_type, ir::ThinkingBlockType::Thinking);
            }
            other => panic!("{other:?}"),
        }
        match &parts[1] {
            // A null thinking value is coerced once (AUDIT #103's guard).
            ir::Part::Thinking(t) => {
                assert_eq!(t.text, "");
                assert!(t.signature.is_none());
            }
            other => panic!("{other:?}"),
        }
        match &parts[2] {
            ir::Part::Thinking(t) => {
                assert_eq!(t.block_type, ir::ThinkingBlockType::RedactedThinking);
                assert_eq!(t.data.as_deref(), Some("BLOB"));
                assert_eq!(t.text, "");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_unknown_blocks_render_as_text() {
        // search_result / tool_reference carry meaning the model needs.
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_reference", "tool_name": "mcp__jira__create_issue"},
                {"type": "search_result", "url": "https://x", "title": "t"}]}]}))
        .unwrap();
        let texts: Vec<String> = req.messages[0]
            .parts
            .iter()
            .filter_map(|p| match p {
                ir::Part::Text(t) => Some(t.text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(texts.len(), 2);
        // Python renders `{k: v for k, v in b.items() if k != "type"}` — the
        // block type itself is deliberately absent from the text.
        assert!(texts[0].contains("mcp__jira__create_issue"), "{texts:?}");
        assert!(!texts[0].contains("tool_reference"), "{texts:?}");
        assert!(texts[1].contains("https://x"), "{texts:?}");
    }

    // -- decode: tools ----------------------------------------------------------

    #[test]
    fn decode_function_tools_with_type_omitted_and_junk_schema() {
        let req = decode(json!({
        "model": "m",
        "messages": [],
        "tools": [
            {"name": "f1", "description": "d", "input_schema": {"type": "object"}},
            {"type": "custom", "name": "f2", "input_schema": "oops", "strict": true},
            {"type": "function", "name": null, "input_examples": [{"a": 1}]},
            {"type": ["list"]},
            "junk",
        ]}))
        .unwrap();
        assert_eq!(req.tools.len(), 3);
        assert_eq!(req.tools[0].name, "f1");
        // A non-dict schema is coerced to {"type": "object"}.
        assert_eq!(
            req.tools[1].parameters_json_schema.get("type"),
            Some(&json!("object"))
        );
        assert_eq!(req.tools[1].strict, Some(true));
        // AUDIT #186: explicit null name → "".
        assert_eq!(req.tools[2].name, "");
        assert_eq!(
            req.tools[2].input_examples.as_ref().map(|v| v.len()),
            Some(1)
        );
    }

    #[test]
    fn decode_builtin_server_tools() {
        let req = decode(json!({
        "model": "m",
        "messages": [],
        "tools": [
            {"type": "web_search_20250305", "name": "web_search",
             "max_uses": 3, "allowed_domains": ["a.com"],
             "unknown_key": "dropped"},
            {"type": "tool_search_tool_regex_20251119", "name": "ts"},
            {"type": "web_search_20999999"},   // future versioned family
        ]}))
        .unwrap();
        assert_eq!(req.tools.len(), 3);
        assert_eq!(req.tools[0].builtin.as_deref(), Some("web_search"));
        assert_eq!(req.tools[0].name, "web_search");
        let cfg = req.tools[0].builtin_config.as_ref().unwrap();
        assert_eq!(cfg.get("max_uses"), Some(&json!(3)));
        assert!(cfg.contains_key("allowed_domains"));
        assert!(!cfg.contains_key("unknown_key"), "config subset only");
        assert_eq!(req.tools[1].builtin.as_deref(), Some("tool_search_regex"));
        assert_eq!(req.tools[2].builtin.as_deref(), Some("web_search"));
        // Never emitted as a function tool.
        assert_eq!(
            req.tools[0].parameters_json_schema.get("type"),
            Some(&json!("object"))
        );
    }

    #[test]
    fn decode_unknown_server_tool_round_trips_on_its_own_surface() {
        // Round 178/179 (AUDIT #531): an unknown builtin keeps its raw wire
        // type + the surface that declared it.
        let req = decode(json!({
            "model": "m",
            "messages": [],
            "tools": [{"type": "code_execution_20250522"}]}))
        .unwrap();
        let t = &req.tools[0];
        assert_eq!(t.builtin.as_deref(), Some("code_execution_20250522"));
        assert_eq!(t.name, "code_execution_20250522");
        let cfg = t.builtin_config.as_ref().unwrap();
        assert_eq!(
            cfg.get(bt::WIRE_TYPE_KEY),
            Some(&json!("code_execution_20250522"))
        );
        assert_eq!(cfg.get(bt::WIRE_SURFACE_KEY), Some(&json!("anthropic")));
        assert_eq!(
            bt::passthrough_wire_type("anthropic", t.builtin_config.as_ref()),
            Some("code_execution_20250522".to_string())
        );
        assert_eq!(
            bt::passthrough_wire_type("gemini", t.builtin_config.as_ref()),
            None
        );
    }

    #[test]
    fn decode_tool_choice_shapes() {
        let req = decode(json!({
            "model": "m", "messages": [],
            "tool_choice": {"type": "any", "disable_parallel_tool_use": true}}))
        .unwrap();
        assert_eq!(req.tool_choice, Some(ir::ToolChoice::Required));
        assert_eq!(req.gen_params.disable_parallel_tool_use, Some(true));

        let req = decode(json!({
            "model": "m", "messages": [],
            "tool_choice": {"type": "tool", "name": "get_weather"}}))
        .unwrap();
        assert_eq!(
            req.tool_choice,
            Some(ir::ToolChoice::Named("get_weather".into()))
        );

        let req = decode(json!({
            "model": "m", "messages": [], "tool_choice": {"type": "auto"}}))
        .unwrap();
        assert_eq!(req.tool_choice, Some(ir::ToolChoice::Auto));

        let req = decode(json!({
            "model": "m", "messages": [], "tool_choice": {"type": "none"}}))
        .unwrap();
        assert_eq!(req.tool_choice, Some(ir::ToolChoice::None));

        // AUDIT #186: `"name": null` → "", not forwarded as null.
        let req = decode(json!({
            "model": "m", "messages": [],
            "tool_choice": {"type": "tool", "name": null}}))
        .unwrap();
        assert_eq!(req.tool_choice, Some(ir::ToolChoice::Named("".into())));

        // A typed-wrong disable_parallel_tool_use is dropped, not forwarded.
        let req = decode(json!({
            "model": "m", "messages": [],
            "tool_choice": {"type": "auto", "disable_parallel_tool_use": "yes"}}))
        .unwrap();
        assert_eq!(req.gen_params.disable_parallel_tool_use, None);

        // Junk / absent tool_choice.
        for tc in [json!("auto"), json!(true), json!(null), json!({})] {
            let req = decode(json!({"model": "m", "messages": [], "tool_choice": tc})).unwrap();
            assert!(req.tool_choice.is_none(), "tc {tc:?}");
        }
    }

    // -- decode: thinking / effort / sampling -----------------------------------

    #[test]
    fn decode_thinking_config() {
        let req = decode(json!({
            "model": "m", "messages": [],
            "thinking": {"type": "enabled", "budget_tokens": 2048}}))
        .unwrap();
        assert_eq!(req.gen_params.thinking_type.as_deref(), Some("enabled"));
        assert_eq!(req.gen_params.thinking_budget, Some(2048));

        // Numeric strings and whole floats coerce; junk drops the mode.
        let req = decode(json!({
            "model": "m", "messages": [],
            "thinking": {"type": "enabled", "budget_tokens": "1024"}}))
        .unwrap();
        assert_eq!(req.gen_params.thinking_budget, Some(1024));

        let req = decode(json!({
            "model": "m", "messages": [],
            "thinking": {"type": "enabled", "budget_tokens": 2048.0}}))
        .unwrap();
        assert_eq!(req.gen_params.thinking_budget, Some(2048));

        let req = decode(json!({
            "model": "m", "messages": [],
            "thinking": {"type": "enabled", "budget_tokens": "abc"}}))
        .unwrap();
        assert_eq!(req.gen_params.thinking_type, None);
        assert_eq!(req.gen_params.thinking_budget, None);

        // disabled maps to reasoning_effort="none" so OpenAI upstreams turn
        // reasoning off; adaptive is model-driven.
        let req = decode(json!({
            "model": "m", "messages": [], "thinking": {"type": "disabled"}}))
        .unwrap();
        assert_eq!(req.gen_params.thinking_type.as_deref(), Some("disabled"));
        assert_eq!(req.gen_params.reasoning_effort.as_deref(), Some("none"));

        let req = decode(json!({
            "model": "m", "messages": [], "thinking": {"type": "adaptive"}}))
        .unwrap();
        assert_eq!(req.gen_params.thinking_type.as_deref(), Some("adaptive"));
        assert_eq!(req.gen_params.reasoning_effort, None);

        // Malformed thinking is ignored.
        let req = decode(json!({"model": "m", "messages": [], "thinking": "on"})).unwrap();
        assert_eq!(req.gen_params.thinking_type, None);
    }

    #[test]
    fn decode_output_config_effort_and_format() {
        // AUDIT #156: output_config.effort must not be discarded.
        let req = decode(json!({
            "model": "m", "messages": [],
            "output_config": {"effort": "high"}}))
        .unwrap();
        assert_eq!(req.gen_params.effort.as_deref(), Some("high"));
        // Junk effort is dropped.
        let req = decode(json!({
            "model": "m", "messages": [],
            "output_config": {"effort": 5, "format": {"type": "text"}}}))
        .unwrap();
        assert_eq!(req.gen_params.effort, None);

        // output_config.format json_schema (AUDIT #359 coercion).
        let req = decode(json!({
            "model": "m", "messages": [],
            "output_config": {"format": {"type": "json_schema", "name": "out",
                                          "schema": {"type": "object"},
                                          "strict": true}}}))
        .unwrap();
        match &req.gen_params.response_format {
            Some(ir::ResponseFormat::JsonSchema {
                json_schema,
                name,
                strict,
            }) => {
                assert_eq!(json_schema.get("type"), Some(&json!("object")));
                assert_eq!(name.as_deref(), Some("out"));
                assert_eq!(*strict, Some(true));
            }
            other => panic!("{other:?}"),
        }
        // A junk schema is coerced to the always-legal empty object.
        let req = decode(json!({
            "model": "m", "messages": [],
            "output_config": {"format": {"type": "json_schema", "schema": "oops"}}}))
        .unwrap();
        match &req.gen_params.response_format {
            Some(ir::ResponseFormat::JsonSchema { json_schema, .. }) => {
                assert_eq!(json_schema.get("type"), Some(&json!("object")))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decode_max_tokens_and_stop_sequences() {
        // AUDIT #325: this ladder accepts digit strings, deliberately.
        let req = decode(json!({"model": "m", "messages": [], "max_tokens": "77"})).unwrap();
        assert_eq!(req.gen_params.max_tokens, Some(77));
        let req = decode(json!({"model": "m", "messages": [], "max_tokens": 1024})).unwrap();
        assert_eq!(req.gen_params.max_tokens, Some(1024));
        let req = decode(json!({"model": "m", "messages": [], "max_tokens": true})).unwrap();
        assert_eq!(req.gen_params.max_tokens, None);
        let req = decode(json!({"model": "m", "messages": [], "max_tokens": 7.5})).unwrap();
        assert_eq!(req.gen_params.max_tokens, None);

        // A bare stop string is ONE sequence; non-string list items drop.
        let req = decode(json!({
            "model": "m", "messages": [], "stop_sequences": "END"}))
        .unwrap();
        assert_eq!(req.gen_params.stop, vec!["END"]);
        let req = decode(json!({
            "model": "m", "messages": [], "stop_sequences": ["a", 1, "b"]}))
        .unwrap();
        assert_eq!(req.gen_params.stop, vec!["a", "b"]);
        let req = decode(json!({"model": "m", "messages": [], "stop_sequences": 5})).unwrap();
        assert!(req.gen_params.stop.is_empty());

        // Sampling params: coerce_float / coerce_int (AUDIT #83/#187).
        let req = decode(json!({
            "model": "m", "messages": [],
            "temperature": 0.5, "top_p": 1, "top_k": 40, "stream": 1}))
        .unwrap();
        assert_eq!(req.gen_params.temperature, Some(0.5));
        assert_eq!(req.gen_params.top_p, Some(1.0));
        assert_eq!(req.gen_params.top_k, Some(40));
        assert!(req.stream, "wire_bool: 1 streams");
        let req = decode(json!({
            "model": "m", "messages": [], "top_k": true, "stream": "true"}))
        .unwrap();
        assert_eq!(req.gen_params.top_k, None, "bool top_k must be rejected");
        assert!(
            !req.stream,
            "a string is a client bug, not a request to stream"
        );
    }

    #[test]
    fn decode_extras_passthrough_and_unmodelled_drop() {
        let req = decode(json!({
            "model": "m", "messages": [],
            "mcp_servers": [{"type": "url", "url": "https://mcp", "name": "n"}],
            "service_tier": "standard",
            "metadata": {"user_id": "u"},
            "totally_unknown": 1}))
        .unwrap();
        assert!(req.extras.contains_key("mcp_servers"));
        assert_eq!(req.extras.get("service_tier"), Some(&json!("standard")));
        assert!(req.extras.contains_key("metadata"));
        // Unmodelled keys are dropped by the allowlist (and logged once).
        assert!(!req.extras.contains_key("totally_unknown"));
        assert_eq!(req.extras.len(), 3);
    }

    // -- encoder: basics ---------------------------------------------------------

    #[test]
    fn stream_text_sequence_is_well_formed() {
        // test_codecs.py::test_anthropic_stream_encoder_sequence
        let mut enc = AnthropicStreamEncoder::new("claude-x", "abc123");
        let mut raw = Vec::new();
        for d in [
            start(),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "Hel".into() }),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "lo".into() }),
            open(0, "tu_9", "f"),
            dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
                index: 0,
                args_fragment: "{\"a\":".into(),
            }),
            dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
                index: 0,
                args_fragment: "1}".into(),
            }),
            dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
            dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                prompt: 10,
                output: 5,
                ..Default::default()
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::ToolCall),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ] {
            if let Some(chunk) = enc.feed(&d) {
                raw.extend(chunk);
            }
        }
        raw.extend(enc.final_frame());
        let blob = String::from_utf8(raw.clone()).unwrap();
        assert!(blob.contains("message_start"));
        assert!(blob.contains("text_delta") && blob.contains("\"Hel\""));
        assert!(blob.contains("tool_use") && blob.contains("tu_9"));
        assert!(blob.contains("input_json_delta"));
        assert!(blob.contains("message_delta") && blob.contains("\"tool_use\""));
        // blocks: text(1) + tool_use(1); each start = one content_block_start
        assert_eq!(blob.matches("event: content_block_start").count(), 2);
        assert_eq!(blob.matches("event: content_block_stop").count(), 2);
    }

    #[test]
    fn message_start_carries_prompt_usage() {
        // AUDIT #156 + round 154.
        let mut enc = AnthropicStreamEncoder::new("claude", "R");
        let raw = enc
            .feed(&dl::IRStreamDelta::StreamStart(dl::StreamStart {
                model: "claude".into(),
                prompt: 11,
                cached: 7,
                cache_creation: 3,
                ..Default::default()
            }))
            .unwrap();
        let (ev, data) = &events(&raw)[0];
        assert_eq!(ev, "message_start");
        let u = &data["message"]["usage"];
        assert_eq!(
            (
                u["input_tokens"].clone(),
                u["cache_read_input_tokens"].clone(),
                u["cache_creation_input_tokens"].clone(),
            ),
            (json!(11), json!(7), json!(3))
        );
        assert_eq!(data["message"]["id"], "msg_R");
        assert_eq!(data["message"]["stop_reason"], Value::Null);
    }

    #[test]
    fn message_start_does_not_rebase_an_unknown_convention() {
        // Round 213: cached_in_prompt None → verbatim.
        let mut enc = AnthropicStreamEncoder::new("m", "r");
        let raw = enc
            .feed(&dl::IRStreamDelta::StreamStart(dl::StreamStart {
                model: "m".into(),
                prompt: 120,
                cached: 100,
                ..Default::default()
            }))
            .unwrap();
        assert_eq!(
            events(&raw)[0].1["message"]["usage"]["input_tokens"],
            json!(120)
        );
    }

    #[test]
    fn message_start_rebases_once_the_convention_is_known() {
        // A UsageFinal records the convention; a LATER StreamStart (a
        // resumed/replayed attempt) re-bases.
        let mut enc = AnthropicStreamEncoder::new("m", "r");
        assert_eq!(
            enc.feed(&dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                cached_in_prompt: Some(true),
                ..Default::default()
            })),
            None
        );
        let raw = enc
            .feed(&dl::IRStreamDelta::StreamStart(dl::StreamStart {
                model: "m".into(),
                prompt: 120,
                cached: 100,
                ..Default::default()
            }))
            .unwrap();
        assert_eq!(
            events(&raw)[0].1["message"]["usage"]["input_tokens"],
            json!(20)
        );
    }

    #[test]
    fn text_stream_is_one_block_with_deltas_inline() {
        // Round 127 control: OPEN 0 text, DELTA 0 text_delta, CLOSE 0.
        let frames = run_stream(&[
            start(),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
            dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                output: 2,
                ..Default::default()
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        assert_eq!(
            block_trace(&frames),
            vec!["OPEN 0 text", "DELTA 0 text_delta", "CLOSE 0"]
        );
    }

    // -- encoder: tool blocks + deferral ------------------------------------------

    #[test]
    fn single_tool_flushes_deferred_text_after_the_tool_closes() {
        // Round 127 control (byte-for-byte trace).
        let frames = run_stream(&[
            start(),
            open(0, "toolu_a", "Grep"),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "MID".into() }),
            dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                output: 9,
                ..Default::default()
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::ToolCall),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        assert_eq!(
            block_trace(&frames),
            vec![
                "OPEN 0 tool_use",
                "CLOSE 0",
                "OPEN 1 text",
                "DELTA 1 text_delta",
                "CLOSE 1"
            ]
        );
    }

    #[test]
    fn parallel_tools_close_in_batch_without_wrapping_text() {
        // Round 127 control: siblings close together at final_frame.
        let frames = run_stream(&[
            start(),
            open(0, "toolu_a", "Grep"),
            open(1, "toolu_b", "Read"),
            dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                output: 9,
                ..Default::default()
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::ToolCall),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        assert_eq!(
            block_trace(&frames),
            vec!["OPEN 0 tool_use", "OPEN 1 tool_use", "CLOSE 1", "CLOSE 0"]
        );
    }

    #[test]
    fn tool_close_does_not_flush_while_a_sibling_tool_block_is_open() {
        // Round 200: `_open_block` tracks only the most recent block; the
        // guard must consult the open SET.
        let mut enc = AnthropicStreamEncoder::new("test-model", "req_1");
        let mut raw = Vec::new();
        for d in [
            start(),
            open(0, "toolu_a", "Grep"),
            open(1, "toolu_b", "Read"),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "MID".into() }),
            dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 1 }),
        ] {
            if let Some(chunk) = enc.feed(&d) {
                raw.extend(chunk);
            }
        }
        let body = String::from_utf8(raw).unwrap().replace(' ', "");
        assert!(
            !body.contains("\"type\":\"text\""),
            "deferred text flushed while a parallel sibling tool block was still open"
        );
        // And round 156's exact state: still in tool mode on the sibling.
        assert_eq!(enc.open_block, Some("tool"));
        assert_eq!(enc.open_tool, Some(0));

        // Feed output only: the terminal `final_frame` legitimately drains the
        // buffer once the stream ENDS, so it is not part of this check (the
        // Python round-200 test collects `feed` alone).
        let mut enc2 = AnthropicStreamEncoder::new("m", "r");
        let mut raw2 = Vec::new();
        for d in [
            start(),
            open(0, "a", "alpha"),
            open(1, "b", "beta"),
            dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 1 }),
            dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "after current close".into(),
            }),
        ] {
            if let Some(chunk) = enc2.feed(&d) {
                raw2.extend(chunk);
            }
        }
        let frames = events(&raw2);
        assert_eq!(enc2.open_block, Some("tool"));
        assert_eq!(enc2.open_tool, Some(0));
        let text_deltas: Vec<&Value> = frames
            .iter()
            .filter(|(e, d)| e == "content_block_delta" && d["delta"]["type"] == "text_delta")
            .map(|(_, d)| d)
            .collect();
        assert!(
            text_deltas.is_empty(),
            "text emitted before the last sibling closed"
        );
    }

    #[test]
    fn deferred_text_survives_the_reordering() {
        // Round 127: the buffered text must not be dropped.
        let frames = run_stream(&[
            start(),
            open(0, "toolu_a", "Grep"),
            open(1, "toolu_b", "Read"),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "MID".into() }),
            dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 1 }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::ToolCall),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        let payload = serde_json::to_string(&frames).unwrap();
        assert!(payload.contains("MID"), "buffered text lost: {payload}");
    }

    #[test]
    fn repeat_open_supersedes_the_still_open_block() {
        // Round 176 (encoder half): the superseded block must close.
        let frames = run_stream(&[
            start(),
            open(0, "call_1", "f"),
            dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
                index: 0,
                args_fragment: "{\"a\":".into(),
            }),
            open(0, "call_2", "f"),
            dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
                index: 0,
                args_fragment: "1}".into(),
            }),
            dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        let trace = block_trace(&frames);
        assert_eq!(
            trace,
            vec![
                "OPEN 0 tool_use",
                "DELTA 0 input_json_delta",
                "CLOSE 0",
                "OPEN 1 tool_use",
                "DELTA 1 input_json_delta",
                "CLOSE 1"
            ]
        );
    }

    #[test]
    fn args_fragment_for_an_unknown_index_is_dropped() {
        // Never stamp input_json_delta onto a text/thinking block.
        let frames = run_stream(&[
            start(),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
            dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
                index: 7,
                args_fragment: "{\"x\":".into(),
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        let trace = block_trace(&frames);
        assert_eq!(trace, vec!["OPEN 0 text", "DELTA 0 text_delta", "CLOSE 0"]);
        assert!(frames
            .iter()
            .all(|(_, d)| d["delta"]["type"] != "input_json_delta"));
    }

    #[test]
    fn deferred_buffer_cap_evicts_the_oldest() {
        let mut enc = AnthropicStreamEncoder::new("m", "r");
        enc.feed(&start()).unwrap();
        enc.feed(&open(0, "t", "f")).unwrap();
        let big = "x".repeat(MAX_DEFERRED_CHARS + 100);
        // Deferred behind the open tool block: feed yields nothing.
        assert!(enc
            .feed(&dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: big.clone()
            }))
            .is_none());
        // A single delta larger than the cap is trimmed to the cap.
        assert!(enc.deferred_chars <= MAX_DEFERRED_CHARS);
        assert_eq!(enc.deferred.len(), 1);
        // The kept tail is the newest part.
        let kept = &enc.deferred[0].text;
        assert_eq!(kept.len(), MAX_DEFERRED_CHARS);
        assert!(kept.ends_with('x'));

        // Many small deltas: the oldest is evicted, the newest survives.
        let mut enc2 = AnthropicStreamEncoder::new("m", "r");
        enc2.feed(&start()).unwrap();
        enc2.feed(&open(0, "t", "f")).unwrap();
        for i in 0..200 {
            let d = dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "y".repeat(2048),
            });
            let _ = i;
            assert!(enc2.feed(&d).is_none());
        }
        assert!(
            enc2.deferred_chars <= MAX_DEFERRED_CHARS,
            "{}",
            enc2.deferred_chars
        );
        // An empty text+no-sig entry is dropped outright.
        let mut enc3 = AnthropicStreamEncoder::new("m", "r");
        enc3.feed(&start()).unwrap();
        enc3.feed(&open(0, "t", "f")).unwrap();
        assert!(enc3
            .feed(&dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "".into()
            }))
            .is_none());
        assert!(enc3.deferred.is_empty());
        // A signature-only entry survives (it ends a buffered thinking run).
        assert!(enc3
            .feed(&dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                signature: Some("s".into()),
                ..Default::default()
            }))
            .is_none());
        assert_eq!(enc3.deferred.len(), 1);
    }

    // -- encoder: thinking + signatures --------------------------------------------

    #[test]
    fn thinking_deltas_with_signature_end_the_block() {
        // Round 213: two signed blocks stay two blocks.
        let frames = run_stream(&[
            start(),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "th".into(),
                ..Default::default()
            }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                signature: Some("SIG1".into()),
                ..Default::default()
            }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "th2".into(),
                ..Default::default()
            }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                signature: Some("SIG2".into()),
                ..Default::default()
            }),
            dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "answer".into(),
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        assert_eq!(
            block_trace(&frames),
            vec![
                "OPEN 0 thinking",
                "DELTA 0 thinking_delta",
                "DELTA 0 signature_delta",
                "CLOSE 0",
                "OPEN 1 thinking",
                "DELTA 1 thinking_delta",
                "DELTA 1 signature_delta",
                "CLOSE 1",
                "OPEN 2 text",
                "DELTA 2 text_delta",
                "CLOSE 2",
            ]
        );
        // The client's view: each block carries its own signature.
        let sig = |frames: &[(String, Value)], idx: i64| {
            frames
                .iter()
                .filter(|(e, d)| {
                    e == "content_block_delta"
                        && d["delta"]["type"] == "signature_delta"
                        && d["index"] == json!(idx)
                })
                .map(|(_, d)| d["delta"]["signature"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(sig(&frames, 0), vec!["SIG1"]);
        assert_eq!(sig(&frames, 1), vec!["SIG2"]);
    }

    #[test]
    fn a_signature_continuing_a_block_does_not_split_it() {
        // Round 213 control: text that merely continues a block (no signature
        // seen yet) still coalesces.
        let frames = run_stream(&[
            start(),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "al".into(),
                ..Default::default()
            }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "pha".into(),
                ..Default::default()
            }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                signature: Some("S".into()),
                ..Default::default()
            }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "beta".into(),
                ..Default::default()
            }),
            dl::IRStreamDelta::Finish(dl::Finish::default()),
            dl::IRStreamDelta::StreamEnd,
        ]);
        assert_eq!(
            block_trace(&frames),
            vec![
                "OPEN 0 thinking",
                "DELTA 0 thinking_delta",
                "DELTA 0 thinking_delta",
                "DELTA 0 signature_delta",
                "CLOSE 0",
                "OPEN 1 thinking",
                "DELTA 1 thinking_delta",
                "CLOSE 1",
            ]
        );
    }

    #[test]
    fn pending_sig_is_flushed_at_final_frame() {
        // Round 24: a late signature must not be dropped.
        let frames = run_stream(&[
            start(),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "thinking hard".into(),
                ..Default::default()
            }),
            dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "answer".into(),
            }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                signature: Some("sig-abc".into()),
                ..Default::default()
            }),
            dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                prompt: 3,
                output: 4,
                ..Default::default()
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        let sigs: Vec<(i64, String)> = frames
            .iter()
            .filter(|(e, d)| e == "content_block_delta" && d["delta"]["type"] == "signature_delta")
            .map(|(_, d)| {
                (
                    d["index"].as_i64().unwrap(),
                    d["delta"]["signature"].as_str().unwrap().into(),
                )
            })
            .collect();
        assert!(
            sigs.iter().any(|(_, s)| s == "sig-abc"),
            "late signature must be flushed at final_frame, not dropped: {sigs:?}"
        );
    }

    #[test]
    fn pending_sig_is_not_adopted_by_a_later_block() {
        // Round 24: the signature for block N flushes to block N, not N+1.
        let frames = run_stream(&[
            start(),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "first".into(),
                ..Default::default()
            }),
            dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "text".into(),
            }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                signature: Some("sig-old".into()),
                ..Default::default()
            }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "second".into(),
                ..Default::default()
            }),
            dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "more".into(),
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        let sigs: Vec<(i64, String)> = frames
            .iter()
            .filter(|(e, d)| e == "content_block_delta" && d["delta"]["type"] == "signature_delta")
            .map(|(_, d)| {
                (
                    d["index"].as_i64().unwrap(),
                    d["delta"]["signature"].as_str().unwrap().into(),
                )
            })
            .collect();
        assert!(
            sigs.iter().any(|(i, s)| *i == 0 && s == "sig-old"),
            "sig-old must attach to the FIRST thinking block: {sigs:?}"
        );
    }

    #[test]
    fn deferred_then_live_thinking_keep_their_own_signatures() {
        // Round 213: thinking buffered behind a tool call, then a second
        // signed block once the tool has closed.
        let frames = run_stream(&[
            start(),
            open(0, "a", "f"),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "th".into(),
                ..Default::default()
            }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                signature: Some("SIG1".into()),
                ..Default::default()
            }),
            dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "th2".into(),
                ..Default::default()
            }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                signature: Some("SIG2".into()),
                ..Default::default()
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        // Rebuild the client's view: {index: [kind, text, signature]}.
        let mut blocks: BTreeMap<i64, (String, String, Option<String>)> = BTreeMap::new();
        for (_, f) in &frames {
            match f["type"].as_str().unwrap_or("") {
                "content_block_start" => {
                    let cb = &f["content_block"];
                    blocks.insert(
                        f["index"].as_i64().unwrap(),
                        (
                            cb["type"].as_str().unwrap().to_string(),
                            cb.get("thinking")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            None,
                        ),
                    );
                }
                "content_block_delta" => {
                    let d = &f["delta"];
                    match d["type"].as_str().unwrap_or("") {
                        "thinking_delta" => {
                            blocks
                                .get_mut(&f["index"].as_i64().unwrap())
                                .unwrap()
                                .1
                                .push_str(d["thinking"].as_str().unwrap_or(""));
                        }
                        "text_delta" => {
                            blocks
                                .get_mut(&f["index"].as_i64().unwrap())
                                .unwrap()
                                .1
                                .push_str(d["text"].as_str().unwrap_or(""));
                        }
                        "input_json_delta" => {
                            blocks
                                .get_mut(&f["index"].as_i64().unwrap())
                                .unwrap()
                                .1
                                .push_str(d["partial_json"].as_str().unwrap_or(""));
                        }
                        "signature_delta" => {
                            let slot = blocks.get_mut(&f["index"].as_i64().unwrap()).unwrap();
                            assert!(slot.2.is_none(), "two signatures on one block");
                            slot.2 = Some(d["signature"].as_str().unwrap().to_string());
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        assert_eq!(blocks[&0].0, "tool_use");
        assert_eq!(
            (blocks[&1].1.as_str(), blocks[&1].2.as_deref()),
            ("th", Some("SIG1"))
        );
        assert_eq!(
            (blocks[&2].1.as_str(), blocks[&2].2.as_deref()),
            ("th2", Some("SIG2"))
        );
    }

    // -- encoder: redacted thinking --------------------------------------------------

    #[test]
    fn redacted_thinking_is_emitted_verbatim_as_its_own_block() {
        let frames = run_stream(&[
            start(),
            dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "prose".into(),
            }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                block_type: Some("redacted_thinking".into()),
                data: Some("BLOB".into()),
                ..Default::default()
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        assert_eq!(
            block_trace(&frames),
            vec![
                "OPEN 0 text",
                "DELTA 0 text_delta",
                "CLOSE 0",
                "OPEN 1 redacted_thinking",
                "CLOSE 1"
            ]
        );
        let start_frame = frames.iter().find(|(e, _)| {
            e == "content_block_start" && {
                // the redacted one (index 1)
                true
            }
        });
        let _ = start_frame;
        let redacted = frames
            .iter()
            .find(|(e, d)| {
                e == "content_block_start" && d["content_block"]["type"] == "redacted_thinking"
            })
            .unwrap();
        assert_eq!(redacted.1["content_block"]["data"], "BLOB");
    }

    #[test]
    fn redacted_thinking_does_not_close_an_open_tool_block() {
        // Round 213: the tool's later argument fragments must still land on
        // the tool block.
        let frames = run_stream(&[
            start(),
            open(0, "toolu_1", "get_weather"),
            dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
                index: 0,
                args_fragment: "{\"a\"".into(),
            }),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                block_type: Some("redacted_thinking".into()),
                data: Some("BLOB".into()),
                ..Default::default()
            }),
            dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
                index: 0,
                args_fragment: ":1}".into(),
            }),
            dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
            dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                prompt: 1,
                output: 2,
                ..Default::default()
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::ToolCall),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        let opened: Vec<i64> = frames
            .iter()
            .filter(|(e, _)| e == "content_block_start")
            .map(|(_, d)| d["index"].as_i64().unwrap())
            .collect();
        let stopped: Vec<i64> = frames
            .iter()
            .filter(|(e, _)| e == "content_block_stop")
            .map(|(_, d)| d["index"].as_i64().unwrap())
            .collect();
        assert_eq!(opened, stopped, "every start has a matching stop, in order");
        let trace = block_trace(&frames);
        // Args land on the tool block (index 0), before and after the blob.
        assert_eq!(
            trace,
            vec![
                "OPEN 0 tool_use",
                "DELTA 0 input_json_delta",
                "DELTA 0 input_json_delta",
                "CLOSE 0",
                "OPEN 1 redacted_thinking",
                "CLOSE 1",
            ]
        );
        let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
        assert_eq!(md.1["delta"]["stop_reason"], "tool_use");
    }

    #[test]
    fn redacted_thinking_inside_the_tool_group_precedes_the_deferred_text() {
        // Round 213: arrival order is preserved.
        let frames = run_stream(&[
            start(),
            open(0, "t", "f"),
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                block_type: Some("redacted_thinking".into()),
                data: Some("BLOB".into()),
                ..Default::default()
            }),
            dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "prose".into(),
            }),
            dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        assert_eq!(
            block_trace(&frames),
            vec![
                "OPEN 0 tool_use",
                "CLOSE 0",
                "OPEN 1 redacted_thinking",
                "CLOSE 1",
                "OPEN 2 text",
                "DELTA 2 text_delta",
                "CLOSE 2",
            ]
        );
    }

    // -- encoder: server tools ---------------------------------------------------

    #[test]
    fn server_tool_call_and_result_are_emitted_as_a_pair() {
        let mut enc = AnthropicStreamEncoder::new("claude-x", "r1");
        enc.feed(&start()).unwrap();
        // The call is buffered, not emitted.
        assert_eq!(
            enc.feed(&builtin_open(0, "srvtoolu_1", "web_search")),
            None,
            "a hosted call is buffered until its result arrives"
        );
        assert_eq!(
            enc.feed(&dl::IRStreamDelta::ToolCallArgsDelta(
                dl::ToolCallArgsDelta {
                    index: 0,
                    args_fragment: "{\"query\":".into(),
                }
            )),
            None
        );
        assert_eq!(
            enc.feed(&dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                index: 0
            })),
            None,
            "the buffered call survives its Close"
        );
        let out = enc
            .feed(&dl::IRStreamDelta::ServerToolResultDelta(
                dl::ServerToolResultDelta {
                    index: 1,
                    block: map(json!({
                        "type": "web_search_tool_result",
                        "tool_use_id": "srvtoolu_1",
                        "content": [{"type": "web_search_result", "url": "https://x"}]
                    })),
                    builtin: Some("web_search".into()),
                },
            ))
            .unwrap();
        let blob = String::from_utf8(out.clone()).unwrap();
        // The call: server_tool_use + its raw args; then the result block.
        assert!(
            blob.contains("\"type\":\"server_tool_use\"")
                || blob.contains("\"type\": \"server_tool_use\"")
        );
        assert!(blob.contains("srvtoolu_1"));
        assert!(blob.contains("web_search_tool_result"));
        // The buffered args ride as the block's single input_json_delta.
        let evs = events(&out);
        let arg_deltas: Vec<&Value> = evs
            .iter()
            .filter(|(e, d)| e == "content_block_delta" && d["delta"]["type"] == "input_json_delta")
            .map(|(_, d)| d)
            .collect();
        assert_eq!(arg_deltas.len(), 1, "args concatenated once: {blob}");
        assert_eq!(arg_deltas[0]["delta"]["partial_json"], "{\"query\":");
        // Both blocks are complete (start + stop). Count the DATA type only:
        // every frame also repeats the event name on its `event:` line.
        assert_eq!(blob.matches("\"type\":\"content_block_start\"").count(), 2);
        assert_eq!(blob.matches("\"type\":\"content_block_stop\"").count(), 2);
    }

    #[test]
    fn a_fallback_paired_result_names_the_call_it_ships_with() {
        // Round 158 / AUDIT #479: ONE id for the pair.
        let mut enc = AnthropicStreamEncoder::new("claude-x", "r1");
        enc.feed(&start()).unwrap();
        // A hosted call is BUFFERED until its result arrives (feed -> None).
        assert!(enc
            .feed(&builtin_open(0, "srvtoolu_real", "web_search"))
            .is_none());
        // Args and Close for a buffered call are accumulated, not emitted.
        assert!(enc
            .feed(&dl::IRStreamDelta::ToolCallArgsDelta(
                dl::ToolCallArgsDelta {
                    index: 0,
                    args_fragment: "{\"query\": \"cats\"}".into(),
                }
            ))
            .is_none());
        assert!(enc
            .feed(&dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                index: 0
            }))
            .is_none());
        let out = enc
            .feed(&dl::IRStreamDelta::ServerToolResultDelta(
                dl::ServerToolResultDelta {
                    index: 1,
                    block: map(json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": "upstream_rewrote_this",
                    "content": []})),
                    builtin: Some("web_search".into()),
                },
            ))
            .unwrap();
        let blob = String::from_utf8(out).unwrap();
        assert!(blob.matches("srvtoolu_real").count() >= 2, "{blob}");
        assert!(
            !blob.contains("upstream_rewrote_this"),
            "the result kept an id no emitted call has: {blob}"
        );
    }

    #[test]
    fn a_matching_result_id_is_left_alone() {
        // Round 158 control.
        let mut enc = AnthropicStreamEncoder::new("claude-x", "r1");
        enc.feed(&start()).unwrap();
        assert!(enc.feed(&builtin_open(0, "srv_1", "web_search")).is_none());
        assert!(enc
            .feed(&dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                index: 0
            }))
            .is_none());
        let out = enc
            .feed(&dl::IRStreamDelta::ServerToolResultDelta(
                dl::ServerToolResultDelta {
                    index: 1,
                    block: map(json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": "srv_1",
                    "content": []})),
                    builtin: Some("web_search".into()),
                },
            ))
            .unwrap();
        assert!(String::from_utf8(out).unwrap().contains("srv_1"));
    }

    #[test]
    fn an_unmatched_result_among_several_calls_is_dropped_but_the_stream_stays_well_formed() {
        // AUDIT #158/#178: the id MUST match when several calls are buffered.
        let mut enc = AnthropicStreamEncoder::new("m", "r");
        enc.feed(&start()).unwrap();
        assert!(enc.feed(&builtin_open(0, "srv_a", "web_search")).is_none());
        assert!(enc
            .feed(&builtin_open(1, "srv_b", "code_execution"))
            .is_none());
        let out = enc
            .feed(&dl::IRStreamDelta::ServerToolResultDelta(
                dl::ServerToolResultDelta {
                    index: 5,
                    block: map(json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": "names_nothing",
                    "content": []})),
                    builtin: Some("web_search".into()),
                },
            ))
            .unwrap();
        let blob = String::from_utf8(out).unwrap();
        assert!(
            !blob.contains("web_search_tool_result"),
            "unpaired result emitted: {blob}"
        );
        // Both buffered calls stay pending for their own results.
        assert_eq!(enc.server_calls.len(), 2);
        // A result with no buffered call at all is dropped too.
        let mut enc2 = AnthropicStreamEncoder::new("m", "r");
        enc2.feed(&start()).unwrap();
        let out = enc2
            .feed(&dl::IRStreamDelta::ServerToolResultDelta(
                dl::ServerToolResultDelta {
                    index: 0,
                    block: map(json!({"type": "web_search_tool_result", "content": []})),
                    builtin: Some("web_search".into()),
                },
            ))
            .unwrap();
        assert!(!String::from_utf8(out)
            .unwrap()
            .contains("web_search_tool_result"));
    }

    #[test]
    fn an_unpaired_server_call_is_dropped_at_final_frame() {
        // A1 (AUDIT #156): a hosted call whose result never arrives is
        // dropped, not emitted unpaired.
        let frames = run_stream(&[
            start(),
            builtin_open(0, "srvtoolu_1", "web_search"),
            dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
                index: 0,
                args_fragment: "{\"query\":\"cats\"}".into(),
            }),
            dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        assert!(
            !frames.iter().any(|(e, _d)| e == "content_block_start"),
            "unpaired server_tool_use emitted: {frames:?}"
        );
    }

    #[test]
    fn a_server_tool_turn_is_still_a_tool_turn() {
        // The Finish arm must count the hosted call: stop stays tool_use.
        let frames = run_stream(&[
            start(),
            builtin_open(0, "srv_1", "web_search"),
            dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
            dl::IRStreamDelta::ServerToolResultDelta(dl::ServerToolResultDelta {
                index: 1,
                block: map(json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": "srv_1",
                    "content": []})),
                builtin: Some("web_search".into()),
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::ToolCall),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
        assert_eq!(md.1["delta"]["stop_reason"], "tool_use");
    }

    // -- encoder: finish / usage / errors -------------------------------------------

    #[test]
    fn usage_final_is_buffered_last_write_wins() {
        // The contract allows repeats and early arrival; final_frame emits
        // the LAST one, once.
        let frames = run_stream(&[
            start(),
            dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                prompt: 5,
                output: 1,
                ..Default::default()
            }),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
            dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                prompt: 10,
                output: 20,
                reasoning: 15,
                ..Default::default()
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
        assert_eq!(md.1["usage"]["input_tokens"], json!(10));
        assert_eq!(md.1["usage"]["output_tokens"], json!(20));
        assert_eq!(
            md.1["usage"]["output_tokens_details"]["thinking_tokens"],
            json!(15)
        );
        assert_eq!(md.1["usage"]["cache_creation_input_tokens"], json!(0));
    }

    #[test]
    fn stream_usage_omits_thinking_details_at_zero() {
        // Round 154: a zero must not become a phantom thinking_tokens: 0.
        let frames = run_stream(&[
            start(),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
            dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                prompt: 10,
                output: 20,
                ..Default::default()
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
        assert_eq!(md.1["usage"]["output_tokens_details"], json!({}));
    }

    #[test]
    fn stream_and_sync_usage_agree() {
        // Round 154 parity: the two paths must not disagree.
        let deltas = [
            start(),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
            dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                prompt: 10,
                output: 20,
                reasoning: 15,
                ..Default::default()
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: None,
            }),
            dl::IRStreamDelta::StreamEnd,
        ];
        let frames = run_stream(&deltas);
        let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
        let turn = ir::AssistantTurn {
            text: "hi".into(),
            usage: ir::Usage {
                prompt_tokens: 10,
                completion_tokens: 20,
                reasoning_tokens: 15,
                ..Default::default()
            },
            ..Default::default()
        };
        let sync = encode_response(&turn, "claude", "R");
        for field in [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "output_tokens_details",
        ] {
            assert_eq!(
                md.1["usage"][field], sync["usage"][field],
                "{field}: stream and sync disagree"
            );
        }
    }

    #[test]
    fn stream_usage_rebases_the_known_convention() {
        let frames = run_stream(&[
            start(),
            dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                prompt: 140,
                cached: 40,
                cached_in_prompt: Some(true),
                output: 5,
                ..Default::default()
            }),
            dl::IRStreamDelta::Finish(dl::Finish::default()),
            dl::IRStreamDelta::StreamEnd,
        ]);
        let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
        assert_eq!(md.1["usage"]["input_tokens"], json!(100));
    }

    #[test]
    fn stop_sequence_rides_the_message_delta() {
        // Round 24.
        let frames = run_stream(&[
            start(),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
            dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                prompt: 1,
                output: 1,
                ..Default::default()
            }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: Some("\n\n".into()),
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
        assert_eq!(md.1["delta"]["stop_sequence"], "\n\n");
    }

    #[test]
    fn a_tool_call_finish_without_blocks_downgrades_to_end_turn() {
        // AUDIT #156/#271: a tool_use stop with nothing behind it is a lie.
        let frames = run_stream(&[
            start(),
            dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::ToolCall),
                stop_sequence: Some("END".into()),
            }),
            dl::IRStreamDelta::StreamEnd,
        ]);
        let md = frames.iter().find(|(e, _)| e == "message_delta").unwrap();
        assert_eq!(md.1["delta"]["stop_reason"], "end_turn");
        // The matched sequence is cleared with the downgrade.
        assert_eq!(md.1["delta"]["stop_sequence"], Value::Null);
    }

    #[test]
    fn stream_error_closes_blocks_clears_deferred_and_is_terminal() {
        // Round 182 + 213: nothing content-bearing may follow the error.
        let mut enc = AnthropicStreamEncoder::new("m", "r");
        let mut raw = enc.feed(&start()).unwrap();
        raw.extend(enc.feed(&open(0, "t", "f")).unwrap_or_default());
        // Text buffered behind the tool + a redacted blob.
        raw.extend(
            enc.feed(&dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "MID".into(),
            }))
            .unwrap_or_default(),
        );
        raw.extend(
            enc.feed(&dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                block_type: Some("redacted_thinking".into()),
                data: Some("BLOB".into()),
                ..Default::default()
            }))
            .unwrap_or_default(),
        );
        raw.extend(
            enc.feed(&dl::IRStreamDelta::StreamError(dl::StreamError {
                message: "boom".into(),
                kind: "connection".into(),
                status: None,
                etype: None,
            }))
            .unwrap_or_default(),
        );
        raw.extend(enc.final_frame());
        let frames = events(&raw);
        let error_at = frames.iter().position(|(e, _)| e == "error").unwrap();
        // The tool block closed BEFORE the error.
        assert!(
            frames[..error_at]
                .iter()
                .any(|(e, d)| e == "content_block_stop" && d["index"] == 0),
            "open tool block not closed before the error"
        );
        // Nothing content-bearing after.
        assert!(
            !frames[error_at + 1..]
                .iter()
                .any(|(e, _)| e == "content_block_start" || e == "content_block_delta"),
            "content after the terminal error: {frames:?}"
        );
        // The error frame itself.
        let (_, e) = &frames[error_at];
        assert_eq!(e["error"]["type"], "api_error");
        assert_eq!(e["error"]["message"], "boom");
    }

    #[test]
    fn stream_error_type_mapping() {
        // AUDIT #478/#484: the spellings Claude Code branches on.
        let mk = |etype: Option<&str>, status: Option<i64>, kind: &str| dl::StreamError {
            message: "x".into(),
            etype: etype.map(String::from),
            status,
            kind: kind.into(),
        };
        assert_eq!(
            stream_error_type(&mk(None, None, "timeout")),
            "timeout_error"
        );
        assert_eq!(
            stream_error_type(&mk(None, Some(529), "unknown")),
            "overloaded_error"
        );
        assert_eq!(
            stream_error_type(&mk(None, Some(429), "unknown")),
            "rate_limit_error"
        );
        assert_eq!(
            stream_error_type(&mk(None, Some(504), "unknown")),
            "timeout_error"
        );
        assert_eq!(
            stream_error_type(&mk(None, Some(500), "unknown")),
            "api_error",
            "wiwi's api_connection_error maps to Anthropic's api_error"
        );
        assert_eq!(
            stream_error_type(&mk(Some("service_unavailable"), None, "unknown")),
            "overloaded_error"
        );
        assert_eq!(
            stream_error_type(&mk(Some("FreeTierError"), None, "unknown")),
            "FreeTierError"
        );
    }

    #[test]
    fn explain_reports_the_shared_vocabulary() {
        // Round 204: one stable state summary.
        let mut enc = AnthropicStreamEncoder::new("m", "r");
        assert!(enc.explain().starts_with("open=none"));
        enc.feed(&open(0, "a", "f")).unwrap();
        let e = enc.explain();
        assert!(e.contains("open=tool"), "{e}");
        assert!(e.contains("tool_calls=1"), "{e}");
        assert!(e.contains("usage=none"), "{e}");
        // Text defers behind the open tool block and usage is held for the
        // terminal delta — neither yields bytes from feed.
        assert!(enc
            .feed(&dl::IRStreamDelta::TextDelta(dl::TextDelta {
                text: "d".into()
            }))
            .is_none());
        assert!(enc
            .feed(&dl::IRStreamDelta::UsageFinal(dl::UsageFinal::default()))
            .is_none());
        let e = enc.explain();
        assert!(e.contains("deferred=1item/1ch"), "{e}");
        assert!(e.contains("usage=buffered"), "{e}");
    }

    // -- encode_response -----------------------------------------------------------

    #[test]
    fn encode_response_basic_shape_and_key_order() {
        let turn = ir::AssistantTurn {
            text: "hello".into(),
            stop_reason: ir::StopReason::Stop,
            stop_sequence: None,
            usage: ir::Usage {
                prompt_tokens: 10,
                completion_tokens: 5,
                cached_tokens: 2,
                cache_creation_tokens: 3,
                reasoning_tokens: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        let body = encode_response(&turn, "claude-x", "req1");
        assert_eq!(
            body.keys().collect::<Vec<_>>(),
            vec![
                "id",
                "type",
                "role",
                "model",
                "content",
                "stop_reason",
                "stop_sequence",
                "usage"
            ]
        );
        assert_eq!(body["id"], "msg_req1");
        assert_eq!(body["type"], "message");
        assert_eq!(body["role"], "assistant");
        assert_eq!(body["model"], "claude-x");
        assert_eq!(body["content"], json!([{"type": "text", "text": "hello"}]));
        assert_eq!(body["stop_reason"], "end_turn");
        assert_eq!(body["stop_sequence"], Value::Null);
        let u = &body["usage"];
        assert_eq!(
            (
                u["input_tokens"].clone(),
                u["output_tokens"].clone(),
                u["cache_read_input_tokens"].clone(),
                u["cache_creation_input_tokens"].clone()
            ),
            (json!(10), json!(5), json!(2), json!(3))
        );
        assert_eq!(u["output_tokens_details"], json!({}));
    }

    #[test]
    fn encode_response_stop_reason_vocabulary() {
        let mk = |sr: ir::StopReason| ir::AssistantTurn {
            stop_reason: sr,
            text: "x".into(),
            ..Default::default()
        };
        // A tool_call reason survives only when a call reached the client
        // (ir::translation::tool_call_finish_is_valid) — otherwise the encoder
        // downgrades it to end_turn, exactly like the Python.
        let with_call = |sr: ir::StopReason| ir::AssistantTurn {
            stop_reason: sr,
            text: "x".into(),
            tool_calls: vec![ir::ToolUsePart {
                id: "tu_1".into(),
                name: "lookup".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            encode_response(&mk(ir::StopReason::Length), "m", "r")["stop_reason"],
            "max_tokens"
        );
        assert_eq!(
            encode_response(&with_call(ir::StopReason::ToolCall), "m", "r")["stop_reason"],
            "tool_use"
        );
        assert_eq!(
            encode_response(&mk(ir::StopReason::ToolCall), "m", "r")["stop_reason"],
            "end_turn",
            "tool_call with no emitted call is downgraded"
        );
        assert_eq!(
            encode_response(&mk(ir::StopReason::ContentFilter), "m", "r")["stop_reason"],
            "refusal"
        );
        assert_eq!(
            encode_response(&mk(ir::StopReason::PauseTurn), "m", "r")["stop_reason"],
            "pause_turn"
        );
        assert_eq!(
            encode_response(&mk(ir::StopReason::StopSequence), "m", "r")["stop_reason"],
            "stop_sequence"
        );
        assert_eq!(
            encode_response(&mk(ir::StopReason::ContextWindowExceeded), "m", "r")["stop_reason"],
            "model_context_window_exceeded"
        );
        assert_eq!(
            encode_response(&mk(ir::StopReason::Compaction), "m", "r")["stop_reason"],
            "compaction"
        );
    }

    #[test]
    fn encode_response_usage_rebase_and_stop_sequence() {
        // Round 213: inclusive convention → exclusive.
        let turn = ir::AssistantTurn {
            text: "x".into(),
            stop_reason: ir::StopReason::Stop,
            stop_sequence: Some("\n\n".into()),
            usage: ir::Usage {
                prompt_tokens: 140,
                completion_tokens: 5,
                cached_tokens: 40,
                cached_in_prompt: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        let body = encode_response(&turn, "m", "r");
        assert_eq!(body["usage"]["input_tokens"], json!(100));
        assert_eq!(body["stop_sequence"], "\n\n");

        // The exclusive convention passes through verbatim.
        let turn = ir::AssistantTurn {
            usage: ir::Usage {
                prompt_tokens: 100,
                cached_tokens: 40,
                cached_in_prompt: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            encode_response(&turn, "m", "r")["usage"]["input_tokens"],
            json!(100)
        );
    }

    #[test]
    fn encode_response_thinking_blocks() {
        let turn = ir::AssistantTurn {
            text: "answer".into(),
            thinking: vec![
                ir::ThinkingPart {
                    text: "plan".into(),
                    signature: Some("sig1".into()),
                    ..Default::default()
                },
                ir::ThinkingPart {
                    text: String::new(),
                    block_type: ir::ThinkingBlockType::RedactedThinking,
                    data: Some("BLOB".into()),
                    ..Default::default()
                },
                ir::ThinkingPart {
                    text: "unsigned".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let body = encode_response(&turn, "m", "r");
        assert_eq!(
            body["content"],
            json!([
                {"type": "thinking", "thinking": "plan", "signature": "sig1"},
                {"type": "redacted_thinking", "data": "BLOB"},
                {"type": "thinking", "thinking": "unsigned"},
                {"type": "text", "text": "answer"},
            ])
        );
    }

    #[test]
    fn encode_response_tool_use_blocks() {
        let turn = ir::AssistantTurn {
            text: String::new(),
            stop_reason: ir::StopReason::ToolCall,
            tool_calls: vec![ir::ToolUsePart {
                id: "tu_1".into(),
                name: "get_weather".into(),
                args: map(json!({"city": "SF"})),
                ..Default::default()
            }],
            ..Default::default()
        };
        let body = encode_response(&turn, "m", "r");
        assert_eq!(
            body["content"],
            json!([{"type": "tool_use", "id": "tu_1", "name": "get_weather",
                    "input": {"city": "SF"}}])
        );
        assert_eq!(body["stop_reason"], "tool_use");
    }

    #[test]
    fn encode_response_builtin_suppressed_without_result() {
        // A1: no result block → the hosted call is suppressed entirely.
        let turn = ir::AssistantTurn {
            text: "I cannot search".into(),
            tool_calls: vec![ir::ToolUsePart {
                id: "srv_1".into(),
                name: "web_search".into(),
                args: map(json!({"query": "cats"})),
                builtin: Some("web_search".into()),
                block_type: ir::ToolUseBlockType::ServerToolUse,
                ..Default::default()
            }],
            ..Default::default()
        };
        let body = encode_response(&turn, "m", "r");
        assert_eq!(
            body["content"],
            json!([{"type": "text", "text": "I cannot search"}])
        );
        assert_eq!(body["stop_reason"], "end_turn", "no tool block → downgrade");
    }

    #[test]
    fn encode_response_builtin_with_result_emits_the_pair() {
        let turn = ir::AssistantTurn {
            stop_reason: ir::StopReason::ToolCall,
            tool_calls: vec![ir::ToolUsePart {
                id: "srv_1".into(),
                name: "web_search".into(),
                args: map(json!({"query": "cats"})),
                builtin: Some("web_search".into()),
                block_type: ir::ToolUseBlockType::ServerToolUse,
                ..Default::default()
            }],
            server_blocks: vec![json!({
                "type": "web_search_tool_result",
                "tool_use_id": "srv_1",
                "content": [{"type": "web_search_result", "url": "https://x"}]
            })],
            ..Default::default()
        };
        let body = encode_response(&turn, "m", "r");
        // The call, its result directly after it — and a hosted pair still
        // makes the turn a tool turn.
        assert_eq!(
            body["content"],
            json!([
                {"type": "server_tool_use", "id": "srv_1", "name": "web_search",
                 "input": {"query": "cats"}},
                {"type": "web_search_tool_result", "tool_use_id": "srv_1",
                 "content": [{"type": "web_search_result", "url": "https://x"}]},
            ])
        );
        assert_eq!(body["stop_reason"], "tool_use");
    }

    #[test]
    fn encode_response_leftover_results_still_belong() {
        // A result whose call the upstream never streamed is not dropped.
        let turn = ir::AssistantTurn {
            text: "hits below".into(),
            server_blocks: vec![json!({
                "type": "web_search_tool_result",
                "tool_use_id": "ghost_call",
                "content": []})],
            ..Default::default()
        };
        let body = encode_response(&turn, "m", "r");
        assert_eq!(body["content"].as_array().unwrap().len(), 2);
        assert_eq!(body["content"][1]["type"], "web_search_tool_result");
    }

    #[test]
    fn encode_response_empty_turn_emits_an_empty_text_block() {
        let body = encode_response(&ir::AssistantTurn::default(), "m", "r");
        assert_eq!(body["content"], json!([{"type": "text", "text": ""}]));
    }

    #[test]
    fn encode_response_reasoning_tokens_surface_in_details() {
        let turn = ir::AssistantTurn {
            usage: ir::Usage {
                reasoning_tokens: 15,
                ..Default::default()
            },
            ..Default::default()
        };
        let body = encode_response(&turn, "m", "r");
        assert_eq!(
            body["usage"]["output_tokens_details"],
            json!({"thinking_tokens": 15})
        );
    }

    // -- error_body -----------------------------------------------------------------

    #[test]
    fn error_body_maps_wiwis_etypes() {
        let cases = [
            ("authentication_error", "authentication_error"),
            ("permission_error", "permission_error"),
            ("rate_limit_error", "rate_limit_error"),
            ("invalid_request_error", "invalid_request_error"),
            ("not_found_error", "not_found_error"),
            ("api_error", "api_error"),
            ("service_unavailable", "overloaded_error"),
            ("overloaded_error", "overloaded_error"),
            ("billing_error", "billing_error"),
            ("invalid_tool_use", "invalid_tool_use"),
            ("request_too_large", "request_too_large"),
            ("timeout_error", "timeout_error"),
            ("api_connection_error", "api_error"),
            ("timeout", "timeout_error"),
            ("budget_exceeded", "permission_error"),
            ("context_window_exceeded", "invalid_request_error"),
            ("content_policy_violation", "invalid_request_error"),
        ];
        for (etype, want) in cases {
            let body = error_body(0, etype, "boom", "");
            assert_eq!(body["error"]["type"], want, "etype {etype}");
            assert_eq!(body["error"]["message"], "boom");
            assert_eq!(body["type"], "error");
        }
        // A recognized etype WINS over the status (a budget_exceeded arrives
        // as a 402 and must stay permission_error).
        let body = error_body(402, "budget_exceeded", "x", "");
        assert_eq!(body["error"]["type"], "permission_error");
    }

    #[test]
    fn error_body_status_fallback_for_unknown_etypes() {
        // AUDIT #476/#484: 529 is the overload signal; 504 is a timeout.
        assert_eq!(
            error_body(529, "NeverSeenBefore", "x", "")["error"]["type"],
            "overloaded_error"
        );
        assert_eq!(
            error_body(504, "NeverSeenBefore", "x", "")["error"]["type"],
            "timeout_error"
        );
        assert_eq!(
            error_body(404, "junk", "x", "")["error"]["type"],
            "not_found_error"
        );
        assert_eq!(
            error_body(413, "junk", "x", "")["error"]["type"],
            "request_too_large"
        );
        assert_eq!(
            error_body(429, "junk", "x", "")["error"]["type"],
            "rate_limit_error"
        );
        assert_eq!(
            error_body(400, "junk", "x", "")["error"]["type"],
            "invalid_request_error"
        );
        assert_eq!(
            error_body(401, "junk", "x", "")["error"]["type"],
            "authentication_error"
        );
        assert_eq!(
            error_body(403, "junk", "x", "")["error"]["type"],
            "permission_error"
        );
        assert_eq!(
            error_body(500, "junk", "x", "")["error"]["type"],
            "api_error"
        );
    }

    #[test]
    fn error_body_echoes_the_request_id_when_given() {
        assert!(error_body(500, "api_error", "x", "")
            .get("request_id")
            .is_none());
        let body = error_body(500, "api_error", "x", "req_abc");
        assert_eq!(body["request_id"], "req_abc");
        // Key order: type, error, request_id.
        assert_eq!(
            body.keys().collect::<Vec<_>>(),
            vec!["type", "error", "request_id"]
        );
    }

    // -- shared helpers -----------------------------------------------------------

    #[test]
    fn stop_reason_out_falls_back_to_end_turn() {
        assert_eq!(stop_reason_out("stop"), "end_turn");
        assert_eq!(stop_reason_out("junk_future_reason"), "end_turn");
    }

    #[test]
    fn py_truthy_matches_python_semantics() {
        assert!(!py_truthy(&json!(null)));
        assert!(!py_truthy(&json!(false)));
        assert!(!py_truthy(&json!(0)));
        assert!(!py_truthy(&json!("")));
        assert!(!py_truthy(&json!([])));
        assert!(!py_truthy(&json!({})));
        assert!(py_truthy(&json!(true)));
        assert!(py_truthy(&json!(1)));
        assert!(py_truthy(&json!("x")));
        assert!(py_truthy(&json!([0])));
        assert!(py_truthy(&json!({"a": 1})));
    }

    #[test]
    fn coerce_int_ladder_accepts_digit_strings_and_whole_floats() {
        assert_eq!(coerce_int_ladder(&json!(77)), Some(77));
        assert_eq!(coerce_int_ladder(&json!("77")), Some(77));
        assert_eq!(coerce_int_ladder(&json!(" 77 ")), Some(77));
        assert_eq!(coerce_int_ladder(&json!(2048.0)), Some(2048));
        assert_eq!(coerce_int_ladder(&json!(2048.5)), None);
        assert_eq!(coerce_int_ladder(&json!(true)), None);
        assert_eq!(coerce_int_ladder(&json!("abc")), None);
        assert_eq!(
            coerce_int_ladder(&json!("-5")),
            None,
            "a minus sign is not a digit string"
        );
        assert_eq!(coerce_int_ladder(&json!(null)), None);
    }

    #[test]
    fn typed_passthrough_is_filtered_and_valid_values_ride() {
        let req = decode(json!({
            "model": "m",
            "messages": [],
            "max_tokens": 16,
            "service_tier": 1,
            "speed": 2,
            "metadata": {"a": 1},
            "cache_control": [],
            "container": 7,
            "context_management": [],
            "mcp_servers": {},
            "fallbacks": {}
        }))
        .unwrap();
        assert!(req.extras.is_empty(), "{:?}", req.extras);

        let req = decode(json!({
            "model": "m",
            "messages": [],
            "max_tokens": 16,
            "service_tier": "standard",
            "speed": "fast",
            "metadata": {"a": "b"},
            "cache_control": {},
            "container": {"id": "c1"},
            "context_management": {},
            "mcp_servers": [],
            "fallbacks": ["default"]
        }))
        .unwrap();
        for field in [
            "service_tier",
            "speed",
            "metadata",
            "cache_control",
            "container",
            "context_management",
            "mcp_servers",
            "fallbacks",
        ] {
            assert!(req.extras.contains_key(field), "{field}");
        }
        // The two alternative spellings the wire also defines.
        let req = decode(json!({
            "model": "m", "messages": [], "max_tokens": 16,
            "container": "c1", "fallbacks": "default"
        }))
        .unwrap();
        assert_eq!(req.extras.get("container"), Some(&json!("c1")));
        assert_eq!(req.extras.get("fallbacks"), Some(&json!("default")));
    }

    #[test]
    fn output_token_cap_has_a_range() {
        let err = decode(json!({"model": "m", "messages": [], "max_tokens": -1})).unwrap_err();
        assert!(err.0.contains("must not be negative"), "{}", err.0);
        let err = decode(json!({
            "model": "m", "messages": [], "max_tokens": 2147483648i64
        }))
        .unwrap_err();
        assert!(err.0.contains("must be no greater than"), "{}", err.0);
        let req = decode(json!({"model": "m", "messages": [], "max_tokens": 0})).unwrap();
        assert_eq!(req.gen_params.max_tokens, Some(0));
    }

    #[test]
    fn stream_error_type_agrees_with_error_body_on_status() {
        for status in [400, 403, 429, 504, 529] {
            let d = dl::StreamError {
                message: "x".into(),
                etype: Some("something_new".into()),
                status: Some(status),
                kind: "unknown".into(),
            };
            assert_eq!(
                stream_error_type(&d),
                error_body(status, "something_new", "x", "r")["error"]["type"]
                    .as_str()
                    .unwrap()
            );
        }
        let unknown = dl::StreamError {
            message: "x".into(),
            etype: Some("FreeTierError".into()),
            status: None,
            kind: "unknown".into(),
        };
        assert_eq!(stream_error_type(&unknown), "FreeTierError");
    }

    #[test]
    fn empty_thinking_delta_does_not_open_a_block() {
        let mut enc = AnthropicStreamEncoder::new("m", "r");
        enc.feed(&dl::IRStreamDelta::StreamStart(dl::StreamStart {
            model: "m".into(),
            ..Default::default()
        }))
        .unwrap();
        assert!(enc
            .feed(&dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                ..Default::default()
            }))
            .is_none());
        assert!(enc.explain().starts_with("open=none"));
    }

    #[test]
    fn deferred_signature_entries_count_toward_cap() {
        let mut enc = AnthropicStreamEncoder::new("m", "r");
        let _ = enc.feed(&open(0, "id", "f"));
        let big = "s".repeat(10_000);
        for _ in 0..40 {
            let _ = enc.feed(&dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: "".into(),
                signature: Some(big.clone()),
                ..Default::default()
            }));
        }
        assert!(enc.deferred_chars <= MAX_DEFERRED_CHARS);
        assert!(enc.deferred.len() <= MAX_DEFERRED_CHARS / big.len() + 1);
    }

    #[test]
    fn decode_null_messages_and_tools_are_treated_as_absent() {
        // Python `if raw_messages is not None and not isinstance(...)` —
        // an explicit JSON null is the same as a missing key.
        let req = decode(json!({"model": "m", "messages": null, "tools": null})).unwrap();
        assert!(req.messages.is_empty());
        assert!(req.tools.is_empty());
        assert!(decode(json!({"model": "m", "messages": "x"})).is_err());
        assert!(decode(json!({"model": "m", "tools": {}})).is_err());
    }

    #[test]
    fn decode_tool_with_null_type_decodes_as_function_tool() {
        // anthropic_messages.py `ttype = t.get("type")` is None for explicit
        // null; `ttype is not None` is False so the function branch runs.
        let req = decode(json!({
            "model": "m",
            "tools": [
                {"type": null, "name": "f", "input_schema": {"type": "object"}},
                {"type": [], "name": "junk"}
            ]
        }))
        .unwrap();
        assert_eq!(req.tools.len(), 1);
        assert_eq!(req.tools[0].name, "f");
        assert!(req.tools[0].builtin.is_none());
    }

    #[test]
    fn decode_max_tokens_huge_digit_string_is_refused_not_dropped() {
        // Python int() is arbitrary-precision: an oversized digit string
        // still reaches check_output_cap and 400s rather than dropping the cap.
        let err = decode(json!({"model": "m", "max_tokens": "999999999999999999999999"}));
        assert!(err.is_err());
        assert!(err.unwrap_err().to_string().contains("max_tokens"));
        assert!(decode(json!({"model": "m", "max_tokens": "2147483648"})).is_err());
        let ok = decode(json!({"model": "m", "max_tokens": "2147483647"})).unwrap();
        assert_eq!(ok.gen_params.max_tokens, Some(2147483647));
    }

    #[test]
    fn decode_huge_budget_string_keeps_enabled_mode_and_xhigh_effort() {
        let digits = "9".repeat(401);
        let req = decode(json!({
            "model": "m",
            "thinking": {"type": "enabled", "budget_tokens": digits}
        }))
        .unwrap();
        assert_eq!(req.gen_params.thinking_type.as_deref(), Some("enabled"));
        assert_eq!(req.gen_params.thinking_budget, Some(i64::MAX));
        assert_eq!(
            req.gen_params.effective_reasoning_effort().as_deref(),
            Some("xhigh")
        );
    }

    #[test]
    fn decode_anthropic_tool_family_bare_stems_canonicalize() {
        let req = decode(json!({
            "model": "m",
            "tools": [
                {"type": "tool_search_tool_bm25"},
                {"type": "tool_search_tool_regex"}
            ]
        }))
        .unwrap();
        assert_eq!(req.tools[0].builtin.as_deref(), Some("tool_search_bm25"));
        assert_eq!(req.tools[1].builtin.as_deref(), Some("tool_search_regex"));
        assert!(req.tools[0]
            .builtin_config
            .as_ref()
            .is_none_or(|c| c.get(bt::WIRE_TYPE_KEY).is_none()));
    }

    #[test]
    fn decode_block_text_fallbacks_use_stdlib_json_dumps_format() {
        let req = decode(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "tool_reference", "tool_name": "é😀"},
                {"type": "tool_result", "tool_use_id": "u1", "content": [
                    {"type": "tool_reference", "name": "x"}
                ]},
                {"type": "tool_result", "tool_use_id": "u2", "content": {
                    "a": 1, "b": [1e-7, 2.0, true]
                }}
            ]}]
        }))
        .unwrap();
        let texts: Vec<&str> = req.messages[0]
            .parts
            .iter()
            .filter_map(|p| match p {
                ir::Part::Text(t) => Some(t.text.as_str()),
                ir::Part::ToolResult(t) => Some(t.content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            vec![
                r#"{"tool_name": "\u00e9\ud83d\ude00"}"#,
                r#"[{"type": "tool_reference", "name": "x"}]"#,
                r#"{"a": 1, "b": [1e-07, 2.0, true]}"#,
            ]
        );
    }

    #[test]
    fn encode_response_omits_empty_string_thinking_signature() {
        let mut turn = ir::AssistantTurn::default();
        turn.thinking.push(ir::ThinkingPart {
            text: "t".into(),
            signature: Some(String::new()),
            ..Default::default()
        });
        let out = encode_response(&turn, "m", "r");
        let block = &out["content"][0];
        assert_eq!(block["type"], json!("thinking"));
        assert!(block.get("signature").is_none());
    }

    #[test]
    fn encode_response_repeated_builtin_call_id_still_emits_second_call() {
        // Python snapshots `_result_ids` before popping `_blocks_by_call`.
        let mut turn = ir::AssistantTurn {
            stop_reason: ir::StopReason::ToolCall,
            ..Default::default()
        };
        for bt in [
            ir::ToolUseBlockType::ServerToolUse,
            ir::ToolUseBlockType::ServerToolUse,
        ] {
            turn.tool_calls.push(ir::ToolUsePart {
                id: "t0".into(),
                name: "web_search".into(),
                builtin: Some("web_search".into()),
                block_type: bt,
                ..Default::default()
            });
        }
        turn.server_blocks.push(json!({
            "type": "web_search_tool_result", "tool_use_id": "t0"
        }));
        let out = encode_response(&turn, "m", "r");
        let types: Vec<&str> = out["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            types,
            vec![
                "server_tool_use",
                "web_search_tool_result",
                "server_tool_use"
            ]
        );
    }

    #[test]
    fn stream_empty_string_signature_never_emits_or_splits_thinking() {
        let th = |text: &str, sig: Option<&str>| {
            dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: text.into(),
                signature: sig.map(String::from),
                ..Default::default()
            })
        };
        let frames = run_stream(&[
            th("a", Some("")),
            th("b", None),
            // A deferred thinking entry carrying sig="" behind a tool also
            // must not stamp an empty signature_delta on flush.
            open(0, "t0", "f"),
            th("c", Some("")),
            dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
        ]);
        assert!(
            !frames.iter().any(|(ev, d)| ev == "content_block_delta"
                && d["delta"]["type"] == json!("signature_delta")),
            "unexpected signature_delta: {frames:?}"
        );
        assert_eq!(
            block_trace(&frames),
            vec![
                "OPEN 0 thinking",
                "DELTA 0 thinking_delta",
                "DELTA 0 thinking_delta",
                "CLOSE 0",
                "OPEN 1 tool_use",
                "CLOSE 1",
                "OPEN 2 thinking",
                "DELTA 2 thinking_delta",
                "CLOSE 2",
            ]
        );
    }

    #[test]
    fn stream_open_tool_sibling_selection_uses_insertion_order() {
        // Python `next(iter(self._tool_blocks))` after closing tool 8 from
        // insertion-ordered {5, 2, 8} picks 5 (not the smallest key, 2).
        let mut enc = AnthropicStreamEncoder::new("m", "r");
        let mut raw = Vec::new();
        for idx in [5, 2, 8] {
            raw.extend(
                enc.feed(&open(idx, &format!("t{idx}"), "f"))
                    .unwrap_or_default(),
            );
        }
        raw.extend(
            enc.feed(&dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                index: 8,
            }))
            .unwrap_or_default(),
        );
        assert_eq!(enc.open_tool, Some(5));
        raw.extend(
            enc.feed(&dl::IRStreamDelta::StreamError(dl::StreamError {
                message: "boom".into(),
                status: Some(500),
                ..Default::default()
            }))
            .unwrap_or_default(),
        );
        let evs = events(&raw);
        let stops: Vec<i64> = evs
            .iter()
            .filter(|(e, _)| e == "content_block_stop")
            .map(|(_, d)| d["index"].as_i64().unwrap())
            .collect();
        // Last 3 stops: closed tool 8 (idx 2), then tool 5 (block idx 0),
        // then remaining tool 2 (block idx 1).
        assert_eq!(&stops[stops.len() - 3..], &[2, 0, 1]);
    }

    #[test]
    fn deferred_cap_counts_chars_and_trims_char_tail() {
        let mut enc = AnthropicStreamEncoder::new("m", "r");
        let _ = enc.feed(&open(0, "t0", "f"));
        let n = 270_000;
        let _ = enc.feed(&dl::IRStreamDelta::TextDelta(dl::TextDelta {
            text: "😀".repeat(n),
        }));
        assert_eq!(enc.deferred_chars, MAX_DEFERRED_CHARS);
        assert_eq!(enc.explain(), format!("open=tool tool_calls=1 open_tools=[0] deferred=1item/{MAX_DEFERRED_CHARS}ch usage=none"));
        let out = enc
            .feed(&dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                index: 0,
            }))
            .unwrap();
        let evs = events(&out);
        let text_deltas: Vec<&Value> = evs
            .iter()
            .filter(|(e, d)| {
                e == "content_block_delta" && d["delta"]["type"] == json!("text_delta")
            })
            .map(|(_, d)| &d["delta"]["text"])
            .collect();
        assert_eq!(text_deltas.len(), 1);
        assert_eq!(
            text_deltas[0].as_str().unwrap().chars().count(),
            MAX_DEFERRED_CHARS
        );
    }
}
