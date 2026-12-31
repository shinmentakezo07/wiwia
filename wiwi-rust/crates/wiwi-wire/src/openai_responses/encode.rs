//! Non-streaming encode side of the OpenAI Responses dialect.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use wiwi_ir as ir;
use wiwi_ir::builtin_tools as bt;
use wiwi_ir::translation as tr;

use super::helpers::{empty_arr, num, obj, s};

// ---------------------------------------------------------------------------
// response-object builders (shared by encode_response and the stream encoder)
// ---------------------------------------------------------------------------

/// Port of `_usage_obj` — the OpenAI Responses usage block, shared by the sync
/// and stream paths.
pub fn usage_obj(prompt: i64, output: i64, cached: i64, reasoning: i64) -> Map<String, Value> {
    obj(vec![
        ("input_tokens", num(prompt)),
        ("output_tokens", num(output)),
        ("total_tokens", num(prompt + output)),
        (
            "input_tokens_details",
            Value::Object(obj(vec![("cached_tokens", num(cached))])),
        ),
        (
            "output_tokens_details",
            Value::Object(obj(vec![("reasoning_tokens", num(reasoning))])),
        ),
    ])
}

/// Port of `_INCOMPLETE_REASONS` — stop_reason → Responses
/// `incomplete_details.reason`. A safety block is NOT a successful
/// completion; reporting "completed" would hide it from the client.
/// `context_window_exceeded` and `pause_turn` are here for the same reason:
/// both mean the turn did NOT complete, and reporting "completed" for a
/// context overflow removed the client's only auto-compact signal
/// (AUDIT #272/#358).
pub fn incomplete_reason(stop: &str) -> Option<&'static str> {
    match stop {
        "length" => Some("max_output_tokens"),
        "content_filter" => Some("content_filter"),
        // A context overflow is a truncation by another name; the spec's own
        // vocabulary for "the turn did not finish" is the reason string, and
        // `max_output_tokens` is the closest existing value.
        "context_window_exceeded" => Some("max_output_tokens"),
        // A paused turn (the provider yielded control back) is likewise not
        // a completion.
        "pause_turn" => Some("pause_turn"),
        _ => None,
    }
}

/// Port of `_response_obj` — terminal response object, shared by
/// [`encode_response`] and the stream encoder's completed frame. Truncated or
/// filtered output is a distinct status ("incomplete" + incomplete_details).
/// `usage` is a `Value` because the Python helper accepts any mapping (its own
/// tests pass None); `created_at` is sync-path only.
pub fn response_obj(
    model: &str,
    req_id: &str,
    stop: &str,
    output: Vec<Map<String, Value>>,
    usage: Value,
    created_at: Option<i64>,
) -> Map<String, Value> {
    let mut resp = obj(vec![
        ("id", s(format!("resp_{req_id}"))),
        ("object", s("response")),
    ]);
    if let Some(ca) = created_at {
        resp.insert("created_at".to_string(), num(ca));
    }
    let reason = incomplete_reason(stop);
    resp.insert(
        "status".to_string(),
        s(if reason.is_some() {
            "incomplete"
        } else {
            "completed"
        }),
    );
    resp.insert("model".to_string(), s(model));
    resp.insert(
        "output".to_string(),
        Value::Array(output.into_iter().map(Value::Object).collect()),
    );
    resp.insert("usage".to_string(), usage);
    if let Some(reason) = reason {
        resp.insert(
            "incomplete_details".to_string(),
            Value::Object(obj(vec![("reason", s(reason))])),
        );
    }
    resp
}

// --- output item builders (shared by encode_response and the stream encoder) --

