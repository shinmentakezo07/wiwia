//! Port of `wiwi/providers/anthropic_adapter.py` — the Anthropic Messages
//! adapter: encode to the Messages wire, decode responses and fold SSE events.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::builtin_tools as bt;
use wiwi_streaming::deltas as dl;

use crate::base::{
    as_dict, as_list, as_str, unhonoured_platform_params, ProviderAdapter, ProviderKeyRef,
    WarningChannel,
};

fn token_count(value: Option<&Value>) -> i64 {
    value.and_then(ir::coerce_int).unwrap_or(0)
}

pub const DEFAULT_MAX_TOKENS: i64 = 4096;
pub const MIN_THINKING_BUDGET: i64 = 1024;
pub const DEFAULT_PROMPT_CACHE_MIN_TOKENS: i64 = 1024;

const ANTHROPIC_STANDARD: &[&str] = &[
    "service_tier",
    "speed",
    "metadata",
    "mcp_servers",
    "container",
    "context_management",
    "fallbacks",
    "cache_control",
];

const JSON_ONLY_INSTRUCTION: &str = "Respond with a single valid JSON object and nothing else — no prose, no markdown code fences, no commentary before or after the JSON.";

/// Port of `_STOP_REASON_IN` — Anthropic stop_reason → IR StopReason.
pub fn stop_reason_in(raw: Option<&str>) -> ir::StopReason {
    match raw.unwrap_or("") {
        "max_tokens" => ir::StopReason::Length,
        "tool_use" => ir::StopReason::ToolCall,
        "stop_sequence" => ir::StopReason::StopSequence,
        "refusal" => ir::StopReason::ContentFilter,
        "pause_turn" => ir::StopReason::PauseTurn,
        "model_context_window_exceeded" => ir::StopReason::ContextWindowExceeded,
        "compaction" => ir::StopReason::Compaction,
        _ => ir::StopReason::Stop,
    }
}

/// The Python's `str | list[dict] | None` system return.
#[derive(Debug, Clone, Default)]
pub enum System {
    #[default]
    None,
    Text(String),
    Blocks(Vec<Value>),
}

/// Port of `_system_blocks_or_text`.
pub fn system_blocks_or_text(messages: &[ir::Message]) -> System {
    let mut text_parts: Vec<&ir::TextPart> = Vec::new();
    for m in messages {
        if m.role != ir::Role::System {
            break;
        }
        for p in &m.parts {
            if let ir::Part::Text(t) = p {
                if !t.text.is_empty() {
                    text_parts.push(t);
                }
            }
        }
    }
    if text_parts.is_empty() {
        return System::None;
    }
    if text_parts
        .iter()
        .any(|p| truthy_cc(&p.cache_control).is_some())
    {
        let blocks = text_parts
            .iter()
            .map(|p| {
                let mut b = Map::new();
                b.insert("type".to_string(), json!("text"));
                b.insert("text".to_string(), json!(p.text));
                if let Some(cc) = truthy_cc(&p.cache_control) {
                    b.insert("cache_control".to_string(), Value::Object(cc.clone()));
                }
                Value::Object(b)
            })
            .collect();
        return System::Blocks(blocks);
    }
    System::Text(
        text_parts
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn json_schema_instruction(schema: Option<&Map<String, Value>>) -> String {
    let Some(schema) = schema.filter(|s| !s.is_empty()) else {
        return JSON_ONLY_INSTRUCTION.to_string();
    };
    match serde_json::to_string(schema) {
        Ok(rendered) => format!(
            "{JSON_ONLY_INSTRUCTION} The JSON object must conform to this JSON Schema:\n{rendered}"
        ),
        Err(_) => JSON_ONLY_INSTRUCTION.to_string(),
    }
}

/// Port of `_with_response_format_instruction`.
pub fn with_response_format_instruction(
    system: System,
    response_format: Option<&ir::ResponseFormat>,
) -> System {
    let Some(rf) = response_format else {
        return system;
    };
    let instruction = match rf {
        ir::ResponseFormat::Text => return system,
        ir::ResponseFormat::JsonObject => JSON_ONLY_INSTRUCTION.to_string(),
        ir::ResponseFormat::JsonSchema { json_schema, .. } => {
            json_schema_instruction(Some(json_schema))
        }
    };
    match system {
        System::None => System::Text(instruction),
        System::Text(s) => System::Text(format!("{s}\n{instruction}")),
        System::Blocks(mut blocks) => {
            blocks.push(json!({"type": "text", "text": instruction}));
            System::Blocks(blocks)
        }
    }
}

/// Python `if p.cache_control:` truthiness: an empty `{}` marker is falsy.
fn truthy_cc(cc: &ir::CacheControl) -> Option<&Map<String, Value>> {
    cc.as_ref().filter(|m| !m.is_empty())
}

fn prefix_token_estimate(req: &ir::Request) -> i64 {
    let mut chars: i64 = 0;
    for t in &req.tools {
        chars += t.name.chars().count() as i64;
        chars += t.description.chars().count() as i64;
        if let Ok(rendered) =
            serde_json::to_string(&Value::Object(t.parameters_json_schema.clone()))
        {
            // Python: len(orjson.dumps(...)) — the UTF-8 BYTE length of the
            // serialized schema, not the character count.
            chars += rendered.len() as i64;
        }
    }
    for m in &req.messages {
        if m.role != ir::Role::System {
            continue;
        }
        for p in &m.parts {
            if let ir::Part::Text(t) = p {
                chars += t.text.chars().count() as i64;
            }
        }
    }
    (chars / 4).max(1)
}

fn count_breakpoints(req: &ir::Request) -> usize {
    let mut n = 0;
    n += req
        .tools
        .iter()
        .filter(|t| truthy_cc(&t.cache_control).is_some())
        .count();
    for m in &req.messages {
        for p in &m.parts {
            let cc = match p {
                ir::Part::Text(t) => truthy_cc(&t.cache_control).is_some(),
                ir::Part::Image(i) => truthy_cc(&i.cache_control).is_some(),
                ir::Part::ToolUse(t) => truthy_cc(&t.cache_control).is_some(),
                ir::Part::ToolResult(t) => truthy_cc(&t.cache_control).is_some(),
                ir::Part::Document(d) => truthy_cc(&d.cache_control).is_some(),
                _ => false,
            };
            if cc {
                n += 1;
            }
        }
    }
    n
}

fn image_block(img: &ir::ImagePart) -> Value {
    let source = if let Some(fid) = img.file_id.as_ref().filter(|f| !f.is_empty()) {
        json!({"type": "file", "file_id": fid})
    } else if let Some(url) = img.url.as_ref().filter(|u| !u.is_empty()) {
        json!({"type": "url", "url": url})
    } else {
        json!({"type": "base64", "media_type": img.mime, "data": img.b64})
    };
    let mut blk = Map::new();
    blk.insert("type".to_string(), json!("image"));
    blk.insert("source".to_string(), source);
    if let Some(cc) = truthy_cc(&img.cache_control) {
        blk.insert("cache_control".to_string(), Value::Object(cc.clone()));
    }
    Value::Object(blk)
}

/// Port of `_flatten_extra_blocks` — the string the Anthropic decoder left in
/// `content` when a result carried no text blocks. Mirrors stdlib
/// `json.dumps(others)` (default separators and `ensure_ascii=True`).
fn flatten_extra_blocks(p: &ir::ToolResultPart) -> String {
    let others: Vec<&Value> = p
        .extra_blocks
        .iter()
        .filter(|b| match b {
            Value::Object(o) => !matches!(
                o.get("type").and_then(Value::as_str),
                Some("image" | "input_image")
            ),
            _ => false,
        })
        .collect();
    if others.is_empty() {
        String::new()
    } else {
        py_json_dumps_slice(&others, true)
    }
}

/// Python stdlib `json.dumps` on a list, matching `", "` / `": "` separators
/// and the requested `ensure_ascii` flag (the same rendering `wiwi-wire`'s
/// `anthropic_messages` uses for `content`).
fn py_json_dumps_slice(items: &[&Value], ensure_ascii: bool) -> String {
    let mut out = String::from("[");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write_py_json(item, ensure_ascii, &mut out);
    }
    out.push(']');
    out
}

fn write_py_json(v: &Value, ensure_ascii: bool, out: &mut String) {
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
        Value::String(s) => write_py_json_str(s, ensure_ascii, out),
        Value::Array(a) => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json(item, ensure_ascii, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, val)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json_str(k, ensure_ascii, out);
                out.push_str(": ");
                write_py_json(val, ensure_ascii, out);
            }
            out.push('}');
        }
    }
}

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

