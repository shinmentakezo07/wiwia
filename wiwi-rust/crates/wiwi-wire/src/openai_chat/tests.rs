use super::helpers::data_url;
use super::*;

use serde_json::{json, Map, Value};
use wiwi_ir as ir;
use wiwi_streaming::deltas as dl;

fn m(v: Value) -> Map<String, Value> {
    v.as_object().expect("object body").clone()
}

fn events(raw: &[u8]) -> Vec<Value> {
    let text = String::from_utf8(raw.to_vec()).unwrap();
    text.split("\n\n")
        .filter(|f| !f.trim().is_empty())
        .map(|f| {
            let data = f
                .lines()
                .filter_map(|l| l.strip_prefix("data: "))
                .collect::<Vec<_>>()
                .join("");
            serde_json::from_str::<Value>(&data).expect("frame json")
        })
        .collect()
}

// -- tracing capture (round 238 / AUDIT #807) --------------------------

use crate::test_capture::{capture_events, CapturedEvent};

/// The captured events whose event name (the tracing message) matches.
fn logged<'e>(events: &'e [CapturedEvent], name: &str) -> Vec<&'e CapturedEvent> {
    events.iter().filter(|e| e.message == name).collect()
}

#[test]
fn unknown_content_block_drop_is_logged() {
    // The Python twin (test_fix_round238.py) asserts an unknown content
    // block is logged rather than dropped silently; this is its Rust
    // mirror over the tracing capture helper.
    let (events, req) = capture_events(|| {
        decode_request(&m(json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": [{"type": "future_block", "x": 1}]}
            ],
        })))
        .expect("well-formed body")
    });
    assert_eq!(req.messages.len(), 1);
    let hits = logged(&events, "openai_chat_unsupported_content_block");
    assert_eq!(
        hits.len(),
        1,
        "expected exactly one drop trace, got: {events:?}"
    );
    assert_eq!(hits[0].level, tracing::Level::DEBUG);
    assert_eq!(hits[0].target, "wiwi_wire::openai_chat");
    assert!(
        hits[0]
            .field("block_type")
            .is_some_and(|v| v.contains("future_block")),
        "block_type must name the dropped block: {events:?}"
    );
}

#[test]
fn malformed_message_entry_is_logged() {
    // Python twin: a non-dict entry in `messages` is skipped with a
    // debug trace rather than 500ing on .get (round 238).
    let (events, req) = capture_events(|| {
        decode_request(&m(json!({
            "model": "m",
            "messages": ["junk", {"role": "user", "content": "hi"}],
        })))
        .expect("well-formed body")
    });
    assert_eq!(req.messages.len(), 1);
    let hits = logged(&events, "openai_chat_malformed_message_skipped");
    assert_eq!(hits.len(), 1, "expected one skip trace, got: {events:?}");
}

#[test]
fn image_url_drop_reasons_match_python() {
    // Python's decode distinguishes an empty url, a non-dict image_url
    // (which reads as url=""), a dict whose url is not a string, and a
    // data URL with an empty payload: empty_url, empty_url, malformed,
    // empty_data_url, in that order (round 238).
    let (events, req) = capture_events(|| {
        decode_request(&m(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": ""}},
                {"type": "image_url", "image_url": 7},
                {"type": "image_url", "image_url": {"url": 7}},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,"}}
            ]}]
        })))
        .expect("well-formed body")
    });
    // All four blocks drop; the empty-turn filler (the Python codec's
    // "if not parts and role != 'assistant'" twin) is the only part.
    assert_eq!(
        req.messages[0].parts.len(),
        1,
        "{:?}",
        req.messages[0].parts
    );
    match &req.messages[0].parts[0] {
        ir::Part::Text(t) => assert!(t.text.is_empty()),
        other => panic!("expected the empty-turn filler, got {other:?}"),
    }
    let hits = logged(&events, "openai_chat_unsupported_content_block");
    assert_eq!(hits.len(), 4, "got: {events:?}");
    let reasons: Vec<Option<&str>> = hits.iter().map(|e| e.field("reason")).collect();
    assert_eq!(
        reasons,
        vec![
            Some("empty_url"),
            Some("empty_url"),
            Some("malformed"),
            Some("empty_data_url")
        ],
        "got: {events:?}"
    );
    for h in &hits {
        assert!(h
            .field("block_type")
            .is_some_and(|v| v.contains("image_url")));
    }
}

