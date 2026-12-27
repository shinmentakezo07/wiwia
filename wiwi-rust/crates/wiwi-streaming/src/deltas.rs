//! Port of `wiwi/streaming/deltas.py` — the IRStreamDelta taxonomy, the
//! contract for the streaming pump (docs/CORE.md §7.1).
//!
//! Ordering contract (adapters guarantee, encoders rely on):
//!   exactly one StreamStart first;
//!   ToolCallOpen -> ToolCallArgsDelta* -> ToolCallClose, nested per index;
//!   a ServerToolResultDelta may follow the Close of its own server-tool index;
//!   UsageFinal at least once, after content;
//!   then Finish;
//!   then exactly one of StreamEnd | StreamError.
//! StreamError may terminate at ANY point, replacing everything after the
//! last emitted delta — it is the abnormal-path terminal and needs no Finish.
//!
//! Two places where the real streams are looser than the shape above, both
//! absorbed downstream so the client still sees a well-formed stream:
//!
//! * Parallel tool calls are SIBLINGS, not strictly nested. Adapters may hold
//!   several indices open at once and close them in a batch. Encoders must
//!   not assume one index at a time.
//! * UsageFinal may arrive MORE THAN ONCE and before the last content delta.
//!   Every encoder buffers it last-write-wins and emits once from its
//!   terminal frame.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use wiwi_ir::{StopReason, ToolUseBlockType};

/// Port of `StreamStart`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamStart {
    pub model: String,
    #[serde(default)]
    pub group: String,
    /// Anthropic reports prompt/cache usage in `message_start`, before any
    /// content, and Claude Code reads it there to drive its context meter
    /// and auto-compact decision (AUDIT #156). Providers that only report
    /// usage at the end leave these at 0.
    #[serde(default)]
    pub prompt: i64,
    #[serde(default)]
    pub cached: i64,
    #[serde(default)]
    pub cache_creation: i64,
}

/// Port of `TextDelta`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TextDelta {
    pub text: String,
}

/// Port of `ThinkingDelta`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ThinkingDelta {
    pub text: String,
    #[serde(default)]
    pub signature: Option<String>,
    /// Anthropic `redacted_thinking` marker: `block_type` names the delta as
    /// such and `data` carries the blob (AUDIT #103).
    #[serde(default)]
    pub block_type: Option<String>,
    #[serde(default)]
    pub data: Option<String>,
    /// OpenAI Responses `reasoning.encrypted_content` (AUDIT #355).
    #[serde(default)]
    pub encrypted_content: Option<String>,
}

/// Port of `ToolCallOpen`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallOpen {
    pub index: i64,
    pub id: String,
    pub name: String,
    /// Canonical builtin name (ir::builtin_tools) when this call invokes a
    /// provider-hosted tool. Encoders use it to suppress (A1) or re-render
    /// as a hosted item.
    #[serde(default)]
    pub builtin: Option<String>,
    /// Original wire block type. Replay must re-emit the same spelling or
    /// the paired result block is unpaired and the API rejects the history.
    #[serde(default = "default_tool_use_block_type")]
    pub block_type: ToolUseBlockType,
}

fn default_tool_use_block_type() -> ToolUseBlockType {
    ToolUseBlockType::ToolUse
}

/// Port of `ToolCallArgsDelta`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallArgsDelta {
    pub index: i64,
    pub args_fragment: String,
}

/// Port of `ToolCallClose`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallClose {
    pub index: i64,
}

/// Port of `ServerToolResultDelta` — a provider-executed tool's RESULT block,
/// carried verbatim. Modelled as a whole block rather than Open/Args/Close
/// because it is delivered whole upstream and has no partial-JSON lifecycle.
/// `index` is the block index so an encoder that emits it can keep the
/// client's numbering; encoders for dialects with no equivalent block ignore
/// it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerToolResultDelta {
    pub index: i64,
    pub block: Map<String, Value>,
    #[serde(default)]
    pub builtin: Option<String>,
}

/// Port of `LogprobsDelta` — per-token log probabilities for the content just
/// emitted. The provider's own `choices[0].logprobs` dict, carried verbatim.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LogprobsDelta {
    pub logprobs: Option<Map<String, Value>>,
}

