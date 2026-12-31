//! Non-streaming encode side of the Chat Completions dialect.

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::translation as tr;

use super::helpers::now_unix;

// ---------------------------------------------------------------------------
// encode_response
// ---------------------------------------------------------------------------

/// Port of `encode_response` — one complete turn as a `chat.completion` body.
pub fn encode_response(turn: &ir::AssistantTurn, model: &str, req_id: &str) -> Map<String, Value> {
    let mut message = Map::new();
    message.insert("role".to_string(), json!("assistant"));
    message.insert(
        "content".to_string(),
        if turn.text.is_empty() {
            Value::Null
        } else {
            json!(turn.text)
        },
    );
    if let Some(refusal) = turn.refusal.as_ref().filter(|s| !s.is_empty()) {
        // Own slot, not content (AUDIT #618). The adapter mirrored the
        // refusal into text for refusal-less dialects; undo that mirror here
        // only.
        message.insert("refusal".to_string(), json!(refusal));
        if &turn.text == refusal {
            message.insert("content".to_string(), Value::Null);
        }
    }
    // A1: provider-hosted builtin calls are suppressed — the client would
    // otherwise try to execute a phantom function. Keyed on the `builtin`
    // flag, not the tool name (AUDIT #156).
    let tool_calls: Vec<&ir::ToolUsePart> = turn
        .tool_calls
        .iter()
        .filter(|t| t.builtin.is_none())
        .collect();
    if !tool_calls.is_empty() {
        message.insert(
            "tool_calls".to_string(),
            Value::Array(
                tool_calls
                    .iter()
                    .map(|t| {
                        json!({
                            "id": t.id,
                            "type": "function",
                            "function": {
                                "name": t.name,
                                // Never forward the original truncated
                                // raw_args; `args` is the repaired IR.
                                "arguments": serde_json::to_string(&Value::Object(t.args.clone()))
                                    .unwrap_or_default(),
                            }
                        })
                    })
                    .collect(),
            ),
        );
    }
    if !turn.thinking.is_empty() {
        let joined: String = turn.thinking.iter().map(|t| t.text.as_str()).collect();
        message.insert("reasoning_content".to_string(), json!(joined));
    }

    let u = &turn.usage;
    // Usage convention re-base: OpenAI totals the prompt INCLUDING cached
    // tokens, but an Anthropic-shaped upstream reports input_tokens EXCLUSIVE
    // of cache reads (cached_in_prompt=False).
    let prompt_incl = tr::inclusive_prompt(u.prompt_tokens, u.cached_tokens, u.cached_in_prompt);
    let usage = json!({
        "prompt_tokens": prompt_incl,
        "completion_tokens": u.completion_tokens,
        "total_tokens": prompt_incl + u.completion_tokens,
        "prompt_tokens_details": {"cached_tokens": u.cached_tokens},
        "completion_tokens_details": {"reasoning_tokens": u.reasoning_tokens},
    });

    let mut fr = tr::ir_to_openai_finish(turn.stop_reason.as_str());
    // A1 downgrade guard: a tool_calls finish with every call suppressed is
    // wrong.
    if fr == "tool_calls" && tool_calls.is_empty() {
        fr = "stop";
    }
    let mut choice = Map::new();
    choice.insert("index".to_string(), json!(0));
    choice.insert("message".to_string(), Value::Object(message));
    choice.insert("finish_reason".to_string(), json!(fr));
    // Per-token logprobs (AUDIT #326): emitted only when the upstream
    // actually returned them, so a response never grows a phantom field.
    if let Some(lp) = &turn.logprobs {
        choice.insert("logprobs".to_string(), Value::Object(lp.clone()));
    }
    // The matched stop sequence (AUDIT #497) rides next to the finish_reason
    // that describes it.
    if let Some(seq) = turn.stop_sequence.as_ref().filter(|s| !s.is_empty()) {
        choice.insert("stop_sequence".to_string(), json!(seq));
    }

    let mut body = Map::new();
    body.insert("id".to_string(), json!(format!("chatcmpl-{req_id}")));
    body.insert("object".to_string(), json!("chat.completion"));
    body.insert("created".to_string(), json!(now_unix()));
    body.insert("model".to_string(), json!(model));
    body.insert(
        "choices".to_string(),
        Value::Array(vec![Value::Object(choice)]),
    );
    body.insert("usage".to_string(), usage);
    body
}