#[test]
fn malformed_content_item_is_logged() {
    let (events, req) = capture_events(|| {
        decode_request(&m(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [7, {"type": "text", "text": "hi"}]}]
        })))
        .expect("well-formed body")
    });
    let parts: usize = req.messages.iter().map(|m| m.parts.len()).sum();
    assert_eq!(parts, 1, "the text part survives");
    let hits = logged(&events, "openai_chat_unsupported_content_block");
    assert_eq!(hits.len(), 1, "got: {events:?}");
    assert_eq!(hits[0].field("reason"), Some("malformed"));
    assert!(hits[0]
        .field("block_type")
        .is_some_and(|v| v.contains("None")));
}

#[test]
fn audio_and_file_drop_reasons_are_logged() {
    // input_audio with a non-string payload, input_audio that is not an
    // object, file that is not an object, file with no payload, and a
    // file data URL with an empty payload (round 238).
    let (events, req) = capture_events(|| {
        decode_request(&m(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "input_audio", "input_audio": {"data": 5}},
                {"type": "input_audio", "input_audio": 7},
                {"type": "file", "file": 7},
                {"type": "file", "file": {}},
                {"type": "file", "file": {"file_data": "data:application/pdf;base64,"}}
            ]}]
        })))
        .expect("well-formed body")
    });
    // All five blocks drop; the empty-turn filler is the only part.
    assert_eq!(
        req.messages[0].parts.len(),
        1,
        "{:?}",
        req.messages[0].parts
    );
    match &req.messages[0].parts[0] {
        ir::Part::Text(t) => assert!(t.text.is_empty()),
        other => panic!("expected the empty-turn filler, got {other:?}"),
    }
    let hits = logged(&events, "openai_chat_unsupported_content_block");
    assert_eq!(hits.len(), 5, "got: {events:?}");
    let reasons: Vec<Option<&str>> = hits.iter().map(|e| e.field("reason")).collect();
    assert_eq!(
        reasons,
        vec![
            Some("malformed"),
            Some("malformed"),
            Some("malformed"),
            Some("no_payload"),
            Some("empty_data_url")
        ],
        "got: {events:?}"
    );
}

#[test]
fn tools_and_tool_calls_drops_are_logged() {
    let (events, req) = capture_events(|| {
        decode_request(&m(json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "tool_calls": [{"id": "c1", "function": 7}]}
            ],
            "tools": [{"type": 7}, {"type": "banana"}, {"type": "function"}]
        })))
        .expect("well-formed body")
    });
    assert!(req.tools.is_empty(), "all three tools must drop");
    let unsupported = logged(&events, "openai_chat_unsupported_tool_skipped");
    assert_eq!(unsupported.len(), 2, "got: {events:?}");
    // A non-string type logs tool_type=None; a string logs it verbatim.
    assert!(unsupported[0]
        .field("tool_type")
        .is_some_and(|v| v.contains("None")));
    assert!(unsupported[1]
        .field("tool_type")
        .is_some_and(|v| v.contains("banana")));
    assert_eq!(
        logged(&events, "openai_chat_malformed_tool_skipped").len(),
        1
    );
    assert_eq!(
        logged(&events, "openai_chat_malformed_tool_call_skipped").len(),
        1
    );
}