/// Port of `merge_logprobs` — accumulate per-token logprobs across successive
/// `LogprobsDelta` frames: concatenate the list-valued members (`content`,
/// `refusal`), keep the first value of scalar members. `None` (or empty)
/// `new` returns `acc`; empty/`None` `acc` initializes from `new`.
pub fn merge_logprobs(
    acc: Option<Map<String, Value>>,
    new: Option<&Map<String, Value>>,
) -> Option<Map<String, Value>> {
    // Python `if not new: return acc` / `if not acc: return new` — an
    // empty/None accumulator initializes from `new` (NOT None out when `new`
    // is non-empty), and `cur is None` overwrites an explicit JSON `null`
    // member just like a missing one.
    let Some(new) = new.filter(|m| !m.is_empty()) else {
        return acc;
    };
    let Some(mut out) = acc.filter(|a| !a.is_empty()) else {
        return Some(new.clone());
    };
    for (key, val) in new {
        match (out.get(key), val) {
            (Some(Value::Array(cur)), Value::Array(v)) => {
                let mut merged = cur.clone();
                merged.extend(v.iter().cloned());
                out.insert(key.clone(), Value::Array(merged));
            }
            (None | Some(Value::Null), v) => {
                out.insert(key.clone(), v.clone());
            }
            _ => {}
        }
    }
    Some(out)
}

/// Port of `UsageFinal`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageFinal {
    #[serde(default)]
    pub prompt: i64,
    #[serde(default)]
    pub cached: i64,
    #[serde(default)]
    pub reasoning: i64,
    #[serde(default)]
    pub output: i64,
    #[serde(default)]
    pub cache_creation: i64,
    #[serde(default)]
    pub estimated: bool,
    #[serde(default)]
    pub cost: f64,
    /// Streaming half of `ir::Usage.cached_in_prompt`: True when `prompt`
    /// already contains `cached`. None means this adapter did not record
    /// the convention, and pricing falls back to the deployment's wire shape.
    #[serde(default)]
    pub cached_in_prompt: Option<bool>,
}

/// Port of `Finish`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Finish {
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
    /// Matched stop sequence (Anthropic surfaces it).
    #[serde(default)]
    pub stop_sequence: Option<String>,
}

impl Finish {
    pub fn stop_reason_or_default(&self) -> StopReason {
        self.stop_reason.unwrap_or(StopReason::Stop)
    }
}

/// Port of `StreamError`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamError {
    pub message: String,
    /// "timeout" | "connection" | "status" | "cancelled" | "unknown".
    #[serde(default = "default_error_kind")]
    pub kind: String,
    #[serde(default)]
    pub status: Option<i64>,
    /// The provider's OWN error type when it named one (Anthropic's
    /// `overloaded_error`, `rate_limit_error`, …). A mid-stream error frame
    /// carries no HTTP status, so kind/status alone cannot recover the
    /// classification the client retries on; this preserves it verbatim.
    #[serde(default)]
    pub etype: Option<String>,
}

fn default_error_kind() -> String {
    "unknown".to_string()
}

/// Port of `stream_error_type` — wiwi's classification of a mid-stream
/// failure, for any dialect to render. The vocabulary is the one
/// `providers::base::error_from_provider_status` puts on `WiwiError.etype`,
/// so a streamed failure and a non-streamed one are classified the same way.
pub fn stream_error_type(d: &StreamError) -> String {
    // Python `if d.etype:` is a truthiness check: an empty `etype` is skipped.
    if let Some(etype) = d.etype.as_deref().filter(|s| !s.is_empty()) {
        return etype.to_string();
    }
    match d.status {
        Some(529) => "overloaded_error".to_string(),
        Some(429) => "rate_limit_error".to_string(),
        Some(504) => "timeout".to_string(),
        _ if d.kind == "timeout" => "timeout".to_string(),
        Some(408 | 500 | 502 | 503) => "api_connection_error".to_string(),
        _ => "api_error".to_string(),
    }
}

/// Port of the `IRStreamDelta` union.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IRStreamDelta {
    StreamStart(StreamStart),
    TextDelta(TextDelta),
    ThinkingDelta(ThinkingDelta),
    ToolCallOpen(ToolCallOpen),
    ToolCallArgsDelta(ToolCallArgsDelta),
    ToolCallClose(ToolCallClose),
    ServerToolResultDelta(ServerToolResultDelta),
    LogprobsDelta(LogprobsDelta),
    UsageFinal(UsageFinal),
    Finish(Finish),
    StreamEnd,
    StreamError(StreamError),
}

