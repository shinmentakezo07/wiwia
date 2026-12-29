//! Port of `wiwi/providers/nim_native_tools.py` — normalize native MiniMax
//! tool markup leaked by NVIDIA NIM into ordinary IR tool-call deltas.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use wiwi_streaming::deltas as dl;

use crate::nim_tool_schema::unalias_nim_tool_args;

/// The namespace is a bracket-delimited tag: `]<]minimax[>[`.
pub const NAMESPACE: &str = "]<]minimax[>[";
pub const TOOL_BLOCK_START: &str = "]<]minimax[>[<tool_call>";
pub const TOOL_BLOCK_END: &str = "]<]minimax[>[</tool_call>";
const INVOKE_START: &str = "]<]minimax[>[<invoke";
const INVOKE_END: &str = "]<]minimax[>[</invoke>";
const ELEMENT_START: &str = "]<]minimax[>[<";
const ELEMENT_END_START: &str = "]<]minimax[>[</";
const MIXED_TEXT_FIELD: &str = "$text";
const MAX_TOOL_BLOCK_CHARS: usize = 4 * 1024 * 1024;
const MAX_ARG_DEPTH: usize = 64;

/// Port of `NimToolProtocolError` — malformed native MiniMax tool markup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NimToolProtocolError(pub String);

impl NimToolProtocolError {
    fn new(msg: impl Into<String>) -> Self {
        NimToolProtocolError(msg.into())
    }
}

impl std::fmt::Display for NimToolProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for NimToolProtocolError {}

/// Port of `_Element`.
#[derive(Debug, Clone)]
struct Element {
    name: String,
    text: String,
    children: Vec<Element>,
}

/// Port of `NativeToolCall`.
#[derive(Debug, Clone)]
pub struct NativeToolCall {
    pub index: i64,
    pub name: String,
    pub arguments: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FramingMode {
    Text,
    ToolBlock,
    AfterToolBlock,
    Finished,
}

/// Port of `MiniMaxFramer` — separates visible text from one native tool block.
#[derive(Debug, Default)]
pub struct MiniMaxFramer {
    mode: Option<FramingMode>,
    text_tail: String,
    tool_tail: String,
    tool_parts: Vec<String>,
    tool_length: usize,
    pub tool_block: Option<String>,
}

impl MiniMaxFramer {
    pub fn new() -> Self {
        Self {
            mode: Some(FramingMode::Text),
            ..Default::default()
        }
    }

    fn mode(&self) -> FramingMode {
        self.mode.unwrap_or(FramingMode::Text)
    }

    pub fn feed(&mut self, text: &str) -> Result<String, NimToolProtocolError> {
        if self.mode() == FramingMode::Finished {
            return Err(NimToolProtocolError::new("framer already finished"));
        }
        if text.is_empty() {
            return Ok(String::new());
        }
        match self.mode() {
            FramingMode::ToolBlock => {
                self.feed_tool_block(text)?;
                return Ok(String::new());
            }
            FramingMode::AfterToolBlock => {
                Self::validate_trailing(text)?;
                return Ok(String::new());
            }
            _ => {}
        }
        let candidate = format!("{}{}", self.text_tail, text);
        let marker_idx = candidate.find(TOOL_BLOCK_START);
        let held = partial_marker_suffix_length(&candidate, TOOL_BLOCK_START);
        let protected_ns: i64 = match marker_idx {
            Some(idx) => idx as i64,
            None if held > 0 => (candidate.len() - held) as i64,
            None => -1,
        };
        if let Some(ns_idx) = candidate.find(NAMESPACE) {
            if ns_idx as i64 != protected_ns {
                return Err(NimToolProtocolError::new(
                    "unexpected NIM namespace in text",
                ));
            }
        }
        if let Some(idx) = marker_idx {
            let visible = candidate[..idx].to_string();
            self.text_tail.clear();
            self.mode = Some(FramingMode::ToolBlock);
            self.feed_tool_block(&candidate[idx + TOOL_BLOCK_START.len()..])?;
            return Ok(visible);
        }
        if held > 0 {
            let visible = candidate[..candidate.len() - held].to_string();
            self.text_tail = candidate[candidate.len() - held..].to_string();
            return Ok(visible);
        }
        self.text_tail.clear();
        Ok(candidate)
    }

