//! Non-streaming encode side of the legacy OpenAI Completions dialect.

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::translation as tr;

/// Unix seconds (`int(time.time())`).
pub(super) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Port of `encode_response` — `choices[].text` plus usage.
///
/// Tool calls are dropped and the finish reason forced to `"stop"`: this
/// dialect has no tool protocol.
pub fn encode_response(turn: &ir::AssistantTurn, model: &str, req_id: &str) -> Map<String, Value> {
    let mut finish = tr::ir_to_openai_finish_typed(turn.stop_reason);
    if !turn.tool_calls.is_empty() || finish == "tool_calls" {
        finish = "stop";
    }
    let u = &turn.usage;
    let prompt_incl = tr::inclusive_prompt(u.prompt_tokens, u.cached_tokens, u.cached_in_prompt);
    let mut body = Map::new();
    body.insert("id".to_string(), json!(format!("cmpl-{req_id}")));
    body.insert("object".to_string(), json!("text_completion"));
    body.insert("created".to_string(), json!(now_unix()));
    body.insert("model".to_string(), json!(model));
    body.insert(
        "choices".to_string(),
        json!([{"index": 0, "text": turn.text, "logprobs": null, "finish_reason": finish}]),
    );
    body.insert(
        "usage".to_string(),
        json!({
            "prompt_tokens": prompt_incl,
            "completion_tokens": u.completion_tokens,
            "total_tokens": prompt_incl + u.completion_tokens,
        }),
    );
    body
}