#[test]
fn tool_message_image_drops_are_logged() {
    // The tool-message content loop's image blocks mirror the main
    // image_url arm's reasons; a non-dict block logs block_type=None
    // (Python round 238).
    let (events, req) = capture_events(|| {
        decode_request(&m(json!({
            "model": "m",
            "messages": [{"role": "tool", "tool_call_id": "c1", "content": [
                {"type": "image_url", "image_url": {"url": ""}},
                {"type": "image_url", "image_url": {"url": 7}},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,"}},
                7
            ]}]
        })))
        .expect("well-formed body")
    });
    // The ToolResultPart is the only part; the four blocks dropped.
    // Python scans tool-message list content twice — once in the generic
    // content loop, once in the tool-specific image loop before "parts"
    // is replaced — so the same 4-reason sequence appears twice (this
    // ordering was verified against the Python twin, round 238).
    assert_eq!(req.messages.len(), 1);
    assert_eq!(req.messages[0].parts.len(), 1);
    let hits = logged(&events, "openai_chat_unsupported_content_block");
    assert_eq!(hits.len(), 8, "got: {events:?}");
    let seq = [
        Some("empty_url"),
        Some("malformed"),
        Some("empty_data_url"),
        Some("malformed"),
    ];
    let reasons: Vec<Option<&str>> = hits.iter().map(|e| e.field("reason")).collect();
    for (i, r) in reasons.iter().enumerate() {
        assert_eq!(*r, seq[i % 4], "got: {events:?}");
    }
    for (i, h) in hits.iter().enumerate() {
        let bt = h.field("block_type").unwrap_or("");
        let want = if i % 4 == 3 { "None" } else { "image_url" };
        assert!(bt.contains(want), "got: {events:?}");
    }
}

#[test]
fn error_envelope_is_openai_shaped() {
    let body = error_body(400, "invalid_request_error", "bad");
    assert_eq!(body.len(), 1);
    assert_eq!(body["error"]["message"], json!("bad"));
    assert_eq!(body["error"]["type"], json!("invalid_request_error"));
    // `code` mirrors the type: Python's `{"code": etype}`.
    assert_eq!(body["error"]["code"], json!("invalid_request_error"));
}

#[test]
fn decode_requires_a_model_and_one_choice() {
    assert!(decode_request(&m(json!({"messages": []}))).is_err());
    assert!(decode_request(&m(json!({"model": "", "messages": []}))).is_err());
    assert!(decode_request(&m(json!({"model": "m", "n": 2}))).is_err());
    assert!(decode_request(&m(json!({"model": "m", "n": 1}))).is_ok());
    assert!(decode_request(&m(json!({"model": "m", "messages": "abc"}))).is_err());
    assert!(decode_request(&m(json!({"model": "m", "tools": 7}))).is_err());
    assert!(decode_request(&m(json!({"model": "m", "functions": "no"}))).is_err());
}

