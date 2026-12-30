//! Port of `wiwi/providers/openrouter_adapter.py` — OpenAI-compatible chat
//! completions with OpenRouter's parameter translation (`reasoning`,
//! `reasoning_details`, `max_completion_tokens`, mid-stream errors).

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::builtin_tools as bt;
use wiwi_ir::translation as tr;
use wiwi_streaming::deltas as dl;

use crate::base::{
    as_dict, as_list, as_str, coerce_args_fragment, ProviderAdapter, ProviderKeyRef, WarningChannel,
};
use crate::openai_adapter::OpenAIAdapter;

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

/// Port of `OpenRouterAdapter` (an `OpenAIAdapter` subclass in the Python).
#[derive(Debug, Default)]
pub struct OpenRouterAdapter {
    pub inner: OpenAIAdapter,
}

impl OpenRouterAdapter {
    pub fn new() -> Self {
        Self {
            inner: OpenAIAdapter::new(),
        }
    }

    fn warn(&mut self, message: impl Into<String>) {
        self.inner.warn(message);
    }

    /// `_encode_tools` — OpenRouter can host builtins (`openrouter:web_search`).
    fn encode_tools(&mut self, req: &ir::Request) -> Option<Vec<Value>> {
        if req.tools.is_empty() {
            return None;
        }
        let mut out: Vec<Value> = Vec::new();
        for t in &req.tools {
            let wt = t
                .builtin
                .as_ref()
                .and_then(|b| bt::wire_type_for("openrouter", b));
            if let Some(builtin) = t.builtin.as_ref() {
                let Some(wt) = wt else {
                    self.warn(format!(
                        "provider-hosted tool '{}' ({}) is not supported by \
                         OpenRouter and was dropped",
                        t.name, builtin
                    ));
                    continue;
                };
                let empty = Map::new();
                let cfg = t.builtin_config.as_ref().unwrap_or(&empty);
                let mut params = Map::new();
                for k in [
                    "max_uses",
                    "allowed_domains",
                    "user_location",
                    "search_context_size",
                ] {
                    if let Some(v) = cfg.get(k) {
                        params.insert(k.to_string(), v.clone());
                    }
                }
                // OpenRouter spells the domain blocklist `excluded_domains`.
                if let Some(blocked) = cfg.get("blocked_domains") {
                    params.insert("excluded_domains".to_string(), blocked.clone());
                }
                out.push(json!({"type": wt, "parameters": params}));
                continue;
            }
            let mut description = t.description.clone();
            if let Some(examples) = t.input_examples.as_ref().filter(|e| !e.is_empty()) {
                let rendered = serde_json::to_string(examples).unwrap_or_default();
                description = if t.description.is_empty() {
                    format!("Example inputs:\n{rendered}")
                } else {
                    format!("{}\n\nExample inputs:\n{rendered}", t.description)
                };
            }
            let mut f = Map::new();
            f.insert("name".to_string(), json!(t.name));
            f.insert("description".to_string(), json!(description));
            f.insert(
                "parameters".to_string(),
                Value::Object(t.parameters_json_schema.clone()),
            );
            if let Some(strict) = t.strict {
                f.insert("strict".to_string(), json!(strict));
            }
            out.push(json!({"type": "function", "function": f}));
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }
}

impl WarningChannel for OpenRouterAdapter {
    fn translation_warnings(&mut self) -> &mut Vec<String> {
        &mut self.inner.warnings
    }
}

impl ProviderAdapter for OpenRouterAdapter {
    fn provider_type(&self) -> &'static str {
        "openrouter"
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
        // Delegate the bulk to the OpenAI encoder, then apply OpenRouter's
        // translations. The Python overrides `_encode_tools`, so the base
        // encoder renders the tool list through THE SUBCLASS; here the inner
        // adapter's own (function-only) rendering is discarded and replaced.
        let mut body =
            self.inner
                .encode_request_for_subclass_tools(req, model_id, deployment_params);
        self.inner
            .warnings
            .retain(|w| !(w.contains("provider-hosted tool") && w.contains("was dropped")));
        body.remove("tools");
        body.remove("tool_choice");
        if let Some(tools) = self.encode_tools(req) {
            body.insert("tools".to_string(), Value::Array(tools));
            if let Some(tc) = req.tool_choice.as_ref() {
                match tc {
                    ir::ToolChoice::None => {
                        body.insert("tool_choice".to_string(), json!("none"));
                    }
                    ir::ToolChoice::Auto => {
                        body.insert("tool_choice".to_string(), json!("auto"));
                    }
                    ir::ToolChoice::Required => {
                        body.insert("tool_choice".to_string(), json!("required"));
                    }
                    ir::ToolChoice::Named(name) => {
                        body.insert(
                            "tool_choice".to_string(),
                            json!({"type": "function", "function": {"name": name}}),
                        );
                    }
                }
            }
        }
        body.remove("reasoning_effort");
        if let Some(ir::ToolChoice::Named(name)) = req.tool_choice.as_ref() {
            if req
                .tools
                .iter()
                .any(|t| t.builtin.as_deref() == Some(name.as_str()))
            {
                if let Some(wire_type) = bt::wire_type_for("openrouter", name) {
                    body.insert("tool_choice".to_string(), json!({"type": wire_type}));
                }
            }
        }
        // OpenRouter does not accept history reasoning fields.
        if let Some(Value::Array(messages)) = body.get_mut("messages") {
            for m in messages.iter_mut() {
                if let Some(m) = m.as_object_mut() {
                    if m.get("role").and_then(Value::as_str) == Some("assistant") {
                        m.remove("reasoning");
                        m.remove("reasoning_content");
                    }
                }
            }
        }
        // `max_tokens` is deprecated on OpenRouter.
        if let Some(v) = body.remove("max_tokens") {
            body.insert("max_completion_tokens".to_string(), v);
        }
        let g = &req.gen_params;
        let effort = g.effective_reasoning_effort();
        let direct_budget = g.thinking_budget;
        let mut reasoning_obj: Option<Map<String, Value>> = None;
        if g.thinking_budget == Some(0) {
            reasoning_obj = Some(json!({"enabled": false}).as_object().unwrap().clone());
        } else if let Some(budget) = direct_budget {
            reasoning_obj = Some(
                json!({"max_tokens": budget.max(1024)})
                    .as_object()
                    .unwrap()
                    .clone(),
            );
        } else if effort.as_deref() == Some("none") {
            reasoning_obj = Some(json!({"enabled": false}).as_object().unwrap().clone());
        } else if let Some(effort) = effort.as_deref() {
            if ["max", "xhigh", "high", "medium", "low", "minimal"].contains(&effort) {
                reasoning_obj = Some(json!({"effort": effort}).as_object().unwrap().clone());
            }
        }
        if let Some(obj) = reasoning_obj.as_ref() {
            body.insert("reasoning".to_string(), Value::Object(obj.clone()));
        }
        // Reasoning is part of the visible output budget: keep
        // max_tokens > budget.
        if let Some(obj) = reasoning_obj.as_ref() {
            if let Some(budget) = obj.get("max_tokens").and_then(ir::coerce_int) {
                let limit = body.get("max_completion_tokens").and_then(ir::coerce_int);
                if let Some(limit) = limit {
                    if limit <= budget {
                        body.insert("max_completion_tokens".to_string(), json!(budget + 1024));
                    }
                }
            }
        }
        if body.get("stream").map(py_truthy).unwrap_or(false) && !req.stream_options_include_usage {
            body.remove("stream_options");
        }
        if req.gen_params.top_k.is_some() {
            self.warn("top_k has no OpenRouter equivalent and was dropped");
        }
        body
    }

