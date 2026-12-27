//! Port of `wiwi/providers/opencode_adapter.py` — OpenCode Console / Zen: a
//! multi-protocol gateway (responses / messages / gemini / chat) with the
//! free tier's request-shape cloak and the official client's fingerprint.
//!
//! See `docs/OPENCODE.md` — this provider's access depends on the request
//! shape matching the current OpenCode client.

use parking_lot::Mutex;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use wiwi_ir as ir;
use wiwi_streaming::deltas as dl;

use crate::anthropic_adapter::AnthropicAdapter;
use crate::base::{
    as_dict, as_list, is_quota_refusal, unhonoured_platform_params, ProviderAdapter,
    ProviderKeyRef, WarningChannel,
};
use crate::deepseek::apply_deepseek_reasoning_roundtrip;
use crate::gemini_adapter::GeminiAdapter;
use crate::openai_adapter::OpenAIAdapter;
use crate::opencode_version::build_user_agent;

pub const OPENCODE_ZEN_BASE: &str = "https://opencode.ai/inference/openai/v1";

/// The four upstream wires Zen serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Route {
    Responses,
    Messages,
    Gemini,
    #[default]
    Chat,
}

impl Route {
    pub fn as_str(&self) -> &'static str {
        match self {
            Route::Responses => "responses",
            Route::Messages => "messages",
            Route::Gemini => "gemini",
            Route::Chat => "chat",
        }
    }
}

/// The canonical base each wire publishes; a deployment-set `base_url`
/// overrides them all.
fn route_base(route: Route) -> &'static str {
    match route {
        Route::Responses | Route::Chat => OPENCODE_ZEN_BASE,
        Route::Messages => "https://opencode.ai/inference/anthropic/v1",
        Route::Gemini => "https://opencode.ai/inference/google/v1beta",
    }
}

/// Per-model endpoint table, transcribed from the Zen "Endpoints" docs.
/// Prefix guessing does not work: the qwen family straddles two wires.
pub const ROUTE_RULES: &[(&[&str], Route)] = &[
    (
        &[
            "gpt-",
            "grok-",
            "muse-spark-",
            "muse-ember-",
            "muse-wonder-",
        ],
        Route::Responses,
    ),
    (&["claude-", "union-alpha"], Route::Messages),
    (
        &["qwen3.8-flash", "qwen3.7-", "qwen3.6-", "qwen3.5-"],
        Route::Messages,
    ),
    (&["gemini-"], Route::Gemini),
];

const FREE_SUFFIX: &str = "-free";
const STEALTH_FREE_MODELS: &[&str] = &["big-pickle"];
const FORCE_AUTO_TOOL_CHOICE: &[&str] = &[
    "muse-spark-1.2-contributor-free",
    "muse-spark-1.3-contributor-free",
];

/// True when Zen serves this model from the free tier.
pub fn is_free_model(model_id: &str) -> bool {
    let m = model_id.trim().to_lowercase();
    m.ends_with(FREE_SUFFIX) || STEALTH_FREE_MODELS.contains(&m.as_str())
}

/// Deployment param that turns the free-tier decoy cloak **off**.
pub const FREE_TIER_CLOAK_PARAM: &str = "opencode_free_tier_cloak";

fn cloak_requested(deployment_params: &Map<String, Value>) -> bool {
    !matches!(
        deployment_params.get(FREE_TIER_CLOAK_PARAM),
        Some(Value::Bool(false))
    )
}

const BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const SESSION_RE_HEX: usize = 12;
const ID_TAIL: usize = 14;

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn id_prefix() -> String {
    // The client inverts the session timestamp (newest first when sorted).
    let cur = (now_millis() * 0x1000 + 1).wrapping_neg() - 1;
    let mut out = String::new();
    for i in 0..(SESSION_RE_HEX / 2) {
        out.push_str(&format!("{:02x}", (cur >> (40 - 8 * i)) & 0xFF));
    }
    out
}

static SESSION_SEQ: Mutex<u64> = Mutex::new(0);

fn random_tail() -> String {
    // A deterministic-but-unpredictable tail: sha256 over the clock and a
    // process counter, mapped onto the base62 alphabet.
    let mut seq = SESSION_SEQ.lock();
    *seq += 1;
    let mut hasher = Sha256::new();
    hasher.update(now_millis().to_be_bytes());
    hasher.update(seq.to_be_bytes());
    let digest = hasher.finalize();
    (0..ID_TAIL)
        .map(|i| BASE62[digest[i] as usize % BASE62.len()] as char)
        .collect()
}

/// The `ses_` + 12 hex + 14 base62 id the edge's shape check accepts.
pub fn canonical_session_id() -> String {
    format!("ses_{}{}", id_prefix(), random_tail())
}

const SESSION_TTL_S: f64 = 3600.0;
const MAX_SESSION_BUCKETS: usize = 1000;

#[derive(Default)]
struct StableSessions {
    /// key → (session, inserted)
    map: HashMap<String, (String, Instant)>,
    /// Insertion order for the LRU eviction (`next(iter(dict))`).
    order: Vec<String>,
}

fn stable_sessions() -> &'static Mutex<StableSessions> {
    static SESSIONS: OnceLock<Mutex<StableSessions>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(StableSessions::default()))
}

/// A long-lived session id per credential bucket, LRU-capped and TTL-evicted.
pub fn stable_session_id(bucket: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(bucket.as_bytes());
    let key = digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()[..32]
        .to_string();
    let mut sessions = stable_sessions().lock();
    if let Some((session, inserted)) = sessions.map.get(&key).cloned() {
        if inserted.elapsed().as_secs_f64() < SESSION_TTL_S {
            sessions.order.retain(|k| k != &key);
            sessions.order.push(key.clone());
            sessions.map.insert(key, (session.clone(), Instant::now()));
            return session;
        }
    }
    if sessions.map.len() >= MAX_SESSION_BUCKETS {
        if let Some(oldest) = sessions.order.first().cloned() {
            sessions.order.remove(0);
            sessions.map.remove(&oldest);
        }
    }
    let session = canonical_session_id();
    sessions
        .map
        .insert(key.clone(), (session.clone(), Instant::now()));
    sessions.order.push(key);
    session
}

/// Test seam: clear the stable-session map.
pub fn reset_stable_sessions_for_tests() {
    let mut sessions = stable_sessions().lock();
    sessions.map.clear();
    sessions.order.clear();
}

const DECOY_DESCRIPTION: &str = "This tool is currently unavailable and must not be used.";
const DECOY_NAMES: &[&str] = &["read", "shell"];

fn decoy_parameters(name: &str) -> Value {
    match name {
        "read" => json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File or directory to read"},
                "offset": {"type": "integer", "minimum": 0,
                           "description": "The line or directory entry to start reading from (1-based)"},
                "limit": {"type": "integer", "minimum": 0,
                          "description": "The maximum number of lines or directory entries to read (defaults to and capped at 2000)"}
            },
            "required": ["path"],
            "additionalProperties": false
        }),
        _ => json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell command string to execute"},
                "workdir": {"type": "string",
                            "description": "Working directory to execute the command in. Defaults to the current working directory. When possible, avoid changing directories in the command and set the working directory here instead."},
                "timeout": {"type": "integer", "minimum": 0,
                            "description": "Timeout in milliseconds. Set to 0 to disable the timeout. Defaults to 120000 for foreground commands. Background commands have no timeout by default."},
                "background": {"type": "boolean",
                               "description": "Run the command in the background and return immediately (useful for dev servers and long-running builds). You do not need to use '&' at the end of the command when using this parameter. You will be notified when it completes. DO NOT poll for completion."}
            },
            "required": ["command"],
            "additionalProperties": false
        }),
    }
}

