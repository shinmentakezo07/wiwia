//! Port of `wiwi/providers/nim_adapter.py` — NVIDIA NIM: OpenAI-compatible
//! chat completions with `chat_template_kwargs` reasoning, tool-schema
//! sanitization, and native MiniMax tool-markup framing.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::translation as tr;
use wiwi_streaming::deltas as dl;

use crate::base::{as_str, coerce_args_fragment, ProviderAdapter, ProviderKeyRef, WarningChannel};
use crate::nim_native_tools::{
    detect_native_markup, native_calls_to_deltas, parse_tool_block, tool_schemas_from_body,
    MiniMaxFramer, NimToolProtocolError,
};
use crate::nim_tool_schema::{
    collect_nim_tool_aliases, sanitize_and_declare, unalias_nim_tool_args,
};
use crate::openai_adapter::OpenAIAdapter;

/// NIM-specific reasoning effort → token budget mapping.
fn nim_effort_budget(effort: &str) -> i64 {
    match effort {
        "minimal" | "low" => 512,
        "medium" => 1024,
        "high" => 2048,
        "xhigh" => 4096,
        "max" => 8192,
        _ => 1024,
    }
}

fn token_count(value: Option<&Value>) -> i64 {
    value.and_then(ir::coerce_int).unwrap_or(0)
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

/// Port of `NimAdapter` (an `OpenAIAdapter` subclass in the Python).
#[derive(Debug)]
pub struct NimAdapter {
    pub inner: OpenAIAdapter,
    content_framer: MiniMaxFramer,
    reasoning_framer: MiniMaxFramer,
    tool_schemas: HashMap<String, Map<String, Value>>,
    tool_aliases: HashMap<String, HashMap<String, String>>,
    /// Literal property names per tool, recorded by `encode_request`.
    declared_props: HashMap<String, HashSet<String>>,
    /// Args fragments for tools with aliased params, buffered per index.
    buffered_args: HashMap<i64, String>,
}

impl Default for NimAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl NimAdapter {
    pub fn new() -> Self {
        NimAdapter {
            inner: OpenAIAdapter::new(),
            content_framer: MiniMaxFramer::new(),
            reasoning_framer: MiniMaxFramer::new(),
            tool_schemas: HashMap::new(),
            tool_aliases: HashMap::new(),
            declared_props: HashMap::new(),
            buffered_args: HashMap::new(),
        }
    }

    /// Port of `_unalias_turn_tool_calls`.
    fn unalias_turn_tool_calls(&self, turn: &mut ir::AssistantTurn) {
        if self.tool_aliases.is_empty() {
            return;
        }
        for tc in turn.tool_calls.iter_mut() {
            if let Some(aliases) = self.tool_aliases.get(&tc.name) {
                if !aliases.is_empty() {
                    tc.args = unalias_nim_tool_args(&tc.args, aliases);
                    tc.raw_args = Some(
                        serde_json::to_string(&Value::Object(tc.args.clone())).unwrap_or_default(),
                    );
                }
            }
        }
    }

    fn flush_buffered_args(&mut self, idx: i64, out: &mut Vec<dl::IRStreamDelta>) {
        let Some(buf) = self.buffered_args.remove(&idx) else {
            return;
        };
        let empty = HashMap::new();
        let aliases = self
            .inner
            .tool_names
            .get(&idx)
            .and_then(|name| self.tool_aliases.get(name))
            .unwrap_or(&empty);
        let mut fragment = buf.clone();
        if let Ok(Value::Object(args)) = serde_json::from_str::<Value>(&buf) {
            fragment = serde_json::to_string(&Value::Object(unalias_nim_tool_args(&args, aliases)))
                .unwrap_or(fragment);
        }
        out.push(dl::IRStreamDelta::ToolCallArgsDelta(
            dl::ToolCallArgsDelta {
                index: idx,
                args_fragment: fragment,
            },
        ));
    }

    /// Port of `_flush_open_tools` — drains buffered args before each Close.
    fn flush_open_tools_draining(&mut self) -> Vec<dl::IRStreamDelta> {
        let mut out: Vec<dl::IRStreamDelta> = Vec::new();
        let mut open: Vec<i64> = self.inner.open_tool_indices.iter().copied().collect();
        open.sort_unstable();
        for open_idx in open {
            if let Some((cid, cname)) = self.inner.pending_opens.remove(&open_idx) {
                out.push(dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
                    index: open_idx,
                    id: cid,
                    name: cname,
                    builtin: None,
                    block_type: Default::default(),
                }));
            }
            self.flush_buffered_args(open_idx, &mut out);
            out.push(dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                index: open_idx,
            }));
        }
        self.inner.open_tool_indices.clear();
        self.inner.tool_names.clear();
        self.inner.pending_opens.clear();
        self.buffered_args.clear();
        self.inner.synthesized_opens.clear();
        self.inner.open_tool_ids.clear();
        out
    }

    /// Port of `_feed_safely` — on a protocol error, reset and pass through.
    fn feed_safely(framer: &mut MiniMaxFramer, chunk: &str, _which: &str) -> String {
        match framer.feed(chunk) {
            Ok(visible) => visible,
            Err(_) => {
                *framer = MiniMaxFramer::new();
                chunk.to_string()
            }
        }
    }

    /// Port of `_flush_framers`.
    fn flush_framers(&mut self) -> Vec<dl::IRStreamDelta> {
        let mut out = Vec::new();
        let tail = match self.content_framer.finish() {
            Ok(t) => t,
            Err(_) => {
                self.content_framer = MiniMaxFramer::new();
                String::new()
            }
        };
        if !tail.is_empty() {
            out.push(dl::IRStreamDelta::TextDelta(dl::TextDelta { text: tail }));
        }
        if let Some(block) = self.content_framer.tool_block.clone() {
            out.extend(self.emit_native_calls(&block));
            self.content_framer.tool_block = None;
        }
        let tail_r = match self.reasoning_framer.finish() {
            Ok(t) => t,
            Err(_) => {
                self.reasoning_framer = MiniMaxFramer::new();
                String::new()
            }
        };
        if !tail_r.is_empty() {
            out.push(dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: tail_r,
                ..Default::default()
            }));
        }
        if let Some(block) = self.reasoning_framer.tool_block.clone() {
            out.extend(self.emit_native_calls(&block));
            self.reasoning_framer.tool_block = None;
        }
        out
    }

    /// Port of `_emit_native_calls`.
    fn emit_native_calls(&mut self, block: &str) -> Vec<dl::IRStreamDelta> {
        match parse_tool_block(block, &self.tool_schemas, &self.tool_aliases) {
            Ok(calls) => native_calls_to_deltas(
                &calls,
                &mut self.inner.open_tool_indices,
                &mut self.inner.tool_names,
            ),
            Err(NimToolProtocolError(_)) => {
                vec![dl::IRStreamDelta::TextDelta(dl::TextDelta {
                    text: block.to_string(),
                })]
            }
        }
    }
}