/// Attach the optional fields the terminal response carries on both the sync
/// and stream paths.
pub(super) fn insert_terminal_extras(
    resp: &mut Map<String, Value>,
    stop_sequence: Option<&str>,
    logprobs: Option<&Map<String, Value>>,
) {
    if let Some(seq) = stop_sequence {
        if !seq.is_empty() {
            resp.insert("stop_sequence".to_string(), s(seq));
        }
    }
    if let Some(logprobs) = logprobs {
        resp.insert("logprobs".to_string(), Value::Object(logprobs.clone()));
    }
}

/// The `output_text` content part shape shared by message items and stream
/// events.
pub(super) fn output_text_part(text: &str) -> Value {
    Value::Object(obj(vec![
        ("type", s("output_text")),
        ("text", s(text)),
        ("annotations", empty_arr()),
    ]))
}

/// Port of `_reasoning_item` — a reasoning output item; `n` disambiguates
/// multiple thinking blocks. `encrypted_content` is the opaque blob the
/// Responses API hands back and demands back on the next turn (AUDIT #355);
/// it is emitted only when present — a reasoning item with no blob must not
/// grow a fake one.
pub fn reasoning_item(
    text: &str,
    req_id: &str,
    n: i64,
    encrypted_content: Option<&str>,
) -> Map<String, Value> {
    let mut item = obj(vec![
        ("type", s("reasoning")),
        ("id", s(format!("rs_{req_id}_{n}"))),
        (
            "summary",
            Value::Array(vec![Value::Object(obj(vec![
                ("type", s("summary_text")),
                ("text", s(text)),
            ]))]),
        ),
    ]);
    if let Some(ec) = encrypted_content.filter(|ec| !ec.is_empty()) {
        item.insert("encrypted_content".to_string(), s(ec));
    }
    item
}

/// Port of `_message_item_id` — the output item id for a streamed message
/// item. Streaming emits one message item per interleaved text run, so the id
/// has to be per-item: a bare `msg_<req>` gave a text run before a tool call
/// and the one flushed after it the same id, and a client accumulating output
/// items by id cannot tell two items with one name apart (AUDIT #375). The
/// non-stream path keeps the plain `msg_<req>` spelling.
pub fn message_item_id(req_id: &str, n: i64) -> String {
    format!("msg_{req_id}_{n}")
}

/// Port of `_message_item`.
pub fn message_item(text: &str, req_id: &str, n: Option<i64>) -> Map<String, Value> {
    let item_id = match n {
        Some(n) => message_item_id(req_id, n),
        None => format!("msg_{req_id}"),
    };
    obj(vec![
        ("type", s("message")),
        ("id", s(item_id)),
        ("status", s("completed")),
        ("role", s("assistant")),
        ("content", Value::Array(vec![output_text_part(text)])),
    ])
}

/// Port of `_function_call_item`.
pub fn function_call_item(
    item_id: &str,
    call_id: &str,
    name: &str,
    arguments: &str,
) -> Map<String, Value> {
    obj(vec![
        ("type", s("function_call")),
        ("id", s(item_id)),
        ("call_id", s(call_id)),
        ("name", s(name)),
        ("arguments", s(arguments)),
    ])
}

/// Port of `_builtin_is_tool_search` — true when a hosted builtin is a tool
/// search rather than a web search. The registry is the source of truth: both
/// `tool_search_bm25` and `tool_search_regex` map onto the Responses
/// surface's generic `tool_search` wire type, while `web_search` maps onto
/// `web_search`. Accepts either the canonical name or the Anthropic wire
/// spelling, since `ToolCallOpen.builtin` carries whatever the provider named
/// the block.
pub fn builtin_is_tool_search(builtin: Option<&str>) -> bool {
    let Some(builtin) = builtin.filter(|b| !b.is_empty()) else {
        return false;
    };
    let canonical = canonical_anthropic(builtin).unwrap_or(builtin);
    bt::wire_type_for("openai_responses", canonical) == Some("tool_search")
}