fn write_py_json_str(s: &str, ensure_ascii: bool, out: &mut String) {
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
            c if ensure_ascii && (' '..='~').contains(&c) => out.push(c),
            c if !ensure_ascii && (c as u32) >= 0x20 => out.push(c),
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

fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Port of `AnthropicAdapter`.
#[derive(Debug, Default)]
pub struct AnthropicAdapter {
    pub warnings: Vec<String>,
    tool_indices: HashSet<i64>,
    /// tool_use id → tool name, so a server tool's RESULT block (which names
    /// only the id) can be tagged with the canonical builtin of its call.
    tool_names_by_id: HashMap<String, String>,
    pending_prompt: i64,
    pending_cached: i64,
    pending_cache_creation: i64,
}

impl AnthropicAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    fn should_inject(
        &self,
        req: &ir::Request,
        params: &Map<String, Value>,
        body: Option<&Map<String, Value>>,
    ) -> bool {
        if !params.get("prompt_cache").map(py_truthy).unwrap_or(false) {
            return false;
        }
        if count_breakpoints(req) > 0
            || body
                .map(|b| b.contains_key("cache_control"))
                .unwrap_or(false)
        {
            return false;
        }
        // Python: `if not isinstance(min_tokens, int) or min_tokens <= 0` —
        // floats (even whole floats like 2048.0) fall back to the default.
        let min_tokens = match params.get("prompt_cache_min_tokens") {
            Some(Value::Bool(true)) => 1,
            Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n
                .as_i64()
                .filter(|&n| n > 0)
                .unwrap_or(DEFAULT_PROMPT_CACHE_MIN_TOKENS),
            _ => DEFAULT_PROMPT_CACHE_MIN_TOKENS,
        };
        prefix_token_estimate(req) >= min_tokens
    }

    fn inject_cache_breakpoints(
        &self,
        req: &ir::Request,
        body: &mut Map<String, Value>,
        params: &Map<String, Value>,
    ) {
        if !self.should_inject(req, params, Some(body)) {
            return;
        }
        if let Some(Value::Array(system)) = body.get_mut("system") {
            let mut idx = system.len() as i64 - 1;
            if idx > 0 {
                let is_instruction = system
                    .get(idx as usize)
                    .and_then(|v| v.get("text"))
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.contains(JSON_ONLY_INSTRUCTION));
                if is_instruction {
                    idx -= 1;
                }
            }
            if idx >= 0 {
                if let Some(slot) = system.get_mut(idx as usize).and_then(Value::as_object_mut) {
                    if !slot.get("cache_control").map(py_truthy).unwrap_or(false) {
                        slot.insert("cache_control".to_string(), json!({"type": "ephemeral"}));
                    }
                }
            }
        }
        if let Some(Value::Array(tools)) = body.get_mut("tools") {
            if let Some(last) = tools.last_mut().and_then(Value::as_object_mut) {
                if !last.get("cache_control").map(py_truthy).unwrap_or(false) {
                    last.insert("cache_control".to_string(), json!({"type": "ephemeral"}));
                }
            }
        }
    }
}

impl WarningChannel for AnthropicAdapter {
    fn translation_warnings(&mut self) -> &mut Vec<String> {
        &mut self.warnings
    }
}