impl IRStreamDelta {
    /// The Python class name, for log lines and validation messages
    /// (the machine reports "ToolCallClose for closed tool index 1" style).
    pub fn type_name(&self) -> &'static str {
        match self {
            IRStreamDelta::StreamStart(_) => "StreamStart",
            IRStreamDelta::TextDelta(_) => "TextDelta",
            IRStreamDelta::ThinkingDelta(_) => "ThinkingDelta",
            IRStreamDelta::ToolCallOpen(_) => "ToolCallOpen",
            IRStreamDelta::ToolCallArgsDelta(_) => "ToolCallArgsDelta",
            IRStreamDelta::ToolCallClose(_) => "ToolCallClose",
            IRStreamDelta::ServerToolResultDelta(_) => "ServerToolResultDelta",
            IRStreamDelta::LogprobsDelta(_) => "LogprobsDelta",
            IRStreamDelta::UsageFinal(_) => "UsageFinal",
            IRStreamDelta::Finish(_) => "Finish",
            IRStreamDelta::StreamEnd => "StreamEnd",
            IRStreamDelta::StreamError(_) => "StreamError",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stream_error_type_classification() {
        let mk = |etype: Option<&str>, status: Option<i64>, kind: &str| StreamError {
            message: "x".into(),
            etype: etype.map(String::from),
            status,
            kind: kind.into(),
        };
        assert_eq!(
            stream_error_type(&mk(Some("FreeTierError"), None, "unknown")),
            "FreeTierError"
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
            "timeout"
        );
        assert_eq!(stream_error_type(&mk(None, None, "timeout")), "timeout");
        assert_eq!(
            stream_error_type(&mk(None, Some(500), "unknown")),
            "api_connection_error"
        );
        assert_eq!(
            stream_error_type(&mk(None, Some(408), "unknown")),
            "api_connection_error"
        );
        assert_eq!(stream_error_type(&mk(None, None, "unknown")), "api_error");
    }

    #[test]
    fn merge_logprobs_concatenates_lists() {
        let a = serde_json::from_value::<Map<String, Value>>(json!({"content": [{"token": "a"}]}))
            .unwrap();
        let b = serde_json::from_value::<Map<String, Value>>(
            json!({"content": [{"token": "b"}], "other": 1}),
        )
        .unwrap();
        let merged = merge_logprobs(Some(a), Some(&b)).unwrap();
        let content = merged.get("content").unwrap().as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(merged.get("other"), Some(&json!(1)));

        // Empty accumulator initializes from `new`; None/empty `new` returns `acc`.
        assert_eq!(merge_logprobs(None, Some(&b)), Some(b.clone()));
        assert!(merge_logprobs(None, None).is_none());
        assert_eq!(merge_logprobs(Some(b.clone()), None), Some(b.clone()));
        let empty = Map::new();
        assert_eq!(merge_logprobs(Some(b.clone()), Some(&empty)), Some(b));
    }

    #[test]
    fn merge_logprobs_overwrites_explicit_null_and_initializes_from_none() {
        // Verified against wiwi.streaming.deltas.merge_logprobs.
        let new = serde_json::from_value::<Map<String, Value>>(json!({"content": [1]})).unwrap();
        assert_eq!(merge_logprobs(None, Some(&new)), Some(new.clone()));

        let acc = serde_json::from_value::<Map<String, Value>>(json!({"a": null})).unwrap();
        let upd = serde_json::from_value::<Map<String, Value>>(json!({"a": 5})).unwrap();
        assert_eq!(
            merge_logprobs(Some(acc), Some(&upd)),
            Some(serde_json::from_value(json!({"a": 5})).unwrap())
        );
    }

    #[test]
    fn stream_error_type_skips_empty_etype_like_python_truthiness() {
        // Python `if d.etype:` is falsy for `""` (deltas.py `stream_error_type`).
        let d = StreamError {
            message: "x".into(),
            kind: "unknown".into(),
            status: Some(429),
            etype: Some(String::new()),
        };
        assert_eq!(stream_error_type(&d), "rate_limit_error");
    }

    #[test]
    fn delta_serde_roundtrip() {
        let d = IRStreamDelta::ToolCallOpen(ToolCallOpen {
            index: 2,
            id: "call_1".into(),
            name: "get_weather".into(),
            builtin: None,
            block_type: ToolUseBlockType::ServerToolUse,
        });
        let s = serde_json::to_string(&d).unwrap();
        let back: IRStreamDelta = serde_json::from_str(&s).unwrap();
        assert!(matches!(back, IRStreamDelta::ToolCallOpen(_)));
        if let IRStreamDelta::ToolCallOpen(t) = back {
            assert_eq!(t.block_type, ToolUseBlockType::ServerToolUse);
            assert_eq!(t.index, 2);
        }
    }
}
