//! Round 172 (wire half) — Rust twin of tests/test_fix_round172.py:
//! streaming stop_sequence/logprobs/encrypted_content halves, usage-convention
//! re-basing at every wire encoder, file_id decoding, decoder coercion, and
//! the Anthropic stream-error vocabulary.

use serde_json::{json, Map, Value};
use wiwi_ir::types as ir;
use wiwi_streaming::deltas as dl;
use wiwi_wire::anthropic_messages as am;
use wiwi_wire::openai_chat as oc;
use wiwi_wire::openai_completions as ocomp;
use wiwi_wire::openai_responses as oresp;

fn m(v: Value) -> Map<String, Value> {
    v.as_object().expect("object body").clone()
}

fn flat(b: &[u8]) -> String {
    String::from_utf8_lossy(b).replace("\": ", "\":")
}

fn start() -> dl::IRStreamDelta {
    dl::IRStreamDelta::StreamStart(dl::StreamStart {
        model: "m".into(),
        ..Default::default()
    })
}

fn finish(reason: ir::StopReason, seq: Option<&str>) -> dl::IRStreamDelta {
    dl::IRStreamDelta::Finish(dl::Finish {
        stop_reason: Some(reason),
        stop_sequence: seq.map(str::to_string),
    })
}

// --- streaming stop_sequence ---

#[test]
fn chat_stream_emits_stop_sequence() {
    let mut enc = oc::ChatStreamEncoder::new("m", "r1", false);
    enc.feed(&start());
    enc.feed(&finish(ir::StopReason::StopSequence, Some("END")));
    let out = enc.final_frame(None, None);
    assert!(flat(&out).contains("\"stop_sequence\":\"END\""));
    // and absent when none matched
    let mut enc2 = oc::ChatStreamEncoder::new("m", "r2", false);
    enc2.feed(&start());
    enc2.feed(&finish(ir::StopReason::Stop, None));
    let out2 = String::from_utf8_lossy(&enc2.final_frame(None, None)).to_string();
    assert!(!out2.contains("stop_sequence"));
}

#[test]
fn chat_stream_clears_stop_sequence_on_tool_downgrade() {
    let mut enc = oc::ChatStreamEncoder::new("m", "r1", false);
    enc.feed(&start());
    enc.feed(&finish(ir::StopReason::ToolCall, Some("END")));
    let out = flat(&enc.final_frame(None, None));
    assert!(!out.contains("stop_sequence"));
    assert!(out.contains("\"finish_reason\":\"stop\""));
}

#[test]
fn responses_stream_emits_stop_sequence() {
    let mut enc = oresp::ResponsesStreamEncoder::new("m", "r1");
    let _ = enc.feed(&start());
    let _ = enc.feed(&dl::IRStreamDelta::TextDelta(dl::TextDelta {
        text: "hi".into(),
    }));
    let _ = enc.feed(&finish(ir::StopReason::StopSequence, Some("END")));
    let tail = enc.completed();
    assert!(flat(&tail).contains("\"stop_sequence\":\"END\""));
}

// --- streaming logprobs ---

#[test]
fn responses_stream_emits_logprobs() {
    let mut enc = oresp::ResponsesStreamEncoder::new("m", "r1");
    let _ = enc.feed(&start());
    let _ = enc.feed(&dl::IRStreamDelta::LogprobsDelta(dl::LogprobsDelta {
        logprobs: Some(m(json!({"content": [{"token": "a"}]}))),
    }));
    let _ = enc.feed(&finish(ir::StopReason::Stop, None));
    let tail = flat(&enc.completed());
    assert!(tail.contains("logprobs"));
    assert!(tail.contains("\"token\":\"a\""));
}

// --- deferred encrypted_content blob ---

#[test]
fn responses_deferred_thinking_keeps_blob() {
    let mut enc = oresp::ResponsesStreamEncoder::new("m", "r1");
    let deltas = [
        start(),
        dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
            index: 0,
            id: "c1".into(),
            name: "get".into(),
            builtin: None,
            block_type: ir::ToolUseBlockType::ToolUse,
        }),
        dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
            index: 0,
            args_fragment: "{}".into(),
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: "hmm".into(),
            encrypted_content: Some("BLOB".into()),
            ..Default::default()
        }),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
        finish(ir::StopReason::ToolCall, None),
    ];
    for d in &deltas {
        let _ = enc.feed(d);
    }
    let tail = String::from_utf8_lossy(&enc.completed()).to_string();
    assert!(tail.contains("BLOB"));
}

#[test]
fn responses_blob_only_deferred_thinking_survives() {
    let mut enc = oresp::ResponsesStreamEncoder::new("m", "r1");
    let deltas = [
        start(),
        dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
            index: 0,
            id: "c1".into(),
            name: "get".into(),
            builtin: None,
            block_type: ir::ToolUseBlockType::ToolUse,
        }),
        dl::IRStreamDelta::ThinkingDelta(dl::ThinkingDelta {
            text: String::new(),
            encrypted_content: Some("ONLYBLOB".into()),
            ..Default::default()
        }),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
        finish(ir::StopReason::ToolCall, None),
    ];
    for d in &deltas {
        let _ = enc.feed(d);
    }
    let tail = String::from_utf8_lossy(&enc.completed()).to_string();
    assert!(tail.contains("ONLYBLOB"));
}