impl ProviderAdapter for AnthropicAdapter {
    fn provider_type(&self) -> &'static str {
        "anthropic"
    }

    fn speaks_messages(&self, _model_id: &str) -> bool {
        true
    }

    fn headers(&self, key: &ProviderKeyRef) -> HashMap<String, String> {
        let mut h = HashMap::new();
        h.insert("x-api-key".to_string(), key.secret.clone());
        h.insert("anthropic-version".to_string(), "2023-06-01".to_string());
        h
    }

    fn build_url(&self, base_url: &str, _model_id: &str, _stream: bool) -> String {
        format!("{}/messages", base_url.trim_end_matches('/'))
    }

    fn encode_request(
        &mut self,
        req: &ir::Request,
        model_id: &str,
        deployment_params: &Map<String, Value>,
    ) -> Map<String, Value> {
        let g = &req.gen_params;
        let mut system = system_blocks_or_text(&req.messages);
        // Force block form up front when injecting, so the JSON-output
        // instruction lands in its own trailing block.
        if matches!(system, System::Text(_)) && self.should_inject(req, deployment_params, None) {
            if let System::Text(text) = &system {
                system = System::Blocks(vec![json!({"type": "text", "text": text})]);
            }
        }

        // Pairing gate: hosted calls are legal on the wire only with a result
        // naming the same id.
        let hosted_calls = |m: &ir::Message| -> HashSet<String> {
            m.parts
                .iter()
                .filter_map(|p| match p {
                    ir::Part::ToolUse(t) if t.builtin.is_some() => Some(t.id.clone()),
                    _ => None,
                })
                .collect()
        };
        let mut paired_hosted: HashSet<String> = HashSet::new();
        for m in &req.messages {
            let hosted = hosted_calls(m);
            for p in &m.parts {
                if let ir::Part::ToolResult(r) = p {
                    if r.block_type != "tool_result" && hosted.contains(&r.tool_use_id) {
                        paired_hosted.insert(r.tool_use_id.clone());
                    }
                }
            }
        }
        for i in 0..req.messages.len().saturating_sub(1) {
            let mcp_calls: HashSet<String> = req.messages[i]
                .parts
                .iter()
                .filter_map(|p| match p {
                    ir::Part::ToolUse(t)
                        if t.builtin.is_some()
                            && t.block_type == ir::ToolUseBlockType::McpToolUse =>
                    {
                        Some(t.id.clone())
                    }
                    _ => None,
                })
                .collect();
            if mcp_calls.is_empty() {
                continue;
            }
            for p in &req.messages[i + 1].parts {
                if let ir::Part::ToolResult(r) = p {
                    if r.block_type == "mcp_tool_result" && mcp_calls.contains(&r.tool_use_id) {
                        paired_hosted.insert(r.tool_use_id.clone());
                    }
                }
            }
        }

        let mut msgs: Vec<Value> = Vec::new();
        let mut seen_non_system = false;
        for m in &req.messages {
            if m.role == ir::Role::System && !seen_non_system {
                continue;
            }
            seen_non_system = true;
            let mut blocks: Vec<Value> = Vec::new();
            for p in &m.parts {
                match p {
                    ir::Part::Text(t) => {
                        if t.text.is_empty() {
                            continue;
                        }
                        let mut b = Map::new();
                        b.insert("type".to_string(), json!("text"));
                        b.insert("text".to_string(), json!(t.text));
                        if let Some(cc) = truthy_cc(&t.cache_control) {
                            b.insert("cache_control".to_string(), Value::Object(cc.clone()));
                        }
                        blocks.push(Value::Object(b));
                    }
                    ir::Part::Image(img) => blocks.push(image_block(img)),
                    ir::Part::Document(d) => {
                        let mut doc = Map::new();
                        doc.insert("type".to_string(), json!("document"));
                        let source = if let Some(fid) = d.file_id.as_ref().filter(|f| !f.is_empty())
                        {
                            json!({"type": "file", "file_id": fid})
                        } else if let Some(url) = d.url.as_ref().filter(|u| !u.is_empty()) {
                            json!({"type": "url", "url": url})
                        } else {
                            json!({"type": "base64", "media_type": d.mime, "data": d.b64})
                        };
                        doc.insert("source".to_string(), source);
                        if let Some(name) = d.name.as_ref().filter(|n| !n.is_empty()) {
                            doc.insert("title".to_string(), json!(name));
                        }
                        if let Some(context) = d.context.as_ref().filter(|c| !c.is_empty()) {
                            doc.insert("context".to_string(), json!(context));
                        }
                        if let Some(cc) = truthy_cc(&d.cache_control) {
                            doc.insert("cache_control".to_string(), Value::Object(cc.clone()));
                        }
                        blocks.push(Value::Object(doc));
                    }
                    ir::Part::Audio(_) => {
                        self.warn(
                            "an audio attachment was dropped: the Messages API \
                             has no audio content block",
                        );
                    }
                    ir::Part::ToolUse(t) => {
                        if t.builtin.is_some() && !paired_hosted.contains(&t.id) {
                            self.warn(
                                "an unpaired provider-hosted call was dropped: \
                                 Anthropic rejects an unpaired server_tool_use \
                                 in replayed history",
                            );
                            continue;
                        }
                        // Python: `p.block_type or ...` — `ToolUsePart.block_type`
                        // is always non-empty (`__post_init__`), so the original
                        // block type is replayed verbatim.
                        let utype = t.block_type.as_str();
                        let mut ub = Map::new();
                        ub.insert("type".to_string(), json!(utype));
                        ub.insert("id".to_string(), json!(t.id));
                        ub.insert("name".to_string(), json!(t.name));
                        ub.insert("input".to_string(), Value::Object(t.args.clone()));
                        if let Some(cc) = truthy_cc(&t.cache_control) {
                            ub.insert("cache_control".to_string(), Value::Object(cc.clone()));
                        }
                        blocks.push(Value::Object(ub));
                    }
                    ir::Part::ToolResult(r) => {
                        // Mirror `ToolResultPart.__post_init__`'s degrade rule.
                        let btype = if r.block_type == "tool_result"
                            || r.block_type.ends_with("_tool_result")
                        {
                            r.block_type.as_str()
                        } else {
                            "tool_result"
                        };
                        if btype != "tool_result" && !paired_hosted.contains(&r.tool_use_id) {
                            let mut kept = false;
                            if !r.content.is_empty() {
                                blocks.push(json!({"type": "text", "text": r.content}));
                                kept = true;
                            }
                            for img in &r.images {
                                blocks.push(image_block(img));
                                kept = true;
                            }
                            if !r.extra_blocks.is_empty() {
                                // Python: json.dumps(p.extra_blocks, ensure_ascii=False).
                                let refs: Vec<&Value> = r.extra_blocks.iter().collect();
                                blocks.push(json!({
                                    "type": "text",
                                    "text": py_json_dumps_slice(&refs, false),
                                }));
                                kept = true;
                            }
                            if kept {
                                self.warn(
                                    "an unpaired provider-hosted tool result was \
                                     kept as text: Anthropic rejects it without a \
                                     call in the history",
                                );
                            }
                            continue;
                        }
                        let mut result = Map::new();
                        result.insert("type".to_string(), json!(btype));
                        result.insert("tool_use_id".to_string(), json!(r.tool_use_id));
                        result.insert("content".to_string(), json!(r.content));
                        if r.is_error {
                            result.insert("is_error".to_string(), json!(true));
                        }
                        if let Some(cc) = truthy_cc(&r.cache_control) {
                            result.insert("cache_control".to_string(), Value::Object(cc.clone()));
                        }
                        if !r.images.is_empty() || !r.extra_blocks.is_empty() {
                            let mut content_blocks: Vec<Value> = Vec::new();
                            if !r.content.is_empty() && r.content != flatten_extra_blocks(r) {
                                content_blocks.push(json!({"type": "text", "text": r.content}));
                            }
                            for img in &r.images {
                                content_blocks.push(image_block(img));
                            }
                            content_blocks.extend(r.extra_blocks.iter().cloned());
                            result.insert("content".to_string(), Value::Array(content_blocks));
                        }
                        blocks.push(Value::Object(result));
                    }
                    ir::Part::Thinking(t) => {
                        if t.block_type == ir::ThinkingBlockType::RedactedThinking {
                            if let Some(data) = t.data.as_ref() {
                                // Python: `p.block_type == "redacted_thinking"
                                // and p.data is not None` — an empty string is
                                // replayed verbatim too.
                                blocks.push(json!({
                                    "type": "redacted_thinking",
                                    "data": data,
                                }));
                                continue;
                            }
                        }
                        if t.signature.as_deref().unwrap_or("").is_empty() {
                            // An unsigned thinking block is a guaranteed 400 on
                            // replay; drop it and tell the caller (AUDIT #500).
                            self.warn(
                                "an unsigned thinking block was dropped: this \
                                 provider requires a signed thinking block on \
                                 replay, and the source did not carry one",
                            );
                            continue;
                        }
                        blocks.push(json!({
                            "type": "thinking",
                            "thinking": t.text,
                            "signature": t.signature,
                        }));
                    }
                }
            }
            let role = match m.role {
                ir::Role::Assistant => "assistant",
                ir::Role::System => "system",
                // user, and tool (tool results ride in a user turn)
                _ => "user",
            };
            if blocks.is_empty() && role == "assistant" {
                // The turn has to survive, and Anthropic rejects an empty
                // content block: carry a single space (AUDIT #322).
                blocks = vec![json!({"type": "text", "text": " "})];
            }
            if !blocks.is_empty() {
                let merged = match msgs.last_mut() {
                    Some(last) if last["role"] == json!(role) => {
                        if let Some(Value::Array(existing)) = last.get_mut("content") {
                            existing.extend(std::mem::take(&mut blocks));
                        }
                        true
                    }
                    _ => false,
                };
                if !merged {
                    msgs.push(json!({"role": role, "content": blocks}));
                }
            }
        }

        // `max_tokens: 0` is Anthropic's cache pre-warm signal — only a
        // genuinely absent value falls through (AUDIT #156).
        let max_tokens = match g.max_tokens {
            Some(mt) => mt,
            None => deployment_params
                .get("max_tokens")
                .filter(|v| py_truthy(v))
                .and_then(ir::coerce_int)
                .unwrap_or(DEFAULT_MAX_TOKENS),
        };
        let mut body = Map::new();
        body.insert("model".to_string(), json!(model_id));
        body.insert("max_tokens".to_string(), json!(max_tokens));
        body.insert("messages".to_string(), Value::Array(msgs));

        // Structured outputs ride natively as output_config.format (json_schema
        // only); json_object stays a system instruction.
        match g.response_format.as_ref() {
            Some(ir::ResponseFormat::JsonSchema {
                json_schema,
                name,
                strict,
            }) => {
                let mut fmt = Map::new();
                fmt.insert("type".to_string(), json!("json_schema"));
                fmt.insert(
                    "schema".to_string(),
                    if json_schema.is_empty() {
                        json!({"type": "object"})
                    } else {
                        Value::Object(json_schema.clone())
                    },
                );
                if let Some(name) = name {
                    fmt.insert("name".to_string(), json!(name));
                }
                if let Some(strict) = strict {
                    fmt.insert("strict".to_string(), json!(strict));
                }
                body.insert("output_config".to_string(), json!({"format": fmt}));
            }
            other => {
                system = with_response_format_instruction(system, other);
            }
        }
        if let Some(effort) = g.effort.as_ref().filter(|e| !e.is_empty()) {
            match body.entry("output_config".to_string()) {
                serde_json::map::Entry::Occupied(mut o) => {
                    if let Some(obj) = o.get_mut().as_object_mut() {
                        obj.insert("effort".to_string(), json!(effort));
                    }
                }
                serde_json::map::Entry::Vacant(v) => {
                    v.insert(json!({"effort": effort}));
                }
            }
        }
        match system {
            System::None => {}
            System::Text(s) => {
                body.insert("system".to_string(), json!(s));
            }
            System::Blocks(b) => {
                body.insert("system".to_string(), Value::Array(b));
            }
        }
        if let Some(t) = g.temperature {
            body.insert("temperature".to_string(), json!(t));
        }
        if let Some(p) = g.top_p {
            body.insert("top_p".to_string(), json!(p));
        }
        if let Some(k) = g.top_k {
            body.insert("top_k".to_string(), json!(k));
        }
        if !g.stop.is_empty() {
            body.insert("stop_sequences".to_string(), json!(g.stop));
        }

        // Thinking configuration.
        if g.thinking_type.as_deref() == Some("adaptive") {
            body.insert("thinking".to_string(), json!({"type": "adaptive"}));
        } else if g.thinking_type.as_deref() != Some("disabled") {
            let mut thinking_enabled = g.thinking_budget.is_some()
                || (g.reasoning_effort.is_some() && g.reasoning_effort.as_deref() != Some("none"))
                || g.thinking_type.as_deref() == Some("enabled");
            if g.thinking_budget == Some(0) {
                thinking_enabled = false;
            }
            if thinking_enabled {
                match g.effective_thinking_budget() {
                    None => {}
                    Some(budget) => {
                        let budget = budget.max(MIN_THINKING_BUDGET);
                        // `max_tokens` must exceed `budget_tokens`; only lift a
                        // POSITIVE cap (a zero cap is the pre-warm signal).
                        let current = body.get("max_tokens").and_then(ir::coerce_int).unwrap_or(0);
                        if current > 0 && current <= budget {
                            body.insert("max_tokens".to_string(), json!(budget + 1024));
                        }
                        body.insert(
                            "thinking".to_string(),
                            json!({"type": "enabled", "budget_tokens": budget}),
                        );
                    }
                }
            }
        }

        // Python: `not deployment_params.get("drop_params", True)` — an
        // explicit null or falsy value disables dropping (forwards extras).
        let drop_params = deployment_params
            .get("drop_params")
            .map(py_truthy)
            .unwrap_or(true);
        let extras = req.extras.clone();
        for (k, v) in &extras {
            if (ANTHROPIC_STANDARD.contains(&k.as_str()) || !drop_params) && !body.contains_key(k) {
                body.insert(k.clone(), v.clone());
            }
        }

        if g.seed.is_some() {
            self.warn("seed has no Messages API equivalent and was dropped");
        }
        if g.parallel_tool_calls == Some(true) {
            self.warn(
                "parallel_tool_calls=true has no Messages API equivalent \
                 (parallel is the default) and was dropped",
            );
        }
        for name in unhonoured_platform_params(&extras) {
            self.warn(format!(
                "'{name}' has no Messages API equivalent and was dropped"
            ));
        }

        if !req.tools.is_empty() {
            let mut rendered: Vec<Value> = Vec::new();
            for t in &req.tools {
                let Some(builtin) = t.builtin.as_ref() else {
                    let mut entry = Map::new();
                    entry.insert("name".to_string(), json!(t.name));
                    entry.insert("description".to_string(), json!(t.description));
                    entry.insert(
                        "input_schema".to_string(),
                        Value::Object(t.parameters_json_schema.clone()),
                    );
                    if let Some(strict) = t.strict {
                        entry.insert("strict".to_string(), json!(strict));
                    }
                    if let Some(examples) = t.input_examples.as_ref() {
                        entry.insert("input_examples".to_string(), json!(examples));
                    }
                    if let Some(defer) = t.defer_loading {
                        entry.insert("defer_loading".to_string(), json!(defer));
                    }
                    if let Some(cc) = t.cache_control.as_ref() {
                        entry.insert("cache_control".to_string(), Value::Object(cc.clone()));
                    }
                    rendered.push(Value::Object(entry));
                    continue;
                };
                let wt = match bt::wire_type_for("anthropic", builtin) {
                    Some(wire_type) => Some(wire_type),
                    None => bt::passthrough_wire_type("anthropic", t.builtin_config.as_ref()),
                };
                let Some(wt) = wt else {
                    self.warn(format!(
                        "builtin tool '{}' has no Messages API equivalent and was dropped",
                        if t.name.is_empty() {
                            builtin.as_str()
                        } else {
                            t.name.as_str()
                        }
                    ));
                    continue;
                };
                let mut entry = Map::new();
                entry.insert("type".to_string(), json!(wt));
                entry.insert(
                    "name".to_string(),
                    json!(if t.name.is_empty() {
                        builtin.clone()
                    } else {
                        t.name.clone()
                    }),
                );
                let empty = Map::new();
                let cfg = t.builtin_config.as_ref().unwrap_or(&empty);
                for k in [
                    "max_uses",
                    "allowed_domains",
                    "blocked_domains",
                    "user_location",
                ] {
                    if let Some(v) = cfg.get(k) {
                        entry.insert(k.to_string(), v.clone());
                    }
                }
                if let Some(cc) = t.cache_control.as_ref() {
                    entry.insert("cache_control".to_string(), Value::Object(cc.clone()));
                }
                rendered.push(Value::Object(entry));
            }
            if !rendered.is_empty() {
                body.insert("tools".to_string(), Value::Array(rendered));
            }
            let disable = g.disable_parallel_tool_use;
            let mut tc_obj: Option<Map<String, Value>> = match req.tool_choice.as_ref() {
                Some(ir::ToolChoice::None) => {
                    Some(json!({"type": "none"}).as_object().unwrap().clone())
                }
                Some(ir::ToolChoice::Auto) => {
                    Some(json!({"type": "auto"}).as_object().unwrap().clone())
                }
                Some(ir::ToolChoice::Required) => {
                    Some(json!({"type": "any"}).as_object().unwrap().clone())
                }
                Some(ir::ToolChoice::Named(name)) => Some(
                    json!({"type": "tool", "name": name})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                None => None,
            };
            if let Some(tc) = tc_obj.as_mut() {
                if let Some(disable) = disable {
                    tc.insert("disable_parallel_tool_use".to_string(), json!(disable));
                }
                body.insert("tool_choice".to_string(), Value::Object(tc.clone()));
            } else if let Some(disable) = disable {
                body.insert(
                    "tool_choice".to_string(),
                    json!({"type": "auto", "disable_parallel_tool_use": disable}),
                );
            }
        }
        if req.stream {
            body.insert("stream".to_string(), json!(true));
        }
        self.inject_cache_breakpoints(req, &mut body, deployment_params);
        body
    }

    fn decode_response(&mut self, _status: u16, body: &[u8]) -> ir::AssistantTurn {
        let data: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let data = as_dict(&data);
        let mut turn = ir::AssistantTurn::default();
        for block in as_list(data.get("content").unwrap_or(&Value::Null)) {
            let Some(block) = block.as_object() else {
                continue;
            };
            let btype = block.get("type").and_then(Value::as_str);
            match btype {
                Some("text") => {
                    if let Some(raw) = block.get("text").and_then(Value::as_str) {
                        turn.text.push_str(raw);
                    }
                }
                Some("thinking") => {
                    turn.thinking.push(ir::ThinkingPart {
                        text: block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        signature: block
                            .get("signature")
                            .and_then(Value::as_str)
                            .map(String::from),
                        ..Default::default()
                    });
                }
                Some("redacted_thinking") => {
                    turn.thinking.push(ir::ThinkingPart {
                        text: String::new(),
                        block_type: ir::ThinkingBlockType::RedactedThinking,
                        // Python: `rd = block.get("data", "")` then non-str -> "".
                        data: Some(
                            block
                                .get("data")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        ),
                        ..Default::default()
                    });
                }
                Some("tool_use") => {
                    turn.tool_calls.push(ir::ToolUsePart {
                        id: as_str(block.get("id").unwrap_or(&Value::Null), ""),
                        name: as_str(block.get("name").unwrap_or(&Value::Null), ""),
                        args: match block.get("input") {
                            Some(Value::Object(o)) => o.clone(),
                            _ => Map::new(),
                        },
                        ..Default::default()
                    });
                }
                Some("server_tool_use" | "mcp_tool_use") => {
                    let name = as_str(block.get("name").unwrap_or(&Value::Null), "");
                    turn.tool_calls.push(ir::ToolUsePart {
                        id: as_str(block.get("id").unwrap_or(&Value::Null), ""),
                        name: name.clone(),
                        args: match block.get("input") {
                            Some(Value::Object(o)) => o.clone(),
                            _ => Map::new(),
                        },
                        builtin: Some(if name.is_empty() {
                            "server_tool".to_string()
                        } else {
                            name
                        }),
                        block_type: ir::ToolUseBlockType::parse_or_default(btype.unwrap_or("")),
                        ..Default::default()
                    });
                }
                Some(other) if other.ends_with("_tool_result") => {
                    turn.server_blocks.push(Value::Object(block.clone()));
                }
                _ => {}
            }
        }
        turn.stop_reason = stop_reason_in(data.get("stop_reason").and_then(Value::as_str));
        turn.stop_sequence = data
            .get("stop_sequence")
            .and_then(Value::as_str)
            .map(String::from);
        let u = as_dict(data.get("usage").unwrap_or(&Value::Null));
        let out_details = as_dict(u.get("output_tokens_details").unwrap_or(&Value::Null));
        turn.usage = ir::Usage {
            prompt_tokens: token_count(u.get("input_tokens")),
            completion_tokens: token_count(u.get("output_tokens")),
            cached_tokens: token_count(u.get("cache_read_input_tokens")),
            cache_creation_tokens: token_count(u.get("cache_creation_input_tokens")),
            reasoning_tokens: token_count(out_details.get("thinking_tokens")),
            cached_in_prompt: Some(false),
            ..Default::default()
        };
        turn
    }

    fn decode_stream_event(&mut self, event: &str, data: &str) -> Vec<dl::IRStreamDelta> {
        if data == "[DONE]" {
            // The OpenAI terminator on an Anthropic-typed upstream (AUDIT #420).
            let mut out = self.flush_open_tools();
            if !out.is_empty() {
                out.push(dl::IRStreamDelta::Finish(dl::Finish {
                    stop_reason: Some(ir::StopReason::ToolCall),
                    stop_sequence: None,
                }));
            }
            out.push(dl::IRStreamDelta::StreamEnd);
            return out;
        }
        let payload: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let Some(payload) = payload.as_object() else {
            return Vec::new();
        };
        // Python: `etype = payload.get("type", event)` — an explicit non-string
        // `"type"` (null, number, ...) does NOT fall back to the SSE event name.
        let etype = match payload.get("type") {
            None => event,
            Some(Value::String(s)) => s.as_str(),
            Some(_) => return Vec::new(),
        };
        let mut out: Vec<dl::IRStreamDelta> = Vec::new();
        match etype {
            "message_start" => {
                let m = as_dict(payload.get("message").unwrap_or(&Value::Null));
                let u = as_dict(m.get("usage").unwrap_or(&Value::Null));
                self.pending_prompt = token_count(u.get("input_tokens"));
                self.pending_cached = token_count(u.get("cache_read_input_tokens"));
                self.pending_cache_creation = token_count(u.get("cache_creation_input_tokens"));
                out.push(dl::IRStreamDelta::StreamStart(dl::StreamStart {
                    model: m
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    prompt: self.pending_prompt,
                    cached: self.pending_cached,
                    cache_creation: self.pending_cache_creation,
                    ..Default::default()
                }));
            }
            "content_block_start" => {
                let cb = as_dict(payload.get("content_block").unwrap_or(&Value::Null));
                let idx = block_index(payload);
                match cb.get("type").and_then(Value::as_str) {
                    Some("redacted_thinking") => {
                        // Python: `data=cb.get("data", "")` — missing key yields
                        // "", an explicit null yields None.
                        let data = match cb.get("data") {
                            None => Some(String::new()),
                            Some(Value::Null) => None,
                            Some(v) => Some(v.as_str().unwrap_or("").to_string()),
                        };
                        out.push(dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                            text: String::new(),
                            block_type: Some("redacted_thinking".to_string()),
                            data,
                            ..Default::default()
                        }));
                    }
                    Some("tool_use" | "server_tool_use" | "mcp_tool_use") => {
                        let Some(idx) = idx else { return out };
                        if self.tool_indices.contains(&idx) {
                            out.push(dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                                index: idx,
                            }));
                            self.tool_indices.remove(&idx);
                        }
                        self.tool_indices.insert(idx);
                        let btype = cb.get("type").and_then(Value::as_str).unwrap_or("");
                        let is_server = matches!(btype, "server_tool_use" | "mcp_tool_use");
                        let cid = as_str(cb.get("id").unwrap_or(&Value::Null), "");
                        let cname = as_str(cb.get("name").unwrap_or(&Value::Null), "");
                        if is_server && !cid.is_empty() {
                            self.tool_names_by_id.insert(
                                cid.clone(),
                                if cname.is_empty() {
                                    "server_tool".to_string()
                                } else {
                                    cname.clone()
                                },
                            );
                        }
                        out.push(dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
                            index: idx,
                            id: cid,
                            name: cname.clone(),
                            builtin: if is_server {
                                Some(if cname.is_empty() {
                                    "server_tool".to_string()
                                } else {
                                    cname
                                })
                            } else {
                                None
                            },
                            block_type: ir::ToolUseBlockType::parse_or_default(btype),
                        }));
                    }
                    Some(other) if other.ends_with("_tool_result") => {
                        let Some(idx) = idx else { return out };
                        let tid = cb.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                        out.push(dl::IRStreamDelta::ServerToolResultDelta(
                            dl::ServerToolResultDelta {
                                index: idx,
                                block: cb.clone(),
                                builtin: self.tool_names_by_id.get(tid).cloned(),
                            },
                        ));
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let d = as_dict(payload.get("delta").unwrap_or(&Value::Null));
                match d.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        out.push(dl::IRStreamDelta::TextDelta(dl::TextDelta {
                            text: d
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        }));
                    }
                    Some("thinking_delta") => {
                        out.push(dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                            text: d
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            ..Default::default()
                        }));
                    }
                    Some("signature_delta") => {
                        out.push(dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                            text: String::new(),
                            signature: d.get("signature").and_then(Value::as_str).map(String::from),
                            ..Default::default()
                        }));
                    }
                    Some("input_json_delta") => {
                        let idx = block_index(payload);
                        if let Some(idx) = idx.filter(|i| self.tool_indices.contains(i)) {
                            out.push(dl::IRStreamDelta::ToolCallArgsDelta(
                                dl::ToolCallArgsDelta {
                                    index: idx,
                                    args_fragment: d
                                        .get("partial_json")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string(),
                                },
                            ));
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let idx = match block_index(payload) {
                    Some(idx) => Some(idx),
                    None => {
                        // With exactly one call open the frame can only mean
                        // that one; with several it is ambiguous (AUDIT #419).
                        if self.tool_indices.len() != 1 {
                            return out;
                        }
                        self.tool_indices.iter().copied().next()
                    }
                };
                if let Some(idx) = idx.filter(|i| self.tool_indices.contains(i)) {
                    self.tool_indices.remove(&idx);
                    out.push(dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                        index: idx,
                    }));
                }
            }
            "message_delta" => {
                let d = as_dict(payload.get("delta").unwrap_or(&Value::Null));
                let u = as_dict(payload.get("usage").unwrap_or(&Value::Null));
                let out_details = as_dict(u.get("output_tokens_details").unwrap_or(&Value::Null));
                out.push(dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                    prompt: self.pending_prompt,
                    cached: self.pending_cached,
                    cache_creation: self.pending_cache_creation,
                    reasoning: token_count(out_details.get("thinking_tokens")),
                    output: token_count(u.get("output_tokens")),
                    cached_in_prompt: Some(false),
                    ..Default::default()
                }));
                out.push(dl::IRStreamDelta::Finish(dl::Finish {
                    stop_reason: Some(stop_reason_in(d.get("stop_reason").and_then(Value::as_str))),
                    stop_sequence: d
                        .get("stop_sequence")
                        .and_then(Value::as_str)
                        .map(String::from),
                }));
            }
            "message_stop" => out.push(dl::IRStreamDelta::StreamEnd),
            "error" => {
                let err = as_dict(payload.get("error").unwrap_or(&Value::Null));
                out.push(dl::IRStreamDelta::StreamError(dl::StreamError {
                    message: as_str(
                        err.get("message").unwrap_or(&Value::Null),
                        "unknown anthropic error",
                    ),
                    kind: "status".to_string(),
                    status: None,
                    etype: err.get("type").and_then(Value::as_str).map(String::from),
                }));
            }
            _ => {}
        }
        out
    }

    fn reset(&mut self) {
        self.tool_indices.clear();
        self.tool_names_by_id.clear();
        self.pending_prompt = 0;
        self.pending_cached = 0;
        self.pending_cache_creation = 0;
        self.warnings.clear();
    }

    fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }
}