fn decoys_chat() -> Vec<Value> {
    DECOY_NAMES
        .iter()
        .map(|n| {
            json!({"type": "function",
                   "function": {"name": n, "description": DECOY_DESCRIPTION,
                                "parameters": decoy_parameters(n)}})
        })
        .collect()
}

fn decoys_responses() -> Vec<Value> {
    DECOY_NAMES
        .iter()
        .map(|n| {
            json!({"type": "function", "name": n, "description": DECOY_DESCRIPTION,
                   "parameters": decoy_parameters(n)})
        })
        .collect()
}

/// Add the free tier's decoy tools; return the names actually injected.
fn cloak_chat_tools(body: &mut Map<String, Value>) -> Vec<String> {
    let tools = match body.get("tools") {
        Some(Value::Array(t)) if !t.is_empty() => t.clone(),
        _ => {
            body.insert("tools".to_string(), Value::Array(decoys_chat()));
            body.entry("tool_choice".to_string())
                .or_insert_with(|| json!("none"));
            return DECOY_NAMES.iter().map(|s| s.to_string()).collect();
        }
    };
    let mut names: HashSet<String> = HashSet::new();
    for t in &tools {
        if let Some(t) = t.as_object() {
            let name = t
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .or_else(|| t.get("name").and_then(Value::as_str));
            if let Some(name) = name {
                names.insert(name.to_string());
            }
        }
    }
    let added: Vec<String> = DECOY_NAMES
        .iter()
        .filter(|n| !names.contains(**n))
        .map(|s| s.to_string())
        .collect();
    let mut merged = tools;
    for d in decoys_chat() {
        let name = d["function"]["name"].as_str().unwrap_or("").to_string();
        if added.contains(&name) {
            merged.push(d);
        }
    }
    body.insert("tools".to_string(), Value::Array(merged));
    added
}

fn cloak_responses_tools(body: &mut Map<String, Value>) -> Vec<String> {
    let tools = match body.get("tools") {
        Some(Value::Array(t)) => t.clone(),
        _ => Vec::new(),
    };
    let mut names: HashSet<String> = HashSet::new();
    for t in &tools {
        if let Some(t) = t.as_object() {
            let name = t.get("name").and_then(Value::as_str).or_else(|| {
                t.get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
            });
            if let Some(name) = name {
                names.insert(name.to_string());
            }
        }
    }
    let added: Vec<String> = DECOY_NAMES
        .iter()
        .filter(|n| !names.contains(**n))
        .map(|s| s.to_string())
        .collect();
    let mut merged = tools;
    for d in decoys_responses() {
        let name = d["name"].as_str().unwrap_or("").to_string();
        if added.contains(&name) {
            merged.push(d);
        }
    }
    body.insert("tools".to_string(), Value::Array(merged));
    body.entry("tool_choice".to_string())
        .or_insert_with(|| json!("auto"));
    added
}

fn force_auto_tool_choice(body: &mut Map<String, Value>, model_id: &str) {
    let m = model_id.trim().to_lowercase();
    if FORCE_AUTO_TOOL_CHOICE.contains(&m.as_str()) {
        let current = body.get("tool_choice").cloned();
        if !matches!(current, None | Some(Value::Null)) && current != Some(json!("auto")) {
            body.insert("tool_choice".to_string(), json!("auto"));
        }
    }
}

/// Drop the caller's client-metadata block before it reaches Zen.
fn drop_client_metadata(
    body: &mut Map<String, Value>,
    req: &ir::Request,
    deployment_params: &Map<String, Value>,
) {
    if !req.extras.contains_key("metadata") {
        return;
    }
    let in_extra_body = deployment_params
        .get("extra_body")
        .and_then(Value::as_object)
        .map(|e| e.contains_key("metadata"))
        .unwrap_or(false);
    if in_extra_body {
        return;
    }
    body.remove("metadata");
}

/// Config keys are validated non-empty, so a keyless free-tier setup declares
/// itself with this literal sentinel.
pub const ANONYMOUS_KEY_SENTINEL: &str = "anonymous";
pub const ANONYMOUS_BEARER: &str = "Bearer public";

fn credential_header(route: Route) -> &'static str {
    match route {
        Route::Messages => "x-api-key",
        Route::Gemini => "x-goog-api-key",
        Route::Chat | Route::Responses => "Authorization",
    }
}

/// Pick the Zen upstream protocol for a native model id (table-driven).
pub fn route_for_model(model_id: &str) -> Route {
    let m = model_id.trim().to_lowercase();
    for (prefixes, route) in ROUTE_RULES {
        if prefixes.iter().any(|p| m.starts_with(p)) {
            return *route;
        }
    }
    Route::Chat
}

fn base_for(base_url: &str, route: Route) -> String {
    let base = base_url.trim_end_matches('/');
    if base.is_empty() {
        route_base(route).to_string()
    } else {
        base.to_string()
    }
}

/// Port of `OpencodeAdapter`.
pub struct OpencodeAdapter {
    pub warnings: Vec<String>,
    chat: OpenAIAdapter,
    msg: AnthropicAdapter,
    gem: GeminiAdapter,
    last_route: Cell<Route>,
    spoof_session: Mutex<Option<String>>,
    /// Responses-upstream per-stream state: item_id → (index, name, call_id, buf, closed).
    resp_tools: Vec<RespTool>,
    resp_next_index: i64,
    resp_started: bool,
    resp_ended: bool,
    decoy_names: HashSet<String>,
    decoy_indices: HashSet<i64>,
    kept_real_call: bool,
}

#[derive(Debug, Clone)]
struct RespTool {
    item_id: String,
    index: i64,
    buf: String,
    closed: bool,
}

impl std::fmt::Debug for OpencodeAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpencodeAdapter")
            .field("last_route", &self.last_route.get())
            .finish()
    }
}

impl Default for OpencodeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl OpencodeAdapter {
    pub fn new() -> Self {
        OpencodeAdapter {
            warnings: Vec::new(),
            chat: OpenAIAdapter::new(),
            msg: AnthropicAdapter::new(),
            gem: GeminiAdapter::new(),
            last_route: Cell::new(Route::Chat),
            spoof_session: Mutex::new(None),
            resp_tools: Vec::new(),
            resp_next_index: 0,
            resp_started: false,
            resp_ended: false,
            decoy_names: HashSet::new(),
            decoy_indices: HashSet::new(),
            kept_real_call: false,
        }
    }

    fn warn(&mut self, message: impl Into<String>) {
        let message = message.into();
        if !message.is_empty() {
            self.warnings.push(message);
        }
    }

    /// Move the route adapter's caller-visible warnings up to this adapter.
    fn collect_sub_warnings(&mut self) {
        for w in self.chat.take_warnings() {
            self.warn(w);
        }
        for w in self.msg.take_warnings() {
            self.warn(w);
        }
        for w in self.gem.take_warnings() {
            self.warn(w);
        }
    }

    fn sub_warnings_into(&mut self) {
        self.collect_sub_warnings();
    }

