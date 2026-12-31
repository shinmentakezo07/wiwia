//! Request options: tools, tool choice, response format, generation params,
//! and the effort ↔ thinking-budget ladders.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::content::CacheControl;

/// Port of `Tool`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub parameters_json_schema: Map<String, Value>,
    /// G3: OpenAI structured-output strictness / Anthropic strict tool use.
    pub strict: Option<bool>,
    /// Anthropic tool-use examples.
    pub input_examples: Option<Vec<Map<String, Value>>>,
    /// Anthropic prompt-cache breakpoint on tool def.
    pub cache_control: CacheControl,
    /// Provider-hosted builtin tool: canonical name from builtin_tools, not a
    /// function tool the model defines. For a builtin the registry does not
    /// know, this is the RAW wire type the inbound surface declared, and
    /// builtin_config records `_wire_type` + `_wire_surface`.
    pub builtin: Option<String>,
    pub builtin_config: Option<Map<String, Value>>,
    /// Anthropic tool search: definition sent on every request but held out
    /// of the model's context until a search discovers it.
    pub defer_loading: Option<bool>,
}

impl Tool {
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Tool {
            name: name.into(),
            description: description.into(),
            ..Self::default()
        }
    }
}

impl Default for Tool {
    /// Python's dataclass default is `{"type": "object"}`, not an empty map.
    /// The derive cannot express it, so it is written by hand — the same
    /// reason `Tool::new` seeds the map. `wire/openai_responses.rs:363`
    /// already documents this trap ("NOT `{}` — `Tool::default()`'s derive
    /// would give an empty map").
    fn default() -> Self {
        let mut parameters_json_schema = Map::new();
        parameters_json_schema.insert("type".to_string(), Value::String("object".to_string()));
        Tool {
            name: String::new(),
            description: String::new(),
            parameters_json_schema,
            strict: None,
            input_examples: None,
            cache_control: None,
            builtin: None,
            builtin_config: None,
            defer_loading: None,
        }
    }
}

/// Port of the `ToolChoice` union.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Named(String),
}

/// Port of `ResponseFormat`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub enum ResponseFormat {
    #[default]
    Text,
    JsonObject,
    JsonSchema {
        json_schema: Map<String, Value>,
        /// Schema name for OpenAI.
        name: Option<String>,
        strict: Option<bool>,
    },
}

/// Port of `GenParams`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenParams {
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub max_tokens: Option<i64>,
    pub stop: Vec<String>,
    pub seed: Option<i64>,
    /// G3: >1 rejected on backends without native support.
    pub n: i64,
    pub response_format: Option<ResponseFormat>,
    pub parallel_tool_calls: Option<bool>,
    /// Anthropic: disable_parallel_tool_use rides inside tool_choice, but the
    /// IR keeps it separate so either dialect can set it independently.
    pub disable_parallel_tool_use: Option<bool>,
    /// "none" | "minimal" | "low" … "max".
    pub reasoning_effort: Option<String>,
    pub thinking_budget: Option<i64>,
    /// Anthropic 2026 `output_config.effort` — distinct from
    /// reasoning_effort; see the Python docstring for the precedence rules.
    pub effort: Option<String>,
    /// "enabled" | "adaptive" | "disabled".
    pub thinking_type: Option<String>,
    /// Anthropic (and Gemini) sampling param; ignored by OpenAI.
    pub top_k: Option<i64>,
}