    pub fn finish(&mut self) -> Result<String, NimToolProtocolError> {
        if self.mode() == FramingMode::Finished {
            return Ok(String::new());
        }
        if self.mode() == FramingMode::Text {
            let tail = std::mem::take(&mut self.text_tail);
            self.mode = Some(FramingMode::Finished);
            if tail.contains(NAMESPACE) {
                // Incomplete marker: drop it rather than emit garbage.
                return Ok(String::new());
            }
            return Ok(tail);
        }
        // TOOL_BLOCK at finish = incomplete tool call; drop it.
        self.tool_parts.clear();
        self.tool_tail.clear();
        self.mode = Some(FramingMode::Finished);
        Ok(String::new())
    }

    fn feed_tool_block(&mut self, text: &str) -> Result<(), NimToolProtocolError> {
        let candidate = format!("{}{}", self.tool_tail, text);
        match candidate.find(TOOL_BLOCK_END) {
            None => {
                let held = partial_marker_suffix_length(&candidate, TOOL_BLOCK_END);
                if held > 0 {
                    self.append_tool_fragment(&candidate[..candidate.len() - held])?;
                    self.tool_tail = candidate[candidate.len() - held..].to_string();
                } else {
                    self.append_tool_fragment(&candidate)?;
                    self.tool_tail.clear();
                }
                Ok(())
            }
            Some(end_idx) => {
                self.append_tool_fragment(&candidate[..end_idx])?;
                self.tool_block = Some(self.tool_parts.concat());
                self.tool_parts.clear();
                self.tool_tail.clear();
                self.mode = Some(FramingMode::AfterToolBlock);
                Self::validate_trailing(&candidate[end_idx + TOOL_BLOCK_END.len()..])
            }
        }
    }

    fn append_tool_fragment(&mut self, fragment: &str) -> Result<(), NimToolProtocolError> {
        if fragment.is_empty() {
            return Ok(());
        }
        self.tool_length += fragment.len();
        if self.tool_length > MAX_TOOL_BLOCK_CHARS {
            return Err(NimToolProtocolError::new("oversized native tool block"));
        }
        self.tool_parts.push(fragment.to_string());
        Ok(())
    }

    fn validate_trailing(text: &str) -> Result<(), NimToolProtocolError> {
        if !text.trim().is_empty() {
            return Err(NimToolProtocolError::new("content after native tool block"));
        }
        Ok(())
    }
}

/// Port of `parse_tool_block` — a complete native tool block → calls.
pub fn parse_tool_block(
    block: &str,
    schemas: &HashMap<String, Map<String, Value>>,
    aliases: &HashMap<String, HashMap<String, String>>,
) -> Result<Vec<NativeToolCall>, NimToolProtocolError> {
    let mut cursor = 0usize;
    let mut calls: Vec<NativeToolCall> = Vec::new();
    loop {
        cursor = skip_ws(block, cursor);
        if cursor == block.len() {
            break;
        }
        let (name, body, next) = parse_invoke(block, cursor)?;
        cursor = next;
        let schema = schemas.get(&name);
        let empty = Map::new();
        let schema = schema.unwrap_or(&empty);
        let mut arguments = parse_arguments(&body, schema)?;
        if let Some(tool_aliases) = aliases.get(&name) {
            arguments = unalias_nim_tool_args(&arguments, tool_aliases);
        }
        calls.push(NativeToolCall {
            index: calls.len() as i64,
            name,
            arguments,
        });
    }
    if calls.is_empty() {
        return Err(NimToolProtocolError::new("empty native tool block"));
    }
    Ok(calls)
}

fn parse_invoke(
    text: &str,
    cursor: usize,
) -> Result<(String, String, usize), NimToolProtocolError> {
    if !text[cursor..].starts_with(INVOKE_START) {
        return Err(NimToolProtocolError::new("malformed invoke tag"));
    }
    let tag_end = text[cursor + INVOKE_START.len()..]
        .find('>')
        .map(|i| cursor + INVOKE_START.len() + i)
        .ok_or_else(|| NimToolProtocolError::new("incomplete invoke tag"))?;
    let attrs = &text[cursor + INVOKE_START.len()..tag_end];
    let name = parse_invoke_name(attrs)?;
    let body_start = tag_end + 1;
    let body_end = text[body_start..]
        .find(INVOKE_END)
        .map(|i| body_start + i)
        .ok_or_else(|| NimToolProtocolError::new("incomplete invoke block"))?;
    Ok((
        name,
        text[body_start..body_end].to_string(),
        body_end + INVOKE_END.len(),
    ))
}

fn parse_invoke_name(attrs: &str) -> Result<String, NimToolProtocolError> {
    let value = attrs.trim();
    if !value.starts_with("name") {
        return Err(NimToolProtocolError::new("invoke without name attribute"));
    }
    let rest = value["name".len()..].trim_start();
    let Some(rest) = rest.strip_prefix('=') else {
        return Err(NimToolProtocolError::new("malformed name attribute"));
    };
    let rest = rest.trim();
    if rest.is_empty() {
        return Err(NimToolProtocolError::new("empty tool name"));
    }
    let quote = rest.chars().next().expect("non-empty (guarded above)");
    let name = if quote == '"' || quote == '\'' {
        if rest.len() < 2 || !rest.ends_with(quote) {
            return Err(NimToolProtocolError::new("unterminated tool name"));
        }
        rest[1..rest.len() - 1].to_string()
    } else {
        if rest.chars().any(char::is_whitespace) {
            return Err(NimToolProtocolError::new("malformed invoke attributes"));
        }
        rest.to_string()
    };
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(NimToolProtocolError::new("empty tool name"));
    }
    Ok(name)
}