/// `bt::canonical_for("anthropic", ...)` plus the bare family-stem match
/// (`builtin_tools.py:canonical_for`, AUDIT #691): `wiwi-ir`'s port checks
/// `stem_` prefixes only, missing exact stems like `tool_search_tool_regex`.
fn canonical_anthropic(wire_type: &str) -> Option<&'static str> {
    if let Some(c) = bt::canonical_for("anthropic", wire_type) {
        return Some(c);
    }
    for (canonical, row) in bt::builtin_tool_types() {
        if let Some(Some(family)) = row.get("anthropic") {
            if let Some((stem, _)) = family.rsplit_once('_') {
                if wire_type == stem {
                    return Some(*canonical);
                }
            }
        }
    }
    None
}

/// Port of `_builtin_call_item` — A1 carve-out: a hosted builtin call is a
/// self-contained item. The Responses protocol has no separate result item
/// for hosted tools, so replay needs no pairing. Takes the query already
/// extracted — the sync path reads a parsed args dict while the stream path
/// parses a raw JSON string, and the two are not interchangeable (see
/// [`builtin_query`]).
///
/// A tool search is a DIFFERENT item type from a web search: labelling a
/// tool-search step as a web search told the client a search that never
/// happened had run, and hid the real one.
pub fn builtin_call_item(
    item_id: &str,
    query: &Value,
    builtin: Option<&str>,
) -> Map<String, Value> {
    // The model's args are unvalidated JSON: `{"query": 5}` must not put a
    // non-string into the item's string-typed query field.
    let query = query.as_str().unwrap_or("");
    if builtin_is_tool_search(builtin) {
        return obj(vec![
            ("type", s("tool_search_call")),
            ("id", s(item_id)),
            ("status", s("completed")),
            ("execution", s("server")),
            ("call_id", Value::Null),
            ("arguments", Value::Object(obj(vec![("query", s(query))]))),
        ]);
    }
    obj(vec![
        ("type", s("web_search_call")),
        ("id", s(item_id)),
        ("status", s("completed")),
        (
            "action",
            Value::Object(obj(vec![("type", s("search")), ("query", s(query))])),
        ),
    ])
}

/// Port of `_builtin_query` — extract the search query from a hosted call's
/// raw argument string. A well-formed JSON scalar or array parses cleanly but
/// has no `.get`: an upstream that streamed `[1]`, `5` or `"abc"` as the
/// arguments crashed the encoder mid-stream, after content had already been
/// sent (AUDIT #165). Only a JSON object can carry a query.
pub fn builtin_query(arguments: &str) -> Value {
    builtin_query_for(arguments, false)
}

/// Port of `_builtin_query(arguments, tool_search=...)` — with the regex
/// tool-search `pattern` fallback (AUDIT #691, UPDATE.md Round 235). Returns
/// a JSON string (`Value::String`).
pub fn builtin_query_for(arguments: &str, tool_search: bool) -> Value {
    let parsed: Map<String, Value> = serde_json::from_str(arguments).unwrap_or_else(|_| Map::new());
    Value::String(query_from_args(&parsed, tool_search))
}

/// Port of `_query_from_args` — read `query` from hosted-tool args, falling
/// back to regex `pattern` when `tool_search` is set. A non-string `query`
/// (or null) falls back to a string `pattern` on tool search, else `""`.
pub fn query_from_args(args: &Map<String, Value>, tool_search: bool) -> String {
    if let Some(q) = args.get("query").and_then(Value::as_str) {
        return q.to_string();
    }
    if tool_search {
        if let Some(pat) = args.get("pattern").and_then(Value::as_str) {
            return pat.to_string();
        }
    }
    String::new()
}