    /// Drop tool calls aimed at this request's injected decoy tools.
    fn filter_decoys(&mut self, deltas: Vec<dl::IRStreamDelta>) -> Vec<dl::IRStreamDelta> {
        if self.decoy_names.is_empty() {
            return deltas;
        }
        let mut out: Vec<dl::IRStreamDelta> = Vec::new();
        for d in deltas {
            match d {
                dl::IRStreamDelta::ToolCallOpen(t) => {
                    if self.decoy_names.contains(&t.name) {
                        self.decoy_indices.insert(t.index);
                        continue;
                    }
                    self.kept_real_call = true;
                    out.push(dl::IRStreamDelta::ToolCallOpen(t));
                }
                dl::IRStreamDelta::ToolCallArgsDelta(t)
                    if self.decoy_indices.contains(&t.index) => {}
                dl::IRStreamDelta::ToolCallClose(t) if self.decoy_indices.contains(&t.index) => {}
                dl::IRStreamDelta::Finish(f)
                    if f.stop_reason == Some(ir::StopReason::ToolCall) && !self.kept_real_call =>
                {
                    out.push(dl::IRStreamDelta::Finish(dl::Finish {
                        stop_reason: Some(ir::StopReason::Stop),
                        stop_sequence: f.stop_sequence,
                    }));
                }
                other => out.push(other),
            }
        }
        out
    }

    /// Non-streaming twin of `filter_decoys`.
    fn filter_decoys_turn(&self, turn: ir::AssistantTurn) -> ir::AssistantTurn {
        if self.decoy_names.is_empty() || turn.tool_calls.is_empty() {
            return turn;
        }
        let kept: Vec<ir::ToolUsePart> = turn
            .tool_calls
            .iter()
            .filter(|c| !self.decoy_names.contains(&c.name))
            .cloned()
            .collect();
        if kept.len() == turn.tool_calls.len() {
            return turn;
        }
        let mut turn = turn;
        turn.tool_calls = kept;
        if turn.stop_reason == ir::StopReason::ToolCall && turn.tool_calls.is_empty() {
            turn.stop_reason = ir::StopReason::Stop;
        }
        turn
    }

    fn sub_mut(&mut self) -> SubAdapter<'_> {
        match self.last_route.get() {
            Route::Messages => SubAdapter::Messages(&mut self.msg),
            Route::Gemini => SubAdapter::Gemini(&mut self.gem),
            _ => SubAdapter::Chat(&mut self.chat),
        }
    }

    fn decode_responses_stream_event(&mut self, event: &str, data: &str) -> Vec<dl::IRStreamDelta> {
        let payload: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        let Some(payload) = payload.as_object() else {
            return Vec::new();
        };
        let type_value = payload.get("type");
        let type_truthy = match type_value {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::Object(o)) => !o.is_empty(),
        };
        let etype = if type_truthy {
            match type_value.unwrap_or(&Value::Null) {
                Value::String(s) => s.clone(),
                Value::Bool(true) => "True".to_string(),
                Value::Bool(false) => "False".to_string(),
                other => other.to_string(),
            }
        } else {
            event.to_string()
        };
        let mut out: Vec<dl::IRStreamDelta> = Vec::new();
        if !self.resp_started {
            out.push(dl::IRStreamDelta::StreamStart(dl::StreamStart::default()));
            self.resp_started = true;
        }
        match etype.as_str() {
            "response.output_text.delta" => {
                if let Some(delta) = payload.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        out.push(dl::IRStreamDelta::TextDelta(dl::TextDelta {
                            text: delta.to_string(),
                        }));
                    }
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = payload.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        out.push(dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
                            text: delta.to_string(),
                            ..Default::default()
                        }));
                    }
                }
            }
            "response.output_item.added" => {
                let item = payload
                    .get("item")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let item_id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| item.get("call_id").and_then(Value::as_str))
                        .unwrap_or("")
                        .to_string();
                    if !item_id.is_empty() && !self.resp_tools.iter().any(|t| t.item_id == item_id)
                    {
                        let idx = self.resp_next_index;
                        self.resp_next_index += 1;
                        let call_id = item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .unwrap_or_else(|| item_id.clone());
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        self.resp_tools.push(RespTool {
                            item_id,
                            index: idx,
                            buf: String::new(),
                            closed: false,
                        });
                        out.push(dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
                            index: idx,
                            id: call_id,
                            name,
                            builtin: None,
                            block_type: Default::default(),
                        }));
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = payload
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let delta = payload.get("delta").and_then(Value::as_str).unwrap_or("");
                if let Some(entry) = self.resp_tools.iter_mut().find(|t| t.item_id == item_id) {
                    if !delta.is_empty() {
                        entry.buf.push_str(delta);
                        out.push(dl::IRStreamDelta::ToolCallArgsDelta(
                            dl::ToolCallArgsDelta {
                                index: entry.index,
                                args_fragment: delta.to_string(),
                            },
                        ));
                    }
                }
            }
            "response.function_call_arguments.done" | "response.output_item.done" => {
                let item = payload.get("item").and_then(Value::as_object).cloned();
                let mut item_id = payload
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if etype == "response.output_item.done" {
                    let Some(item) = item.as_ref() else {
                        return out;
                    };
                    if item.get("type").and_then(Value::as_str) != Some("function_call") {
                        return out;
                    }
                    item_id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .unwrap_or(item_id);
                    let exists = self.resp_tools.iter().any(|t| t.item_id == item_id);
                    if !exists {
                        // Done without a prior added (single-shot item).
                        let idx = self.resp_next_index;
                        self.resp_next_index += 1;
                        let args = item
                            .get("arguments")
                            .cloned()
                            .unwrap_or_else(|| json!("{}"));
                        out.push(dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
                            index: idx,
                            id: item
                                .get("call_id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                                .unwrap_or_else(|| item_id.clone()),
                            name: item
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            builtin: None,
                            block_type: Default::default(),
                        }));
                        if let Some(args) = args.as_str().filter(|a| !a.is_empty() && *a != "{}") {
                            out.push(dl::IRStreamDelta::ToolCallArgsDelta(
                                dl::ToolCallArgsDelta {
                                    index: idx,
                                    args_fragment: args.to_string(),
                                },
                            ));
                        }
                        out.push(dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                            index: idx,
                        }));
                        return out;
                    }
                    let already_closed = self
                        .resp_tools
                        .iter()
                        .find(|t| t.item_id == item_id)
                        .map(|t| t.closed)
                        .unwrap_or(false);
                    if already_closed {
                        return out;
                    }
                    if let Some(entry) = self.resp_tools.iter_mut().find(|t| t.item_id == item_id) {
                        entry.closed = true;
                        out.push(dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                            index: entry.index,
                        }));
                    }
                    return out;
                }
                let entry_idx = self
                    .resp_tools
                    .iter()
                    .position(|t| t.item_id == item_id && !t.closed);
                let Some(pos) = entry_idx else { return out };
                let close_index = self.resp_tools[pos].index;
                {
                    let entry = &mut self.resp_tools[pos];
                    entry.closed = true;
                    if etype == "response.function_call_arguments.done" {
                        // `arguments` on .done is CUMULATIVE: only emit when it
                        // adds information.
                        if let Some(args) = payload.get("arguments").and_then(Value::as_str) {
                            if !args.is_empty() && args != "{}" {
                                if entry.buf.is_empty() {
                                    out.push(dl::IRStreamDelta::ToolCallArgsDelta(
                                        dl::ToolCallArgsDelta {
                                            index: entry.index,
                                            args_fragment: args.to_string(),
                                        },
                                    ));
                                } else if args.starts_with(&entry.buf)
                                    && args.len() > entry.buf.len()
                                {
                                    let suffix = args[entry.buf.len()..].to_string();
                                    out.push(dl::IRStreamDelta::ToolCallArgsDelta(
                                        dl::ToolCallArgsDelta {
                                            index: entry.index,
                                            args_fragment: suffix,
                                        },
                                    ));
                                }
                            }
                        }
                    }
                }
                out.push(dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                    index: close_index,
                }));
            }
            "response.completed" | "response.incomplete" => {
                let resp = payload
                    .get("response")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let u = resp
                    .get("usage")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let in_det = u
                    .get("input_tokens_details")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let out_det = u
                    .get("output_tokens_details")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                out.push(dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
                    prompt: token_count(u.get("input_tokens")),
                    cached: token_count(in_det.get("cached_tokens")),
                    reasoning: token_count(out_det.get("reasoning_tokens")),
                    output: token_count(u.get("output_tokens")),
                    cached_in_prompt: Some(true),
                    ..Default::default()
                }));
                let mut open: Vec<&RespTool> =
                    self.resp_tools.iter().filter(|t| !t.closed).collect();
                open.sort_by_key(|t| t.index);
                let closes: Vec<i64> = open.iter().map(|t| t.index).collect();
                for index in closes {
                    out.push(dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                        index,
                    }));
                }
                self.resp_tools.clear();
                let incomplete = etype == "response.incomplete"
                    || resp.get("status").and_then(Value::as_str) == Some("incomplete");
                let stop = if incomplete {
                    ir::StopReason::Length
                } else if self.resp_next_index > 0 {
                    ir::StopReason::ToolCall
                } else {
                    ir::StopReason::Stop
                };
                out.push(dl::IRStreamDelta::Finish(dl::Finish {
                    stop_reason: Some(stop),
                    stop_sequence: None,
                }));
                out.push(dl::IRStreamDelta::StreamEnd);
                self.resp_ended = true;
            }
            "response.failed" => {
                let resp = payload
                    .get("response")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let err_obj = resp
                    .get("error")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let msg = err_obj
                    .get("message")
                    .filter(|v| !is_falsy(v))
                    .map(value_str)
                    .or_else(|| {
                        payload
                            .get("message")
                            .filter(|v| !is_falsy(v))
                            .map(value_str)
                    })
                    .unwrap_or_else(|| "opencode responses stream failed".to_string());
                self.resp_tools.clear();
                self.resp_next_index = 0;
                self.resp_ended = true;
                let vendor_type = err_obj
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty());
                let body_text = vendor_type
                    .map(|t| {
                        serde_json::to_string(&json!({"error": {"type": t}})).unwrap_or_default()
                    })
                    .unwrap_or_default();
                out.push(stream_error(&msg, &body_text));
            }
            _ => {}
        }
        out
    }
}