fn parse_arguments(
    body: &str,
    schema: &Map<String, Value>,
) -> Result<Map<String, Value>, NimToolProtocolError> {
    let mut cursor = 0usize;
    let mut elements: Vec<Element> = Vec::new();
    loop {
        cursor = skip_ws(body, cursor);
        if cursor == body.len() {
            break;
        }
        let (element, next) = parse_element(body, cursor, 1)?;
        elements.push(element);
        cursor = next;
    }
    elements_to_object(&elements, schema)
}

fn parse_element(
    text: &str,
    cursor: usize,
    depth: usize,
) -> Result<(Element, usize), NimToolProtocolError> {
    if depth > MAX_ARG_DEPTH {
        return Err(NimToolProtocolError::new("excessively nested arguments"));
    }
    if !text[cursor..].starts_with(ELEMENT_START) || text[cursor..].starts_with(ELEMENT_END_START) {
        return Err(NimToolProtocolError::new("malformed argument tag"));
    }
    let name_start = cursor + ELEMENT_START.len();
    let tag_end = text[name_start..]
        .find('>')
        .map(|i| name_start + i)
        .ok_or_else(|| NimToolProtocolError::new("incomplete argument tag"))?;
    let name = &text[name_start..tag_end];
    if name.is_empty() || name.trim() != name || name.chars().any(char::is_whitespace) {
        return Err(NimToolProtocolError::new("invalid argument name"));
    }
    let close_tag = format!("{ELEMENT_END_START}{name}>");
    let mut cursor = tag_end + 1;
    let mut text_parts: Vec<String> = Vec::new();
    let mut children: Vec<Element> = Vec::new();
    loop {
        let marker = text[cursor..]
            .find(NAMESPACE)
            .map(|i| cursor + i)
            .ok_or_else(|| NimToolProtocolError::new("incomplete argument"))?;
        text_parts.push(text[cursor..marker].to_string());
        if text[marker..].starts_with(&close_tag) {
            cursor = marker + close_tag.len();
            break;
        }
        if text[marker..].starts_with(ELEMENT_START)
            && !text[marker..].starts_with(ELEMENT_END_START)
        {
            let (child, next) = parse_element(text, marker, depth + 1)?;
            children.push(child);
            cursor = next;
            continue;
        }
        return Err(NimToolProtocolError::new("mismatched argument tags"));
    }
    Ok((
        Element {
            name: name.to_string(),
            text: text_parts.concat(),
            children,
        },
        cursor,
    ))
}

fn elements_to_object(
    elements: &[Element],
    schema: &Map<String, Value>,
) -> Result<Map<String, Value>, NimToolProtocolError> {
    let prop_schemas = match schema.get("properties") {
        Some(Value::Object(p)) => p.clone(),
        _ => Map::new(),
    };
    let additional = match schema.get("additionalProperties") {
        Some(Value::Object(a)) => a.clone(),
        _ => Map::new(),
    };
    let mut out = Map::new();
    for el in elements {
        let ps = match prop_schemas.get(&el.name) {
            Some(Value::Object(p)) => p.clone(),
            _ => additional.clone(),
        };
        out.insert(el.name.clone(), element_value(el, &ps)?);
    }
    Ok(out)
}