// --- usage-convention re-base ---

fn turn_with_usage(
    prompt: i64,
    cached: i64,
    cached_in_prompt: bool,
    completion: i64,
) -> ir::AssistantTurn {
    ir::AssistantTurn {
        text: "ok".into(),
        usage: ir::Usage {
            prompt_tokens: prompt,
            cached_tokens: cached,
            cached_in_prompt: Some(cached_in_prompt),
            completion_tokens: completion,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn chat_sync_rebases_anthropic_convention_usage() {
    let turn = turn_with_usage(100, 40, false, 5);
    let resp = oc::encode_response(&turn, "m", "r1");
    assert_eq!(resp["usage"]["prompt_tokens"], json!(140));
    assert_eq!(resp["usage"]["total_tokens"], json!(145));
    assert_eq!(
        resp["usage"]["prompt_tokens_details"]["cached_tokens"],
        json!(40)
    );
}

#[test]
fn chat_sync_keeps_openai_convention_usage() {
    let turn = turn_with_usage(140, 40, true, 5);
    let resp = oc::encode_response(&turn, "m", "r1");
    assert_eq!(resp["usage"]["prompt_tokens"], json!(140));
}

#[test]
fn chat_stream_rebases_usage() {
    let mut enc = oc::ChatStreamEncoder::new("m", "r1", true);
    enc.feed(&start());
    enc.feed(&dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
        prompt: 100,
        cached: 40,
        cached_in_prompt: Some(false),
        output: 5,
        ..Default::default()
    }));
    enc.feed(&finish(ir::StopReason::Stop, None));
    let out = flat(&enc.final_frame(None, None));
    assert!(out.contains("\"prompt_tokens\":140"));
}

#[test]
fn anthropic_sync_rebases_openai_convention_usage() {
    let turn = turn_with_usage(140, 40, true, 5);
    let resp = am::encode_response(&turn, "m", "r1");
    assert_eq!(resp["usage"]["input_tokens"], json!(100));
    assert_eq!(resp["usage"]["cache_read_input_tokens"], json!(40));
}

#[test]
fn anthropic_stream_rebases_usage() {
    let mut enc = am::AnthropicStreamEncoder::new("m", "r1");
    enc.feed(&start());
    enc.feed(&dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
        prompt: 140,
        cached: 40,
        cached_in_prompt: Some(true),
        output: 5,
        ..Default::default()
    }));
    enc.feed(&finish(ir::StopReason::Stop, None));
    let out = flat(&enc.final_frame());
    assert!(out.contains("\"input_tokens\":100"));
}

#[test]
fn completions_rebase_sync_and_stream() {
    let turn = turn_with_usage(10, 4, false, 2);
    let resp = ocomp::encode_response(&turn, "m", "r1");
    assert_eq!(resp["usage"]["prompt_tokens"], json!(14));
    let mut enc = ocomp::CompletionStreamEncoder::new("m", "r1", true);
    enc.feed(&dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
        prompt: 10,
        cached: 4,
        cached_in_prompt: Some(false),
        output: 2,
        ..Default::default()
    }));
    enc.feed(&finish(ir::StopReason::Stop, None));
    let out = flat(&enc.final_frame(None, None));
    assert!(out.contains("\"prompt_tokens\":14"));
}

#[test]
fn responses_rebase_sync_and_stream() {
    let turn = turn_with_usage(100, 40, false, 7);
    let resp = oresp::encode_response(&turn, "m", "r1");
    assert_eq!(resp["usage"]["input_tokens"], json!(140));
    let mut enc = oresp::ResponsesStreamEncoder::new("m", "r1");
    let _ = enc.feed(&start());
    let _ = enc.feed(&dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
        prompt: 100,
        cached: 40,
        cached_in_prompt: Some(false),
        output: 7,
        ..Default::default()
    }));
    let _ = enc.feed(&finish(ir::StopReason::Stop, None));
    let out = flat(&enc.completed());
    assert!(out.contains("\"input_tokens\":140"));
}

// --- file_id handling ---

#[test]
fn chat_decode_reads_file_part() {
    let body = m(json!({"model": "gpt", "messages": [{
        "role": "user",
        "content": [{"type": "file", "file": {"file_id": "file-123"}}]}]}));
    let r = oc::decode_request(&body).expect("decode");
    match &r.messages[0].parts[0] {
        ir::Part::Document(d) => assert_eq!(d.file_id.as_deref(), Some("file-123")),
        other => panic!("expected DocumentPart, got {other:?}"),
    }
}