impl WarningChannel for NimAdapter {
    fn translation_warnings(&mut self) -> &mut Vec<String> {
        &mut self.inner.warnings
    }
}

impl ProviderAdapter for NimAdapter {
    fn provider_type(&self) -> &'static str {
        "nvidia-nim"
    }

    fn headers(&self, key: &ProviderKeyRef) -> HashMap<String, String> {
        let mut h = HashMap::new();
        h.insert(
            "Authorization".to_string(),
            format!("Bearer {}", key.secret),
        );
        h
    }

    fn build_url(&self, base_url: &str, _model_id: &str, _stream: bool) -> String {
        format!("{}/chat/completions", base_url.trim_end_matches('/'))
    }

    fn encode_request(
        &mut self,
        req: &ir::Request,
        model_id: &str,
        deployment_params: &Map<String, Value>,
    ) -> Map<String, Value> {
        let mut body = self.inner.encode_request(req, model_id, deployment_params);
        for key in [
            "reasoning_effort",
            "reasoning",
            "reasoning_budget",
            "reasoning_tokens",
            "thinking",
            "thinking_budget_tokens",
        ] {
            body.remove(key);
        }
        for key in [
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
        ] {
            if body.contains_key(key) {
                self.inner.warn(format!(
                    "'{key}' is not supported by this provider and was dropped"
                ));
                body.remove(key);
            }
        }
        // Keep only non-reasoning sub-keys of any caller/deployment
        // `chat_template_kwargs`.
        if let Some(Value::Object(ctk)) = body.get_mut("chat_template_kwargs") {
            for key in ["thinking", "enable_thinking", "reasoning_budget"] {
                ctk.remove(key);
            }
            if ctk.is_empty() {
                body.remove("chat_template_kwargs");
            }
        }
        let g = &req.gen_params;
        let effort = g.effective_reasoning_effort();
        let budget = g.thinking_budget;
        if effort.as_deref() == Some("none") {
            let chat = chat_kwargs(&mut body);
            chat.insert("thinking".to_string(), json!(false));
            chat.insert("enable_thinking".to_string(), json!(false));
        } else if effort.is_some() || budget.is_some() {
            let chat = chat_kwargs(&mut body);
            chat.insert("thinking".to_string(), json!(true));
            chat.insert("enable_thinking".to_string(), json!(true));
            if let Some(budget) = budget {
                chat.insert("reasoning_budget".to_string(), json!(budget));
            } else if let Some(effort) = effort.as_ref() {
                chat.insert(
                    "reasoning_budget".to_string(),
                    json!(nim_effort_budget(effort)),
                );
            }
        }
        if let Some(Value::Array(tools)) = body.get("tools").cloned() {
            let (mut clean, declared) = sanitize_and_declare(&tools);
            self.declared_props = declared;
            body.insert(
                "tools".to_string(),
                Value::Array(std::mem::take(&mut clean)),
            );
        }
        body
    }

    fn decode_response(&mut self, status: u16, body: &[u8]) -> ir::AssistantTurn {
        let mut turn = self.inner.decode_response(status, body);
        if turn.tool_calls.is_empty() && !turn.text.is_empty() {
            if let Some((block_start, block_end, markup)) = detect_native_markup(&turn.text) {
                let calls = parse_tool_block(&markup, &HashMap::new(), &self.tool_aliases)
                    .unwrap_or_default();
                if !calls.is_empty() {
                    turn.text = format!("{}{}", &turn.text[..block_start], &turn.text[block_end..])
                        .trim()
                        .to_string();
                    for c in &calls {
                        turn.tool_calls.push(ir::ToolUsePart {
                            id: format!("call_nim_resp_{}", c.index),
                            name: c.name.clone(),
                            args: c.arguments.clone(),
                            raw_args: Some(
                                serde_json::to_string(&Value::Object(c.arguments.clone()))
                                    .unwrap_or_default(),
                            ),
                            ..Default::default()
                        });
                    }
                }
            }
        }
        self.unalias_turn_tool_calls(&mut turn);
        turn
    }

    fn decode_stream_event(&mut self, _event: &str, data: &str) -> Vec<dl::IRStreamDelta> {
        if data == "[DONE]" {
            let mut out = self.flush_framers();
            let flushed = self.flush_open_tools_draining();
            let had_tools = !flushed.is_empty();
            out.extend(flushed);
            if had_tools {
                out.push(dl::IRStreamDelta::Finish(dl::Finish {
                    stop_reason: Some(ir::StopReason::ToolCall),
                    stop_sequence: None,
                }));
            }
            out.push(dl::IRStreamDelta::StreamEnd);
            return out;
        }
        let chunk: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let Some(chunk) = chunk.as_object() else {
            return Vec::new();
        };
        let mut out: Vec<dl::IRStreamDelta> = Vec::new();
        if let Some(err) = chunk.get("error").and_then(Value::as_object) {
            out.extend(self.flush_open_tools_draining());
            let message = err
                .get("message")
                .filter(|v| py_truthy(v))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_else(|| "upstream stream error".to_string());
            out.push(dl::IRStreamDelta::StreamError(dl::StreamError {
                message,
                kind: "status".to_string(),
                status: None,
                etype: err.get("type").and_then(Value::as_str).map(String::from),
            }));
            return out;
        }
        if let Some(u) = chunk.get("usage").and_then(Value::as_object) {
            let dp = u
                .get("prompt_tokens_details")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let dc = u
                .get("completion_tokens_details")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            out.push(dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                prompt: token_count(u.get("prompt_tokens")),
                cached: token_count(dp.get("cached_tokens")),
                reasoning: token_count(dc.get("reasoning_tokens")),
                output: token_count(u.get("completion_tokens")),
                cached_in_prompt: Some(true),
                ..Default::default()
            }));
        }
        let choices: Vec<Value> = match chunk.get("choices") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        if choices.is_empty() {
            return out;
        }
        let Some(c) = choices[0].as_object() else {
            return out;
        };
        let delta = match c.get("delta") {
            Some(Value::Object(o)) => o.clone(),
            _ => Map::new(),
        };
        // Content goes through the framer: native tool markup is buffered and
        // parsed, visible text passes through.
        if let Some(content) = delta.get("content").and_then(Value::as_str) {
            if !content.is_empty() {
                let visible = Self::feed_safely(&mut self.content_framer, content, "content");
                if !visible.is_empty() {
                    out.push(dl::IRStreamDelta::TextDelta(dl::TextDelta {
                        text: visible,
                    }));
                }
                if let Some(block) = self.content_framer.tool_block.clone() {
                    out.extend(self.emit_native_calls(&block));
                    self.content_framer.tool_block = None;
                }
            }
        }
        let reasoning = delta
            .get("reasoning_content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                delta
                    .get("reasoning")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .map(str::to_string);
        if let Some(reasoning) = reasoning {
            let visible_r = Self::feed_safely(&mut self.reasoning_framer, &reasoning, "reasoning");
            if !visible_r.is_empty() {
                out.push(dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                    text: visible_r,
                    ..Default::default()
                }));
            }
            if let Some(block) = self.reasoning_framer.tool_block.clone() {
                out.extend(self.emit_native_calls(&block));
                self.reasoning_framer.tool_block = None;
            }
        }
        let tool_calls: Vec<Value> = match delta.get("tool_calls") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        for (i, tc) in tool_calls.iter().enumerate() {
            let Some(tc) = tc.as_object() else { continue };
            let idx = match tc.get("index") {
                Some(Value::Number(n)) => n.as_i64().unwrap_or(i as i64),
                _ => i as i64,
            };
            let fn_ = tc
                .get("function")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let name_fragment = as_str(fn_.get("name").unwrap_or(&Value::Null), "");
            if let Some(call_id) = tc.get("id").filter(|v| py_truthy(v)) {
                if self.inner.synthesized_opens.remove(&idx) {
                    self.inner.tool_names.insert(idx, name_fragment.clone());
                    self.inner.open_tool_ids.insert(idx, call_id.clone());
                    if let Some(args) = fn_.get("arguments").filter(|v| py_truthy(v)) {
                        let aliased = self
                            .inner
                            .tool_names
                            .get(&idx)
                            .and_then(|n| self.tool_aliases.get(n))
                            .map(|a| !a.is_empty())
                            .unwrap_or(false);
                        if aliased {
                            self.buffered_args
                                .entry(idx)
                                .or_default()
                                .push_str(&coerce_args_fragment(args));
                        } else {
                            out.push(dl::IRStreamDelta::ToolCallArgsDelta(
                                dl::ToolCallArgsDelta {
                                    index: idx,
                                    args_fragment: coerce_args_fragment(args),
                                },
                            ));
                        }
                    }
                    continue;
                }
                if self.inner.tool_call_continues(idx, call_id) {
                    if let Some(slot) = self.inner.pending_opens.get_mut(&idx) {
                        slot.1 = name_fragment.clone();
                    }
                } else {
                    if self.inner.open_tool_indices.contains(&idx) {
                        if let Some((cid, cname)) = self.inner.pending_opens.remove(&idx) {
                            out.push(dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
                                index: idx,
                                id: cid,
                                name: cname,
                                builtin: None,
                                block_type: Default::default(),
                            }));
                        }
                        self.flush_buffered_args(idx, &mut out);
                        out.push(dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                            index: idx,
                        }));
                    }
                    self.inner.open_tool_indices.insert(idx);
                    self.inner.open_tool_ids.insert(idx, call_id.clone());
                    self.inner.tool_names.insert(idx, name_fragment.clone());
                    self.inner
                        .pending_opens
                        .insert(idx, (wire_id(call_id), name_fragment.clone()));
                }
            } else if !name_fragment.is_empty() && self.inner.open_tool_indices.contains(&idx) {
                let accumulated =
                    self.inner.tool_names.get(&idx).cloned().unwrap_or_default() + &name_fragment;
                self.inner.tool_names.insert(idx, accumulated.clone());
                if let Some(slot) = self.inner.pending_opens.get_mut(&idx) {
                    slot.1 = accumulated;
                }
            }
            if let Some(args) = fn_.get("arguments").filter(|v| py_truthy(v)) {
                if let Some((cid, cname)) = self.inner.pending_opens.remove(&idx) {
                    out.push(dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
                        index: idx,
                        id: cid,
                        name: cname,
                        builtin: None,
                        block_type: Default::default(),
                    }));
                } else if !self.inner.open_tool_indices.contains(&idx) {
                    self.inner.open_tool_indices.insert(idx);
                    self.inner.tool_names.insert(idx, name_fragment.clone());
                    self.inner.synthesized_opens.insert(idx);
                    self.inner.open_tool_ids.insert(idx, json!(""));
                    out.push(dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
                        index: idx,
                        id: String::new(),
                        name: name_fragment.clone(),
                        builtin: None,
                        block_type: Default::default(),
                    }));
                }
                let aliased = self
                    .inner
                    .tool_names
                    .get(&idx)
                    .and_then(|n| self.tool_aliases.get(n))
                    .map(|a| !a.is_empty())
                    .unwrap_or(false);
                if aliased {
                    self.buffered_args
                        .entry(idx)
                        .or_default()
                        .push_str(&coerce_args_fragment(args));
                } else {
                    out.push(dl::IRStreamDelta::ToolCallArgsDelta(
                        dl::ToolCallArgsDelta {
                            index: idx,
                            args_fragment: coerce_args_fragment(args),
                        },
                    ));
                }
            }
        }
        if let Some(fr) = c.get("finish_reason").filter(|v| py_truthy(v)) {
            let flushed = self.flush_framers();
            out.extend(flushed);
            out.extend(self.flush_open_tools_draining());
            out.push(dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(tr::normalize_finish_reason(fr)),
                stop_sequence: None,
            }));
        }
        out
    }

    fn reset(&mut self) {
        self.inner.reset();
        self.content_framer = MiniMaxFramer::new();
        self.reasoning_framer = MiniMaxFramer::new();
        self.tool_schemas.clear();
        self.tool_aliases.clear();
        self.declared_props.clear();
        self.buffered_args.clear();
    }

    fn take_warnings(&mut self) -> Vec<String> {
        self.inner.take_warnings()
    }

    fn set_tool_context(&mut self, body: &Map<String, Value>) {
        self.tool_schemas = tool_schemas_from_body(body);
        if let Some(Value::Array(tools)) = body.get("tools") {
            self.tool_aliases = collect_nim_tool_aliases(tools, Some(&self.declared_props));
        }
    }
}