fn element_value(
    element: &Element,
    schema: &Map<String, Value>,
) -> Result<Value, NimToolProtocolError> {
    let declared = schema_type(schema);
    if !element.children.is_empty() {
        if declared.as_deref() == Some("array") {
            let item_schema = match schema.get("items") {
                Some(Value::Object(i)) => i.clone(),
                _ => Map::new(),
            };
            let items: Result<Vec<Value>, NimToolProtocolError> = element
                .children
                .iter()
                .map(|child| element_value(child, &item_schema))
                .collect();
            return Ok(Value::Array(items?));
        }
        let mut result = elements_to_object(&element.children, schema)?;
        if !element.text.trim().is_empty() {
            let mut mixed = MIXED_TEXT_FIELD.to_string();
            while result.contains_key(&mixed) {
                mixed = format!("${mixed}");
            }
            result.insert(mixed, Value::String(element.text.clone()));
        }
        return Ok(Value::Object(result));
    }
    coerce_text(&element.text, schema)
}

/// Port of `_schema_type` — one useful non-null JSON type.
fn schema_type(schema: &Map<String, Value>) -> Option<String> {
    match schema.get("type") {
        Some(Value::String(s)) => return Some(s.clone()),
        Some(Value::Array(types)) => {
            let non_null: Vec<&str> = types
                .iter()
                .filter_map(Value::as_str)
                .filter(|t| *t != "null")
                .collect();
            if non_null.len() == 1 {
                return Some(non_null[0].to_string());
            }
        }
        _ => {}
    }
    for keyword in ["oneOf", "anyOf"] {
        let Some(Value::Array(alts)) = schema.get(keyword) else {
            continue;
        };
        let mut types: HashSet<String> = HashSet::new();
        for alt in alts {
            if let Value::Object(a) = alt {
                if let Some(t) = schema_type(a) {
                    if t != "null" {
                        types.insert(t);
                    }
                }
            }
        }
        if types.len() == 1 {
            return types.into_iter().next();
        }
    }
    None
}

/// Python `str(ev)` rendering used by the `enum`/`const` comparison.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

/// Port of `_coerce_text` — decode a textual argument per its JSON type,
/// raising `NimToolProtocolError` on conversion failure (Python wraps
/// `ValueError` from `_coerce_text_inner`).
fn coerce_text(value: &str, schema: &Map<String, Value>) -> Result<Value, NimToolProtocolError> {
    coerce_text_inner(value, schema)
        .ok_or_else(|| NimToolProtocolError::new(format!("invalid tool argument value: {value:?}")))
}

fn coerce_text_inner(value: &str, schema: &Map<String, Value>) -> Option<Value> {
    if let Some(Value::Array(enum_vals)) = schema.get("enum") {
        for ev in enum_vals {
            if py_str(ev) == value {
                return Some(ev.clone());
            }
        }
    }
    if let Some(const_val) = schema.get("const") {
        if py_str(const_val) == value {
            return Some(const_val.clone());
        }
    }
    let vt = schema_type(schema);
    let stripped = value.trim();
    match vt.as_deref() {
        Some("integer") => parse_python_integer(stripped),
        Some("number") => serde_json::from_str::<Value>(stripped)
            .ok()
            .filter(|v| v.is_number()),
        Some("boolean") => {
            if stripped.eq_ignore_ascii_case("true") {
                Some(Value::Bool(true))
            } else if stripped.eq_ignore_ascii_case("false") {
                Some(Value::Bool(false))
            } else {
                None
            }
        }
        Some("null") => {
            if stripped.eq_ignore_ascii_case("null") {
                Some(Value::Null)
            } else {
                None
            }
        }
        Some("array") => serde_json::from_str::<Value>(stripped)
            .ok()
            .filter(|v| v.is_array()),
        Some("object") => serde_json::from_str::<Value>(stripped)
            .ok()
            .filter(|v| v.is_object()),
        // The Python returns the raw string for an untyped schema.
        _ => Some(Value::String(value.to_string())),
    }
}

