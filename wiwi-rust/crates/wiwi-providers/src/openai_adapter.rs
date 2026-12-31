//! Port of `wiwi/providers/openai_adapter.py` — the OpenAI Chat Completions
//! adapter (also serves `openai-compatible`, `gmicloud` and `bai`, which share
//! the same wire shape).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::translation as tr;
use wiwi_streaming::deltas as dl;

use crate::base::{
    as_dict, as_list, as_str, coerce_args_fragment, ProviderAdapter, ProviderKeyRef, WarningChannel,
};

/// Python's `_token_count` — a usage counter as the `int` the IR requires.
/// `.get(k, 0)` defaults only a *missing* key, so a JSON null passed straight
/// through and poisoned the totals (AUDIT #194). A bool is not a count.
fn token_count(value: Option<&Value>) -> i64 {
    value.and_then(ir::coerce_int).unwrap_or(0)
}

/// The Python's `content` local: `None`, a bare str, or the content-parts
/// list the multimodal arms append to.
#[derive(Debug, Clone, Default)]
enum Content {
    #[default]
    None,
    Text(String),
    Parts(Vec<Value>),
}

impl Content {
    /// `if content is None or isinstance(content, str): content =
    /// ([{"type": "text", "text": content}] if content else [])`
    fn ensure_parts(&mut self) {
        match self {
            Content::None => *self = Content::Parts(Vec::new()),
            Content::Text(s) => {
                let text = std::mem::take(s);
                let mut parts = Vec::new();
                if !text.is_empty() {
                    parts.push(json!({"type": "text", "text": text}));
                }
                *self = Content::Parts(parts);
            }
            Content::Parts(_) => {}
        }
    }

    fn push_part(&mut self, value: Value) {
        self.ensure_parts();
        if let Content::Parts(parts) = self {
            parts.push(value);
        }
    }

    fn push_text(&mut self, text: &str) {
        match self {
            Content::None => *self = Content::Text(text.to_string()),
            Content::Text(existing) => existing.push_str(text),
            Content::Parts(parts) => parts.push(json!({"type": "text", "text": text})),
        }
    }

    fn to_value(&self) -> Value {
        match self {
            Content::None => Value::Null,
            Content::Text(s) => json!(s),
            Content::Parts(parts) => Value::Array(parts.clone()),
        }
    }
}