impl AnthropicAdapter {
    fn flush_open_tools(&mut self) -> Vec<dl::IRStreamDelta> {
        let mut indices: Vec<i64> = self.tool_indices.iter().copied().collect();
        indices.sort_unstable();
        let out = indices
            .into_iter()
            .map(|index| dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index }))
            .collect();
        self.tool_indices.clear();
        out
    }
}

/// Port of `_block_index` — the frame's content-block index, or None when it
/// names no recoverable block (AUDIT #419).
fn block_index(payload: &Map<String, Value>) -> Option<i64> {
    match payload.get("index") {
        None => Some(0),
        Some(Value::Bool(_)) => None,
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else {
                let f = n.as_f64()?;
                if f.fract() == 0.0 && f.is_finite() {
                    Some(f as i64)
                } else {
                    None
                }
            }
        }
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_part(s: &str) -> ir::Part {
        ir::Part::Text(ir::TextPart {
            text: s.to_string(),
            cache_control: None,
        })
    }

    fn req(messages: Vec<ir::Message>) -> ir::Request {
        ir::Request {
            model: "m".into(),
            messages,
            ..Default::default()
        }
    }

    fn encode(a: &mut AnthropicAdapter, r: &ir::Request) -> Map<String, Value> {
        a.encode_request(r, "claude-x", &Map::new())
    }

    #[test]
    fn system_hoisting_and_cache_block_form() {
        let mut cc = Map::new();
        cc.insert("type".to_string(), json!("ephemeral"));
        let msgs = vec![
            ir::Message {
                role: ir::Role::System,
                parts: vec![
                    ir::Part::Text(ir::TextPart {
                        text: "a".into(),
                        cache_control: None,
                    }),
                    ir::Part::Text(ir::TextPart {
                        text: "b".into(),
                        cache_control: Some(cc),
                    }),
                    text_part(""),
                ],
            },
            ir::Message {
                role: ir::Role::User,
                parts: vec![text_part("hi")],
            },
        ];
        match system_blocks_or_text(&msgs) {
            System::Blocks(b) => {
                assert_eq!(b.len(), 2, "empty text blocks are dropped: {b:?}");
                assert_eq!(b[1]["cache_control"], json!({"type": "ephemeral"}));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn mid_conversation_system_stays_in_messages() {
        let mut a = AnthropicAdapter::new();
        let r = req(vec![
            ir::Message {
                role: ir::Role::System,
                parts: vec![text_part("top")],
            },
            ir::Message {
                role: ir::Role::User,
                parts: vec![text_part("hi")],
            },
            ir::Message {
                role: ir::Role::System,
                parts: vec![text_part("mid")],
            },
        ]);
        let body = encode(&mut a, &r);
        assert_eq!(body["system"], json!("top"));
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1]["role"], json!("system"));
    }

    #[test]
    fn adjacent_same_role_messages_merge() {
        let mut a = AnthropicAdapter::new();
        let r = req(vec![
            ir::Message {
                role: ir::Role::User,
                parts: vec![text_part("one")],
            },
            ir::Message {
                role: ir::Role::User,
                parts: vec![text_part("two")],
            },
        ]);
        let body = encode(&mut a, &r);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn tool_results_ride_in_a_user_turn() {
        let mut a = AnthropicAdapter::new();
        let r = req(vec![
            ir::Message {
                role: ir::Role::Assistant,
                parts: vec![ir::Part::ToolUse(ir::ToolUsePart {
                    id: "tu_1".into(),
                    name: "lookup".into(),
                    args: Map::new(),
                    ..Default::default()
                })],
            },
            ir::Message {
                role: ir::Role::Tool,
                parts: vec![ir::Part::ToolResult(ir::ToolResultPart {
                    tool_use_id: "tu_1".into(),
                    content: "ok".into(),
                    ..Default::default()
                })],
            },
        ]);
        let body = encode(&mut a, &r);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["content"][0]["type"], json!("tool_use"));
        assert_eq!(msgs[1]["role"], json!("user"));
        assert_eq!(msgs[1]["content"][0]["type"], json!("tool_result"));
    }

    #[test]
    fn unpaired_hosted_call_is_dropped_with_a_warning() {
        let mut a = AnthropicAdapter::new();
        let r = req(vec![ir::Message {
            role: ir::Role::Assistant,
            parts: vec![ir::Part::ToolUse(ir::ToolUsePart {
                id: "srv".into(),
                name: "web_search".into(),
                builtin: Some("web_search".into()),
                block_type: ir::ToolUseBlockType::ServerToolUse,
                ..Default::default()
            })],
        }]);
        let body = encode(&mut a, &r);
        assert!(body["messages"][0]["content"][0]["type"] != json!("server_tool_use"));
        assert!(a
            .warnings
            .iter()
            .any(|w| w.contains("unpaired provider-hosted")));
    }

    #[test]
    fn max_tokens_zero_survives_as_prewarm() {
        let mut r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("x")],
        }]);
        r.gen_params.max_tokens = Some(0);
        assert_eq!(
            encode(&mut AnthropicAdapter::new(), &r)["max_tokens"],
            json!(0)
        );
        r.gen_params.max_tokens = None;
        assert_eq!(
            encode(&mut AnthropicAdapter::new(), &r)["max_tokens"],
            json!(DEFAULT_MAX_TOKENS)
        );
    }

    #[test]
    fn thinking_budget_is_clamped_and_lifts_max_tokens() {
        let mut r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("x")],
        }]);
        r.gen_params.thinking_budget = Some(100);
        r.gen_params.max_tokens = Some(50);
        let body = encode(&mut AnthropicAdapter::new(), &r);
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 1024})
        );
        assert_eq!(body["max_tokens"], json!(2048));
        // budget 0 disables thinking entirely.
        r.gen_params.thinking_budget = Some(0);
        r.gen_params.max_tokens = Some(100);
        let body = encode(&mut AnthropicAdapter::new(), &r);
        assert!(!body.contains_key("thinking"));
    }

    #[test]
    fn json_schema_rides_output_config() {
        let mut r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("x")],
        }]);
        r.gen_params.response_format = Some(ir::ResponseFormat::JsonSchema {
            json_schema: [("type".to_string(), json!("object"))]
                .into_iter()
                .collect(),
            name: Some("s".into()),
            strict: Some(true),
        });
        let body = encode(&mut AnthropicAdapter::new(), &r);
        assert_eq!(
            body["output_config"]["format"]["type"],
            json!("json_schema")
        );
        assert_eq!(body["output_config"]["format"]["name"], json!("s"));
        // json_object is a system instruction instead.
        let mut r2 = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("x")],
        }]);
        r2.gen_params.response_format = Some(ir::ResponseFormat::JsonObject);
        let body = encode(&mut AnthropicAdapter::new(), &r2);
        assert_eq!(body["system"], json!(JSON_ONLY_INSTRUCTION));
        assert!(!body.contains_key("output_config"));
    }

    #[test]
    fn seeds_and_platform_params_are_reported() {
        let mut r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("x")],
        }]);
        r.gen_params.seed = Some(1);
        r.extras.insert("logit_bias".to_string(), json!({}));
        let mut a = AnthropicAdapter::new();
        let body = encode(&mut a, &r);
        assert!(!body.contains_key("seed"));
        assert!(a.warnings.iter().any(|w| w.contains("seed")));
        assert!(a.warnings.iter().any(|w| w.contains("logit_bias")));
    }

    #[test]
    fn decode_response_collects_blocks_and_usage() {
        let body = br#"{"content":[
            {"type":"thinking","thinking":"hm","signature":"S"},
            {"type":"text","text":"hello"},
            {"type":"tool_use","id":"t1","name":"f","input":{"a":1}},
            {"type":"server_tool_use","id":"s1","name":"web_search","input":{}},
            {"type":"web_search_tool_result","tool_use_id":"s1","content":[]}],
            "stop_reason":"tool_use","stop_sequence":"END",
            "usage":{"input_tokens":10,"output_tokens":4,
                     "cache_read_input_tokens":3,"cache_creation_input_tokens":2,
                     "output_tokens_details":{"thinking_tokens":1}}}"#;
        let turn = AnthropicAdapter::new().decode_response(200, body);
        assert_eq!(turn.text, "hello");
        assert_eq!(turn.thinking[0].signature.as_deref(), Some("S"));
        assert_eq!(turn.tool_calls[0].id, "t1");
        assert_eq!(turn.tool_calls[1].builtin.as_deref(), Some("web_search"));
        assert_eq!(turn.server_blocks.len(), 1);
        assert_eq!(turn.stop_reason, ir::StopReason::ToolCall);
        assert_eq!(turn.stop_sequence.as_deref(), Some("END"));
        assert_eq!(turn.usage.prompt_tokens, 10);
        assert_eq!(turn.usage.cached_tokens, 3);
        assert_eq!(turn.usage.cache_creation_tokens, 2);
        assert_eq!(turn.usage.reasoning_tokens, 1);
        assert_eq!(turn.usage.cached_in_prompt, Some(false));
    }

    fn ev(a: &mut AnthropicAdapter, v: Value) -> Vec<dl::IRStreamDelta> {
        a.decode_stream_event("", &serde_json::to_string(&v).unwrap())
    }

    #[test]
    fn stream_start_carries_prompt_usage() {
        let mut a = AnthropicAdapter::new();
        let out = ev(
            &mut a,
            json!({"type":"message_start","message":{"model":"claude",
                "usage":{"input_tokens":11,"cache_read_input_tokens":2,
                         "cache_creation_input_tokens":1}}}),
        );
        match &out[0] {
            dl::IRStreamDelta::StreamStart(s) => {
                assert_eq!(s.model, "claude");
                assert_eq!(s.prompt, 11);
                assert_eq!(s.cached, 2);
                assert_eq!(s.cache_creation, 1);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn stream_tool_lifecycle() {
        let mut a = AnthropicAdapter::new();
        let out = ev(
            &mut a,
            json!({"type":"content_block_start","index":1,
                "content_block":{"type":"tool_use","id":"t1","name":"f"}}),
        );
        assert!(
            matches!(&out[0], dl::IRStreamDelta::ToolCallOpen(o) if o.index == 1 && o.id == "t1")
        );
        let out = ev(
            &mut a,
            json!({"type":"content_block_delta","index":1,
                "delta":{"type":"input_json_delta","partial_json":"{\"a\":"}}),
        );
        assert!(
            matches!(&out[0], dl::IRStreamDelta::ToolCallArgsDelta(t) if t.args_fragment == "{\"a\":")
        );
        let out = ev(&mut a, json!({"type":"content_block_stop","index":1}));
        assert!(matches!(&out[0], dl::IRStreamDelta::ToolCallClose(c) if c.index == 1));
    }

    #[test]
    fn stream_args_for_a_block_that_never_opened_are_dropped() {
        let mut a = AnthropicAdapter::new();
        let out = ev(
            &mut a,
            json!({"type":"content_block_delta","index":0,
                "delta":{"type":"input_json_delta","partial_json":"{}"}}),
        );
        assert!(out.is_empty());
    }

    #[test]
    fn stream_message_delta_emits_usage_then_finish() {
        let mut a = AnthropicAdapter::new();
        ev(
            &mut a,
            json!({"type":"message_start","message":{"usage":{"input_tokens":9}}}),
        );
        let out = ev(
            &mut a,
            json!({"type":"message_delta","delta":{"stop_reason":"max_tokens","stop_sequence":null},
                "usage":{"output_tokens":3}}),
        );
        assert!(
            matches!(&out[0], dl::IRStreamDelta::UsageFinal(u) if u.prompt == 9 && u.output == 3)
        );
        assert!(
            matches!(&out[1], dl::IRStreamDelta::Finish(f) if f.stop_reason == Some(ir::StopReason::Length))
        );
    }

    #[test]
    fn stream_done_flushes_and_terminates() {
        let mut a = AnthropicAdapter::new();
        ev(
            &mut a,
            json!({"type":"content_block_start","index":0,
                "content_block":{"type":"tool_use","id":"t1","name":"f"}}),
        );
        let out = a.decode_stream_event("", "[DONE]");
        assert!(matches!(&out[0], dl::IRStreamDelta::ToolCallClose(_)));
        assert!(matches!(&out[1], dl::IRStreamDelta::Finish(_)));
        assert!(matches!(&out[2], dl::IRStreamDelta::StreamEnd));
    }

    #[test]
    fn stream_error_frame() {
        let mut a = AnthropicAdapter::new();
        let out = ev(
            &mut a,
            json!({"type":"error","error":{"type":"overloaded_error","message":"busy"}}),
        );
        match &out[0] {
            dl::IRStreamDelta::StreamError(e) => {
                assert_eq!(e.message, "busy");
                assert_eq!(e.etype.as_deref(), Some("overloaded_error"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn block_index_handles_wrong_types() {
        let m = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(block_index(&m(json!({}))), Some(0));
        assert_eq!(block_index(&m(json!({"index": 2}))), Some(2));
        // A numerically-whole float names the same block (AUDIT #419).
        assert_eq!(block_index(&m(json!({"index": 1.0}))), Some(1));
        assert_eq!(block_index(&m(json!({"index": 1.5}))), None);
        assert_eq!(block_index(&m(json!({"index": true}))), None);
        assert_eq!(block_index(&m(json!({"index": [0]}))), None);
        assert_eq!(block_index(&m(json!({"index": "1"}))), None);
    }

    #[test]
    fn empty_cache_control_is_falsy_except_on_tool_definitions() {
        let empty_cc = Some(Map::new());
        let mut a = AnthropicAdapter::new();
        let mut tool = ir::Tool::new("f", "d");
        tool.cache_control = empty_cc.clone();
        let r = ir::Request {
            tools: vec![tool],
            messages: vec![
                ir::Message {
                    role: ir::Role::System,
                    parts: vec![ir::Part::Text(ir::TextPart {
                        text: "sys".into(),
                        cache_control: empty_cc.clone(),
                    })],
                },
                ir::Message {
                    role: ir::Role::User,
                    parts: vec![ir::Part::Text(ir::TextPart {
                        text: "hi".into(),
                        cache_control: empty_cc,
                    })],
                },
            ],
            ..Default::default()
        };
        let body = encode(&mut a, &r);
        assert_eq!(body["system"], json!("sys"));
        assert!(body["messages"][0]["content"][0]
            .get("cache_control")
            .is_none());
        // Tool entries check `is not None` in Python, so `{}` survives there.
        assert_eq!(body["tools"][0]["cache_control"], json!({}));
        // Empty `{}` is not a caller breakpoint: auto-injection still runs.
        assert_eq!(count_breakpoints(&r), 0);
    }

    #[test]
    fn paired_tool_use_replays_its_own_block_type_and_result_degrades_junk() {
        let mut a = AnthropicAdapter::new();
        let r = req(vec![ir::Message {
            role: ir::Role::Assistant,
            parts: vec![
                ir::Part::ToolUse(ir::ToolUsePart {
                    id: "c1".into(),
                    name: "web_search".into(),
                    builtin: Some("web_search".into()),
                    block_type: ir::ToolUseBlockType::ToolUse,
                    ..Default::default()
                }),
                ir::Part::ToolResult(ir::ToolResultPart {
                    tool_use_id: "c1".into(),
                    content: "ok".into(),
                    block_type: "web_search_tool_result".into(),
                    ..Default::default()
                }),
                ir::Part::ToolResult(ir::ToolResultPart {
                    tool_use_id: "c2".into(),
                    content: "other".into(),
                    block_type: "not_a_result".into(),
                    ..Default::default()
                }),
            ],
        }]);
        let body = encode(&mut a, &r);
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], json!("tool_use"));
        assert_eq!(content[1]["type"], json!("web_search_tool_result"));
        assert_eq!(content[2]["type"], json!("tool_result"));
    }

    #[test]
    fn redacted_thinking_empty_string_data_is_replayed_verbatim() {
        let mut a = AnthropicAdapter::new();
        let r = req(vec![ir::Message {
            role: ir::Role::Assistant,
            parts: vec![
                ir::Part::Thinking(ir::ThinkingPart {
                    text: String::new(),
                    block_type: ir::ThinkingBlockType::RedactedThinking,
                    data: Some(String::new()),
                    ..Default::default()
                }),
                ir::Part::Thinking(ir::ThinkingPart {
                    text: String::new(),
                    block_type: ir::ThinkingBlockType::RedactedThinking,
                    data: None,
                    ..Default::default()
                }),
            ],
        }]);
        let body = encode(&mut a, &r);
        assert_eq!(
            body["messages"][0]["content"],
            json!([{"type": "redacted_thinking", "data": ""}])
        );
        assert_eq!(a.warnings.len(), 1, "only the None-data block warns");
    }

    #[test]
    fn tool_result_extra_blocks_match_python_json_dumps_rendering() {
        let extra = json!({"type": "tool_reference", "tool_name": "café"});
        // `wiwi-wire` flattened this via stdlib `json.dumps` (spaces + ascii).
        let flattened = py_json_dumps_slice(&[&extra], true);
        assert_eq!(
            flattened,
            "[{\"type\": \"tool_reference\", \"tool_name\": \"caf\\u00e9\"}]"
        );
        let mut a = AnthropicAdapter::new();
        let r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![ir::Part::ToolResult(ir::ToolResultPart {
                tool_use_id: "t1".into(),
                content: flattened,
                extra_blocks: vec![extra],
                ..Default::default()
            })],
        }]);
        let body = encode(&mut a, &r);
        // Duplicate flattened text block is suppressed.
        assert_eq!(
            body["messages"][0]["content"][0]["content"],
            json!([{"type": "tool_reference", "tool_name": "café"}])
        );

        // Orphan server-tool result: text plus json.dumps(..., ensure_ascii=False).
        let r2 = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![ir::Part::ToolResult(ir::ToolResultPart {
                tool_use_id: "t2".into(),
                content: String::new(),
                block_type: "web_search_tool_result".into(),
                extra_blocks: vec![json!({"type": "x", "s": "é", "n": 1.0})],
                ..Default::default()
            })],
        }]);
        let body2 = encode(&mut a, &r2);
        assert_eq!(
            body2["messages"][0]["content"][0]["text"],
            json!("[{\"type\": \"x\", \"s\": \"é\", \"n\": 1.0}]")
        );
    }

    #[test]
    fn drop_params_null_or_falsy_forwards_non_standard_extras() {
        for drop_param in [
            Value::Null,
            json!(false),
            json!(0),
            Value::String(String::new()),
        ] {
            let mut r = req(vec![ir::Message {
                role: ir::Role::User,
                parts: vec![text_part("hi")],
            }]);
            r.extras.insert("custom_knob".into(), json!(7));
            r.extras.insert("model".into(), json!("evil-override"));
            r.extras.insert("metadata".into(), json!({"a": 1}));
            let mut params = Map::new();
            params.insert("drop_params".into(), drop_param);
            let mut a = AnthropicAdapter::new();
            let body = a.encode_request(&r, "claude-x", &params);
            assert_eq!(body["custom_knob"], json!(7));
            assert_eq!(body["model"], json!("claude-x"), "setdefault keeps model");
            assert_eq!(body["metadata"], json!({"a": 1}));
        }

        let mut r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("hi")],
        }]);
        r.extras.insert("custom_knob".into(), json!(7));
        r.extras.insert("metadata".into(), json!({"a": 1}));
        let mut params = Map::new();
        params.insert("drop_params".into(), json!(true));
        let body = AnthropicAdapter::new().encode_request(&r, "m", &params);
        assert!(body.get("custom_knob").is_none());
        assert_eq!(body["metadata"], json!({"a": 1}));
    }

    #[test]
    fn prompt_cache_min_tokens_bool_true_behaves_as_one() {
        let r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("hi")],
        }]);
        let mut params = Map::new();
        params.insert("prompt_cache".into(), json!(true));
        params.insert("prompt_cache_min_tokens".into(), json!(true));
        assert!(AnthropicAdapter::new().should_inject(&r, &params, None));
    }

    #[test]
    fn prompt_cache_min_tokens_float_falls_back_to_default_and_schema_counts_bytes() {
        let long_sys = "x".repeat(4800); // 1200 estimated tokens.
        let r = req(vec![
            ir::Message {
                role: ir::Role::System,
                parts: vec![text_part(&long_sys)],
            },
            ir::Message {
                role: ir::Role::User,
                parts: vec![text_part("hi")],
            },
        ]);
        let mut params = Map::new();
        params.insert("prompt_cache".into(), json!(true));
        // A float min_tokens is rejected by Python isinstance(int): default 1024.
        params.insert("prompt_cache_min_tokens".into(), json!(2048.0));
        let body = AnthropicAdapter::new().encode_request(&r, "m", &params);
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"}),
            "1200-token estimate clears default 1024, not 2048"
        );

        // Schema contribution uses the UTF-8 byte length of serialized JSON.
        let mut tool = ir::Tool::new("t", "");
        tool.parameters_json_schema = serde_json::from_value(json!({
            "description": "é".repeat(100)
        }))
        .unwrap();
        let r2 = ir::Request {
            tools: vec![tool],
            ..Default::default()
        };
        let schema_bytes =
            serde_json::to_string(&Value::Object(r2.tools[0].parameters_json_schema.clone()))
                .unwrap()
                .len() as i64;
        assert_eq!(prefix_token_estimate(&r2), (1 + schema_bytes) / 4);
    }

    #[test]
    fn redacted_thinking_decode_defaults_data_to_empty_string() {
        let turn = AnthropicAdapter::new().decode_response(
            200,
            br#"{"content":[{"type":"redacted_thinking"},{"type":"redacted_thinking","data":null}]}"#,
        );
        assert_eq!(turn.thinking.len(), 2);
        assert_eq!(turn.thinking[0].data.as_deref(), Some(""));
        assert_eq!(turn.thinking[1].data.as_deref(), Some(""));

        let mut a = AnthropicAdapter::new();
        let out = ev(
            &mut a,
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "redacted_thinking"}}),
        );
        assert!(
            matches!(&out[0], dl::IRStreamDelta::ThinkingDelta(d) if d.data.as_deref() == Some(""))
        );
        let out = ev(
            &mut a,
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "redacted_thinking", "data": null}}),
        );
        assert!(matches!(&out[0], dl::IRStreamDelta::ThinkingDelta(d) if d.data.is_none()));
    }

    #[test]
    fn stream_non_string_type_does_not_fall_back_to_sse_event_name() {
        let mut a = AnthropicAdapter::new();
        assert!(a
            .decode_stream_event("message_stop", "{\"type\": null}")
            .is_empty());
        assert!(a
            .decode_stream_event("message_start", "{\"type\": 7, \"message\": {}}")
            .is_empty());
        // Missing `type` key still falls back to the SSE event name.
        let out = a.decode_stream_event("message_stop", "{}");
        assert!(matches!(&out[..], [dl::IRStreamDelta::StreamEnd]));
    }
}
