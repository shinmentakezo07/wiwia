//! Port of `wiwi/providers/gemini_adapter.py` — Google Gemini:
//! `generateContent` REST + `alt=sse` streaming.

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::builtin_tools as bt;
use wiwi_streaming::deltas as dl;

use crate::base::{
    as_dict, as_list, as_str, unhonoured_platform_params, ProviderAdapter, ProviderKeyRef,
    WarningChannel,
};

/// Process-wide counter making Gemini's synthetic tool ids unique ACROSS
/// requests (`_TOOL_ID_SEQ`).
static TOOL_ID_SEQ: AtomicU64 = AtomicU64::new(0);

fn synthetic_tool_id(name: &str) -> String {
    let n = TOOL_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("call_{}_{n}", if name.is_empty() { "x" } else { name })
}

fn token_count(value: Option<&Value>) -> i64 {
    value.and_then(ir::coerce_int).unwrap_or(0)
}

/// Port of `_FINISH_MAP` — Gemini `finishReason` → IR stop reason.
pub fn finish_reason(raw: Option<&str>) -> ir::StopReason {
    match raw.unwrap_or("") {
        "MAX_TOKENS" => ir::StopReason::Length,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED" | "SPII" => {
            ir::StopReason::ContentFilter
        }
        _ => ir::StopReason::Stop,
    }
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

fn text_of(value: &Value) -> String {
    value.as_str().unwrap_or("").to_string()
}

/// Port of `GeminiAdapter`.
#[derive(Debug, Default)]
pub struct GeminiAdapter {
    pub warnings: Vec<String>,
    started: bool,
    saw_function_call: bool,
    tool_seq: i64,
    /// A stream's terminal tail (UsageFinal + Finish + StreamEnd) may be
    /// emitted exactly once (AUDIT #161).
    saw_tail: bool,
}

impl GeminiAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    fn function_calling_config(req: &ir::Request) -> Option<Value> {
        match req.tool_choice.as_ref()? {
            ir::ToolChoice::None => Some(json!({"mode": "NONE"})),
            ir::ToolChoice::Required => Some(json!({"mode": "ANY"})),
            ir::ToolChoice::Named(name) => {
                Some(json!({"mode": "ANY", "allowedFunctionNames": [name]}))
            }
            ir::ToolChoice::Auto => Some(json!({"mode": "AUTO"})),
        }
    }

    fn usage_from(u: &Map<String, Value>) -> dl::UsageFinal {
        dl::UsageFinal {
            prompt: token_count(u.get("promptTokenCount")),
            cached: token_count(u.get("cachedContentTokenCount")),
            reasoning: token_count(u.get("thoughtsTokenCount")),
            output: token_count(u.get("candidatesTokenCount"))
                + token_count(u.get("thoughtsTokenCount")),
            cached_in_prompt: Some(true),
            ..Default::default()
        }
    }
}

impl WarningChannel for GeminiAdapter {
    fn translation_warnings(&mut self) -> &mut Vec<String> {
        &mut self.warnings
    }
}