/// Port of `_role_parts_to_content` — IR messages as OpenAI Chat wire
/// messages.
pub fn role_parts_to_content(
    messages: &[ir::Message],
    emit_per_message_reasoning: bool,
    warnings: &mut Vec<String>,
) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for m in messages {
        if m.role == ir::Role::System {
            let text = m
                .parts
                .iter()
                .filter_map(|p| match p {
                    ir::Part::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ");
            out.push(json!({"role": "system", "content": text}));
            continue;
        }
        if m.role == ir::Role::Tool {
            for p in &m.parts {
                let ir::Part::ToolResult(p) = p else { continue };
                if p.block_type != "tool_result" {
                    // A provider-executed tool's result answers no entry in
                    // `tool_calls`, so a role:"tool" message would be an
                    // orphan. Fold its payload into the turn as text.
                    out.push(json!({"role": "assistant", "content": p.content}));
                    continue;
                }
                let text: String = if p.is_error {
                    format!("[tool error] {}", p.content)
                } else {
                    p.content.clone()
                };
                let mut content = json!(text);
                if !p.images.is_empty() {
                    let mut parts_out: Vec<Value> = Vec::new();
                    if !p.content.is_empty() {
                        parts_out.push(json!({"type": "text", "text": text}));
                    }
                    for img in &p.images {
                        if let Some(fid) = img.file_id.as_ref().filter(|f| !f.is_empty()) {
                            parts_out.push(json!({"type": "file", "file": {"file_id": fid}}));
                            continue;
                        }
                        let url = image_url(img);
                        parts_out.push(json!({"type": "image_url", "image_url": {"url": url}}));
                    }
                    content = Value::Array(parts_out);
                }
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": p.tool_use_id,
                    "content": content,
                }));
            }
            continue;
        }
        // user and assistant roles
        let mut content = Content::None;
        let mut tool_calls: Vec<Value> = Vec::new();
        let mut reasoning = String::new();
        let mut emitted_tool_results = false;
        for p in &m.parts {
            match p {
                ir::Part::Text(t) => content.push_text(&t.text),
                ir::Part::Image(img) => {
                    content.ensure_parts();
                    if let Some(fid) = img.file_id.as_ref().filter(|f| !f.is_empty()) {
                        content.push_part(json!({"type": "file", "file": {"file_id": fid}}));
                    } else {
                        let url = image_url(img);
                        content.push_part(json!({"type": "image_url", "image_url": {"url": url}}));
                    }
                }
                ir::Part::Audio(a) => {
                    content.ensure_parts();
                    let mime = if a.mime.is_empty() {
                        "audio/wav"
                    } else {
                        a.mime.as_str()
                    };
                    let fmt = mime.strip_prefix("audio/").unwrap_or(mime);
                    content.push_part(json!({
                        "type": "input_audio",
                        "input_audio": {"data": a.b64.clone().unwrap_or_default(), "format": fmt},
                    }));
                }
                ir::Part::Document(d) => {
                    content.ensure_parts();
                    if let Some(fid) = d.file_id.as_ref().filter(|f| !f.is_empty()) {
                        content.push_part(json!({"type": "file", "file": {"file_id": fid}}));
                    } else if let Some(url) = d.url.as_ref().filter(|u| !u.is_empty()) {
                        content.push_part(json!({"type": "file", "file": {"file_data": url}}));
                    } else if let Some(b64) = d.b64.as_ref().filter(|b| !b.is_empty()) {
                        let mime = if d.mime.is_empty() {
                            "application/pdf"
                        } else {
                            d.mime.as_str()
                        };
                        content.push_part(json!({
                            "type": "file",
                            "file": {"file_data": format!("data:{mime};base64,{b64}")},
                        }));
                    }
                    // The Chat wire has no field for a document's title or
                    // context; report the drop (AUDIT #499).
                    if d.name.is_some() || d.context.is_some() {
                        warnings.push(
                            "a document's title/context was dropped: the Chat \
Completions wire has no field for it"
                                .to_string(),
                        );
                    }
                }
                ir::Part::ToolUse(t) => {
                    if t.builtin.is_some() {
                        // Provider-hosted call: no OpenAI-wire backend can host
                        // it and the client cannot dispatch it. Its paired
                        // result rides as text instead.
                        continue;
                    }
                    tool_calls.push(json!({
                        "id": t.id,
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "arguments": serde_json::to_string(&Value::Object(t.args.clone()))
                                .unwrap_or_default(),
                        },
                    }));
                }
                ir::Part::Thinking(t) => {
                    if t.block_type == ir::ThinkingBlockType::RedactedThinking {
                        // Opaque encrypted blob: only Anthropic can read it.
                        continue;
                    }
                    reasoning.push_str(&t.text);
                }
                ir::Part::ToolResult(p) => {
                    if p.block_type != "tool_result" {
                        // Provider-executed result: keep it as text on the
                        // current message (it can sit in an ASSISTANT turn).
                        content.push_part(json!({"type": "text", "text": p.content}));
                        continue;
                    }
                    if m.role != ir::Role::User {
                        continue;
                    }
                    let text: String = if p.is_error {
                        format!("[tool error] {}", p.content)
                    } else {
                        p.content.clone()
                    };
                    let mut tool_content = json!(text);
                    if !p.images.is_empty() {
                        let mut parts_out: Vec<Value> = Vec::new();
                        if !p.content.is_empty() {
                            parts_out.push(json!({"type": "text", "text": text}));
                        }
                        for img in &p.images {
                            if let Some(fid) = img.file_id.as_ref().filter(|f| !f.is_empty()) {
                                parts_out.push(json!({"type": "file", "file": {"file_id": fid}}));
                                continue;
                            }
                            let url = image_url(img);
                            parts_out.push(json!({"type": "image_url", "image_url": {"url": url}}));
                        }
                        tool_content = Value::Array(parts_out);
                    }
                    out.push(json!({
                        "role": "tool",
                        "tool_call_id": p.tool_use_id,
                        "content": tool_content,
                    }));
                    emitted_tool_results = true;
                }
            }
        }
        // Fully consumed as tool_result messages: skip the empty trailing
        // user message (OpenRouter rejects content: null).
        if emitted_tool_results && matches!(content, Content::None) && tool_calls.is_empty() {
            continue;
        }
        let mut msg = Map::new();
        msg.insert("role".to_string(), json!(m.role.as_str()));
        if !matches!(content, Content::None) {
            msg.insert("content".to_string(), content.to_value());
        } else if tool_calls.is_empty() {
            // No content and no tool calls: empty string rather than null.
            msg.insert("content".to_string(), json!(""));
        }
        if !tool_calls.is_empty() {
            msg.insert("tool_calls".to_string(), Value::Array(tool_calls));
            if !msg.contains_key("content") {
                msg.insert("content".to_string(), Value::Null);
            }
        }
        if !reasoning.is_empty() && m.role == ir::Role::Assistant && emit_per_message_reasoning {
            msg.insert("reasoning_content".to_string(), json!(reasoning));
        }
        out.push(Value::Object(msg));
    }
    out
}

fn image_url(img: &ir::ImagePart) -> String {
    match img.url.as_ref().filter(|u| !u.is_empty()) {
        Some(url) => url.clone(),
        None => format!(
            "data:{};base64,{}",
            if img.mime.is_empty() {
                "image/png"
            } else {
                img.mime.as_str()
            },
            img.b64.clone().unwrap_or_default()
        ),
    }
}

/// The provider types that share this adapter's wire shape.
pub const OPENAI_WIRE_TYPES: &[&str] = &["openai", "openai-compatible", "gmicloud", "bai"];