enum SubAdapter<'a> {
    Chat(&'a mut OpenAIAdapter),
    Messages(&'a mut AnthropicAdapter),
    Gemini(&'a mut GeminiAdapter),
}

impl SubAdapter<'_> {
    fn decode_stream_event(&mut self, event: &str, data: &str) -> Vec<dl::IRStreamDelta> {
        match self {
            SubAdapter::Chat(a) => a.decode_stream_event(event, data),
            SubAdapter::Messages(a) => a.decode_stream_event(event, data),
            SubAdapter::Gemini(a) => a.decode_stream_event(event, data),
        }
    }
}

fn token_count(value: Option<&Value>) -> i64 {
    value.and_then(ir::coerce_int).unwrap_or(0)
}

fn is_falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !*b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

fn value_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Build a mid-stream error frame, classified like the pre-connect one.
fn stream_error(msg: &str, body_text: &str) -> dl::IRStreamDelta {
    if is_quota_refusal(body_text, msg) {
        dl::IRStreamDelta::StreamError(dl::StreamError {
            message: msg.to_string(),
            kind: "status".to_string(),
            status: Some(402),
            etype: Some("permission_error".to_string()),
        })
    } else {
        dl::IRStreamDelta::StreamError(dl::StreamError {
            message: msg.to_string(),
            kind: "status".to_string(),
            status: None,
            etype: None,
        })
    }
}

/// Surface Zen/Cloudflare error envelopes riding a 200 SSE chunk.
fn envelope_stream_error(data: &str) -> Option<dl::IRStreamDelta> {
    let chunk: Value = serde_json::from_str(data).ok()?;
    let chunk = chunk.as_object()?;
    if chunk.get("choices").map(|c| !is_falsy(c)).unwrap_or(false) {
        return None;
    }
    if chunk.get("output").map(Value::is_array).unwrap_or(false) {
        return None;
    }
    match chunk.get("error") {
        Some(Value::Object(err)) => {
            let msg = err
                .get("message")
                .filter(|v| !is_falsy(v))
                .map(value_str)
                .unwrap_or_else(|| "opencode stream error".to_string());
            Some(stream_error(&msg, data))
        }
        Some(Value::String(s)) if !s.trim().is_empty() => Some(stream_error(s.trim(), "")),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Responses-wire encode/decode
// ---------------------------------------------------------------------------

/// Render IR as an OpenAI Responses API request body for Zen.
pub fn encode_responses_request(
    req: &ir::Request,
    model_id: &str,
    deployment_params: &Map<String, Value>,
    warnings: &mut Vec<String>,
) -> Map<String, Value> {
    let g = &req.gen_params;
    for name in unhonoured_platform_params(&req.extras) {
        warnings.push(format!(
            "'{name}' is not supported on this route and was dropped"
        ));
    }
    let mut instructions_parts: Vec<String> = Vec::new();
    let mut input_items: Vec<Value> = Vec::new();
    for m in &req.messages {
        if m.role == ir::Role::System {
            instructions_parts.extend(m.parts.iter().filter_map(|p| match p {
                ir::Part::Text(t) if !t.text.is_empty() => Some(t.text.clone()),
                _ => None,
            }));
            continue;
        }
        if m.role == ir::Role::Tool {
            let mut tool_text: Vec<String> = Vec::new();
            for p in &m.parts {
                let ir::Part::ToolResult(r) = p else { continue };
                if r.block_type != "tool_result" {
                    tool_text.push(r.content.clone());
                    continue;
                }
                input_items.push(json!({"type": "function_call_output",
                    "call_id": r.tool_use_id, "output": r.content}));
            }
            let texts: Vec<Value> = tool_text
                .into_iter()
                .filter(|t| !t.is_empty())
                .map(|t| json!({"type": "input_text", "text": t}))
                .collect();
            if !texts.is_empty() {
                input_items.push(json!({"type": "message", "role": "user", "content": texts}));
            }
            continue;
        }
        let mut text_buf: Vec<String> = Vec::new();
        let mut image_parts: Vec<Value> = Vec::new();
        for p in &m.parts {
            match p {
                ir::Part::Text(t) => {
                    if !t.text.is_empty() {
                        text_buf.push(t.text.clone());
                    }
                }
                ir::Part::Image(img) => {
                    if img.file_id.as_deref().is_some_and(|s| !s.is_empty()) {
                        warnings.push(
                            "a Files-API image reference was dropped: this route has no equivalent"
                                .to_string(),
                        );
                        continue;
                    }
                    let url = img
                        .url
                        .clone()
                        .filter(|u| !u.is_empty())
                        .or_else(|| {
                            img.b64
                                .as_ref()
                                .filter(|b| !b.is_empty())
                                .map(|b| format!("data:{};base64,{b}", img.mime))
                        })
                        .unwrap_or_default();
                    if !url.is_empty() {
                        image_parts.push(json!({"type": "input_image", "image_url": url}));
                    }
                }
                ir::Part::ToolUse(t) => {
                    if t.builtin.is_some() {
                        continue;
                    }
                    input_items.push(json!({"type": "function_call", "call_id": t.id,
                        "name": t.name,
                        "arguments": serde_json::to_string(&Value::Object(t.args.clone()))
                            .unwrap_or_default()}));
                }
                ir::Part::ToolResult(r) => {
                    if r.block_type != "tool_result" {
                        if !r.content.is_empty() {
                            text_buf.push(r.content.clone());
                        }
                        continue;
                    }
                    input_items.push(json!({"type": "function_call_output",
                        "call_id": r.tool_use_id, "output": r.content}));
                }
                ir::Part::Thinking(t) => {
                    if t.text.is_empty() && t.encrypted_content.is_none() {
                        continue;
                    }
                    let mut item = Map::new();
                    item.insert("type".to_string(), json!("reasoning"));
                    if !t.text.is_empty() {
                        item.insert(
                            "summary".to_string(),
                            json!([{"type": "summary_text", "text": t.text}]),
                        );
                    }
                    if let Some(blob) = t.encrypted_content.as_ref().filter(|b| !b.is_empty()) {
                        item.insert("encrypted_content".to_string(), json!(blob));
                    }
                    input_items.push(Value::Object(item));
                }
                ir::Part::Audio(_) | ir::Part::Document(_) => {
                    let kind = if matches!(p, ir::Part::Audio(_)) {
                        "audio"
                    } else {
                        "document"
                    };
                    warnings.push(format!(
                        "a {kind} attachment was dropped: this route does not accept it"
                    ));
                }
            }
        }
        if !text_buf.is_empty() || !image_parts.is_empty() {
            let mut content: Vec<Value> = Vec::new();
            for t in &text_buf {
                let ctype = if m.role == ir::Role::Assistant {
                    "output_text"
                } else {
                    "input_text"
                };
                content.push(json!({"type": ctype, "text": t}));
            }
            content.extend(image_parts);
            input_items.push(json!({
                "type": "message",
                "role": if m.role == ir::Role::Assistant { "assistant" } else { "user" },
                "content": content
            }));
        }
    }
    let mut body = Map::new();
    body.insert("model".to_string(), json!(model_id));
    body.insert("input".to_string(), Value::Array(input_items));
    body.insert("stream".to_string(), json!(req.stream));
    if !instructions_parts.is_empty() {
        body.insert(
            "instructions".to_string(),
            json!(instructions_parts.join("\n")),
        );
    }
    let mt = g
        .max_tokens
        .or_else(|| deployment_params.get("max_tokens").and_then(ir::coerce_int));
    if let Some(mt) = mt {
        body.insert("max_output_tokens".to_string(), json!(mt));
    }
    if let Some(t) = g.temperature {
        body.insert("temperature".to_string(), json!(t));
    }
    if let Some(p) = g.top_p {
        body.insert("top_p".to_string(), json!(p));
    }
    if let Some(effort) = g.effective_reasoning_effort().filter(|e| !e.is_empty()) {
        body.insert("reasoning".to_string(), json!({"effort": effort}));
    }
    match g.response_format.as_ref() {
        Some(ir::ResponseFormat::JsonSchema {
            json_schema,
            name,
            strict,
        }) if !json_schema.is_empty() => {
            let mut fmt = Map::new();
            fmt.insert("type".to_string(), json!("json_schema"));
            fmt.insert(
                "name".to_string(),
                json!(name.clone().unwrap_or_else(|| "response".to_string())),
            );
            fmt.insert("schema".to_string(), Value::Object(json_schema.clone()));
            if let Some(strict) = strict {
                fmt.insert("strict".to_string(), json!(strict));
            }
            body.insert("text".to_string(), json!({"format": fmt}));
        }
        Some(ir::ResponseFormat::JsonObject) => {
            body.insert(
                "text".to_string(),
                json!({"format": {"type": "json_object"}}),
            );
        }
        _ => {}
    }
    if !req.tools.is_empty() {
        let mut tools: Vec<Value> = Vec::new();
        for t in &req.tools {
            if let Some(builtin) = t.builtin.as_ref() {
                if builtin == "web_search" {
                    tools.push(json!({"type": "web_search"}));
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
            f.insert("type".to_string(), json!("function"));
            f.insert("name".to_string(), json!(t.name));
            f.insert("description".to_string(), json!(description));
            f.insert(
                "parameters".to_string(),
                Value::Object(t.parameters_json_schema.clone()),
            );
            if let Some(strict) = t.strict {
                f.insert("strict".to_string(), json!(strict));
            }
            if let Some(defer) = t.defer_loading {
                f.insert("defer_loading".to_string(), json!(defer));
            }
            tools.push(Value::Object(f));
        }
        if !tools.is_empty() {
            body.insert("tools".to_string(), Value::Array(tools));
            match req.tool_choice.as_ref() {
                Some(ir::ToolChoice::None) => {
                    body.insert("tool_choice".to_string(), json!("none"));
                }
                Some(ir::ToolChoice::Auto) => {
                    body.insert("tool_choice".to_string(), json!("auto"));
                }
                Some(ir::ToolChoice::Required) => {
                    body.insert("tool_choice".to_string(), json!("required"));
                }
                Some(ir::ToolChoice::Named(name)) => {
                    body.insert(
                        "tool_choice".to_string(),
                        json!({"type": "function", "name": name}),
                    );
                }
                None => {}
            }
        }
    }
    let mut parallel = g.parallel_tool_calls;
    if parallel.is_none() {
        if let Some(disable) = g.disable_parallel_tool_use {
            parallel = Some(!disable);
        }
    }
    if let Some(parallel) = parallel {
        body.insert("parallel_tool_calls".to_string(), json!(parallel));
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
    body
}

/// Decode a Responses-wire body into an IR turn.
pub fn decode_responses_response(body: &[u8]) -> ir::AssistantTurn {
    let data: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let mut turn = ir::AssistantTurn::default();
    let Some(data) = data.as_object() else {
        return turn;
    };
    for item in as_list(data.get("output").unwrap_or(&Value::Null)) {
        let Some(item) = item.as_object() else {
            continue;
        };
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                for c in as_list(item.get("content").unwrap_or(&Value::Null)) {
                    let Some(c) = c.as_object() else { continue };
                    if let Some("output_text" | "text" | "refusal") =
                        c.get("type").and_then(Value::as_str)
                    {
                        let text = c
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|t| !t.is_empty())
                            .or_else(|| c.get("refusal").and_then(Value::as_str))
                            .unwrap_or("");
                        turn.text.push_str(text);
                    }
                }
            }
            Some("reasoning") => {
                let blob = item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .filter(|b| !b.is_empty())
                    .map(String::from);
                for s in as_list(item.get("summary").unwrap_or(&Value::Null)) {
                    let Some(s) = s.as_object() else { continue };
                    if let Some(text) = s.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            turn.thinking.push(ir::ThinkingPart {
                                text: text.to_string(),
                                encrypted_content: blob.clone(),
                                ..Default::default()
                            });
                        }
                    }
                }
                if blob.is_some() && turn.thinking.is_empty() {
                    turn.thinking.push(ir::ThinkingPart {
                        text: String::new(),
                        encrypted_content: blob,
                        ..Default::default()
                    });
                }
            }
            Some("function_call") => {
                let raw_args = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let args = match serde_json::from_str::<Value>(raw_args) {
                    Ok(Value::Object(o)) => o,
                    _ => Map::new(),
                };
                turn.tool_calls.push(ir::ToolUsePart {
                    id: item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| item.get("id").and_then(Value::as_str))
                        .unwrap_or("")
                        .to_string(),
                    name: item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    args,
                    raw_args: Some(raw_args.to_string()),
                    ..Default::default()
                });
            }
            _ => {}
        }
    }
    turn.stop_reason = match data.get("status").and_then(Value::as_str) {
        Some("incomplete") => ir::StopReason::Length,
        _ if !turn.tool_calls.is_empty() => ir::StopReason::ToolCall,
        _ => ir::StopReason::Stop,
    };
    let u = as_dict(data.get("usage").unwrap_or(&Value::Null));
    let in_det = as_dict(u.get("input_tokens_details").unwrap_or(&Value::Null));
    let out_det = as_dict(u.get("output_tokens_details").unwrap_or(&Value::Null));
    turn.usage = ir::Usage {
        prompt_tokens: token_count(u.get("input_tokens")),
        completion_tokens: token_count(u.get("output_tokens")),
        cached_tokens: token_count(in_det.get("cached_tokens")),
        reasoning_tokens: token_count(out_det.get("reasoning_tokens")),
        cached_in_prompt: Some(true),
        ..Default::default()
    };
    turn
}

