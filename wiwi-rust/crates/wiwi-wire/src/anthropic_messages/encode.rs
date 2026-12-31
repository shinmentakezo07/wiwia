//! Non-streaming encode side of the Anthropic Messages dialect.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use wiwi_ir as ir;
use wiwi_ir::translation as tr;

use super::helpers::output_tokens_details;

/// Count content blocks whose `"type"` is one of `types` (tool-turn validity
/// bookkeeping — `tool_use` vs the hosted `server_tool_use`/`mcp_tool_use`).
fn count_blocks(content: &[Value], types: &[&str]) -> usize {
    content
        .iter()
        .filter(|b| {
            b.get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| types.contains(&t))
        })
        .count()
}

// ---------------------------------------------------------------------------
// stop-reason vocabulary
// ---------------------------------------------------------------------------

/// Port of `_STOP_REASON_OUT` — IR StopReason → Anthropic stop_reason. The IR
/// carries Anthropic's own vocabulary (pause_turn, stop_sequence,
/// context_window_exceeded, compaction), so those round-trip unchanged; the
/// remaining IR values come from the narrower dialects and map onto their
/// closest Anthropic spelling. The counterpart for the OpenAI
/// finish_reason vocabulary is `tr::ir_to_openai_finish` — the two must stay
/// inverses of each other, and the Anthropic adapter's `_STOP_REASON_IN` is
/// the inverse of this map.
pub fn stop_reason_out(stop_reason: &str) -> &'static str {
    match stop_reason {
        "stop" => "end_turn",
        "length" => "max_tokens",
        "tool_call" => "tool_use",
        "content_filter" => "refusal",
        "pause_turn" => "pause_turn",
        "stop_sequence" => "stop_sequence",
        "context_window_exceeded" => "model_context_window_exceeded",
        "compaction" => "compaction",
        _ => "end_turn",
    }
}

// ---------------------------------------------------------------------------
// encode_response
// ---------------------------------------------------------------------------