/// Python `int(stripped)` grammar for base 10: optional sign and single
/// underscores between digits (no leading/trailing/doubled underscore).
fn parse_python_integer(stripped: &str) -> Option<Value> {
    let (negative, digits) = match stripped.as_bytes().first() {
        Some(b'-') => (true, &stripped[1..]),
        Some(b'+') => (false, &stripped[1..]),
        _ => (false, stripped),
    };
    if digits.is_empty() {
        return None;
    }
    for part in digits.split('_') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    let mut normalized: String = digits.chars().filter(|c| *c != '_').collect();
    if negative {
        normalized.insert(0, '-');
    }
    if let Ok(i) = normalized.parse::<i64>() {
        return Some(Value::Number(i.into()));
    }
    if !negative {
        if let Ok(u) = normalized.parse::<u64>() {
            return Some(Value::Number(u.into()));
        }
    }
    // serde_json without arbitrary_precision stores wider integers as finite
    // floats; still accept them rather than dropping the whole tool argument.
    serde_json::from_str::<Value>(&normalized)
        .ok()
        .filter(Value::is_number)
}

fn uuid_hex() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Port of `native_calls_to_deltas`.
pub fn native_calls_to_deltas(
    calls: &[NativeToolCall],
    open_indices: &mut HashSet<i64>,
    tool_names: &mut HashMap<i64, String>,
) -> Vec<dl::IRStreamDelta> {
    let mut out = Vec::new();
    let mut known: Vec<i64> = open_indices
        .iter()
        .chain(tool_names.keys())
        .copied()
        .collect();
    known.sort_unstable();
    let mut next_free = known.last().copied().unwrap_or(-1) + 1;
    for call in calls {
        let mut idx = call.index;
        if open_indices.contains(&idx) || tool_names.contains_key(&idx) {
            idx = next_free;
            next_free += 1;
        }
        let call_id = format!("call_nim_{}", uuid_hex());
        tool_names.insert(idx, call.name.clone());
        out.push(dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
            index: idx,
            id: call_id,
            name: call.name.clone(),
            builtin: None,
            block_type: Default::default(),
        }));
        out.push(dl::IRStreamDelta::ToolCallArgsDelta(
            dl::ToolCallArgsDelta {
                index: idx,
                args_fragment: serde_json::to_string(&Value::Object(call.arguments.clone()))
                    .unwrap_or_else(|_| "{}".to_string()),
            },
        ));
        out.push(dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
            index: idx,
        }));
        open_indices.remove(&idx);
    }
    out
}

/// Port of `tool_schemas_from_body` — `{tool_name: parameters_schema}`.
pub fn tool_schemas_from_body(body: &Map<String, Value>) -> HashMap<String, Map<String, Value>> {
    let mut schemas = HashMap::new();
    let Some(Value::Array(tools)) = body.get("tools") else {
        return schemas;
    };
    for tool in tools {
        let Some(tool) = tool.as_object() else {
            continue;
        };
        let Some(fn_) = tool.get("function").and_then(Value::as_object) else {
            continue;
        };
        let Some(name) = fn_
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        schemas.insert(
            name.to_string(),
            match fn_.get("parameters") {
                Some(Value::Object(p)) => p.clone(),
                _ => Map::new(),
            },
        );
    }
    schemas
}

/// Port of `_detect_native_markup` — `(block_start, block_end, inner)`.
pub fn detect_native_markup(text: &str) -> Option<(usize, usize, String)> {
    let start = text.find(TOOL_BLOCK_START)?;
    let end = text[start + TOOL_BLOCK_START.len()..]
        .find(TOOL_BLOCK_END)
        .map(|i| start + TOOL_BLOCK_START.len() + i)?;
    let inner = text[start + TOOL_BLOCK_START.len()..end].to_string();
    Some((start, end + TOOL_BLOCK_END.len(), inner))
}

fn skip_ws(text: &str, cursor: usize) -> usize {
    let mut c = cursor;
    while let Some(ch) = text.get(c..).and_then(|rest| rest.chars().next()) {
        if !ch.is_whitespace() {
            break;
        }
        c += ch.len_utf8();
    }
    c
}