impl GenParams {
    /// Port of `effective_reasoning_effort`. Precedence, most-specific-first:
    /// explicit reasoning_effort; thinking_type "disabled" → "none";
    /// explicit effort; budget through the inverse ladder; thinking_type
    /// "enabled" → "medium"; "adaptive" stays absent (model-driven).
    ///
    /// Borrows the configured strings and only allocates for the one derived
    /// spelling (a budget mapped through the inverse ladder).
    pub fn effective_reasoning_effort(&self) -> Option<Cow<'_, str>> {
        if let Some(e) = self.reasoning_effort.as_deref().filter(|e| !e.is_empty()) {
            return Some(Cow::Borrowed(e));
        }
        if self.thinking_type.as_deref() == Some("disabled") {
            return Some(Cow::Borrowed("none"));
        }
        if let Some(e) = self.effort.as_deref().filter(|e| !e.is_empty()) {
            return Some(Cow::Borrowed(e));
        }
        if let Some(b) = self.thinking_budget {
            return Some(Cow::Owned(thinking_budget_to_effort(b)));
        }
        if self.thinking_type.as_deref() == Some("enabled") {
            return Some(Cow::Borrowed("medium"));
        }
        None
    }

    /// Port of `effective_thinking_budget`. Returns None when thinking is
    /// explicitly OFF (reasoning_effort == "none" or thinking_type ==
    /// "disabled") and when neither field is set. The off-switches are
    /// checked BEFORE the direct budget.
    pub fn effective_thinking_budget(&self) -> Option<i64> {
        if self.thinking_type.as_deref() == Some("disabled")
            || self.reasoning_effort.as_deref() == Some("none")
        {
            return None;
        }
        if let Some(b) = self.thinking_budget {
            return Some(b);
        }
        if let Some(e) = self.reasoning_effort.as_deref().filter(|e| !e.is_empty()) {
            return effort_to_thinking_budget(e);
        }
        if let Some(e) = self.effort.as_deref().filter(|e| !e.is_empty()) {
            return effort_to_thinking_budget(e);
        }
        // "enabled" with no other knob: the caller asked for thinking but gave
        // no budget. The default level's budget, not None — None means "off".
        if self.thinking_type.as_deref() == Some("enabled") {
            return effort_to_thinking_budget("medium");
        }
        None
    }
}

impl Default for GenParams {
    /// Python's default has `n: int = 1`; the derive would give 0.
    fn default() -> Self {
        GenParams {
            temperature: None,
            top_p: None,
            max_tokens: None,
            stop: Vec::new(),
            seed: None,
            n: 1,
            response_format: None,
            parallel_tool_calls: None,
            disable_parallel_tool_use: None,
            reasoning_effort: None,
            thinking_budget: None,
            effort: None,
            thinking_type: None,
            top_k: None,
        }
    }
}

// The effort ↔ budget mapping. Conservative defaults; providers that support
// effort levels natively (OpenAI) use the string directly, providers that use
// token budgets (Anthropic) get the mapped value. "none" disables thinking.
// "minimal" (2026) shares the 1024 floor with "low"; "max" (2026) shares the
// 64000 cap with "xhigh".
fn effort_budget(effort: &str) -> Option<i64> {
    match effort {
        "none" => None, // thinking disabled
        "minimal" | "low" => Some(1024),
        "medium" => Some(8000),
        "high" => Some(32000),
        "xhigh" | "max" => Some(64000),
        _ => None, // unknown value: leave thinking OFF, never guess a budget
    }
}

/// Port of `effort_to_thinking_budget` — map a reasoning_effort level to a
/// thinking token budget. Unknown values return None: a typo or a future
/// level must leave thinking OFF, never silently enable it.
pub fn effort_to_thinking_budget(effort: &str) -> Option<i64> {
    effort_budget(effort)
}

/// Port of `coerce_int` — coerce a JSON numeric to `int`, or None when it is
/// not one. Wire decoders must not forward a malformed `max_tokens` upstream
/// verbatim (AUDIT #83). A genuine bool is rejected.
pub fn coerce_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(_) => None,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.is_finite() {
                    Some(f as i64)
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Port of `thinking_budget_to_effort` — map a thinking token budget to the
/// nearest reasoning_effort level. 0 means disabled → "none". "minimal" and
/// "max" are intentionally NOT reachable here; they alias low/xhigh in the
/// forward map, so the inverse keeps its original boundaries.
pub fn thinking_budget_to_effort(budget: i64) -> String {
    // Whole-number ladder: the Python twin accepts floats too, but the Rust
    // type is i64 so every value is finite and the i64 comparison is exact
    // (no lossy i64 → f64 cast near the boundaries).
    if budget <= 0 {
        return "none".to_string();
    }
    if budget <= 2048 {
        return "low".to_string();
    }
    if budget <= 16000 {
        return "medium".to_string();
    }
    if budget <= 48000 {
        return "high".to_string();
    }
    "xhigh".to_string()
}