/// Port of `encode_response` — a complete IR turn → a Messages response body.
///
/// The Python takes a `RequestContext` first argument that this function
/// never reads (its own tests pass `None`), so the Rust port drops it.
pub fn encode_response(turn: &ir::AssistantTurn, model: &str, req_id: &str) -> Map<String, Value> {
    let mut content: Vec<Value> = Vec::new();
    // Provider-executed result blocks, grouped by the call they answer so
    // each one lands directly after its `server_tool_use` (the order the API
    // itself emits). Blocks whose id matches no call stay in the leftover
    // pass below rather than being dropped. A Vec of pairs (not a map):
    // first-seen order is what the leftover pass must preserve.
    let mut blocks_by_call: Vec<(String, Vec<Value>)> = Vec::new();
    for blk in &turn.server_blocks {
        let tid = blk
            .get("tool_use_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let Some(tid) = tid else { continue };
        match blocks_by_call.iter_mut().find(|(k, _)| k == tid) {
            Some(slot) => slot.1.push(blk.clone()),
            None => blocks_by_call.push((tid.to_string(), vec![blk.clone()])),
        }
    }
    for t in &turn.thinking {
        if t.block_type == ir::ThinkingBlockType::RedactedThinking {
            // Encrypted thinking must be re-emitted verbatim: the client
            // replays this content on the next turn, and a blob rendered as
            // an empty, unsigned `thinking` block is 400-bait upstream. The
            // streaming encoder has had this branch since #103; the sync path
            // was the missing mirror (AUDIT #125).
            content.push(json!({
                "type": "redacted_thinking",
                "data": t.data.as_deref().unwrap_or(""),
            }));
            continue;
        }
        let mut tb = Map::new();
        tb.insert("type".to_string(), json!("thinking"));
        tb.insert("thinking".to_string(), json!(t.text));
        // Python `if t.signature:` — an empty-string signature is omitted.
        if let Some(sig) = t.signature.as_deref().filter(|s| !s.is_empty()) {
            tb.insert("signature".to_string(), json!(sig));
        }
        content.push(Value::Object(tb));
    }
    if !turn.text.is_empty() {
        content.push(json!({"type": "text", "text": turn.text}));
    }
    // Python snapshots `_result_ids = set(_blocks_by_call)` BEFORE the loop:
    // membership is tested against the original id set while blocks are
    // popped one call at a time (a repeated call id still emits its call
    // block, just with no remaining result blocks to append).
    let result_ids: HashSet<String> = blocks_by_call.iter().map(|(k, _)| k.clone()).collect();
    for t in &turn.tool_calls {
        // A1: a provider-hosted call with NO result block to pair it with is
        // suppressed — the client would try to execute a phantom function,
        // and an unpaired server_tool_use in replayed history is rejected by
        // Anthropic. A call whose result IS present is emitted as
        // `server_tool_use` and followed by that result, which is the shape
        // the API itself produces. Keyed on the `builtin` flag, NOT the tool
        // name: a caller may legitimately define a function tool called
        // `web_search`, and a name match deleted that real call from the
        // response entirely (AUDIT #156).
        if t.builtin.is_some() {
            if !t.id.is_empty() && result_ids.contains(t.id.as_str()) {
                content.push(json!({
                    "type": t.block_type.as_str(),
                    "id": t.id,
                    "name": t.name,
                    "input": t.args,
                }));
                if let Some(pos) = blocks_by_call.iter().position(|(k, _)| k == &t.id) {
                    let (_, blocks) = blocks_by_call.remove(pos);
                    content.extend(blocks);
                }
            }
            continue;
        }
        content.push(json!({
            "type": "tool_use",
            "id": t.id,
            "name": t.name,
            "input": t.args,
        }));
    }
    // Results whose call the upstream never streamed (or that arrived after
    // the call list was built) still belong in the turn: dropping them would
    // lose the search hits the model needs to answer.
    for (_, leftover) in &blocks_by_call {
        content.extend(leftover.iter().cloned());
    }
    if content.is_empty() {
        content.push(json!({"type": "text", "text": ""}));
    }
    let u = &turn.usage;
    let mut sr = stop_reason_out(turn.stop_reason.as_str());
    // Tool-turn validity (tr::tool_call_finish_is_valid): a tool_use
    // stop_reason needs a tool block behind it, and a paired
    // `server_tool_use` IS such a block — the provider ran the tool, but the
    // turn is still a tool turn and Anthropic's upstream reports tool_use for
    // it. Counting only `tool_use` blocks downgraded a complete hosted-tool
    // turn to end_turn here, exactly as the streaming encoder did before the
    // same fix.
    let tool_blocks = count_blocks(&content, &["tool_use"]);
    let server_blocks = count_blocks(&content, &["server_tool_use", "mcp_tool_use"]);
    if !tr::tool_call_finish_is_valid(turn.stop_reason.as_str(), tool_blocks, server_blocks) {
        sr = "end_turn";
    }
    // Usage convention re-base: the Messages API's `input_tokens` EXCLUDES
    // cache reads, but an OpenAI-shaped upstream totals the prompt INCLUDING
    // them (cached_in_prompt=True). Emitting that verbatim made a Claude Code
    // context meter count the cached tokens twice — over by exactly the
    // cached amount on every turn after the first.
    let input_excl = tr::exclusive_prompt(u.prompt_tokens, u.cached_tokens, u.cached_in_prompt);
    let mut usage = Map::new();
    usage.insert("input_tokens".to_string(), json!(input_excl));
    usage.insert("output_tokens".to_string(), json!(u.completion_tokens));
    usage.insert(
        "cache_read_input_tokens".to_string(),
        json!(u.cached_tokens),
    );
    usage.insert(
        "cache_creation_input_tokens".to_string(),
        json!(u.cache_creation_tokens),
    );
    usage.insert(
        "output_tokens_details".to_string(),
        output_tokens_details(u.reasoning_tokens),
    );
    let mut body = Map::new();
    body.insert("id".to_string(), json!(format!("msg_{req_id}")));
    body.insert("type".to_string(), json!("message"));
    body.insert("role".to_string(), json!("assistant"));
    body.insert("model".to_string(), json!(model));
    body.insert("content".to_string(), Value::Array(content));
    body.insert("stop_reason".to_string(), json!(sr));
    body.insert("stop_sequence".to_string(), json!(turn.stop_sequence));
    body.insert("usage".to_string(), Value::Object(usage));
    body
}