/// Length of a suffix of `text` that is a prefix of `marker`.
fn partial_marker_suffix_length(text: &str, marker: &str) -> usize {
    let max_len = text.len().min(marker.len().saturating_sub(1));
    for length in (1..=max_len).rev() {
        // Only split on char boundaries.
        if !text.is_char_boundary(text.len() - length) {
            continue;
        }
        if marker.starts_with(&text[text.len() - length..]) {
            return length;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(name: &str, text: &str) -> String {
        format!("{NAMESPACE}<{name}>{text}{NAMESPACE}</{name}>")
    }

    fn block(name: &str, args: &str) -> String {
        format!("{TOOL_BLOCK_START}{NAMESPACE}<invoke name=\"{name}\">{args}{INVOKE_END}{TOOL_BLOCK_END}")
    }

    /// The INNER markup between the tool-block markers — what
    /// `parse_tool_block` consumes (the Python passes the framer's inner
    /// `tool_block`, not the bracketed span).
    fn inner_block(name: &str, args: &str) -> String {
        format!("{NAMESPACE}<invoke name=\"{name}\">{args}{INVOKE_END}")
    }

    #[test]
    fn framer_separates_text_from_a_tool_block() {
        let mut f = MiniMaxFramer::new();
        let mut visible = String::new();
        for chunck in ["hello ", "wor", "ld"] {
            visible.push_str(&f.feed(chunck).unwrap());
        }
        assert_eq!(visible, "hello world");
        assert!(f.tool_block.is_none());
        let b = block("lookup", &el("q", "cats"));
        let _ = f.feed(&b).unwrap();
        assert!(f.tool_block.is_some());
    }

    #[test]
    fn framer_holds_a_partial_marker() {
        let mut f = MiniMaxFramer::new();
        // A partial marker prefix must be held back, not emitted.
        assert_eq!(f.feed("hi ]<]mini").unwrap(), "hi ");
        // The next chunk disproves the marker, so the held text flows out.
        assert_eq!(f.feed("x").unwrap(), "]<]minix");
        assert_eq!(f.finish().unwrap(), "");
    }

    #[test]
    fn framer_rejects_text_after_a_completed_block() {
        let mut f = MiniMaxFramer::new();
        let b = block("lookup", &el("q", "cats"));
        let _ = f.feed(&b).unwrap();
        assert!(f.tool_block.is_some());
        assert!(f.feed(" trailing").is_err());
    }

    #[test]
    fn stray_namespace_in_text_is_a_protocol_error() {
        let mut f = MiniMaxFramer::new();
        assert!(f.feed("]<]minimax[>[<bogus>").is_err());
    }

    #[test]
    fn parse_block_reads_typed_arguments() {
        let b = inner_block("lookup", &format!("{}{}", el("q", "cats"), el("n", "3")));
        let mut schema = Map::new();
        let mut props = Map::new();
        props.insert("q".to_string(), serde_json::json!({"type": "string"}));
        props.insert("n".to_string(), serde_json::json!({"type": "integer"}));
        schema.insert("type".to_string(), serde_json::json!("object"));
        schema.insert("properties".to_string(), Value::Object(props));
        let schemas = [("lookup".to_string(), schema)].into_iter().collect();
        let calls = parse_tool_block(&b, &schemas, &HashMap::new()).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "lookup");
        assert_eq!(calls[0].arguments["q"], serde_json::json!("cats"));
        assert_eq!(calls[0].arguments["n"], serde_json::json!(3));
    }

    #[test]
    fn nested_elements_become_nested_objects_and_arrays() {
        let b = inner_block("edit", &el("edits", &el("item", &el("old", "a"))));
        let mut schema = Map::new();
        let mut props = Map::new();
        props.insert(
            "edits".to_string(),
            serde_json::json!({"type": "array",
                "items": {"type": "object",
                    "properties": {"old": {"type": "string"}}}}),
        );
        schema.insert("properties".to_string(), Value::Object(props));
        let schemas = [("edit".to_string(), schema)].into_iter().collect();
        let calls = parse_tool_block(&b, &schemas, &HashMap::new()).unwrap();
        assert_eq!(
            calls[0].arguments["edits"][0]["old"],
            serde_json::json!("a")
        );
    }

    #[test]
    fn integer_coercion_supports_python_signs_underscores_and_u64() {
        let schema = serde_json::json!({"type": "integer"});
        let schema = schema.as_object().unwrap();
        assert_eq!(
            coerce_text("1_000", schema).unwrap(),
            serde_json::json!(1000)
        );
        assert_eq!(coerce_text(" +12 ", schema).unwrap(), serde_json::json!(12));
        assert_eq!(
            coerce_text("18446744073709551615", schema).unwrap(),
            serde_json::json!(u64::MAX)
        );
        assert_eq!(
            coerce_text("-9223372036854775808", schema).unwrap(),
            serde_json::json!(i64::MIN)
        );
        for bad in ["_1", "1_", "1__2", "+", "1.0"] {
            assert!(coerce_text(bad, schema).is_err(), "{bad} must be rejected");
        }
    }

    #[test]
    fn native_tool_call_ids_are_uuid4_hex_and_skip_ws_is_unicode_aware() {
        let calls = vec![NativeToolCall {
            index: 0,
            name: "f".into(),
            arguments: Map::new(),
        }];
        let out = native_calls_to_deltas(&calls, &mut HashSet::new(), &mut HashMap::new());
        let dl::IRStreamDelta::ToolCallOpen(open) = &out[0] else {
            panic!("expected ToolCallOpen");
        };
        let hex = open.id.strip_prefix("call_nim_").unwrap();
        assert_eq!(hex.len(), 32);
        assert!(hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_eq!(&hex[12..13], "4");
        assert!(matches!(&hex[16..17], "8" | "9" | "a" | "b"));

        let text = "\u{2003}\u{00a0}x";
        assert_eq!(skip_ws(text, 0), text.len() - 1);
    }

    #[test]
    fn native_calls_get_fresh_indices_and_ids() {
        let calls = vec![
            NativeToolCall {
                index: 0,
                name: "f".into(),
                arguments: Map::new(),
            },
            NativeToolCall {
                index: 1,
                name: "g".into(),
                arguments: Map::new(),
            },
        ];
        let mut open: HashSet<i64> = [0i64].into_iter().collect();
        let mut names: HashMap<i64, String> = HashMap::new();
        let out = native_calls_to_deltas(&calls, &mut open, &mut names);
        assert_eq!(out.len(), 6, "{out:?}");
        // Index 0 was in play, so the first native call moves above it.
        match &out[0] {
            dl::IRStreamDelta::ToolCallOpen(o) => assert_eq!(o.index, 1),
            other => panic!("{other:?}"),
        }
        match &out[3] {
            dl::IRStreamDelta::ToolCallOpen(o) => assert_eq!(o.index, 2),
            other => panic!("{other:?}"),
        }
        // The pre-existing structured index is untouched (the native calls
        // were assigned fresh ones, which are discarded at once).
        assert_eq!(open, [0i64].into_iter().collect());
    }

    #[test]
    fn invalid_typed_argument_raises_protocol_error() {
        for (ty, bad) in [
            ("integer", "abc"),
            ("number", "not-a-num"),
            ("number", "true"),
            ("boolean", "yes"),
            ("null", "nil"),
            ("array", "{}"),
            ("object", "[1]"),
        ] {
            let b = inner_block("f", &el("x", bad));
            let mut props = Map::new();
            props.insert("x".to_string(), serde_json::json!({"type": ty}));
            let schema = serde_json::json!({"type": "object", "properties": props})
                .as_object()
                .unwrap()
                .clone();
            let schemas = [("f".to_string(), schema)].into_iter().collect();
            assert!(
                parse_tool_block(&b, &schemas, &HashMap::new()).is_err(),
                "{ty} with {bad:?} must fail like Python ValueError -> NimToolProtocolError"
            );
        }
    }

    #[test]
    fn schema_type_array_falls_through_to_anyof() {
        let schema = serde_json::json!({
            "type": ["string", "integer"],
            "anyOf": [{"type": "integer"}, {"type": "integer"}]
        });
        assert_eq!(
            schema_type(schema.as_object().unwrap()).as_deref(),
            Some("integer")
        );
    }

    #[test]
    fn enum_bool_uses_python_str_rendering() {
        let schema = serde_json::json!({"enum": [true, false]})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(coerce_text("True", &schema).unwrap(), Value::Bool(true));
        // "true" != str(True) ("True"); falls through to untyped raw string.
        assert_eq!(
            coerce_text("true", &schema).unwrap(),
            Value::String("true".into())
        );
    }

    #[test]
    fn detect_markup_finds_the_span() {
        let b = block("f", &el("x", "1"));
        let text = format!("before {b} after");
        let (start, end, inner) = detect_native_markup(&text).unwrap();
        assert_eq!(&text[start..end], b);
        assert!(inner.contains("<invoke"));
        assert!(detect_native_markup("plain").is_none());
    }
}