#[test]
fn chat_decode_reads_file_data_document() {
    let body = m(json!({"model": "gpt", "messages": [{
        "role": "user",
        "content": [{"type": "file", "file": {"file_data": "https://x/y.pdf"}}]}]}));
    let r = oc::decode_request(&body).expect("decode");
    match &r.messages[0].parts[0] {
        ir::Part::Document(d) => assert_eq!(d.url.as_deref(), Some("https://x/y.pdf")),
        other => panic!("expected DocumentPart, got {other:?}"),
    }
}

#[test]
fn responses_decode_input_image_file_id() {
    let body = m(json!({"model": "gpt", "input": [{
        "role": "user",
        "content": [{"type": "input_image", "file_id": "file-7"}]}]}));
    let r = oresp::decode_request(&body, None).expect("decode");
    match &r.messages[0].parts[0] {
        ir::Part::Image(img) => assert_eq!(img.file_id.as_deref(), Some("file-7")),
        other => panic!("expected ImagePart, got {other:?}"),
    }
}

// --- decoder coercion ---

#[test]
fn chat_coerces_typed_wrong_sampling_params() {
    let body = m(json!({
        "model": "gpt",
        "messages": [{"role": "user", "content": "hi"}],
        "temperature": "0.7", "top_p": true, "seed": "7",
        "parallel_tool_calls": "yes"
    }));
    let r = oc::decode_request(&body).expect("decode");
    let g = r.gen_params;
    assert_eq!(g.temperature, None);
    assert_eq!(g.top_p, None);
    assert_eq!(g.seed, None);
    assert_eq!(g.parallel_tool_calls, None);
    assert_eq!(g.n, 1);
}

#[test]
fn anthropic_coerces_temperature_and_disable_parallel() {
    let body = m(json!({
        "model": "c", "max_tokens": 8,
        "messages": [{"role": "user", "content": "hi"}],
        "temperature": "hot", "top_p": [],
        "tool_choice": {"type": "auto", "disable_parallel_tool_use": "yes"}
    }));
    let r = am::decode_request(&body).expect("decode");
    assert_eq!(r.gen_params.temperature, None);
    assert_eq!(r.gen_params.top_p, None);
    assert_eq!(r.gen_params.disable_parallel_tool_use, None);
}

#[test]
fn responses_coerces_seed_and_parallel() {
    let body = m(json!({
        "model": "gpt", "input": "hi", "seed": true,
        "parallel_tool_calls": "false", "temperature": {}
    }));
    let r = oresp::decode_request(&body, None).expect("decode");
    assert_eq!(r.gen_params.seed, None);
    assert_eq!(r.gen_params.parallel_tool_calls, None);
    assert_eq!(r.gen_params.disable_parallel_tool_use, None);
    assert_eq!(r.gen_params.temperature, None);
}

#[test]
fn responses_reasoning_summary_rides_extras() {
    let body = m(json!({
        "model": "gpt", "input": "hi",
        "reasoning": {"effort": "high", "summary": "detailed"}
    }));
    let r = oresp::decode_request(&body, None).expect("decode");
    assert_eq!(r.gen_params.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(r.extras.get("reasoning_summary"), Some(&json!("detailed")));
}

#[test]
fn completions_coerces_typed_wrong_params() {
    let body = m(json!({"model": "gpt", "prompt": "hi", "temperature": "x", "top_p": true}));
    let r = ocomp::decode_request(&body).expect("decode");
    assert_eq!(r.gen_params.temperature, None);
    assert_eq!(r.gen_params.top_p, None);
}

// --- Anthropic tool-result decode ---

#[test]
fn anthropic_text_plus_blocks_keeps_text_content() {
    let body = m(json!({"model": "c", "max_tokens": 8, "messages": [{
        "role": "user",
        "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [
            {"type": "text", "text": "Found 1."},
            {"type": "tool_reference", "name": "search"}]}]}]}));
    let r = am::decode_request(&body).expect("decode");
    match &r.messages[0].parts[0] {
        ir::Part::ToolResult(tr) => {
            assert_eq!(tr.content, "Found 1.");
            assert_eq!(tr.extra_blocks.len(), 1);
        }
        other => panic!("expected ToolResultPart, got {other:?}"),
    }
}

// --- Anthropic stream error type vocabulary ---

#[test]
fn anthropic_stream_error_maps_connection_type() {
    let mut enc = am::AnthropicStreamEncoder::new("m", "r1");
    let out = enc
        .feed(&dl::IRStreamDelta::StreamError(dl::StreamError {
            message: "boom".into(),
            kind: "status".into(),
            status: Some(503),
            etype: None,
        }))
        .expect("error frame");
    let out = String::from_utf8_lossy(&out).to_string();
    assert!(out.contains("\"api_error\""));
    assert!(!out.contains("api_connection_error"));
}

#[test]
fn anthropic_stream_error_keeps_overloaded() {
    let mut enc = am::AnthropicStreamEncoder::new("m", "r1");
    let out = enc
        .feed(&dl::IRStreamDelta::StreamError(dl::StreamError {
            message: "overloaded".into(),
            kind: "status".into(),
            status: Some(529),
            etype: None,
        }))
        .expect("error frame");
    let out = String::from_utf8_lossy(&out).to_string();
    assert!(out.contains("overloaded_error"));
}