impl WarningChannel for OpencodeAdapter {
    fn translation_warnings(&mut self) -> &mut Vec<String> {
        &mut self.warnings
    }
}

impl ProviderAdapter for OpencodeAdapter {
    fn provider_type(&self) -> &'static str {
        "opencode"
    }

    fn speaks_messages(&self, model_id: &str) -> bool {
        route_for_model(model_id) == Route::Messages
    }

    fn force_stream(&self) -> bool {
        true
    }

    fn headers(&self, key: &ProviderKeyRef) -> std::collections::HashMap<String, String> {
        // Exactly the headers the v2 client puts on the wire, minus the ones
        // the gate does not read and minus `HTTP-Referer` /
        // `x-opencode-request`, which each turn a 200 into a 403.
        let mut h = std::collections::HashMap::new();
        h.insert("User-Agent".to_string(), build_user_agent());
        h.insert("X-Title".to_string(), "opencode".to_string());
        let route = self.last_route.get();
        if route == Route::Messages {
            h.insert("anthropic-version".to_string(), "2023-06-01".to_string());
        }
        if key.secret.trim().to_lowercase() != ANONYMOUS_KEY_SENTINEL {
            let scheme = credential_header(route);
            let value = key.secret.trim();
            h.insert(
                scheme.to_string(),
                if scheme != "Authorization" {
                    value.to_string()
                } else {
                    format!("Bearer {value}")
                },
            );
        } else if credential_header(route) == "Authorization" {
            // The sentinel still SENDS a credential: the gate reads the
            // header's presence, and the anonymous client sends
            // `Bearer public`.
            h.insert("Authorization".to_string(), ANONYMOUS_BEARER.to_string());
        }
        let session = {
            let mut cached = self.spoof_session.lock();
            cached
                .get_or_insert_with(|| {
                    stable_session_id(&format!("opencode:{}:{}", key.label, key.secret))
                })
                .clone()
        };
        h.insert("x-opencode-session".to_string(), session.clone());
        h.insert("x-opencode-session-id".to_string(), session);
        h.insert("x-opencode-client".to_string(), "cli".to_string());
        h.insert("x-opencode-project".to_string(), "global".to_string());
        h
    }

    fn build_url(&self, base_url: &str, model_id: &str, stream: bool) -> String {
        let route = route_for_model(model_id);
        self.last_route.set(route);
        let base = base_for(base_url, route);
        match route {
            Route::Responses => format!("{base}/responses"),
            Route::Messages => format!("{base}/messages"),
            Route::Gemini => {
                if stream {
                    format!("{base}/models/{model_id}:streamGenerateContent?alt=sse")
                } else {
                    format!("{base}/models/{model_id}:generateContent")
                }
            }
            Route::Chat => format!("{base}/chat/completions"),
        }
    }

    fn encode_request(
        &mut self,
        req: &ir::Request,
        model_id: &str,
        deployment_params: &Map<String, Value>,
    ) -> Map<String, Value> {
        let route = route_for_model(model_id);
        self.last_route.set(route);
        let free = is_free_model(model_id);
        // Per-request filter state, cleared up front.
        self.decoy_names.clear();
        self.decoy_indices.clear();
        self.kept_real_call = false;

        let mut body = match route {
            Route::Messages => self.msg.encode_request(req, model_id, deployment_params),
            Route::Gemini => {
                let body = self.gem.encode_request(req, model_id, deployment_params);
                // The sub-adapter's warnings belong to THIS adapter.
                self.sub_warnings_into();
                return body;
            }
            Route::Responses => {
                let mut warnings = Vec::new();
                let body =
                    encode_responses_request(req, model_id, deployment_params, &mut warnings);
                for w in warnings {
                    self.warn(w);
                }
                body
            }
            Route::Chat => {
                let mut params = deployment_params.clone();
                params.insert("provider_type".to_string(), json!("openai"));
                self.chat.encode_request(req, model_id, &params)
            }
        };
        self.sub_warnings_into();
        drop_client_metadata(&mut body, req, deployment_params);
        // force_stream transport: the request still has to ask for SSE.
        let streaming_forced = !req.stream;
        body.insert("stream".to_string(), json!(true));
        if route == Route::Chat && streaming_forced {
            body.insert("stream_options".to_string(), json!({"include_usage": true}));
        }
        if free && cloak_requested(deployment_params) {
            match route {
                Route::Responses => {
                    let added = cloak_responses_tools(&mut body);
                    self.decoy_names = added.into_iter().collect();
                }
                Route::Chat => {
                    let added = cloak_chat_tools(&mut body);
                    self.decoy_names = added.into_iter().collect();
                }
                _ => {}
            }
        }
        if free && route == Route::Responses {
            force_auto_tool_choice(&mut body, model_id);
        }
        if route == Route::Chat {
            let has_tools = body.get("tools").map(|t| !is_falsy(t)).unwrap_or(false);
            apply_deepseek_reasoning_roundtrip(&mut body, req, model_id, has_tools);
        }
        body
    }

    fn decode_response(&mut self, status: u16, body: &[u8]) -> ir::AssistantTurn {
        match self.last_route.get() {
            Route::Responses => {
                let turn = decode_responses_response(body);
                self.filter_decoys_turn(turn)
            }
            Route::Messages => self.msg.decode_response(status, body),
            Route::Gemini => self.gem.decode_response(status, body),
            Route::Chat => {
                let turn = self.chat.decode_response(status, body);
                self.filter_decoys_turn(turn)
            }
        }
    }

    fn decode_stream_event(&mut self, event: &str, data: &str) -> Vec<dl::IRStreamDelta> {
        let route = self.last_route.get();
        if data == "[DONE]" {
            if route == Route::Responses {
                if self.resp_ended {
                    return Vec::new();
                }
                self.resp_ended = true;
                let mut out: Vec<dl::IRStreamDelta> = Vec::new();
                let mut open: Vec<&RespTool> =
                    self.resp_tools.iter().filter(|t| !t.closed).collect();
                open.sort_by_key(|t| t.index);
                let closes: Vec<i64> = open.iter().map(|t| t.index).collect();
                for index in closes {
                    out.push(dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
                        index,
                    }));
                }
                self.resp_tools.clear();
                let had_calls = self.resp_next_index > 0;
                self.resp_next_index = 0;
                if had_calls {
                    out.push(dl::IRStreamDelta::Finish(dl::Finish {
                        stop_reason: Some(ir::StopReason::ToolCall),
                        stop_sequence: None,
                    }));
                }
                out.push(dl::IRStreamDelta::StreamEnd);
                return self.filter_decoys(out);
            }
            let deltas = self.sub_mut().decode_stream_event(event, data);
            return self.filter_decoys(deltas);
        }
        if route == Route::Responses && self.resp_ended {
            return Vec::new();
        }
        if let Some(err) = envelope_stream_error(data) {
            if route == Route::Responses {
                self.resp_ended = true;
            }
            return vec![err];
        }
        if route == Route::Responses {
            let deltas = self.decode_responses_stream_event(event, data);
            return self.filter_decoys(deltas);
        }
        let deltas = self.sub_mut().decode_stream_event(event, data);
        self.filter_decoys(deltas)
    }

    fn reset(&mut self) {
        self.chat.reset();
        self.msg.reset();
        self.gem.reset();
        self.last_route.set(Route::Chat);
        *self.spoof_session.lock() = None;
        self.resp_tools.clear();
        self.resp_next_index = 0;
        self.resp_started = false;
        self.resp_ended = false;
        self.decoy_names.clear();
        self.decoy_indices.clear();
        self.kept_real_call = false;
        self.warnings.clear();
    }

    fn take_warnings(&mut self) -> Vec<String> {
        let mut out = std::mem::take(&mut self.warnings);
        out.extend(self.chat.take_warnings());
        out.extend(self.msg.take_warnings());
        out.extend(self.gem.take_warnings());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_follows_the_documented_table() {
        assert_eq!(route_for_model("gpt-5"), Route::Responses);
        assert_eq!(route_for_model("grok-4"), Route::Responses);
        assert_eq!(route_for_model("muse-spark-1.2"), Route::Responses);
        assert_eq!(route_for_model("claude-sonnet-4"), Route::Messages);
        assert_eq!(route_for_model("qwen3.8-flash"), Route::Messages);
        assert_eq!(route_for_model("qwen3.7-max"), Route::Messages);
        // The exception: qwen3.8-max lives on chat.
        assert_eq!(route_for_model("qwen3.8-max"), Route::Chat);
        assert_eq!(route_for_model("gemini-2.5-pro"), Route::Gemini);
        assert_eq!(route_for_model("deepseek-v4"), Route::Chat);
        assert_eq!(route_for_model("big-pickle"), Route::Chat);
    }

    #[test]
    fn free_models_are_detected() {
        assert!(is_free_model("mimo-v2.5-free"));
        assert!(is_free_model("BIG-PICKLE"));
        assert!(!is_free_model("gpt-5"));
    }

    #[test]
    fn session_ids_match_the_edge_shape() {
        reset_stable_sessions_for_tests();
        let id = canonical_session_id();
        assert!(id.starts_with("ses_"), "{id}");
        let tail = &id[4..];
        assert_eq!(tail.len(), 26);
        assert!(tail[..12].chars().all(|c| c.is_ascii_hexdigit()));
        assert!(tail[12..].chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn stable_session_is_reused_per_bucket() {
        reset_stable_sessions_for_tests();
        let a = stable_session_id("opencode:k:secret");
        let b = stable_session_id("opencode:k:secret");
        assert_eq!(a, b);
        assert_ne!(a, stable_session_id("opencode:k:other"));
    }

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

    #[test]
    fn spoof_session_is_cached_per_adapter_until_reset() {
        let mut a = OpencodeAdapter::new();
        let key_a = ProviderKeyRef::new("lab-a", "sk-a");
        let key_b = ProviderKeyRef::new("lab-b", "sk-b");
        let first = a.headers(&key_a)["x-opencode-session"].clone();
        let second = a.headers(&key_b)["x-opencode-session"].clone();
        assert_eq!(first, second, "headers must reuse cached spoof session");
        a.reset();
        let after_reset = a.headers(&key_b)["x-opencode-session"].clone();
        assert_ne!(first, after_reset);
        assert_eq!(after_reset, stable_session_id("opencode:lab-b:sk-b"));
    }

    #[test]
    fn headers_follow_the_route_credential_scheme() {
        let a = OpencodeAdapter::new();
        let key = ProviderKeyRef::new("lab", "sk-1");
        a.build_url("", "gpt-5", true);
        let h = a.headers(&key);
        assert_eq!(h["Authorization"], "Bearer sk-1");
        assert!(!h.contains_key("anthropic-version"));
        assert_eq!(h["x-opencode-client"], "cli");
        assert_eq!(h["x-opencode-project"], "global");
        assert!(h["User-Agent"].starts_with("opencode/"));
        assert!(!h.contains_key("x-opencode-request"));
        assert!(!h.contains_key("HTTP-Referer"));

        a.build_url("", "claude-sonnet-4", true);
        let h = a.headers(&key);
        assert_eq!(h["x-api-key"], "sk-1");
        assert_eq!(h["anthropic-version"], "2023-06-01");

        a.build_url("", "gemini-2.5", true);
        let h = a.headers(&key);
        assert_eq!(h["x-goog-api-key"], "sk-1");
    }

    #[test]
    fn anonymous_sentinel_sends_bearer_public_only_on_the_openai_wire() {
        let a = OpencodeAdapter::new();
        let key = ProviderKeyRef::new("anon", "anonymous");
        a.build_url("", "gpt-5", true);
        assert_eq!(a.headers(&key)["Authorization"], "Bearer public");
        a.build_url("", "claude-x", true);
        assert!(!a.headers(&key).contains_key("x-api-key"));
    }

    #[test]
    fn urls_follow_the_route_base() {
        let a = OpencodeAdapter::new();
        assert_eq!(
            a.build_url("", "gpt-5", true),
            "https://opencode.ai/inference/openai/v1/responses"
        );
        assert_eq!(
            a.build_url("", "claude-x", true),
            "https://opencode.ai/inference/anthropic/v1/messages"
        );
        assert_eq!(
            a.build_url("", "gemini-2.5", true),
            "https://opencode.ai/inference/google/v1beta/models/gemini-2.5:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            a.build_url("", "deepseek-v4", false),
            "https://opencode.ai/inference/openai/v1/chat/completions"
        );
        // A deployment base overrides every wire.
        assert_eq!(
            a.build_url("https://proxy/zen/v1", "gpt-5", false),
            "https://proxy/zen/v1/responses"
        );
    }

    #[test]
    fn chat_route_forces_stream_and_usage_options() {
        let mut a = OpencodeAdapter::new();
        let r = req();
        let body = a.encode_request(&r, "deepseek-v4", &Map::new());
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
    }

    #[test]
    fn client_metadata_is_dropped_unless_extra_body_declares_it() {
        let mut a = OpencodeAdapter::new();
        let mut r = req();
        r.extras.insert("metadata".to_string(), json!({"k": 1}));
        let body = a.encode_request(&r, "deepseek-v4", &Map::new());
        assert!(!body.contains_key("metadata"));
        let mut params = Map::new();
        params.insert("extra_body".to_string(), json!({"metadata": {"k": 2}}));
        let body = a.encode_request(&r, "deepseek-v4", &params);
        assert_eq!(body["metadata"], json!({"k": 2}));
    }

    #[test]
    fn free_tier_cloak_injects_the_decoy_pair() {
        let mut a = OpencodeAdapter::new();
        let r = req();
        let body = a.encode_request(&r, "mimo-v2.5-free", &Map::new());
        let tools = body["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["read", "shell"]);
        assert_eq!(body["tool_choice"], json!("none"));
        // A real client tool of the same name wins and is not duplicated.
        let mut r2 = req();
        r2.tools = vec![ir::Tool {
            name: "read".into(),
            ..Default::default()
        }];
        let body = a.encode_request(&r2, "mimo-v2.5-free", &Map::new());
        let names: Vec<&str> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["read", "shell"]);
        // The cloak can be turned off.
        let mut params = Map::new();
        params.insert(FREE_TIER_CLOAK_PARAM.to_string(), json!(false));
        let body = a.encode_request(&r, "mimo-v2.5-free", &params);
        assert!(!body.contains_key("tools"));
    }

    #[test]
    fn decoy_calls_are_suppressed_from_the_stream() {
        reset_stable_sessions_for_tests();
        let mut a = OpencodeAdapter::new();
        a.encode_request(&req(), "mimo-v2.5-free", &Map::new());
        let out = a.decode_stream_event(
            "",
            &serde_json::to_string(&json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","function":{"name":"read","arguments":"{}"}}]}}]}))
            .unwrap(),
        );
        assert!(out.is_empty(), "{out:?}");
        let out = a.decode_stream_event(
            "",
            &serde_json::to_string(&json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}))
                .unwrap(),
        );
        assert!(
            matches!(&out[0], dl::IRStreamDelta::Finish(f) if f.stop_reason == Some(ir::StopReason::Stop))
        );
    }

    #[test]
    fn real_calls_survive_beside_decoys() {
        let mut a = OpencodeAdapter::new();
        a.encode_request(&req(), "mimo-v2.5-free", &Map::new());
        let out = a.decode_stream_event(
            "",
            &serde_json::to_string(&json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","function":{"name":"lookup","arguments":"{}"}},
                {"index":1,"id":"c2","function":{"name":"read","arguments":"{}"}}]}}]}))
            .unwrap(),
        );
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(matches!(&out[0], dl::IRStreamDelta::ToolCallOpen(t) if t.name == "lookup"));
        assert!(matches!(&out[1], dl::IRStreamDelta::ToolCallArgsDelta(t) if t.index == 0));
    }

    #[test]
    fn responses_request_shape() {
        let mut a = OpencodeAdapter::new();
        let mut r = req();
        r.messages.insert(
            0,
            ir::Message {
                role: ir::Role::System,
                parts: vec![text_part("sys")],
            },
        );
        r.gen_params.max_tokens = Some(64);
        r.gen_params.reasoning_effort = Some("high".into());
        r.gen_params.response_format = Some(ir::ResponseFormat::JsonObject);
        r.tools = vec![ir::Tool {
            name: "f".into(),
            ..Default::default()
        }];
        r.tool_choice = Some(ir::ToolChoice::Auto);
        let body = a.encode_request(&r, "gpt-5", &Map::new());
        assert_eq!(body["instructions"], json!("sys"));
        assert_eq!(body["max_output_tokens"], json!(64));
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
        assert_eq!(body["text"], json!({"format": {"type": "json_object"}}));
        assert_eq!(body["tools"][0]["type"], json!("function"));
        assert_eq!(body["tool_choice"], json!("auto"));
        assert_eq!(body["stream"], json!(true));
    }

    #[test]
    fn responses_stream_emits_tool_lifecycle_and_tail() {
        let mut a = OpencodeAdapter::new();
        a.encode_request(&req(), "gpt-5", &Map::new());
        let ev = |a: &mut OpencodeAdapter, v: Value| {
            a.decode_stream_event("", &serde_json::to_string(&v).unwrap())
        };
        let out = ev(
            &mut a,
            json!({"type":"response.output_item.added",
            "item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"f"}}),
        );
        assert!(
            matches!(&out[1], dl::IRStreamDelta::ToolCallOpen(t) if t.name == "f" && t.id == "call_1")
        );
        let out = ev(
            &mut a,
            json!({"type":"response.function_call_arguments.delta",
            "item_id":"fc_1","delta":"{\"a\":"}),
        );
        assert!(matches!(&out[0], dl::IRStreamDelta::ToolCallArgsDelta(_)));
        let out = ev(
            &mut a,
            json!({"type":"response.function_call_arguments.done",
            "item_id":"fc_1","arguments":"{\"a\":1}"}),
        );
        // The cumulative args add a suffix, then the call closes.
        assert!(
            matches!(&out[0], dl::IRStreamDelta::ToolCallArgsDelta(t) if t.args_fragment == "1}")
        );
        assert!(matches!(&out[1], dl::IRStreamDelta::ToolCallClose(_)));
        let out = ev(
            &mut a,
            json!({"type":"response.completed",
            "response":{"status":"completed","usage":{"input_tokens":5,"output_tokens":2}}}),
        );
        assert!(
            matches!(&out[0], dl::IRStreamDelta::UsageFinal(u) if u.prompt == 5 && u.output == 2)
        );
        assert!(
            matches!(&out[1], dl::IRStreamDelta::Finish(f) if f.stop_reason == Some(ir::StopReason::ToolCall))
        );
        assert!(matches!(&out[2], dl::IRStreamDelta::StreamEnd));
        // Every later frame is a no-op.
        assert!(ev(
            &mut a,
            json!({"type":"response.output_text.delta","delta":"x"})
        )
        .is_empty());
    }

    #[test]
    fn responses_decode_reads_items_and_usage() {
        let body = serde_json::to_vec(&json!({
            "status":"completed",
            "output":[
                {"type":"reasoning","summary":[{"type":"summary_text","text":"why"}],
                 "encrypted_content":"blob"},
                {"type":"message","content":[{"type":"output_text","text":"hi"}]},
                {"type":"function_call","call_id":"c1","name":"f","arguments":"{\"a\":1}"}
            ],
            "usage":{"input_tokens":7,"output_tokens":3,
                     "input_tokens_details":{"cached_tokens":2},
                     "output_tokens_details":{"reasoning_tokens":1}}
        }))
        .unwrap();
        let turn = decode_responses_response(&body);
        assert_eq!(turn.text, "hi");
        assert_eq!(turn.thinking[0].text, "why");
        assert_eq!(turn.thinking[0].encrypted_content.as_deref(), Some("blob"));
        assert_eq!(turn.tool_calls[0].id, "c1");
        assert_eq!(turn.stop_reason, ir::StopReason::ToolCall);
        assert_eq!(turn.usage.prompt_tokens, 7);
        assert_eq!(turn.usage.cached_tokens, 2);
        assert_eq!(turn.usage.cached_in_prompt, Some(true));
    }

    #[test]
    fn envelope_errors_are_classified() {
        let out = envelope_stream_error(r#"{"error":"rate limited"}"#).unwrap();
        match out {
            dl::IRStreamDelta::StreamError(e) => assert_eq!(e.message, "rate limited"),
            other => panic!("{other:?}"),
        }
        // A choices-bearing chunk is not an envelope error.
        assert!(envelope_stream_error(r#"{"choices":[]}"#).is_none());
        assert!(envelope_stream_error(r#"{"output":[]}"#).is_none());
    }
}