#[test]
fn decode_roles_are_normalized() {
    let req = decode_request(&m(json!({
        "model": "m",
        "messages": [
            {"role": "developer", "content": "sys"},
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "yo"},
            {"role": "nonsense", "content": "x"},
            {"content": "no role"}
        ]
    })))
    .unwrap();
    let roles: Vec<&'static str> = req.messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, vec!["system", "user", "assistant", "user", "user"]);
    // An empty user part keeps its slot.
    match &req.messages[3].parts[0] {
        ir::Part::Text(t) => assert_eq!(t.text, "x"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_image_data_urls_and_documents() {
    let req = decode_request(&m(json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "see"},
            {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,QQ=="}},
            {"type": "image_url", "image_url": {"url": "https://x/y.png"}},
            {"type": "image_url", "image_url": {"url": ""}},
            {"type": "image_url", "image_url": 7},
            {"type": "file", "file": {"file_id": "file-9"}},
            {"type": "file", "file": {"file_data": "data:application/pdf;base64,QQ=="}},
            {"type": "input_audio", "input_audio": {"data": "AAA", "format": "mp3"}},
            {"type": "refusal", "refusal": "nope"},
        ]}]
    })))
    .unwrap();
    let parts = &req.messages[0].parts;
    assert_eq!(parts.len(), 7, "{parts:?}");
    match &parts[1] {
        ir::Part::Image(i) => {
            assert_eq!(i.b64.as_deref(), Some("QQ=="));
            assert_eq!(i.mime, "image/jpeg");
        }
        other => panic!("{other:?}"),
    }
    match &parts[2] {
        ir::Part::Image(i) => assert_eq!(i.url.as_deref(), Some("https://x/y.png")),
        other => panic!("{other:?}"),
    }
    match &parts[3] {
        ir::Part::Document(d) => assert_eq!(d.file_id.as_deref(), Some("file-9")),
        other => panic!("{other:?}"),
    }
    match &parts[4] {
        ir::Part::Document(d) => {
            assert_eq!(d.b64.as_deref(), Some("QQ=="));
            assert_eq!(d.mime, "application/pdf");
        }
        other => panic!("{other:?}"),
    }
    match &parts[5] {
        ir::Part::Audio(a) => {
            assert_eq!(a.b64.as_deref(), Some("AAA"));
            assert_eq!(a.mime, "audio/mp3");
        }
        other => panic!("{other:?}"),
    }
    match &parts[6] {
        ir::Part::Text(t) => assert_eq!(t.text, "nope"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_tool_calls_and_results() {
    let req = decode_request(&m(json!({
        "model": "m",
        "messages": [
            {"role": "assistant", "content": null,
             "reasoning_content": "think",
             "tool_calls": [
                {"id": "c1", "type": "function",
                 "function": {"name": "f", "arguments": "{\"a\": 1}"}},
                {"id": "c2", "type": "function",
                 "function": {"name": "g", "arguments": {"b": 2}}}
             ]},
            {"role": "tool", "tool_call_id": "c1", "content": "ok"},
            {"role": "tool", "name": "g", "content": [{"type": "text", "text": "done"}]}
        ]
    })))
    .unwrap();
    // reasoning_content precedes the tool calls (Anthropic replay order).
    match &req.messages[0].parts[0] {
        ir::Part::Thinking(t) => assert_eq!(t.text, "think"),
        other => panic!("{other:?}"),
    }
    match &req.messages[0].parts[1] {
        ir::Part::ToolUse(t) => {
            assert_eq!(t.id, "c1");
            assert_eq!(t.args["a"], json!(1));
            assert_eq!(t.raw_args.as_deref(), Some("{\"a\": 1}"));
        }
        other => panic!("{other:?}"),
    }
    match &req.messages[0].parts[2] {
        ir::Part::ToolUse(t) => {
            assert_eq!(t.id, "c2");
            assert_eq!(t.args["b"], json!(2));
        }
        other => panic!("{other:?}"),
    }
    match &req.messages[1].parts[0] {
        ir::Part::ToolResult(t) => {
            assert_eq!(t.tool_use_id, "c1");
            assert_eq!(t.content, "ok");
        }
        other => panic!("{other:?}"),
    }
    match &req.messages[2].parts[0] {
        ir::Part::ToolResult(t) => {
            // Legacy role:"function" reply pairs by name.
            assert_eq!(t.tool_use_id, "call_legacy_g");
            assert_eq!(t.content, "done");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_tool_call_needs_an_id_and_tool_result_needs_an_id() {
    let e = decode_request(&m(json!({
        "model": "m",
        "messages": [{"role": "assistant",
         "tool_calls": [{"type": "function", "function": {"name": "f", "arguments": "{}"}}]}]
    })))
    .unwrap_err();
    assert!(e.0.contains("tool_call is missing 'id'"), "{e}");
    let e = decode_request(&m(json!({
        "model": "m",
        "messages": [{"role": "tool", "content": "x"}]
    })))
    .unwrap_err();
    assert!(e.0.contains("tool_call_id"), "{e}");
}

#[test]
fn decode_legacy_functions_and_function_call() {
    let req = decode_request(&m(json!({
        "model": "m",
        "messages": [
            {"role": "assistant", "function_call": {"name": "lookup", "arguments": "{\"q\":1}"}},
            {"role": "function", "name": "lookup", "content": "res"}
        ],
        "functions": [{"name": "lookup", "description": "d",
                       "parameters": {"type": "object"}}],
        "function_call": {"name": "lookup"}
    })))
    .unwrap();
    assert_eq!(req.tools.len(), 1);
    assert_eq!(req.tools[0].name, "lookup");
    assert_eq!(
        req.tool_choice,
        Some(ir::ToolChoice::Named("lookup".to_string()))
    );
    match &req.messages[0].parts[0] {
        ir::Part::ToolUse(t) => {
            assert_eq!(t.id, "call_legacy_lookup");
            assert_eq!(t.name, "lookup");
        }
        other => panic!("{other:?}"),
    }
    match &req.messages[1].parts[0] {
        ir::Part::ToolResult(t) => assert_eq!(t.tool_use_id, "call_legacy_lookup"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn decode_tools_typeless_and_junk() {
    let req = decode_request(&m(json!({
        "model": "m",
        "messages": [],
        "tools": [
            {"type": "function", "function": {"name": "a", "parameters": {"type": "object"}}},
            {"name": "b", "description": "inline", "parameters": "oops"},
            {"type": "other", "function": {"name": "c"}},
            {"type": "function", "function": {"name": null}}
        ]
    })))
    .unwrap();
    let names: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["a", "b", ""]);
    // A junk schema coerces to the empty-object default.
    assert_eq!(req.tools[1].parameters_json_schema["type"], json!("object"));
}

#[test]
fn decode_tool_choice_spellings() {
    let auto = decode_request(&m(
        json!({"model": "m", "messages": [], "tool_choice": "auto"}),
    ))
    .unwrap();
    assert_eq!(auto.tool_choice, Some(ir::ToolChoice::Auto));
    let none = decode_request(&m(json!({"model": "m", "messages": [],
                                            "tool_choice": {"type": "none"}})))
    .unwrap();
    assert_eq!(none.tool_choice, Some(ir::ToolChoice::None));
    let named = decode_request(&m(json!({"model": "m", "messages": [],
                                             "tool_choice": {"type": "function",
                                                             "function": {"name": "f"}}})))
    .unwrap();
    assert_eq!(
        named.tool_choice,
        Some(ir::ToolChoice::Named("f".to_string()))
    );
}

#[test]
fn decode_params_extras_and_response_format() {
    let req = decode_request(&m(json!({
        "model": "m",
        "messages": [],
        "temperature": 0.5, "top_p": 0.9, "max_tokens": 0,
        "max_completion_tokens": 99, "stop": "END", "seed": 3,
        "top_k": 5, "parallel_tool_calls": false,
        "reasoning_effort": "low", "stream": true,
        "stream_options": {"include_usage": true},
        "response_format": {"type": "json_schema",
            "json_schema": {"name": "s", "strict": true, "schema": {"type": "object"}}},
        "extra_thing": 1
    })))
    .unwrap();
    let g = &req.gen_params;
    assert_eq!(g.temperature, Some(0.5));
    // A numeric string is NOT a number (AUDIT #83): the decoder drops it.
    let junk = decode_request(&m(json!({
            "model": "m", "messages": [], "temperature": "0.5"})))
    .unwrap();
    assert_eq!(junk.gen_params.temperature, None);
    assert_eq!(g.top_p, Some(0.9));
    // max_tokens=0 is a real cap and wins over the alias.
    assert_eq!(g.max_tokens, Some(0));
    assert_eq!(g.stop, vec!["END".to_string()]);
    assert_eq!(g.seed, Some(3));
    assert_eq!(g.top_k, Some(5));
    assert_eq!(g.n, 1);
    assert_eq!(g.parallel_tool_calls, Some(false));
    assert_eq!(g.disable_parallel_tool_use, Some(true));
    assert_eq!(g.reasoning_effort.as_deref(), Some("low"));
    assert!(req.stream);
    assert!(req.stream_options_include_usage);
    match g.response_format.as_ref().unwrap() {
        ir::ResponseFormat::JsonSchema { name, strict, .. } => {
            assert_eq!(name.as_deref(), Some("s"));
            assert_eq!(*strict, Some(true));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(req.extras["extra_thing"], json!(1));
    // The known keys never leak into extras.
    assert!(!req.extras.contains_key("temperature"));
}

#[test]
fn encode_response_shape_and_usage_rebase() {
    let mut turn = ir::AssistantTurn {
        text: "hello".into(),
        stop_reason: ir::StopReason::Stop,
        ..Default::default()
    };
    turn.usage = ir::Usage {
        prompt_tokens: 10,
        completion_tokens: 5,
        cached_tokens: 4,
        reasoning_tokens: 2,
        cached_in_prompt: Some(false),
        ..Default::default()
    };
    let body = encode_response(&turn, "gpt-x", "req1");
    assert_eq!(
        body.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["id", "object", "created", "model", "choices", "usage"]
    );
    assert_eq!(body["id"], json!("chatcmpl-req1"));
    assert_eq!(body["object"], json!("chat.completion"));
    assert_eq!(body["model"], json!("gpt-x"));
    let choice = &body["choices"][0];
    assert_eq!(choice["finish_reason"], json!("stop"));
    assert_eq!(choice["message"]["content"], json!("hello"));
    // input_tokens EXCLUSIVE of cache reads → re-based to inclusive.
    assert_eq!(body["usage"]["prompt_tokens"], json!(14));
    assert_eq!(body["usage"]["total_tokens"], json!(19));
    assert_eq!(
        body["usage"]["prompt_tokens_details"]["cached_tokens"],
        json!(4)
    );
    assert_eq!(
        body["usage"]["completion_tokens_details"]["reasoning_tokens"],
        json!(2)
    );
}

#[test]
fn encode_response_suppresses_builtins_and_downgrades() {
    let turn = ir::AssistantTurn {
        text: "x".into(),
        stop_reason: ir::StopReason::ToolCall,
        tool_calls: vec![ir::ToolUsePart {
            id: "srv".into(),
            name: "web_search".into(),
            builtin: Some("web_search".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let body = encode_response(&turn, "m", "r");
    // The hosted call is suppressed, so the finish downgrades.
    assert_eq!(body["choices"][0]["finish_reason"], json!("stop"));
    assert!(body["choices"][0]["message"].get("tool_calls").is_none());
}

#[test]
fn encode_response_refusal_keeps_its_own_slot() {
    let turn = ir::AssistantTurn {
        text: "no".into(),
        refusal: Some("no".into()),
        ..Default::default()
    };
    let body = encode_response(&turn, "m", "r");
    let msg = &body["choices"][0]["message"];
    assert_eq!(msg["refusal"], json!("no"));
    // text == refusal: the mirrored text is removed from content.
    assert_eq!(msg["content"], Value::Null);
}

#[test]
fn empty_refusal_and_stop_sequence_are_omitted() {
    let turn = ir::AssistantTurn {
        text: String::new(),
        refusal: Some(String::new()),
        stop_sequence: Some(String::new()),
        ..Default::default()
    };
    let body = encode_response(&turn, "m", "r");
    assert!(body["choices"][0]["message"].get("refusal").is_none());
    assert!(body["choices"][0].get("stop_sequence").is_none());
    assert_eq!(body["choices"][0]["message"]["content"], Value::Null);

    // Empty refusal with non-empty text must not null out content.
    let turn2 = ir::AssistantTurn {
        text: "hi".into(),
        refusal: Some(String::new()),
        ..Default::default()
    };
    let body2 = encode_response(&turn2, "m", "r");
    assert_eq!(body2["choices"][0]["message"]["content"], json!("hi"));
}

#[test]
fn stream_empty_stop_sequence_emits_no_extra_chunk() {
    let count_frames = |seq: Option<&str>| {
        let mut enc = ChatStreamEncoder::new("m", "r1", false);
        let mut raw = Vec::new();
        for d in [
            start(),
            dl::IRStreamDelta::Finish(dl::Finish {
                stop_reason: Some(ir::StopReason::Stop),
                stop_sequence: seq.map(str::to_string),
            }),
        ] {
            if let Some(chunk) = enc.feed(&d) {
                raw.extend(chunk);
            }
        }
        raw.extend(enc.final_frame(None, None));
        events(&raw)
    };
    let none_frames = count_frames(None);
    assert!(none_frames
        .iter()
        .all(|f| f["choices"][0].get("stop_sequence").is_none()));
    let empty_frames = count_frames(Some(""));
    assert_eq!(empty_frames, none_frames);
    let named_frames = count_frames(Some("END"));
    assert_eq!(named_frames.len(), none_frames.len() + 1);
    assert_eq!(
        named_frames.last().unwrap()["choices"][0]["stop_sequence"],
        json!("END")
    );
}

fn start() -> dl::IRStreamDelta {
    dl::IRStreamDelta::StreamStart(dl::StreamStart {
        model: "m".into(),
        ..Default::default()
    })
}

fn open(index: i64, id: &str, name: &str) -> dl::IRStreamDelta {
    dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
        index,
        id: id.into(),
        name: name.into(),
        builtin: None,
        block_type: Default::default(),
    })
}

fn builtin_open(index: i64, id: &str, name: &str) -> dl::IRStreamDelta {
    dl::IRStreamDelta::ToolCallOpen(dl::ToolCallOpen {
        index,
        id: id.into(),
        name: name.into(),
        builtin: Some(name.into()),
        block_type: ir::ToolUseBlockType::ServerToolUse,
    })
}

#[test]
fn stream_text_and_finish_shape() {
    let mut enc = ChatStreamEncoder::new("gpt-x", "r1", false);
    let mut raw = Vec::new();
    for d in [
        start(),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "hi".into() }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::Stop),
            stop_sequence: None,
        }),
    ] {
        if let Some(chunk) = enc.feed(&d) {
            raw.extend(chunk);
        }
    }
    raw.extend(enc.final_frame(None, None));
    let frames = events(&raw);
    assert_eq!(frames[0]["object"], json!("chat.completion.chunk"));
    assert_eq!(frames[0]["choices"][0]["delta"]["role"], json!("assistant"));
    assert_eq!(frames[1]["choices"][0]["delta"]["content"], json!("hi"));
    assert_eq!(frames[2]["choices"][0]["finish_reason"], json!("stop"));
    // include_usage=false: no usage chunk.
    assert!(frames.iter().all(|f| f.get("usage").is_none()));
}

#[test]
fn stream_tool_calls_and_deferred_prose() {
    let mut enc = ChatStreamEncoder::new("m", "r", false);
    let mut raw = Vec::new();
    for d in [
        start(),
        open(0, "c1", "f"),
        open(1, "c2", "g"),
        dl::IRStreamDelta::TextDelta(dl::TextDelta { text: "mid".into() }),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 1 }),
    ] {
        if let Some(chunk) = enc.feed(&d) {
            raw.extend(chunk);
        }
    }
    // The prose is still buffered: a sibling is open.
    let frames = events(&raw);
    // The role frame carries an empty `content` (as the Python does);
    // what must not appear is the deferred PROSE.
    assert!(
        frames.iter().all(|f| {
            f["choices"][0]["delta"]["content"]
                .as_str()
                .is_none_or(str::is_empty)
        }),
        "prose emitted between two parallel calls"
    );
    assert!(!enc.deferred.is_empty());
    // Closing the last sibling flushes it.
    let chunk = enc
        .feed(&dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose {
            index: 0,
        }))
        .expect("flush on last close");
    let flushed = events(&chunk);
    assert_eq!(flushed.len(), 1);
    assert_eq!(flushed[0]["choices"][0]["delta"]["content"], json!("mid"));
}

#[test]
fn stream_suppresses_builtin_calls() {
    let mut enc = ChatStreamEncoder::new("m", "r", false);
    let mut raw = Vec::new();
    for d in [
        start(),
        builtin_open(0, "srv", "web_search"),
        dl::IRStreamDelta::ToolCallArgsDelta(dl::ToolCallArgsDelta {
            index: 0,
            args_fragment: "{\"q\":".into(),
        }),
        dl::IRStreamDelta::ToolCallClose(dl::ToolCallClose { index: 0 }),
        dl::IRStreamDelta::Finish(dl::Finish {
            stop_reason: Some(ir::StopReason::ToolCall),
            stop_sequence: None,
        }),
    ] {
        if let Some(chunk) = enc.feed(&d) {
            raw.extend(chunk);
        }
    }
    raw.extend(enc.final_frame(None, None));
    let frames = events(&raw);
    assert!(frames
        .iter()
        .all(|f| f["choices"][0]["delta"].get("tool_calls").is_none()));
    // No real call reached the client → the tool finish downgrades.
    assert_eq!(
        frames.last().unwrap()["choices"][0]["finish_reason"],
        json!("stop")
    );
}

#[test]
fn stream_usage_chunk_only_when_requested() {
    let mut enc = ChatStreamEncoder::new("m", "r", true);
    enc.feed(&start());
    enc.feed(&dl::IRStreamDelta::UsageFinal(dl::UsageFinal {
        prompt: 10,
        cached: 4,
        cached_in_prompt: Some(false),
        output: 6,
        reasoning: 1,
        ..Default::default()
    }));
    let raw = enc.final_frame(None, None);
    let frames = events(&raw);
    let usage = frames.last().unwrap();
    assert_eq!(usage["choices"], json!([]));
    assert_eq!(usage["usage"]["prompt_tokens"], json!(14));
    assert_eq!(usage["usage"]["total_tokens"], json!(20));
}

#[test]
fn stream_error_frame_keeps_the_vendor_type() {
    let mut enc = ChatStreamEncoder::new("m", "r", false);
    let raw = enc
        .feed(&dl::IRStreamDelta::StreamError(dl::StreamError {
            message: "boom".into(),
            status: Some(429),
            ..Default::default()
        }))
        .expect("error frame");
    let frames = events(&raw);
    assert_eq!(frames[0]["error"]["message"], json!("boom"));
    assert_eq!(frames[0]["error"]["type"], json!("rate_limit_error"));
    assert_eq!(frames[0]["error"]["code"], json!("rate_limit_error"));
}

#[test]
fn explain_reports_the_shared_vocabulary() {
    let mut enc = ChatStreamEncoder::new("m", "r", false);
    assert!(enc.explain().starts_with("open=none"));
    enc.feed(&open(0, "c1", "f"));
    let e = enc.explain();
    assert!(e.contains("open_tools=[0]"), "{e}");
    assert!(e.contains("tool_calls=1"), "{e}");
}

#[test]
fn typed_passthrough_is_filtered_and_valid_values_ride() {
    let req = decode_request(&m(json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "user": 7,
        "store": "yes",
        "top_logprobs": true,
        "frequency_penalty": "x",
        "logit_bias": {"1": "x"},
        "metadata": {"a": 1},
        "modalities": ["text", 2],
        "prediction": "x",
        "zqx": {"kept": true}
    })))
    .unwrap();
    for field in [
        "user",
        "store",
        "top_logprobs",
        "frequency_penalty",
        "logit_bias",
        "metadata",
        "modalities",
        "prediction",
    ] {
        assert!(!req.extras.contains_key(field), "{field}");
    }
    // An unlisted key is never touched.
    assert_eq!(req.extras.get("zqx"), Some(&json!({"kept": true})));

    let req = decode_request(&m(json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "user": "u",
        "store": false,
        "top_logprobs": 2,
        "frequency_penalty": 0.5,
        "logit_bias": {"1": -2},
        "metadata": {"a": "b"},
        "modalities": ["text"],
        "prediction": {"type": "content", "content": "x"}
    })))
    .unwrap();
    for field in [
        "user",
        "store",
        "top_logprobs",
        "frequency_penalty",
        "logit_bias",
        "metadata",
        "modalities",
        "prediction",
    ] {
        assert!(req.extras.contains_key(field), "{field}");
    }
}