/// Port of `OpenAIAdapter`.
#[derive(Debug, Default)]
pub struct OpenAIAdapter {
    pub warnings: Vec<String>,
    /// Whether the upstream honours a top-level `top_k` (IFM opts in).
    pub supports_top_k: bool,
    pub(crate) suppress_tool_drop_warnings: bool,
    pub(crate) open_tool_indices: HashSet<i64>,
    /// accumulated name fragments per index
    pub(crate) tool_names: HashMap<i64, String>,
    /// Deferred ToolCallOpen per index (id, name): fragmented function names
    /// are buffered until the name is complete.
    pub(crate) pending_opens: HashMap<i64, (String, String)>,
    /// Indices where an Open was synthesized because args arrived with no id.
    pub(crate) synthesized_opens: HashSet<i64>,
    /// Id of the call currently open on each index (AUDIT #473).
    pub(crate) open_tool_ids: HashMap<i64, Value>,
}

impl OpenAIAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Encode the base request body without base-only tool drop warnings;
    /// OpenRouter replaces the tool list with its own polymorphic rendering.
    pub(crate) fn encode_request_for_subclass_tools(
        &mut self,
        req: &ir::Request,
        model_id: &str,
        deployment_params: &Map<String, Value>,
    ) -> Map<String, Value> {
        let previous = self.suppress_tool_drop_warnings;
        self.suppress_tool_drop_warnings = true;
        let body = self.encode_request(req, model_id, deployment_params);
        self.suppress_tool_drop_warnings = previous;
        body
    }

    pub(crate) fn tool_call_continues(&self, idx: i64, call_id: &Value) -> bool {
        match self.open_tool_ids.get(&idx) {
            Some(existing) => !py_falsy(call_id) && existing == call_id,
            None => false,
        }
    }

    pub(crate) fn flush_open_tools(&mut self) -> Vec<dl::IRStreamDelta> {
        let mut out = Vec::new();
        let mut open: Vec<i64> = self.open_tool_indices.iter().copied().collect();
        open.sort_unstable();
        for idx in open {
            if let Some((cid, cname)) = self.pending_opens.remove(&idx) {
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
        self.open_tool_indices.clear();
        self.tool_names.clear();
        self.pending_opens.clear();
        self.synthesized_opens.clear();
        self.open_tool_ids.clear();
        out
    }

    /// `_encode_tools` — IR tools as Chat `tools` entries (base impl emits
    /// function tools only; hosted builtins are dropped with a warning).
    fn encode_tools(&mut self, req: &ir::Request) -> Option<Vec<Value>> {
        if req.tools.is_empty() {
            return None;
        }
        let mut out: Vec<Value> = Vec::new();
        for t in &req.tools {
            if let Some(builtin) = t.builtin.as_ref() {
                if !self.suppress_tool_drop_warnings {
                    self.warn(format!(
                        "provider-hosted tool '{}' ({}) is not supported by this provider and was dropped",
                        t.name, builtin
                    ));
                }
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
            if !self.suppress_tool_drop_warnings {
                if t.cache_control.is_some() {
                    self.warn(
                        "tool 'cache_control' has no Chat Completions equivalent and was dropped",
                    );
                }
                if t.defer_loading.is_some() {
                    self.warn(
                        "tool 'defer_loading' has no Chat Completions equivalent and was dropped",
                    );
                }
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

fn py_falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !*b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

/// Python's `str(value)` for tool ids that arrived as non-strings.
fn wire_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl WarningChannel for OpenAIAdapter {
    fn translation_warnings(&mut self) -> &mut Vec<String> {
        &mut self.warnings
    }
}

impl ProviderAdapter for OpenAIAdapter {
    fn provider_type(&self) -> &'static str {
        "openai"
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

    fn realtime_url(&self, base_url: &str) -> Option<String> {
        let base = base_url.trim_end_matches('/');
        for (http, ws) in [("https://", "wss://"), ("http://", "ws://")] {
            if let Some(rest) = base.strip_prefix(http) {
                return Some(format!("{ws}{rest}/realtime"));
            }
        }
        Some(format!("{base}/realtime"))
    }

    fn encode_request(
        &mut self,
        req: &ir::Request,
        model_id: &str,
        deployment_params: &Map<String, Value>,
    ) -> Map<String, Value> {
        let g = &req.gen_params;
        let ptype = deployment_params
            .get("provider_type")
            .and_then(Value::as_str);
        let emit_per_message_reasoning = !matches!(
            ptype,
            Some("openai-compatible" | "gmicloud" | "openrouter" | "bai" | "nvidia-nim")
        );
        let mut body = Map::new();
        body.insert("model".to_string(), json!(model_id));
        body.insert(
            "messages".to_string(),
            Value::Array(role_parts_to_content(
                &req.messages,
                emit_per_message_reasoning,
                &mut self.warnings,
            )),
        );
        body.insert("stream".to_string(), json!(req.stream));

        let mt = match g.max_tokens {
            Some(v) => Some(json!(v)),
            None => deployment_params
                .get("max_tokens")
                .filter(|v| !v.is_null())
                .cloned(),
        };
        if let Some(mt) = mt {
            body.insert("max_tokens".to_string(), mt);
        }
        if let Some(t) = g.temperature {
            body.insert("temperature".to_string(), json!(t));
        }
        if let Some(p) = g.top_p {
            body.insert("top_p".to_string(), json!(p));
        }
        if !g.stop.is_empty() {
            body.insert("stop".to_string(), json!(g.stop));
        }
        if let Some(seed) = g.seed {
            body.insert("seed".to_string(), json!(seed));
        }
        if let Some(ptc) = g.parallel_tool_calls {
            body.insert("parallel_tool_calls".to_string(), json!(ptc));
        }
        let is_native_openai = !matches!(
            ptype,
            Some("openai-compatible" | "gmicloud" | "nvidia-nim" | "bai")
        );
        if let Some(effort) = g.effective_reasoning_effort() {
            let effort: &str = &effort;
            const VALID_EFFORTS: &[&str] =
                &["none", "minimal", "low", "medium", "high", "xhigh", "max"];
            if is_native_openai && VALID_EFFORTS.contains(&effort) {
                body.insert("reasoning_effort".to_string(), json!(effort));
            }
        }
        if let Some(rf) = g.response_format.as_ref() {
            if !matches!(rf, ir::ResponseFormat::Text) {
                let mut out = Map::new();
                match rf {
                    ir::ResponseFormat::Text => {}
                    ir::ResponseFormat::JsonObject => {
                        out.insert("type".to_string(), json!("json_object"));
                    }
                    ir::ResponseFormat::JsonSchema {
                        json_schema,
                        name,
                        strict,
                    } => {
                        out.insert("type".to_string(), json!("json_schema"));
                        let mut js = Map::new();
                        js.insert(
                            "name".to_string(),
                            json!(name.clone().unwrap_or_else(|| "response".to_string())),
                        );
                        js.insert("schema".to_string(), Value::Object(json_schema.clone()));
                        if let Some(strict) = strict {
                            js.insert("strict".to_string(), json!(strict));
                        }
                        out.insert("json_schema".to_string(), Value::Object(js));
                    }
                }
                body.insert("response_format".to_string(), Value::Object(out));
            }
        }
        if let Some(encoded_tools) = self.encode_tools(req) {
            body.insert("tools".to_string(), Value::Array(encoded_tools));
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
        if g.parallel_tool_calls.is_none() {
            if let Some(disable) = g.disable_parallel_tool_use {
                body.insert("parallel_tool_calls".to_string(), json!(!disable));
            }
        }
        if req.stream && req.stream_options_include_usage {
            body.insert("stream_options".to_string(), json!({"include_usage": true}));
        }
        if let Some(extra) = deployment_params
            .get("extra_body")
            .and_then(Value::as_object)
        {
            for (k, v) in extra {
                if !body.contains_key(k) {
                    body.insert(k.clone(), v.clone());
                }
            }
        }
        const STANDARD: &[&str] = &[
            "frequency_penalty",
            "presence_penalty",
            "logprobs",
            "top_logprobs",
            "user",
            "verbosity",
            "web_search_options",
            "prediction",
            "store",
            "metadata",
            "prompt_cache_key",
            "safety_identifier",
            "modalities",
            "audio",
            "logit_bias",
            "service_tier",
        ];
        let drop_params = deployment_params
            .get("drop_params")
            .map(|v| !py_falsy(v))
            .unwrap_or(true);
        for (k, v) in &req.extras {
            if (STANDARD.contains(&k.as_str()) || !drop_params) && !body.contains_key(k) {
                body.insert(k.clone(), v.clone());
            }
        }
        // `top_k` is typed `int | None` in the IR, so the Python's
        // "not a usable integer" arm is unreachable here.
        if let Some(top_k) = g.top_k {
            if self.supports_top_k {
                body.insert("top_k".to_string(), json!(top_k));
            } else {
                self.warn("top_k has no Chat Completions equivalent and was dropped");
            }
        }
        body
    }

    fn decode_response(&mut self, _status: u16, body: &[u8]) -> ir::AssistantTurn {
        let data: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let data = as_dict(&data);
        let choices = as_list(data.get("choices").unwrap_or(&Value::Null));
        let choice = as_dict(choices.first().unwrap_or(&Value::Null));
        let message = as_dict(choice.get("message").unwrap_or(&Value::Null));
        let refusal = message
            .get("refusal")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let content = message
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let mut turn = ir::AssistantTurn {
            text: content.or_else(|| refusal.clone()).unwrap_or_default(),
            refusal: refusal.clone(),
            ..Default::default()
        };
        let reasoning = message
            .get("reasoning_content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                message
                    .get("reasoning")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
        if let Some(r) = reasoning {
            turn.thinking.push(ir::ThinkingPart {
                text: r.to_string(),
                ..Default::default()
            });
        }
        for tc in as_list(message.get("tool_calls").unwrap_or(&Value::Null)) {
            let Some(tc) = tc.as_object() else { continue };
            let fn_tc = as_dict(tc.get("function").unwrap_or(&Value::Null));
            let (args, raw_args) = match fn_tc.get("arguments") {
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
                id: tc.get("id").map(wire_str).unwrap_or_default(),
                name: fn_tc.get("name").map(wire_str).unwrap_or_default(),
                args,
                raw_args: Some(raw_args),
                ..Default::default()
            });
        }
        turn.stop_reason =
            tr::normalize_finish_reason(choice.get("finish_reason").unwrap_or(&Value::Null));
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
        if let Some(lp) = choice.get("logprobs").and_then(Value::as_object) {
            turn.logprobs = Some(lp.clone());
        }
        turn
    }

    fn decode_stream_event(&mut self, _event: &str, data: &str) -> Vec<dl::IRStreamDelta> {
        if data == "[DONE]" {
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
        let chunk: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let Some(chunk) = chunk.as_object() else {
            return Vec::new();
        };
        let mut out: Vec<dl::IRStreamDelta> = Vec::new();
        if let Some(err) = chunk.get("error").and_then(Value::as_object) {
            out.extend(self.flush_open_tools());
            let message = err
                .get("message")
                .filter(|v| !py_falsy(v))
                .map(wire_str)
                .unwrap_or_else(|| "upstream stream error".to_string());
            out.push(dl::IRStreamDelta::StreamError(dl::StreamError {
                message,
                kind: "status".to_string(),
                status: None,
                etype: err.get("type").and_then(Value::as_str).map(String::from),
            }));
            return out;
        }
        let choices: Vec<Value> = match chunk.get("choices") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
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
        if let Some(lp) = c.get("logprobs").and_then(Value::as_object) {
            if !lp.is_empty() {
                out.push(dl::IRStreamDelta::LogprobsDelta(dl::LogprobsDelta {
                    logprobs: Some(lp.clone()),
                }));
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
            });
        if let Some(r) = reasoning {
            out.push(dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                text: r.to_string(),
                ..Default::default()
            }));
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
            if let Some(call_id) = tc.get("id").filter(|v| !py_falsy(v)) {
                if self.synthesized_opens.remove(&idx) {
                    // The provider omitted the id on the first chunk; adopt the
                    // real one instead of closing/re-opening.
                    self.tool_names.insert(idx, name_fragment.clone());
                    self.open_tool_ids.insert(idx, call_id.clone());
                    if let Some(args) = fn_.get("arguments").filter(|v| !py_falsy(v)) {
                        out.push(dl::IRStreamDelta::ToolCallArgsDelta(
                            dl::ToolCallArgsDelta {
                                index: idx,
                                args_fragment: coerce_args_fragment(args),
                            },
                        ));
                    }
                    continue;
                }
                if self.tool_call_continues(idx, call_id) {
                    if let Some(slot) = self.pending_opens.get_mut(&idx) {
                        slot.1 = name_fragment.clone();
                    }
                } else {
                    if self.open_tool_indices.contains(&idx) {
                        if let Some((cid, cname)) = self.pending_opens.remove(&idx) {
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
                    self.open_tool_indices.insert(idx);
                    self.open_tool_ids.insert(idx, call_id.clone());
                    self.tool_names.insert(idx, name_fragment.clone());
                    self.pending_opens
                        .insert(idx, (wire_str(call_id), name_fragment.clone()));
                }
            } else if !name_fragment.is_empty() && self.open_tool_indices.contains(&idx) {
                let accumulated = self.tool_names.entry(idx).or_default().clone() + &name_fragment;
                self.tool_names.insert(idx, accumulated.clone());
                if let Some(slot) = self.pending_opens.get_mut(&idx) {
                    slot.1 = accumulated;
                }
            }
            if let Some(args) = fn_.get("arguments").filter(|v| !py_falsy(v)) {
                if let Some((cid, cname)) = self.pending_opens.remove(&idx) {
                    out.push(dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
                        index: idx,
                        id: cid,
                        name: cname,
                        builtin: None,
                        block_type: Default::default(),
                    }));
                } else if !self.open_tool_indices.contains(&idx) {
                    // Args with no preceding Open: synthesize the Open so the
                    // strictly-nested contract holds.
                    self.open_tool_indices.insert(idx);
                    self.tool_names.insert(idx, name_fragment.clone());
                    self.synthesized_opens.insert(idx);
                    self.open_tool_ids.insert(idx, json!(""));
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
        if let Some(fr) = c.get("finish_reason").filter(|v| !py_falsy(v)) {
            let mut open: Vec<i64> = self.open_tool_indices.iter().copied().collect();
            open.sort_unstable();
            for open_idx in open {
                if let Some((cid, cname)) = self.pending_opens.remove(&open_idx) {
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
            self.open_tool_indices.clear();
            self.tool_names.clear();
            self.pending_opens.clear();
            self.synthesized_opens.clear();
            self.open_tool_ids.clear();
            out.push(dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(tr::normalize_finish_reason(fr)),
                stop_sequence: None,
            }));
        }
        out
    }

    fn reset(&mut self) {
        self.open_tool_indices.clear();
        self.tool_names.clear();
        self.pending_opens.clear();
        self.synthesized_opens.clear();
        self.open_tool_ids.clear();
        self.warnings.clear();
    }

    fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    fn supports_top_k(&self) -> bool {
        self.supports_top_k
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: ir::Role, parts: Vec<ir::Part>) -> ir::Message {
        ir::Message { role, parts }
    }

    fn text(s: &str) -> ir::Part {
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

    #[test]
    fn system_and_user_messages() {
        let mut warnings = Vec::new();
        let out = role_parts_to_content(
            &[
                msg(ir::Role::System, vec![text("a"), text("b")]),
                msg(ir::Role::User, vec![text("hi")]),
            ],
            true,
            &mut warnings,
        );
        assert_eq!(out[0], json!({"role": "system", "content": "a b"}));
        assert_eq!(out[1], json!({"role": "user", "content": "hi"}));
        assert!(warnings.is_empty());
    }

    #[test]
    fn empty_user_part_emits_empty_string_not_null() {
        let mut warnings = Vec::new();
        let out = role_parts_to_content(&[msg(ir::Role::User, vec![])], true, &mut warnings);
        assert_eq!(out[0]["content"], json!(""));
    }

    #[test]
    fn image_url_and_data_url() {
        let mut warnings = Vec::new();
        let out = role_parts_to_content(
            &[msg(
                ir::Role::User,
                vec![
                    ir::Part::Image(ir::ImagePart {
                        url: Some("https://x/y.png".into()),
                        ..ir::ImagePart::new()
                    }),
                    ir::Part::Image(ir::ImagePart {
                        b64: Some("QQ==".into()),
                        mime: "image/jpeg".into(),
                        ..ir::ImagePart::new()
                    }),
                ],
            )],
            true,
            &mut warnings,
        );
        assert_eq!(
            out[0]["content"],
            json!([
                {"type": "image_url", "image_url": {"url": "https://x/y.png"}},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,QQ=="}}
            ])
        );
    }

    #[test]
    fn assistant_with_tool_calls_has_null_content_and_reasoning() {
        let mut warnings = Vec::new();
        let out = role_parts_to_content(
            &[msg(
                ir::Role::Assistant,
                vec![
                    ir::Part::Thinking(ir::ThinkingPart {
                        text: "why".into(),
                        ..Default::default()
                    }),
                    ir::Part::ToolUse(ir::ToolUsePart {
                        id: "c1".into(),
                        name: "f".into(),
                        args: [("a".to_string(), json!(1))].into_iter().collect(),
                        ..Default::default()
                    }),
                ],
            )],
            true,
            &mut warnings,
        );
        assert_eq!(out[0]["role"], json!("assistant"));
        assert_eq!(out[0]["content"], Value::Null);
        assert_eq!(out[0]["reasoning_content"], json!("why"));
        assert_eq!(out[0]["tool_calls"][0]["function"]["name"], json!("f"));
        assert_eq!(
            out[0]["tool_calls"][0]["function"]["arguments"],
            json!("{\"a\":1}")
        );
    }

    #[test]
    fn user_tool_result_becomes_role_tool_message() {
        let mut warnings = Vec::new();
        let out = role_parts_to_content(
            &[msg(
                ir::Role::User,
                vec![ir::Part::ToolResult(ir::ToolResultPart {
                    tool_use_id: "c1".into(),
                    content: "boom".into(),
                    is_error: true,
                    ..Default::default()
                })],
            )],
            true,
            &mut warnings,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["role"], json!("tool"));
        assert_eq!(out[0]["content"], json!("[tool error] boom"));
    }

    #[test]
    fn builtin_tool_use_is_suppressed_and_builtin_result_becomes_text() {
        let mut warnings = Vec::new();
        let out = role_parts_to_content(
            &[
                msg(
                    ir::Role::Assistant,
                    vec![
                        ir::Part::ToolUse(ir::ToolUsePart {
                            id: "srv".into(),
                            name: "web_search".into(),
                            builtin: Some("web_search".into()),
                            ..Default::default()
                        }),
                        ir::Part::ToolResult(ir::ToolResultPart {
                            tool_use_id: "srv".into(),
                            content: "hits".into(),
                            block_type: "web_search_tool_result".into(),
                            ..Default::default()
                        }),
                    ],
                ),
                msg(
                    ir::Role::Tool,
                    vec![ir::Part::ToolResult(ir::ToolResultPart {
                        tool_use_id: "srv".into(),
                        content: "hits".into(),
                        block_type: "web_search_tool_result".into(),
                        ..Default::default()
                    })],
                ),
            ],
            true,
            &mut warnings,
        );
        // No phantom function call; the result survives as assistant text.
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0]["content"][0],
            json!({"type": "text", "text": "hits"})
        );
        assert!(out[0].get("tool_calls").is_none());
        assert_eq!(out[1]["role"], json!("assistant"));
        assert_eq!(out[1]["content"], json!("hits"));
    }

    fn adapter() -> OpenAIAdapter {
        OpenAIAdapter::new()
    }

    fn encode(a: &mut OpenAIAdapter, req: &ir::Request, ptype: Option<&str>) -> Map<String, Value> {
        let mut dp = Map::new();
        if let Some(p) = ptype {
            dp.insert("provider_type".to_string(), json!(p));
        }
        a.encode_request(req, "model-x", &dp)
    }

    #[test]
    fn encode_request_shape_and_params() {
        let mut a = adapter();
        let mut r = req(vec![msg(ir::Role::User, vec![text("hi")])]);
        r.gen_params.temperature = Some(0.2);
        r.gen_params.top_p = Some(0.9);
        r.gen_params.max_tokens = Some(10);
        r.gen_params.stop = vec!["END".into()];
        r.gen_params.seed = Some(4);
        r.gen_params.parallel_tool_calls = Some(false);
        r.stream = true;
        r.stream_options_include_usage = true;
        let body = encode(&mut a, &r, Some("openai"));
        assert_eq!(body["model"], json!("model-x"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["max_tokens"], json!(10));
        assert_eq!(body["temperature"], json!(0.2));
        assert_eq!(body["top_p"], json!(0.9));
        assert_eq!(body["stop"], json!(["END"]));
        assert_eq!(body["seed"], json!(4));
        assert_eq!(body["parallel_tool_calls"], json!(false));
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
    }

    #[test]
    fn reasoning_effort_only_reaches_native_openai() {
        let mut r = req(vec![msg(ir::Role::User, vec![text("hi")])]);
        r.gen_params.reasoning_effort = Some("high".into());
        assert_eq!(
            encode(&mut adapter(), &r, Some("openai"))["reasoning_effort"],
            json!("high")
        );
        assert!(encode(&mut adapter(), &r, Some("openai-compatible"))
            .get("reasoning_effort")
            .is_none());
        // An unknown level never reaches even a native endpoint.
        r.gen_params.reasoning_effort = Some("turbo".into());
        assert!(encode(&mut adapter(), &r, Some("openai"))
            .get("reasoning_effort")
            .is_none());
    }

    #[test]
    fn top_k_drop_is_reported() {
        let mut r = req(vec![msg(ir::Role::User, vec![text("hi")])]);
        r.gen_params.top_k = Some(5);
        let mut a = adapter();
        let body = encode(&mut a, &r, Some("openai"));
        assert!(!body.contains_key("top_k"));
        assert!(
            a.warnings.iter().any(|w| w.contains("top_k")),
            "{:?}",
            a.warnings
        );
        // A supports_top_k upstream gets the parameter instead.
        let mut a2 = adapter();
        a2.supports_top_k = true;
        let body = encode(&mut a2, &r, Some("openai"));
        assert_eq!(body["top_k"], json!(5));
        assert!(a2.warnings.is_empty());
    }

    #[test]
    fn hosted_tool_drop_is_reported() {
        let mut r = req(vec![msg(ir::Role::User, vec![text("hi")])]);
        r.tools = vec![ir::Tool {
            name: "web_search".into(),
            builtin: Some("web_search".into()),
            ..Default::default()
        }];
        let mut a = adapter();
        let body = encode(&mut a, &r, Some("openai"));
        assert!(!body.contains_key("tools"));
        assert!(
            a.warnings.iter().any(|w| w.contains("provider-hosted")),
            "{:?}",
            a.warnings
        );
    }

    #[test]
    fn decode_response_maps_usage_and_tool_calls() {
        let body = br#"{"choices":[{"message":{"content":null,"refusal":"no",
            "reasoning_content":"think",
            "tool_calls":[{"id":"c1","function":{"name":"f","arguments":"{\"a\":1}"}}]},
            "finish_reason":"tool_calls","logprobs":{"content":[1]}}],
            "usage":{"prompt_tokens":10,"completion_tokens":5,
            "prompt_tokens_details":{"cached_tokens":3},
            "completion_tokens_details":{"reasoning_tokens":2}}}"#;
        let turn = adapter().decode_response(200, body);
        assert_eq!(turn.text, "no");
        assert_eq!(turn.refusal.as_deref(), Some("no"));
        assert_eq!(turn.thinking[0].text, "think");
        assert_eq!(turn.tool_calls[0].id, "c1");
        assert_eq!(turn.tool_calls[0].args["a"], json!(1));
        assert_eq!(turn.stop_reason, ir::StopReason::ToolCall);
        assert_eq!(turn.usage.prompt_tokens, 10);
        assert_eq!(turn.usage.cached_tokens, 3);
        assert_eq!(turn.usage.reasoning_tokens, 2);
        assert_eq!(turn.usage.cached_in_prompt, Some(true));
        assert!(turn.logprobs.is_some());
    }

    #[test]
    fn decode_response_tolerates_null_shapes() {
        let turn = adapter().decode_response(200, br#"{"choices":[null],"usage":null}"#);
        assert_eq!(turn.text, "");
        assert_eq!(turn.stop_reason, ir::StopReason::Stop);
        assert_eq!(turn.usage.prompt_tokens, 0);
    }

    fn chunk(v: Value) -> String {
        serde_json::to_string(&v).unwrap()
    }

    #[test]
    fn stream_text_then_finish() {
        let mut a = adapter();
        let mut out = Vec::new();
        out.extend(
            a.decode_stream_event("", &chunk(json!({"choices":[{"delta":{"content":"hi"}}]}))),
        );
        out.extend(a.decode_stream_event(
            "",
            &chunk(json!({"choices":[{"delta":{},"finish_reason":"stop"}]})),
        ));
        assert!(matches!(&out[0], dl::IRStreamDelta::TextDelta(t) if t.text == "hi"));
        assert!(matches!(
            out.last(),
            Some(dl::IRStreamDelta::Finish(f)) if f.stop_reason == Some(ir::StopReason::Stop)
        ));
    }

    #[test]
    fn stream_usage_rides_any_chunk() {
        let mut a = adapter();
        let out = a.decode_stream_event(
            "",
            &chunk(json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":2}})),
        );
        match &out[0] {
            dl::IRStreamDelta::UsageFinal(u) => {
                assert_eq!(u.prompt, 7);
                assert_eq!(u.output, 2);
                assert_eq!(u.cached_in_prompt, Some(true));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn stream_deferred_open_waits_for_args() {
        let mut a = adapter();
        let out = a.decode_stream_event(
            "",
            &chunk(
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1",
                "function":{"name":"look"}}]}}]}),
            ),
        );
        assert!(
            out.is_empty(),
            "Open must be deferred until the name completes"
        );
        let out = a.decode_stream_event(
            "",
            &chunk(json!({"choices":[{"delta":{"tool_calls":[{"index":0,
                "function":{"arguments":"{\"q\":1}"}}]}}]})),
        );
        assert!(matches!(&out[0], dl::IRStreamDelta::ToolCallOpen(o) if o.name == "look"));
        assert!(
            matches!(&out[1], dl::IRStreamDelta::ToolCallArgsDelta(t) if t.args_fragment == "{\"q\":1}")
        );
    }

    #[test]
    fn stream_echoed_id_is_a_continuation() {
        let mut a = adapter();
        let mut out = a.decode_stream_event(
            "",
            &chunk(
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1",
                "function":{"name":"f","arguments":"{\"a\":"}}]}}]}),
            ),
        );
        out.extend(a.decode_stream_event(
            "",
            &chunk(
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1",
                "function":{"name":"f","arguments":"1}"}}]}}]}),
            ),
        ));
        let opens = out
            .iter()
            .filter(|d| matches!(d, dl::IRStreamDelta::ToolCallOpen(_)))
            .count();
        assert_eq!(opens, 1, "the echoed id must not reopen: {out:?}");
    }

    #[test]
    fn stream_args_without_id_synthesizes_open() {
        let mut a = adapter();
        let out = a.decode_stream_event(
            "",
            &chunk(json!({"choices":[{"delta":{"tool_calls":[{"index":0,
                "function":{"name":"f","arguments":"{}"}}]}}]})),
        );
        assert!(
            matches!(&out[0], dl::IRStreamDelta::ToolCallOpen(o) if o.name == "f" && o.id.is_empty())
        );
        assert!(matches!(&out[1], dl::IRStreamDelta::ToolCallArgsDelta(_)));
    }

    #[test]
    fn stream_done_flushes_open_calls() {
        let mut a = adapter();
        a.decode_stream_event(
            "",
            &chunk(
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1",
                "function":{"name":"f"}}]}}]}),
            ),
        );
        let out = a.decode_stream_event("", "[DONE]");
        assert!(matches!(&out[0], dl::IRStreamDelta::ToolCallOpen(_)));
        assert!(matches!(&out[1], dl::IRStreamDelta::ToolCallClose(_)));
        assert!(
            matches!(&out[2], dl::IRStreamDelta::Finish(f) if f.stop_reason == Some(ir::StopReason::ToolCall))
        );
        assert!(matches!(out.last(), Some(dl::IRStreamDelta::StreamEnd)));
    }

    #[test]
    fn stream_error_frame_is_a_terminal_error() {
        let mut a = adapter();
        let out = a.decode_stream_event(
            "",
            &chunk(json!({"error":{"message":"overloaded","type":"overloaded_error"}})),
        );
        match out.last().unwrap() {
            dl::IRStreamDelta::StreamError(e) => {
                assert_eq!(e.message, "overloaded");
                assert_eq!(e.kind, "status");
                assert_eq!(e.etype.as_deref(), Some("overloaded_error"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn non_dict_and_malformed_frames_are_ignored() {
        let mut a = adapter();
        assert!(a.decode_stream_event("", "not json").is_empty());
        assert!(a.decode_stream_event("", "5").is_empty());
        assert!(a
            .decode_stream_event("", &chunk(json!({"choices": 5})))
            .is_empty());
        assert!(a
            .decode_stream_event("", &chunk(json!({"choices":[null]})))
            .is_empty());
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