/// Port of `encode_response` — re-encode a complete [`ir::AssistantTurn`] as
/// a non-streaming Responses payload.
///
/// (Python's first parameter is the `RequestContext`; the codec never reads
/// it, so it is not part of the Rust signature.)
pub fn encode_response(turn: &ir::AssistantTurn, model: &str, req_id: &str) -> Map<String, Value> {
    let mut output: Vec<Map<String, Value>> = Vec::new();
    // One counter across thinking/message/tool items: a function_call's item
    // id depends on how many items preceded it, so numbering each list
    // separately would renumber ids and break multi-turn replay.
    let mut out_id: i64 = 0;
    for t in &turn.thinking {
        // The blob rides on the item so the next turn can replay it
        // verbatim (AUDIT #355).
        output.push(reasoning_item(
            &t.text,
            req_id,
            out_id,
            t.encrypted_content.as_deref(),
        ));
        out_id += 1;
    }
    if !turn.text.is_empty() || (turn.thinking.is_empty() && turn.tool_calls.is_empty()) {
        // A message rides along when there is text, or when the turn is
        // EMPTY — the client needs some output to read. A reasoning-only or
        // tool-only turn carries its real items; an empty-string message
        // after them is noise the stream arm never emits, and on replay it
        // round-tripped into a placeholder text block (round 213).
        let mut item = message_item(&turn.text, req_id, None);
        if let Some(refusal) = turn.refusal.as_deref().filter(|r| !r.is_empty()) {
            // Responses spells a refusal as its own content part
            // (AUDIT #618).
            let mut content = if turn.text == refusal {
                Vec::new()
            } else {
                item.get("content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            };
            content.push(Value::Object(obj(vec![
                ("type", s("refusal")),
                ("refusal", s(refusal)),
            ])));
            item.insert("content".to_string(), Value::Array(content));
        }
        output.push(item);
        out_id += 1;
    }
    for t in &turn.tool_calls {
        if t.builtin.is_some() {
            // Provider-hosted call (web_search, ...): render as a hosted
            // item rather than a phantom function call the client cannot
            // dispatch. Keyed on the flag, not the name (AUDIT #156). Read
            // the parsed dict, not raw_args: a raw_args that failed to parse
            // must not blank an available query.
            // `_query_from_args(t.args, _builtin_is_tool_search(t.builtin))`
            // — tool search falls back to `pattern` when `query` is absent
            // or non-string (AUDIT #691).
            let query = Value::String(query_from_args(
                &t.args,
                builtin_is_tool_search(t.builtin.as_deref()),
            ));
            output.push(builtin_call_item(&t.id, &query, t.builtin.as_deref()));
        } else {
            let arguments = serde_json::to_string(&t.args).unwrap_or_default();
            output.push(function_call_item(
                &format!("fc_{req_id}_{out_id}"),
                &t.id,
                &t.name,
                &arguments,
            ));
        }
        out_id += 1;
    }
    let u = &turn.usage;
    // Usage convention re-base: OpenAI totals the prompt INCLUDING cached
    // tokens; an Anthropic-shaped upstream reports input_tokens EXCLUSIVE of
    // cache reads (cached_in_prompt=false). Re-emit in this surface's own
    // convention so an OpenAI client's totals are self-consistent. None —
    // emit verbatim rather than shift the total on a guess (round 213).
    let prompt_incl = tr::inclusive_prompt(u.prompt_tokens, u.cached_tokens, u.cached_in_prompt);
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut resp = response_obj(
        model,
        req_id,
        turn.stop_reason.as_str(),
        output,
        Value::Object(usage_obj(
            prompt_incl,
            u.completion_tokens,
            u.cached_tokens,
            u.reasoning_tokens,
        )),
        Some(created_at),
    );
    // The matched stop sequence (AUDIT #497): the Responses surface has no
    // `stop_sequence` field of its own, but the information was on the IR
    // and the caller had no way to learn it.
    // Per-token logprobs (AUDIT #326): the Responses API has no logprobs
    // field, but the caller asked for them and the upstream billed for them.
    // None means "no logprobs" and is distinct from an empty dict.
    insert_terminal_extras(
        &mut resp,
        turn.stop_sequence.as_deref(),
        turn.logprobs.as_ref(),
    );
    resp
}