impl ProviderAdapter for GeminiAdapter {
    fn provider_type(&self) -> &'static str {
        "gemini"
    }

    fn headers(&self, _key: &ProviderKeyRef) -> std::collections::HashMap<String, String> {
        // The key goes in the querystring.
        std::collections::HashMap::new()
    }

    fn build_url(&self, base_url: &str, model_id: &str, stream: bool) -> String {
        let base = match base_url.trim_end_matches('/') {
            "" => "https://generativelanguage.googleapis.com/v1beta",
            other => other,
        };
        let method = if stream {
            "streamGenerateContent?alt=sse&key="
        } else {
            "generateContent?key="
        };
        format!("{base}/models/{model_id}:{method}")
    }

    fn encode_request(
        &mut self,
        req: &ir::Request,
        _model_id: &str,
        deployment_params: &Map<String, Value>,
    ) -> Map<String, Value> {
        let g = &req.gen_params;
        let mut system_parts: Vec<String> = Vec::new();
        let mut contents: Vec<Value> = Vec::new();
        // Gemini requires functionResponse.name to be the *function* name.
        let mut tool_names: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for m in &req.messages {
            for p in &m.parts {
                if let ir::Part::ToolUse(t) = p {
                    tool_names.insert(t.id.clone(), t.name.clone());
                }
            }
        }
        let mut seen_non_system = false;
        for m in &req.messages {
            if m.role == ir::Role::System && !seen_non_system {
                system_parts.extend(m.parts.iter().filter_map(|p| match p {
                    ir::Part::Text(t) => Some(t.text.clone()),
                    _ => None,
                }));
                continue;
            }
            if m.role == ir::Role::System {
                // Mid-conversation system message: fold it in place as
                // explicitly-marked user text (AUDIT #328).
                let mut parts: Vec<Value> = m
                    .parts
                    .iter()
                    .filter_map(|p| match p {
                        ir::Part::Text(t) if !t.text.is_empty() => {
                            Some(json!({"text": format!("[system]\n{}", t.text)}))
                        }
                        _ => None,
                    })
                    .collect();
                if !parts.is_empty() {
                    let merged = match contents.last_mut() {
                        Some(last) if last["role"] == json!("user") => {
                            if let Some(Value::Array(existing)) =
                                last.get_mut("parts").map(|p| p as &mut Value)
                            {
                                existing.extend(std::mem::take(&mut parts));
                            }
                            true
                        }
                        _ => false,
                    };
                    if !merged {
                        contents.push(json!({"role": "user", "parts": parts}));
                    }
                }
                continue;
            }
            seen_non_system = true;
            let role = if m.role == ir::Role::Assistant {
                "model"
            } else {
                "user"
            };
            let mut parts: Vec<Value> = Vec::new();
            for p in &m.parts {
                match p {
                    ir::Part::Thinking(t) => {
                        if t.block_type == ir::ThinkingBlockType::RedactedThinking {
                            self.warn(
                                "a redacted thinking block was dropped: Gemini \
                                 cannot replay encrypted reasoning",
                            );
                            continue;
                        }
                        let mut entry = Map::new();
                        entry.insert("text".to_string(), json!(t.text));
                        entry.insert("thought".to_string(), json!(true));
                        if let Some(sig) = t.signature.as_ref().filter(|s| !s.is_empty()) {
                            entry.insert("thoughtSignature".to_string(), json!(sig));
                        }
                        parts.push(Value::Object(entry));
                    }
                    ir::Part::Image(img) => {
                        if img.file_id.as_deref().is_some_and(|s| !s.is_empty()) {
                            self.warn(
                                "a Files-API image reference was dropped: Gemini \
                                 has no equivalent",
                            );
                        } else if let Some(b64) = img.b64.as_ref().filter(|b| !b.is_empty()) {
                            parts.push(json!({
                                "inline_data": {"mime_type": img.mime, "data": b64}
                            }));
                        } else if let Some(url) = img.url.as_ref().filter(|u| !u.is_empty()) {
                            parts.push(json!({"file_data": {"file_uri": url}}));
                        }
                    }
                    ir::Part::Text(t) => parts.push(json!({"text": t.text})),
                    ir::Part::Document(d) => {
                        if d.file_id.as_deref().is_some_and(|s| !s.is_empty()) {
                            self.warn(
                                "a Files-API document reference was dropped: Gemini \
                                 has no equivalent",
                            );
                        } else if let Some(b64) = d.b64.as_ref().filter(|b| !b.is_empty()) {
                            parts.push(json!({
                                "inline_data": {"mime_type": d.mime, "data": b64}
                            }));
                        } else if let Some(url) = d.url.as_ref().filter(|u| !u.is_empty()) {
                            parts.push(json!({"file_data": {"file_uri": url}}));
                        }
                        if d.name.as_deref().is_some_and(|s| !s.is_empty())
                            || d.context.as_deref().is_some_and(|s| !s.is_empty())
                        {
                            self.warn(
                                "a document's title/context was dropped: Gemini \
                                 has no field for it",
                            );
                        }
                    }
                    ir::Part::Audio(_) => {
                        self.warn(
                            "an audio attachment was dropped: this provider does \
                             not accept the inbound audio shape",
                        );
                    }
                    ir::Part::ToolUse(t) => {
                        if t.builtin.is_some() {
                            continue;
                        }
                        parts.push(json!({"functionCall": {"name": t.name, "args": t.args}}));
                    }
                    ir::Part::ToolResult(r) => {
                        if r.block_type != "tool_result" {
                            parts.push(json!({"text": r.content}));
                            continue;
                        }
                        let resp = match serde_json::from_str::<Value>(&r.content) {
                            Ok(v) => v,
                            Err(_) => json!({"result": r.content}),
                        };
                        let fname = tool_names
                            .get(&r.tool_use_id)
                            .filter(|s| !s.is_empty())
                            .cloned()
                            .unwrap_or_else(|| {
                                r.tool_use_id
                                    .strip_prefix("call_")
                                    .unwrap_or(&r.tool_use_id)
                                    .to_string()
                            });
                        parts.push(json!({"functionResponse": {"name": fname, "response": resp}}));
                        if !r.images.is_empty() {
                            self.warn(
                                "tool-result images were dropped: this provider \
                                 does not reliably accept them in a function \
                                 response",
                            );
                        }
                    }
                }
            }
            if !parts.is_empty() {
                let merged = match contents.last_mut() {
                    Some(last) if last["role"] == json!(role) => {
                        if let Some(Value::Array(existing)) =
                            last.get_mut("parts").map(|p| p as &mut Value)
                        {
                            existing.extend(std::mem::take(&mut parts));
                        }
                        true
                    }
                    _ => false,
                };
                if !merged {
                    contents.push(json!({"role": role, "parts": parts}));
                }
            }
        }
        let mut body = Map::new();
        body.insert("contents".to_string(), Value::Array(contents));
        if !system_parts.is_empty() {
            body.insert(
                "systemInstruction".to_string(),
                json!({"parts": [{"text": system_parts.join("\n")}]}),
            );
        }
        let mut gen = Map::new();
        let mt = g
            .max_tokens
            .or_else(|| deployment_params.get("max_tokens").and_then(ir::coerce_int));
        if let Some(mt) = mt {
            gen.insert("maxOutputTokens".to_string(), json!(mt));
        }
        if let Some(t) = g.temperature {
            gen.insert("temperature".to_string(), json!(t));
        }
        if let Some(p) = g.top_p {
            gen.insert("topP".to_string(), json!(p));
        }
        if let Some(k) = g.top_k {
            gen.insert("topK".to_string(), json!(k));
        }
        if !g.stop.is_empty() {
            gen.insert("stopSequences".to_string(), json!(g.stop));
        }
        if g.seed.is_some() {
            self.warn("seed has no Gemini equivalent and was dropped");
        }
        for name in unhonoured_platform_params(&req.extras) {
            self.warn(format!("'{name}' has no Gemini equivalent and was dropped"));
        }
        match g.response_format.as_ref() {
            Some(ir::ResponseFormat::JsonObject) => {
                gen.insert("responseMimeType".to_string(), json!("application/json"));
            }
            Some(ir::ResponseFormat::JsonSchema {
                json_schema, name, ..
            }) => {
                gen.insert("responseMimeType".to_string(), json!("application/json"));
                if !json_schema.is_empty() {
                    gen.insert(
                        "responseSchema".to_string(),
                        Value::Object(json_schema.clone()),
                    );
                }
                if let Some(name) = name.as_ref().filter(|n| !n.is_empty()) {
                    let mut with_title = Map::new();
                    with_title.insert("title".to_string(), json!(name));
                    for (k, v) in json_schema {
                        with_title.insert(k.clone(), v.clone());
                    }
                    gen.insert("responseSchema".to_string(), Value::Object(with_title));
                }
            }
            _ => {}
        }
        // Reasoning effort → thinkingConfig.
        let thinking_budget = g.effective_thinking_budget();
        if g.thinking_budget == Some(0) || g.reasoning_effort.as_deref() == Some("none") {
            gen.insert("thinkingConfig".to_string(), json!({"thinkingBudget": 0}));
        } else if let Some(budget) = thinking_budget {
            gen.insert(
                "thinkingConfig".to_string(),
                json!({"thinkingBudget": budget}),
            );
        }
        if !gen.is_empty() {
            body.insert("generationConfig".to_string(), Value::Object(gen));
        }
        if !req.tools.is_empty() {
            let mut decls: Vec<Value> = Vec::new();
            for t in &req.tools {
                if t.builtin.is_some() {
                    continue;
                }
                let mut desc = t.description.clone();
                if let Some(examples) = t.input_examples.as_ref().filter(|e| !e.is_empty()) {
                    let rendered = serde_json::to_string(examples).unwrap_or_default();
                    desc = if t.description.is_empty() {
                        format!("Example inputs:\n{rendered}")
                    } else {
                        format!("{}\n\nExample inputs:\n{rendered}", t.description)
                    };
                }
                decls.push(json!({
                    "name": t.name,
                    "description": desc,
                    "parameters": t.parameters_json_schema,
                }));
            }
            if req
                .tools
                .iter()
                .any(|t| t.builtin.is_none() && t.strict == Some(true))
            {
                self.warn(
                    "tool 'strict' mode has no Gemini equivalent; arguments are \
                     unconstrained",
                );
            }
            let mut entries: Vec<Value> = Vec::new();
            if !decls.is_empty() {
                entries.push(json!({"functionDeclarations": decls}));
            }
            for t in &req.tools {
                let Some(builtin) = t.builtin.as_ref() else {
                    continue;
                };
                let Some(wt) = bt::wire_type_for("gemini", builtin) else {
                    self.warn(format!(
                        "provider-hosted tool '{}' ({}) is not supported by \
                         Gemini and was dropped",
                        t.name, builtin
                    ));
                    continue;
                };
                entries.push(json!({wt: {}}));
            }
            if !entries.is_empty() {
                body.insert("tools".to_string(), Value::Array(entries));
            }
            if let Some(fcc) = Self::function_calling_config(req) {
                body.insert(
                    "toolConfig".to_string(),
                    json!({"functionCallingConfig": fcc}),
                );
            }
            if req.gen_params.disable_parallel_tool_use == Some(true) {
                self.warn(
                    "disable_parallel_tool_use has no Gemini equivalent; \
                     parallel tool calls cannot be suppressed",
                );
            }
        }
        body
    }

    fn decode_response(&mut self, _status: u16, body: &[u8]) -> ir::AssistantTurn {
        let data: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let data = as_dict(&data);
        let pf = as_dict(data.get("promptFeedback").unwrap_or(&Value::Null));
        let block_reason = pf.get("blockReason").filter(|v| py_truthy(v)).cloned();
        let cands = as_list(data.get("candidates").unwrap_or(&Value::Null));
        let cand = as_dict(cands.first().unwrap_or(&Value::Null));
        let content = as_dict(cand.get("content").unwrap_or(&Value::Null));
        let mut turn = ir::AssistantTurn::default();
        for part in as_list(content.get("parts").unwrap_or(&Value::Null)) {
            let Some(part) = part.as_object() else {
                continue;
            };
            let is_thought = part.get("thought").map(py_truthy).unwrap_or(false);
            if is_thought && part.contains_key("text") {
                turn.thinking.push(ir::ThinkingPart {
                    text: text_of(part.get("text").unwrap_or(&Value::Null)),
                    signature: part
                        .get("thoughtSignature")
                        .and_then(Value::as_str)
                        .map(String::from),
                    ..Default::default()
                });
            } else if part.contains_key("text") {
                turn.text
                    .push_str(&text_of(part.get("text").unwrap_or(&Value::Null)));
            } else if part.contains_key("functionCall") {
                let fc = as_dict(part.get("functionCall").unwrap_or(&Value::Null));
                let fname = as_str(fc.get("name").unwrap_or(&Value::Null), "");
                turn.tool_calls.push(ir::ToolUsePart {
                    id: synthetic_tool_id(&fname),
                    name: fname,
                    args: match fc.get("args") {
                        Some(Value::Object(o)) => o.clone(),
                        _ => Map::new(),
                    },
                    ..Default::default()
                });
            }
        }
        if block_reason.is_some() {
            turn.stop_reason = ir::StopReason::ContentFilter;
        } else {
            let finish = cand.get("finishReason").and_then(Value::as_str);
            turn.stop_reason = finish_reason(finish);
            if !turn.tool_calls.is_empty() {
                turn.stop_reason = ir::StopReason::ToolCall;
            }
        }
        let u = as_dict(data.get("usageMetadata").unwrap_or(&Value::Null));
        turn.usage = ir::Usage {
            prompt_tokens: token_count(u.get("promptTokenCount")),
            completion_tokens: token_count(u.get("candidatesTokenCount"))
                + token_count(u.get("thoughtsTokenCount")),
            cached_tokens: token_count(u.get("cachedContentTokenCount")),
            reasoning_tokens: token_count(u.get("thoughtsTokenCount")),
            cached_in_prompt: Some(true),
            ..Default::default()
        };
        turn
    }

    fn decode_stream_event(&mut self, _event: &str, data: &str) -> Vec<dl::IRStreamDelta> {
        let payload: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let Some(payload) = payload.as_object() else {
            return Vec::new();
        };
        if let Some(err) = payload.get("error").and_then(Value::as_object) {
            return vec![dl::IRStreamDelta::StreamError(dl::StreamError {
                message: as_str(
                    err.get("message").unwrap_or(&Value::Null),
                    "unknown gemini error",
                ),
                kind: "status".to_string(),
                status: err.get("code").and_then(Value::as_i64),
                etype: None,
            })];
        }
        let pf = payload.get("promptFeedback").and_then(Value::as_object);
        let block_reason = pf
            .and_then(|p| p.get("blockReason"))
            .filter(|v| py_truthy(v))
            .cloned();
        let cands = payload.get("candidates");
        let cand_list: &[Value] = match cands {
            Some(Value::Array(a)) => a,
            _ => &[],
        };
        if block_reason.is_none() && !cand_list.is_empty() && !cand_list[0].is_object() {
            return Vec::new();
        }
        if block_reason.is_none() && !cand_list.is_empty() {
            if let Some(content) = cand_list[0].get("content") {
                if py_truthy(content) && !content.is_object() {
                    return Vec::new();
                }
            }
        }
        let mut out: Vec<dl::IRStreamDelta> = Vec::new();
        if !self.started {
            out.push(dl::IRStreamDelta::StreamStart(dl::StreamStart::default()));
            self.started = true;
            self.saw_function_call = false;
            self.tool_seq = 0;
            self.saw_tail = false;
        }
        let cand = cand_list
            .first()
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let parts: Vec<Value> = match cand.get("content") {
            Some(Value::Object(c)) => match c.get("parts") {
                Some(Value::Array(p)) => p.clone(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        for part in &parts {
            let Some(part) = part.as_object() else {
                continue;
            };
            let is_thought = part.get("thought").map(py_truthy).unwrap_or(false);
            if is_thought && part.contains_key("text") {
                out.push(dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                    text: text_of(part.get("text").unwrap_or(&Value::Null)),
                    ..Default::default()
                }));
            } else if part.contains_key("text") {
                out.push(dl::IRStreamDelta::TextDelta(dl::TextDelta {
                    text: text_of(part.get("text").unwrap_or(&Value::Null)),
                }));
            } else if part.contains_key("functionCall") {
                let Some(fc) = part.get("functionCall").and_then(Value::as_object) else {
                    continue;
                };
                self.saw_function_call = true;
                let n = self.tool_seq;
                self.tool_seq += 1;
                let fname = as_str(fc.get("name").unwrap_or(&Value::Null), "");
                out.push(dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
                    index: n,
                    id: synthetic_tool_id(&fname),
                    name: fname,
                    builtin: None,
                    block_type: Default::default(),
                }));
                out.push(dl::IRStreamDelta::ToolCallArgsDelta(
                    dl::ToolCallArgsDelta {
                        index: n,
                        args_fragment: serde_json::to_string(
                            fc.get("args")
                                .filter(|v| py_truthy(v))
                                .unwrap_or(&json!({})),
                        )
                        .unwrap_or_else(|_| "{}".to_string()),
                    },
                ));
                out.push(dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                    index: n,
                }));
            }
        }
        if block_reason.is_some() {
            if let Some(u) = payload.get("usageMetadata").and_then(Value::as_object) {
                out.push(dl::IRStreamDelta::UsageFinal(Self::usage_from(u)));
            }
            out.push(dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::ContentFilter),
                stop_sequence: None,
            }));
            out.push(dl::IRStreamDelta::StreamEnd);
            self.saw_tail = true;
            return out;
        }
        // Non-block arms test truthiness (`if u:`): an empty `{}` usageMetadata
        // is falsy and must neither emit a zero UsageFinal nor close the stream.
        // (The block arm above intentionally uses isinstance(u, dict).)
        let u = payload
            .get("usageMetadata")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty());
        let finish = cand.get("finishReason").filter(|v| py_truthy(v)).cloned();
        if finish.is_some() && !self.saw_tail {
            if let Some(u) = u {
                out.push(dl::IRStreamDelta::UsageFinal(Self::usage_from(u)));
            }
            let stop = if self.saw_function_call {
                ir::StopReason::ToolCall
            } else {
                finish_reason(finish.as_ref().and_then(Value::as_str))
            };
            out.push(dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(stop),
                stop_sequence: None,
            }));
            out.push(dl::IRStreamDelta::StreamEnd);
            self.saw_tail = true;
        } else if let Some(u) = u {
            let has_parts = cand
                .get("content")
                .map(as_dict)
                .and_then(|c| c.get("parts").cloned())
                .map(|p| py_truthy(&p))
                .unwrap_or(false);
            if !self.saw_tail && !has_parts {
                out.push(dl::IRStreamDelta::UsageFinal(Self::usage_from(u)));
                out.push(dl::IRStreamDelta::Finish(dl::Finish {
                    stop_reason: Some(if self.saw_function_call {
                        ir::StopReason::ToolCall
                    } else {
                        ir::StopReason::Stop
                    }),
                    stop_sequence: None,
                }));
                out.push(dl::IRStreamDelta::StreamEnd);
                self.saw_tail = true;
            }
        }
        out
    }

    fn reset(&mut self) {
        self.started = false;
        self.saw_function_call = false;
        self.tool_seq = 0;
        self.saw_tail = false;
        self.warnings.clear();
    }

    fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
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

    fn encode(a: &mut GeminiAdapter, r: &ir::Request) -> Map<String, Value> {
        a.encode_request(r, "gemini-2.5", &Map::new())
    }

    #[test]
    fn build_url_switches_method() {
        let a = GeminiAdapter::new();
        assert_eq!(
            a.build_url("https://x/v1beta", "gemini-2.5", false),
            "https://x/v1beta/models/gemini-2.5:generateContent?key="
        );
        assert_eq!(
            a.build_url("", "m", true),
            "https://generativelanguage.googleapis.com/v1beta/models/m:streamGenerateContent?alt=sse&key="
        );
    }

    #[test]
    fn encode_contents_and_system_instruction() {
        let mut a = GeminiAdapter::new();
        let r = req(vec![
            ir::Message {
                role: ir::Role::System,
                parts: vec![text_part("sys")],
            },
            ir::Message {
                role: ir::Role::User,
                parts: vec![text_part("hi")],
            },
            ir::Message {
                role: ir::Role::Assistant,
                parts: vec![text_part("yo")],
            },
        ]);
        let body = encode(&mut a, &r);
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], json!("sys"));
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 2);
        assert_eq!(contents[0]["role"], json!("user"));
        assert_eq!(contents[1]["role"], json!("model"));
    }

    #[test]
    fn mid_conversation_system_is_folded_in_place() {
        let mut a = GeminiAdapter::new();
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
                role: ir::Role::Assistant,
                parts: vec![text_part("yo")],
            },
            ir::Message {
                role: ir::Role::System,
                parts: vec![text_part("mid")],
            },
            ir::Message {
                role: ir::Role::User,
                parts: vec![text_part("more")],
            },
        ]);
        let body = encode(&mut a, &r);
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[2]["role"], json!("user"));
        assert_eq!(contents[2]["parts"][0]["text"], json!("[system]\nmid"));
        assert_eq!(contents[2]["parts"][1]["text"], json!("more"));
    }

    #[test]
    fn tool_calls_and_results_round_trip() {
        let mut a = GeminiAdapter::new();
        let r = req(vec![
            ir::Message {
                role: ir::Role::Assistant,
                parts: vec![ir::Part::ToolUse(ir::ToolUsePart {
                    id: "call_lookup_1".into(),
                    name: "lookup".into(),
                    args: [("q".to_string(), json!("x"))].into_iter().collect(),
                    ..Default::default()
                })],
            },
            ir::Message {
                role: ir::Role::Tool,
                parts: vec![ir::Part::ToolResult(ir::ToolResultPart {
                    tool_use_id: "call_lookup_1".into(),
                    content: r#"{"ok": true}"#.into(),
                    ..Default::default()
                })],
            },
        ]);
        let body = encode(&mut a, &r);
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(
            contents[0]["parts"][0]["functionCall"]["name"],
            json!("lookup")
        );
        assert_eq!(
            contents[1]["parts"][0]["functionResponse"]["name"],
            json!("lookup")
        );
        assert_eq!(
            contents[1]["parts"][0]["functionResponse"]["response"],
            json!({"ok": true})
        );
    }

    #[test]
    fn json_schema_becomes_response_schema() {
        let mut a = GeminiAdapter::new();
        let mut r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("x")],
        }]);
        r.gen_params.response_format = Some(ir::ResponseFormat::JsonSchema {
            json_schema: [("type".to_string(), json!("object"))]
                .into_iter()
                .collect(),
            name: Some("S".into()),
            strict: None,
        });
        let body = encode(&mut a, &r);
        assert_eq!(
            body["generationConfig"]["responseMimeType"],
            json!("application/json")
        );
        assert_eq!(
            body["generationConfig"]["responseSchema"]["title"],
            json!("S")
        );
        assert_eq!(
            body["generationConfig"]["responseSchema"]["type"],
            json!("object")
        );
    }

    #[test]
    fn thinking_budget_zero_disables() {
        let mut a = GeminiAdapter::new();
        let mut r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("x")],
        }]);
        r.gen_params.thinking_budget = Some(0);
        let body = encode(&mut a, &r);
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            json!(0)
        );
        r.gen_params.thinking_budget = Some(2048);
        let body = encode(&mut a, &r);
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            json!(2048)
        );
    }

    #[test]
    fn decode_response_routes_thoughts_and_calls() {
        let body = br#"{"candidates":[{"content":{"parts":[
            {"text":"think","thought":true,"thoughtSignature":"S"},
            {"text":"answer"},
            {"functionCall":{"name":"lookup","args":{"q":1}}}]},
            "finishReason":"STOP"}],
            "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4,
                "thoughtsTokenCount":2,"cachedContentTokenCount":3}}"#;
        let turn = GeminiAdapter::new().decode_response(200, body);
        assert_eq!(turn.text, "answer");
        assert_eq!(turn.thinking[0].signature.as_deref(), Some("S"));
        assert_eq!(turn.tool_calls[0].name, "lookup");
        assert_eq!(turn.stop_reason, ir::StopReason::ToolCall);
        assert_eq!(turn.usage.prompt_tokens, 10);
        assert_eq!(turn.usage.completion_tokens, 6);
        assert_eq!(turn.usage.reasoning_tokens, 2);
        assert_eq!(turn.usage.cached_tokens, 3);
        assert_eq!(turn.usage.cached_in_prompt, Some(true));
    }

    #[test]
    fn decode_response_block_reason_is_content_filter() {
        let body = br#"{"promptFeedback":{"blockReason":"SAFETY"}}"#;
        let turn = GeminiAdapter::new().decode_response(200, body);
        assert_eq!(turn.stop_reason, ir::StopReason::ContentFilter);
    }

    #[test]
    fn stream_emits_start_once_and_terminal_once() {
        let mut a = GeminiAdapter::new();
        let first = a.decode_stream_event(
            "",
            r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]}}],
                "usageMetadata":{"promptTokenCount":3}}"#,
        );
        assert!(matches!(&first[0], dl::IRStreamDelta::StreamStart(_)));
        assert!(matches!(&first[1], dl::IRStreamDelta::TextDelta(t) if t.text == "hi"));
        // Intermediate usage + parts: no tail yet (usage rides every chunk).
        assert_eq!(first.len(), 2, "{first:?}");
        let second = a.decode_stream_event(
            "",
            r#"{"candidates":[{"content":{"parts":[{"text":"!"}]},"finishReason":"STOP"}],
                "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":1}}"#,
        );
        assert!(matches!(&second[1], dl::IRStreamDelta::UsageFinal(_)));
        assert!(matches!(&second[2], dl::IRStreamDelta::Finish(_)));
        assert!(matches!(&second[3], dl::IRStreamDelta::StreamEnd));
        // A later finish frame cannot emit a second tail (AUDIT #161).
        let third = a.decode_stream_event("", r#"{"candidates":[{"finishReason":"STOP"}]}"#);
        assert!(third.is_empty(), "{third:?}");
    }

    #[test]
    fn stream_function_call_is_open_args_close() {
        let mut a = GeminiAdapter::new();
        let out = a.decode_stream_event(
            "",
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"f","args":{"a":1}}}]}}]}"#,
        );
        assert!(
            matches!(&out[1], dl::IRStreamDelta::ToolCallOpen(o) if o.name == "f" && o.index == 0)
        );
        assert!(
            matches!(&out[2], dl::IRStreamDelta::ToolCallArgsDelta(t) if t.args_fragment == r#"{"a":1}"#)
        );
        assert!(matches!(&out[3], dl::IRStreamDelta::ToolCallClose(c) if c.index == 0));
    }

    #[test]
    fn stream_block_keeps_the_partial_content() {
        let mut a = GeminiAdapter::new();
        let out = a.decode_stream_event(
            "",
            r#"{"promptFeedback":{"blockReason":"SAFETY"},
                "candidates":[{"content":{"parts":[{"text":"partial"}]}}],
                "usageMetadata":{"promptTokenCount":1}}"#,
        );
        assert!(out
            .iter()
            .any(|d| matches!(d, dl::IRStreamDelta::TextDelta(t) if t.text == "partial")));
        assert!(matches!(out.last(), Some(dl::IRStreamDelta::StreamEnd)));
        assert!(out.iter().any(|d| matches!(d, dl::IRStreamDelta::Finish(f) if f.stop_reason == Some(ir::StopReason::ContentFilter))));
    }

    #[test]
    fn stream_error_frame() {
        let mut a = GeminiAdapter::new();
        let out = a.decode_stream_event("", r#"{"error":{"code":429,"message":"slow down"}}"#);
        match &out[0] {
            dl::IRStreamDelta::StreamError(e) => {
                assert_eq!(e.message, "slow down");
                assert_eq!(e.status, Some(429));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn corrupt_frames_are_dropped_whole() {
        let mut a = GeminiAdapter::new();
        assert!(a.decode_stream_event("", "5").is_empty());
        assert!(a
            .decode_stream_event("", r#"{"candidates":[5]}"#)
            .is_empty());
        assert!(a
            .decode_stream_event("", r#"{"candidates":[{"content":5}]}"#)
            .is_empty());
    }

    #[test]
    fn speaks_messages_and_realtime_default_to_false_and_none() {
        let a = GeminiAdapter::new();
        assert!(!a.speaks_messages("gemini-2.5-pro"));
        assert_eq!(a.realtime_url("https://x"), None);
    }

    #[test]
    fn empty_file_id_and_empty_doc_metadata_fall_through_without_warning() {
        let mut a = GeminiAdapter::new();
        let r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![
                ir::Part::Image(ir::ImagePart {
                    file_id: Some("".into()),
                    b64: Some("abc".into()),
                    mime: "image/png".into(),
                    ..Default::default()
                }),
                ir::Part::Document(ir::DocumentPart {
                    file_id: Some("".into()),
                    b64: Some("pdf".into()),
                    mime: "application/pdf".into(),
                    name: Some("".into()),
                    context: Some("".into()),
                    ..Default::default()
                }),
            ],
        }]);
        let body = encode(&mut a, &r);
        let parts = body["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts[0]["inline_data"]["data"], json!("abc"));
        assert_eq!(parts[1]["inline_data"]["data"], json!("pdf"));
        assert!(a.take_warnings().is_empty());
    }

    #[test]
    fn empty_matched_tool_name_falls_back_to_stripped_tool_use_id() {
        let mut a = GeminiAdapter::new();
        let r = req(vec![
            ir::Message {
                role: ir::Role::Assistant,
                parts: vec![ir::Part::ToolUse(ir::ToolUsePart {
                    id: "call_t_0".into(),
                    name: "".into(),
                    args: Map::new(),
                    ..Default::default()
                })],
            },
            ir::Message {
                role: ir::Role::Tool,
                parts: vec![ir::Part::ToolResult(ir::ToolResultPart {
                    tool_use_id: "call_t_0".into(),
                    content: "{}".into(),
                    ..Default::default()
                })],
            },
        ]);
        let body = encode(&mut a, &r);
        assert_eq!(
            body["contents"][1]["parts"][0]["functionResponse"]["name"],
            json!("t_0")
        );
    }

    #[test]
    fn disable_parallel_tool_use_false_emits_no_warning() {
        let mut a = GeminiAdapter::new();
        let mut r = req(vec![ir::Message {
            role: ir::Role::User,
            parts: vec![text_part("hi")],
        }]);
        r.tools = vec![ir::Tool {
            name: "f".into(),
            description: String::new(),
            parameters_json_schema: Map::new(),
            ..Default::default()
        }];
        r.gen_params.disable_parallel_tool_use = Some(false);
        encode(&mut a, &r);
        assert!(a.take_warnings().is_empty());
        r.gen_params.disable_parallel_tool_use = Some(true);
        encode(&mut a, &r);
        assert_eq!(a.take_warnings().len(), 1);
    }

    #[test]
    fn stream_falsy_function_call_args_serialize_as_empty_object() {
        let mut a = GeminiAdapter::new();
        for args in ["null", "false", "0", "\"\"", "[]"] {
            a.reset();
            let data = format!(
                r#"{{"candidates":[{{"content":{{"parts":[{{"functionCall":{{"name":"f","args":{args}}}}}]}}}}]}}"#
            );
            let out = a.decode_stream_event("", &data);
            assert!(
                matches!(&out[2], dl::IRStreamDelta::ToolCallArgsDelta(t) if t.args_fragment == "{}"),
                "args={args}: {out:?}"
            );
        }
    }

    #[test]
    fn stream_empty_usage_object_does_not_emit_usage_or_close_non_block() {
        let mut a = GeminiAdapter::new();
        let finish = a.decode_stream_event(
            "",
            r#"{"candidates":[{"finishReason":"STOP"}],"usageMetadata":{}}"#,
        );
        // StreamStart + Finish + StreamEnd, without a zero UsageFinal.
        assert_eq!(finish.len(), 3, "{finish:?}");
        assert!(matches!(&finish[1], dl::IRStreamDelta::Finish(_)));

        a.reset();
        let usage_only = a.decode_stream_event("", r#"{"candidates":[{}],"usageMetadata":{}}"#);
        assert_eq!(usage_only.len(), 1, "{usage_only:?}");
        assert!(matches!(&usage_only[0], dl::IRStreamDelta::StreamStart(_)));

        // Block arm uses isinstance(u, dict), so an empty dict still emits UsageFinal.
        a.reset();
        let blocked = a.decode_stream_event(
            "",
            r#"{"promptFeedback":{"blockReason":"SAFETY"},"usageMetadata":{}}"#,
        );
        assert!(blocked
            .iter()
            .any(|d| matches!(d, dl::IRStreamDelta::UsageFinal(_))));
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