    fn decode_response(&mut self, _status: u16, body: &[u8]) -> ir::AssistantTurn {
        let data: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let data = as_dict(&data);
        let choices = as_list(data.get("choices").unwrap_or(&Value::Null));
        let choice = as_dict(choices.first().unwrap_or(&Value::Null));
        let message = as_dict(choice.get("message").unwrap_or(&Value::Null));
        let mut content: String = match message.get("content") {
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|part| part.as_object())
                .filter(|part| {
                    matches!(
                        part.get("type").and_then(Value::as_str),
                        Some("text" | "output_text")
                    )
                })
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect(),
            Some(Value::String(s)) => s.clone(),
            _ => message
                .get("refusal")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        };
        if content.is_empty() {
            content = String::new();
        }
        let mut turn = ir::AssistantTurn {
            text: content,
            ..Default::default()
        };
        let reasoning_str = message
            .get("reasoning")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                message
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
        if let Some(r) = reasoning_str {
            turn.thinking.push(ir::ThinkingPart {
                text: r.to_string(),
                ..Default::default()
            });
        }
        for rd in as_list(message.get("reasoning_details").unwrap_or(&Value::Null)) {
            let Some(rd) = rd.as_object() else { continue };
            match rd.get("type").and_then(Value::as_str).unwrap_or("") {
                "reasoning.text" => turn.thinking.push(ir::ThinkingPart {
                    text: rd
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    signature: rd
                        .get("signature")
                        .and_then(Value::as_str)
                        .map(String::from),
                    ..Default::default()
                }),
                "reasoning.summary" => turn.thinking.push(ir::ThinkingPart {
                    text: rd
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    ..Default::default()
                }),
                "reasoning.encrypted" => turn.thinking.push(ir::ThinkingPart {
                    text: rd
                        .get("data")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    signature: rd.get("id").and_then(Value::as_str).map(String::from),
                    ..Default::default()
                }),
                _ => {}
            }
        }
        for tc in as_list(message.get("tool_calls").unwrap_or(&Value::Null)) {
            let Some(tc) = tc.as_object() else { continue };
            let fn_ = as_dict(tc.get("function").unwrap_or(&Value::Null));
            let (args, raw_args) = match fn_.get("arguments") {
                Some(Value::Object(o)) => (
                    o.clone(),
                    serde_json::to_string(&Value::Object(o.clone())).unwrap_or_default(),
                ),
                Some(Value::String(s)) => {
                    let raw = if s.is_empty() {
                        "{}".to_string()
                    } else {
                        s.clone()
                    };
                    let parsed = match serde_json::from_str::<Value>(&raw) {
                        Ok(Value::Object(o)) => o,
                        Ok(_) => Map::new(),
                        Err(_) => {
                            wiwi_streaming::partial_json::repair_to_object(&raw).unwrap_or_default()
                        }
                    };
                    (parsed, raw)
                }
                _ => (Map::new(), "{}".to_string()),
            };
            turn.tool_calls.push(ir::ToolUsePart {
                id: as_str(tc.get("id").unwrap_or(&Value::Null), ""),
                name: as_str(fn_.get("name").unwrap_or(&Value::Null), ""),
                args,
                raw_args: Some(raw_args),
                ..Default::default()
            });
        }
        turn.stop_reason =
            tr::normalize_finish_reason(choice.get("finish_reason").unwrap_or(&json!("stop")));
        let u = as_dict(data.get("usage").unwrap_or(&Value::Null));
        let details_p = as_dict(u.get("prompt_tokens_details").unwrap_or(&Value::Null));
        let details_c = as_dict(u.get("completion_tokens_details").unwrap_or(&Value::Null));
        turn.usage = ir::Usage {
            prompt_tokens: token_count(u.get("prompt_tokens")),
            completion_tokens: token_count(u.get("completion_tokens")),
            cached_tokens: token_count(details_p.get("cached_tokens")),
            reasoning_tokens: token_count(details_c.get("reasoning_tokens")),
            cached_in_prompt: Some(true),
            ..Default::default()
        };
        turn
    }

    fn decode_stream_event(&mut self, _event: &str, data: &str) -> Vec<dl::IRStreamDelta> {
        if data == "[DONE]" {
            let mut out = self.inner.flush_open_tools();
            if !out.is_empty() {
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
        let top_error = chunk.get("error").and_then(Value::as_object).cloned();
        let choices: Vec<Value> = match chunk.get("choices") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        if let Some(top_error) = top_error {
            let message = top_error
                .get("message")
                .filter(|v| py_truthy(v))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_else(|| "OpenRouter stream error".to_string());
            let mut out = self.inner.flush_open_tools();
            out.push(dl::IRStreamDelta::StreamError(dl::StreamError {
                message,
                kind: "status".to_string(),
                status: None,
                etype: None,
            }));
            return out;
        }
        let mut out: Vec<dl::IRStreamDelta> = Vec::new();
        if let Some(u) = chunk.get("usage").and_then(Value::as_object) {
            let dp = as_dict(u.get("prompt_tokens_details").unwrap_or(&Value::Null));
            let dc = as_dict(u.get("completion_tokens_details").unwrap_or(&Value::Null));
            out.push(dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                prompt: token_count(u.get("prompt_tokens")),
                cached: token_count(dp.get("cached_tokens")),
                reasoning: token_count(dc.get("reasoning_tokens")),
                output: token_count(u.get("completion_tokens")),
                cached_in_prompt: Some(true),
                ..Default::default()
            }));
        }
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
        if let Some(content) = delta.get("content").and_then(Value::as_str) {
            if !content.is_empty() {
                out.push(dl::IRStreamDelta::TextDelta(dl::TextDelta {
                    text: content.to_string(),
                }));
            }
        }
        let reasoning_text = delta
            .get("reasoning")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                delta
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
        if let Some(r) = reasoning_text {
            out.push(dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: r.to_string(),
                ..Default::default()
            }));
        }
        for rd in as_list(delta.get("reasoning_details").unwrap_or(&Value::Null)) {
            let Some(rd) = rd.as_object() else { continue };
            match rd.get("type").and_then(Value::as_str).unwrap_or("") {
                "reasoning.text" => {
                    let text = rd.get("text").and_then(Value::as_str).unwrap_or("");
                    if !text.is_empty() {
                        out.push(dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                            text: text.to_string(),
                            signature: rd
                                .get("signature")
                                .and_then(Value::as_str)
                                .map(String::from),
                            ..Default::default()
                        }));
                    }
                }
                "reasoning.summary" => {
                    let summary = rd.get("summary").and_then(Value::as_str).unwrap_or("");
                    if !summary.is_empty() {
                        out.push(dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                            text: summary.to_string(),
                            ..Default::default()
                        }));
                    }
                }
                "reasoning.encrypted" => {
                    let encrypted = rd.get("data").and_then(Value::as_str).unwrap_or("");
                    if !encrypted.is_empty() {
                        out.push(dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                            text: encrypted.to_string(),
                            signature: rd.get("id").and_then(Value::as_str).map(String::from),
                            ..Default::default()
                        }));
                    }
                }
                _ => {}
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
            let fn_ = as_dict(tc.get("function").unwrap_or(&Value::Null));
            let name_fragment = as_str(fn_.get("name").unwrap_or(&Value::Null), "");
            let call_id = as_str(tc.get("id").unwrap_or(&Value::Null), "");
            if !call_id.is_empty() {
                if self.inner.synthesized_opens.remove(&idx) {
                    self.inner.tool_names.insert(idx, name_fragment.clone());
                    self.inner.open_tool_ids.insert(idx, json!(call_id));
                    if let Some(args) = fn_.get("arguments").filter(|v| py_truthy(v)) {
                        out.push(dl::IRStreamDelta::ToolCallArgsDelta(
                            dl::ToolCallArgsDelta {
                                index: idx,
                                args_fragment: coerce_args_fragment(args),
                            },
                        ));
                    }
                    continue;
                }
                if self.inner.tool_call_continues(idx, &json!(call_id)) {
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
                        out.push(dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                            index: idx,
                        }));
                    }
                    self.inner.open_tool_indices.insert(idx);
                    self.inner.open_tool_ids.insert(idx, json!(call_id));
                    self.inner.tool_names.insert(idx, name_fragment.clone());
                    self.inner
                        .pending_opens
                        .insert(idx, (call_id, name_fragment.clone()));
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
                out.push(dl::IRStreamDelta::ToolCallArgsDelta(
                    dl::ToolCallArgsDelta {
                        index: idx,
                        args_fragment: coerce_args_fragment(args),
                    },
                ));
            }
        }
        if let Some(fr) = c.get("finish_reason").filter(|v| py_truthy(v)) {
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
                out.push(dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                    index: open_idx,
                }));
            }
            self.inner.open_tool_indices.clear();
            self.inner.tool_names.clear();
            self.inner.pending_opens.clear();
            self.inner.synthesized_opens.clear();
            self.inner.open_tool_ids.clear();
            out.push(dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(tr::normalize_finish_reason(fr)),
                stop_sequence: None,
            }));
        }
        out
    }

    fn reset(&mut self) {
        self.inner.reset();
    }

    fn take_warnings(&mut self) -> Vec<String> {
        self.inner.take_warnings()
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

    fn encode(a: &mut OpenRouterAdapter, r: &ir::Request) -> Map<String, Value> {
        a.encode_request(r, "or-model", &Map::new())
    }

    #[test]
    fn subclass_tools_do_not_emit_base_tool_drop_warnings() {
        let mut r = req(vec![]);
        let mut tool = ir::Tool::new("fn1", "desc");
        tool.cache_control = Some(Map::new());
        tool.defer_loading = Some(true);
        r.tools = vec![tool];

        let mut base = OpenAIAdapter::new();
        base.encode_request(&r, "m", &Map::new());
        let base_warnings = base.take_warnings();
        assert!(base_warnings.iter().any(|w| w.contains("cache_control")));
        assert!(base_warnings.iter().any(|w| w.contains("defer_loading")));

        let mut or = OpenRouterAdapter::new();
        encode(&mut or, &r);
        let warnings = or.take_warnings();
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn reasoning_budget_wins_and_renames_max_tokens() {
        let mut a = OpenRouterAdapter::new();
        let mut r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("x")],
        }]);
        r.gen_params.max_tokens = Some(200);
        r.gen_params.thinking_budget = Some(500);
        let body = encode(&mut a, &r);
        assert!(!body.contains_key("max_tokens"));
        assert_eq!(body["max_completion_tokens"], json!(2048));
        assert_eq!(body["reasoning"], json!({"max_tokens": 1024}));
    }

    #[test]
    fn effort_maps_to_reasoning_effort_object() {
        let mut a = OpenRouterAdapter::new();
        let mut r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("x")],
        }]);
        r.gen_params.reasoning_effort = Some("high".into());
        let body = encode(&mut a, &r);
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
        assert!(!body.contains_key("reasoning_effort"));
        // Zero budget disables.
        r.gen_params.reasoning_effort = None;
        r.gen_params.thinking_budget = Some(0);
        let body = encode(&mut a, &r);
        assert_eq!(body["reasoning"], json!({"enabled": false}));
        // An unknown level is never forwarded.
        r.gen_params.thinking_budget = None;
        r.gen_params.reasoning_effort = Some("turbo".into());
        let body = encode(&mut a, &r);
        assert!(!body.contains_key("reasoning"));
    }

    #[test]
    fn hosted_web_search_is_renderable() {
        let mut a = OpenRouterAdapter::new();
        let mut r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("x")],
        }]);
        r.tools = vec![ir::Tool {
            name: "web_search".into(),
            builtin: Some("web_search".into()),
            builtin_config: Some(
                [("blocked_domains".to_string(), json!(["x.com"]))]
                    .into_iter()
                    .collect(),
            ),
            ..Default::default()
        }];
        let body = encode(&mut a, &r);
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], json!("openrouter:web_search"));
        assert_eq!(tools[0]["parameters"]["excluded_domains"], json!(["x.com"]));
    }

    #[test]
    fn history_reasoning_is_stripped() {
        let mut a = OpenRouterAdapter::new();
        let r = req(vec![ir::Message {
            role: ir::Role::Assistant,
            parts: vec![
                ir::Part::Thinking(ir::ThinkingPart {
                    text: "why".into(),
                    ..Default::default()
                }),
                text_part("answer"),
            ],
        }]);
        let body = encode(&mut a, &r);
        assert!(body["messages"][0].get("reasoning_content").is_none());
    }

    #[test]
    fn decode_response_flattens_content_array_and_reasoning_details() {
        let body = br#"{"choices":[{"message":{"content":[{"type":"text","text":"a"},{"type":"image","text":"x"},{"type":"text","text":"b"}],
            "reasoning":"r",
            "reasoning_details":[{"type":"reasoning.text","text":"t","signature":"S"},
                {"type":"reasoning.summary","summary":"sum"},
                {"type":"reasoning.encrypted","data":"enc","id":"id1"}],
            "tool_calls":[{"id":"c1","function":{"name":"f","arguments":"{\"a\":1}"}}]},
            "finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":5,"completion_tokens":2,
                "prompt_tokens_details":{"cached_tokens":1}}}"#;
        let turn = OpenRouterAdapter::new().decode_response(200, body);
        assert_eq!(turn.text, "ab");
        assert_eq!(turn.thinking.len(), 4);
        assert_eq!(turn.thinking[1].signature.as_deref(), Some("S"));
        assert_eq!(turn.thinking[2].text, "sum");
        assert_eq!(turn.thinking[3].signature.as_deref(), Some("id1"));
        assert_eq!(turn.tool_calls[0].args["a"], json!(1));
        assert_eq!(turn.stop_reason, ir::StopReason::ToolCall);
        assert_eq!(turn.usage.cached_tokens, 1);
        assert_eq!(turn.usage.cached_in_prompt, Some(true));
    }

    fn ev(a: &mut OpenRouterAdapter, v: Value) -> Vec<dl::IRStreamDelta> {
        a.decode_stream_event("", &serde_json::to_string(&v).unwrap())
    }

    #[test]
    fn stream_mid_stream_error_closes_open_calls_first() {
        let mut a = OpenRouterAdapter::new();
        ev(
            &mut a,
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1",
                "function":{"name":"f"}}]}}]}),
        );
        let out = ev(&mut a, json!({"error":{"message":"upstream failed"}}));
        assert!(matches!(&out[0], dl::IRStreamDelta::ToolCallOpen(_)));
        assert!(matches!(&out[1], dl::IRStreamDelta::ToolCallClose(_)));
        assert!(
            matches!(&out[2], dl::IRStreamDelta::StreamError(e) if e.message == "upstream failed")
        );
    }

    #[test]
    fn stream_reasoning_details_become_thinking_deltas() {
        let mut a = OpenRouterAdapter::new();
        let out = ev(
            &mut a,
            json!({"choices":[{"delta":{"reasoning_details":[
                {"type":"reasoning.text","text":"t","signature":"S"},
                {"type":"reasoning.summary","summary":"s"}]}}]}),
        );
        assert_eq!(out.len(), 2);
        assert!(
            matches!(&out[0], dl::IRStreamDelta::ThinkingDelta(t) if t.signature.as_deref() == Some("S"))
        );
        assert!(matches!(&out[1], dl::IRStreamDelta::ThinkingDelta(t) if t.text == "s"));
    }

    #[test]
    fn stream_finish_closes_every_open_tool() {
        let mut a = OpenRouterAdapter::new();
        ev(
            &mut a,
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1",
                "function":{"name":"f","arguments":"{}"}}]}}]}),
        );
        let out = ev(
            &mut a,
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        );
        assert!(matches!(&out[0], dl::IRStreamDelta::ToolCallClose(c) if c.index == 0));
        assert!(
            matches!(&out[1], dl::IRStreamDelta::Finish(f) if f.stop_reason == Some(ir::StopReason::ToolCall))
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