fn chat_kwargs(body: &mut Map<String, Value>) -> &mut Map<String, Value> {
    if !body
        .get("chat_template_kwargs")
        .map(|v| v.is_object())
        .unwrap_or(false)
    {
        body.insert(
            "chat_template_kwargs".to_string(),
            Value::Object(Map::new()),
        );
    }
    body.get_mut("chat_template_kwargs")
        .and_then(Value::as_object_mut)
        .expect("chat_template_kwargs is inserted above")
}

fn wire_id(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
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

    fn req() -> ir::Request {
        ir::Request {
            model: "m".into(),
            messages: vec![ir::Message {
                role: ir::Role::User,
                parts: vec![text_part("hi")],
            }],
            ..Default::default()
        }
    }

    fn encode(a: &mut NimAdapter, r: &ir::Request) -> Map<String, Value> {
        a.encode_request(r, "nim-model", &Map::new())
    }

    #[test]
    fn reasoning_becomes_chat_template_kwargs() {
        let mut a = NimAdapter::new();
        let mut r = req();
        r.gen_params.reasoning_effort = Some("high".into());
        let body = encode(&mut a, &r);
        assert!(!body.contains_key("reasoning_effort"));
        assert_eq!(
            body["chat_template_kwargs"],
            json!({"thinking": true, "enable_thinking": true, "reasoning_budget": 2048})
        );
        // A direct budget wins over the effort mapping.
        r.gen_params.thinking_budget = Some(700);
        let body = encode(&mut a, &r);
        assert_eq!(body["chat_template_kwargs"]["reasoning_budget"], json!(700));
        // "none" disables.
        r.gen_params.thinking_budget = None;
        r.gen_params.reasoning_effort = Some("none".into());
        let body = encode(&mut a, &r);
        assert_eq!(
            body["chat_template_kwargs"],
            json!({"thinking": false, "enable_thinking": false})
        );
    }

    #[test]
    fn platform_params_are_stripped_with_a_warning() {
        let mut a = NimAdapter::new();
        let mut r = req();
        r.extras.insert("logit_bias".to_string(), json!({}));
        r.extras.insert("store".to_string(), json!(true));
        let body = encode(&mut a, &r);
        assert!(!body.contains_key("logit_bias"));
        assert!(!body.contains_key("store"));
        assert!(a.inner.warnings.iter().any(|w| w.contains("logit_bias")));
    }

    #[test]
    fn tool_schemas_are_sanitized_and_aliases_recorded() {
        let mut a = NimAdapter::new();
        let mut r = req();
        r.tools = vec![ir::Tool {
            name: "f".into(),
            parameters_json_schema: json!({
                "type": "object",
                "additionalProperties": true,
                "properties": {"type": {"type": "string"}}
            })
            .as_object()
            .unwrap()
            .clone(),
            ..Default::default()
        }];
        let body = encode(&mut a, &r);
        let params = &body["tools"][0]["function"]["parameters"];
        assert!(params.get("additionalProperties").is_none());
        assert!(params["properties"].get("_nim_arg_type").is_some());
        a.set_tool_context(&body);
        assert_eq!(
            a.tool_aliases["f"].get("_nim_arg_type").map(String::as_str),
            Some("type")
        );
    }

    #[test]
    fn decode_response_converts_native_markup() {
        let mut a = NimAdapter::new();
        let body = serde_json::to_vec(&json!({
            "choices": [{"message": {"content":
                "]<]minimax[>[<tool_call>]<]minimax[>[<invoke name=\"lookup\">]<]minimax[>[<q>cats]<]minimax[>[</q>]<]minimax[>[</invoke>]<]minimax[>[</tool_call>"
            }, "finish_reason": "stop"}]
        }))
        .unwrap();
        let turn = a.decode_response(200, &body);
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].name, "lookup");
        assert_eq!(turn.tool_calls[0].args["q"], json!("cats"));
    }

    fn chunk(v: Value) -> String {
        serde_json::to_string(&v).unwrap()
    }

    #[test]
    fn stream_aliased_args_are_buffered_and_unaliasd_on_finish() {
        let mut a = NimAdapter::new();
        let mut r = req();
        r.tools = vec![ir::Tool {
            name: "f".into(),
            parameters_json_schema: json!({
                "type": "object",
                "properties": {"type": {"type": "string"}}
            })
            .as_object()
            .unwrap()
            .clone(),
            ..Default::default()
        }];
        let body = encode(&mut a, &r);
        a.set_tool_context(&body);
        let out = a.decode_stream_event(
            "",
            &chunk(
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1",
                "function":{"name":"f","arguments":"{\"_nim_arg_type\":\"x\"}"}}]}}]}),
            ),
        );
        // Only the Open is emitted; the args are buffered.
        assert!(matches!(&out[0], dl::IRStreamDelta::ToolCallOpen(o) if o.name == "f"));
        assert_eq!(out.len(), 1, "{out:?}");
        let out = a.decode_stream_event(
            "",
            &chunk(json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]})),
        );
        let args: Vec<&dl::IRStreamDelta> = out
            .iter()
            .filter(|d| matches!(d, dl::IRStreamDelta::ToolCallArgsDelta(_)))
            .collect();
        assert_eq!(args.len(), 1);
        match args[0] {
            dl::IRStreamDelta::ToolCallArgsDelta(t) => {
                assert_eq!(t.args_fragment, "{\"type\":\"x\"}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn stream_native_markup_becomes_tool_deltas() {
        let mut a = NimAdapter::new();
        let out = a.decode_stream_event(
            "",
            &chunk(json!({"choices":[{"delta":{"content":
                "]<]minimax[>[<tool_call>]<]minimax[>[<invoke name=\"f\">]<]minimax[>[<a>1]<]minimax[>[</a>]<]minimax[>[</invoke>]<]minimax[>[</tool_call>"
            }}]})),
        );
        assert!(matches!(&out[0], dl::IRStreamDelta::ToolCallOpen(o) if o.name == "f"));
        assert!(matches!(&out[1], dl::IRStreamDelta::ToolCallArgsDelta(_)));
        assert!(matches!(&out[2], dl::IRStreamDelta::ToolCallClose(_)));
    }

    #[test]
    fn stream_done_flushes_framers_then_tools() {
        let mut a = NimAdapter::new();
        // Visible text is emitted immediately; only a held partial marker
        // waits for the framer tail.
        let out = a.decode_stream_event(
            "",
            &chunk(json!({"choices":[{"delta":{"content":"partial ]<]minim"}}]})),
        );
        assert!(matches!(&out[0], dl::IRStreamDelta::TextDelta(t) if t.text == "partial "));
        let out = a.decode_stream_event("", "[DONE]");
        assert!(matches!(&out[0], dl::IRStreamDelta::TextDelta(t) if t.text == "]<]minim"));
        assert!(matches!(out.last(), Some(dl::IRStreamDelta::StreamEnd)));
    }

    #[test]
    fn malformed_native_markup_degrades_to_text() {
        let mut a = NimAdapter::new();
        let out = a.decode_stream_event(
            "",
            &chunk(
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1",
                "function":{"name":"f","arguments":"{}"}}]}}]}),
            ),
        );
        assert!(matches!(&out[0], dl::IRStreamDelta::ToolCallOpen(_)));
        // A frame whose content is a stray namespace degrades to plain text.
        let out = a.decode_stream_event(
            "",
            &chunk(json!({"choices":[{"delta":{"content":"]<]minimax[>[<bogus>"}}]})),
        );
        assert!(
            matches!(&out[0], dl::IRStreamDelta::TextDelta(_)),
            "{out:?}"
        );
    }
    #[test]
    fn token_count_round233_junk_degrades_to_zero() {
        // Round 233 / AUDIT #194 parity: a missing or typed-wrong usage
        // counter is 0, never a panic. `ir::coerce_int` rejects non-integral
        // and non-numeric values (including `bool`, which is not a token
        // count); `unwrap_or(0)` covers both a missing key and a rejected
        // value. Ported from Python's `_token_count` totality sweep.
        assert_eq!(token_count(None), 0);
        assert_eq!(token_count(Some(&json!(null))), 0);
        assert_eq!(token_count(Some(&json!(true))), 0);
        assert_eq!(token_count(Some(&json!(false))), 0);
        assert_eq!(token_count(Some(&json!("50"))), 0);
        assert_eq!(token_count(Some(&json!([1, 2]))), 0);
        assert_eq!(token_count(Some(&json!({"a": 1}))), 0);
        assert_eq!(token_count(Some(&json!(1.5))), 0);
        // Real counts, including the integral-float widening coerce_int allows.
        assert_eq!(token_count(Some(&json!(120))), 120);
        assert_eq!(token_count(Some(&json!(0))), 0);
        assert_eq!(token_count(Some(&json!(16.0))), 16);
    }
}