#[test]
fn output_token_cap_has_a_range() {
    let err = decode_request(&m(json!({
        "model": "m", "messages": [], "max_tokens": -1
    })))
    .unwrap_err();
    assert!(err.0.contains("must not be negative"), "{}", err.0);
    let err = decode_request(&m(json!({
        "model": "m", "messages": [], "max_tokens": 2147483648i64
    })))
    .unwrap_err();
    assert!(err.0.contains("must be no greater than"), "{}", err.0);
    // An explicit zero stays a real cap.
    let req = decode_request(&m(json!({
        "model": "m", "messages": [], "max_tokens": 0
    })))
    .unwrap();
    assert_eq!(req.gen_params.max_tokens, Some(0));
}

#[test]
fn non_assistant_tool_calls_are_ignored() {
    let req = decode_request(&m(json!({
            "model": "m",
            "messages": [
                {"role": "user", "content": "hi", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": {"a": 1}, "tool_calls": [{"function": {"name": "g"}}]}
            ]
        })))
        .unwrap();
    assert!(!req.messages[0]
        .parts
        .iter()
        .any(|p| matches!(p, ir::Part::ToolUse(_))));
    match &req.messages[1].parts[0] {
        ir::Part::ToolResult(t) => assert_eq!(t.content, r#"{"a":1}"#),
        other => panic!("{other:?}"),
    }
}

#[test]
fn empty_data_url_payloads_are_skipped() {
    assert!(data_url("data:image/png;base64,", "image/png").is_none());
    let req = decode_request(&m(json!({
        "model": "m",
        "messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,"}},
            {"type": "file", "file": {"file_data": "data:application/pdf;base64,"}}
        ]}]
    })))
    .unwrap();
    assert!(!req.messages[0]
        .parts
        .iter()
        .any(|p| matches!(p, ir::Part::Image(_) | ir::Part::Document(_))));
}
