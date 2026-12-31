use super::*;

use crate::test_capture::{capture_events, CapturedEvent};
use serde_json::json;
use serde_json::{Map, Value};
use wiwi_ir as ir;
use wiwi_ir::builtin_tools as bt;
use wiwi_streaming::deltas::*;

use super::decode::{decode_document, decode_image, item_images, item_text};
use super::helpers::empty_obj;

// -- helpers ---------------------------------------------------------

fn m(v: serde_json::Value) -> Map<String, Value> {
    serde_json::from_value(v).unwrap()
}

/// The Python tests' `_events`: one JSON object per `data: ` line.
fn events(raw: &[u8]) -> Vec<Map<String, Value>> {
    std::str::from_utf8(raw)
        .unwrap_or_default()
        .split('\n')
        .filter_map(|line| {
            let data = line.strip_prefix("data: ")?;
            serde_json::from_str::<Map<String, Value>>(data).ok()
        })
        .collect()
}

fn ev_types(raw: &[u8]) -> Vec<String> {
    events(raw)
        .into_iter()
        .filter_map(|e| e.get("type").and_then(Value::as_str).map(String::from))
        .collect()
}

/// Drive the encoder the way `server/app.py` does: feed, then the
/// terminal event.
fn run(deltas: &[IRStreamDelta]) -> Vec<u8> {
    let mut enc = ResponsesStreamEncoder::new("m", "R");
    let mut out = Vec::new();
    for d in deltas {
        out.extend_from_slice(&enc.feed(d));
    }
    out.extend_from_slice(&enc.completed());
    out
}

fn start() -> IRStreamDelta {
    IRStreamDelta::StreamStart(StreamStart {
        model: "m".into(),
        ..Default::default()
    })
}
fn td(text: &str) -> IRStreamDelta {
    IRStreamDelta::TextDelta(TextDelta { text: text.into() })
}
fn th(text: &str) -> IRStreamDelta {
    IRStreamDelta::ThinkingDelta(ThinkingDelta {
        text: text.into(),
        ..Default::default()
    })
}
fn th_blob(text: &str, blob: &str) -> IRStreamDelta {
    IRStreamDelta::ThinkingDelta(ThinkingDelta {
        text: text.into(),
        encrypted_content: Some(blob.into()),
        ..Default::default()
    })
}
fn open(index: i64, id: &str, name: &str) -> IRStreamDelta {
    IRStreamDelta::ToolCallOpen(ToolCallOpen {
        index,
        id: id.into(),
        name: name.into(),
        builtin: None,
        block_type: Default::default(),
    })
}
fn open_builtin(index: i64, id: &str, name: &str, builtin: &str) -> IRStreamDelta {
    IRStreamDelta::ToolCallOpen(ToolCallOpen {
        index,
        id: id.into(),
        name: name.into(),
        builtin: Some(builtin.into()),
        block_type: ir::ToolUseBlockType::ServerToolUse,
    })
}
fn args(index: i64, frag: &str) -> IRStreamDelta {
    IRStreamDelta::ToolCallArgsDelta(ToolCallArgsDelta {
        index,
        args_fragment: frag.into(),
    })
}
fn close(index: i64) -> IRStreamDelta {
    IRStreamDelta::ToolCallClose(ToolCallClose { index })
}
fn finish(stop: ir::StopReason) -> IRStreamDelta {
    IRStreamDelta::Finish(Finish {
        stop_reason: Some(stop),
        stop_sequence: None,
    })
}
fn text_part(p: &ir::Part) -> &str {
    match p {
        ir::Part::Text(t) => &t.text,
        _ => panic!("expected a text part"),
    }
}

// -- decode: silent-drop logging (round 238 twin) ----------------------

/// Events whose tracing message equals `name`, in emission order.
fn logged<'e>(events: &'e [CapturedEvent], name: &str) -> Vec<&'e CapturedEvent> {
    events.iter().filter(|e| e.message == name).collect()
}

/// The Python probe corpus for the drop ladder: one body touching every
/// silent-drop site. Field values mirror wiwi/wire/openai_responses.py
/// (block_type="image"/"input_file" plus reason=...; field-less
/// responses_malformed_* events).
#[test]
fn responses_decode_drop_ladder_is_logged() {
    let body = m(json!({
        "model": "m",
        "input": [
            7,
            {"type": "banana"},
            {"type": "message", "role": "user", "content": [
                7,
                {"type": "input_image", "image_url": 7},
                {"type": "input_image", "image_url": {"url": 7}},
                {"type": "input_image", "image_url": {"url": ""}},
                {"type": "input_image", "image_url": {"url": "data:image/png;base64,"}},
                {"type": "input_file", "file_data": 5},
                {"type": "input_file"},
                {"type": "input_file", "file_data": "data:application/pdf;base64,"},
                {"type": "input_audio", "input_audio": {"data": ""}},
                {"type": "future_block"},
            ]},
        ],
        "tools": [7],
        "tool_choice": "banana",
        "text": {"format": {"type": "grammar"}},
    }));
    let (events, req) = capture_events(|| decode_request(&body, None).unwrap());
    assert_eq!(req.messages.len(), 1);
    let seq: Vec<&str> = events.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(
        seq,
        vec![
            "responses_malformed_input_item",
            "responses_unsupported_input_item",
            "responses_malformed_content_block",
            "responses_unsupported_content_block", // image x4
            "responses_unsupported_content_block",
            "responses_unsupported_content_block",
            "responses_unsupported_content_block",
            "responses_unsupported_content_block", // input_file x3
            "responses_unsupported_content_block",
            "responses_unsupported_content_block",
            "responses_unsupported_content_block", // input_audio, future_block
            "responses_unsupported_content_block",
            "responses_malformed_tool_skipped",
            "responses_unknown_tool_choice",
            "responses_unsupported_response_format",
        ]
    );
    // Four truthy non-string image_url values all log image/malformed_url.
    let img: Vec<_> = logged(&events, "responses_unsupported_content_block")
        .into_iter()
        .filter(|e| e.field("reason") == Some("malformed_url"))
        .collect();
    assert_eq!(img.len(), 4);
    assert!(img.iter().all(|e| e.field("block_type") == Some("image")));
    // Documents: two no_payload then one empty_data_url, all input_file.
    let docs: Vec<_> = logged(&events, "responses_unsupported_content_block")
        .into_iter()
        .filter(|e| e.field("block_type") == Some("input_file"))
        .collect();
    assert_eq!(docs.len(), 3);
    let reasons: Vec<Option<&str>> = docs.iter().map(|e| e.field("reason")).collect();
    assert_eq!(
        reasons,
        vec![
            Some("no_payload"),
            Some("no_payload"),
            Some("empty_data_url")
        ]
    );
    // The pre-existing audio/unknown-ctype arms fire WITHOUT a reason.
    for bt in ["input_audio", "future_block"] {
        let hits: Vec<_> = logged(&events, "responses_unsupported_content_block")
            .into_iter()
            .filter(|e| e.field("block_type") == Some(bt))
            .collect();
        assert_eq!(hits.len(), 1, "block_type {bt}");
        assert!(hits[0].field("reason").is_none(), "block_type {bt}");
    }
    let warn = logged(&events, "responses_unsupported_input_item");
    assert_eq!(warn.len(), 1);
    assert!(warn[0].field("item_type").unwrap().contains("banana"));
    for name in [
        "responses_malformed_input_item",
        "responses_malformed_content_block",
        "responses_malformed_tool_skipped",
        "responses_unknown_tool_choice",
    ] {
        assert_eq!(logged(&events, name).len(), 1, "{name}");
    }
    let rf = logged(&events, "responses_unsupported_response_format");
    assert_eq!(rf.len(), 1);
    assert!(rf[0].field("format_type").unwrap().contains("grammar"));
}

#[test]
fn responses_image_url_drop_reasons_match_python() {
    let body = m(json!({
        "model": "m",
        "input": [{"type": "message", "role": "user", "content": [
            {"type": "input_image"},
            {"type": "input_image", "image_url": ""},
            {"type": "input_image", "image_url": "data:image/png;base64,"},
            {"type": "input_image", "image_url": "https://x/y.png"},
        ]}],
    }));
    let (events, req) = capture_events(|| decode_request(&body, None).unwrap());
    assert_eq!(req.messages.len(), 1);
    assert_eq!(req.messages[0].parts.len(), 1);
    assert!(matches!(req.messages[0].parts[0], ir::Part::Image(_)));
    let hits = logged(&events, "responses_unsupported_content_block");
    let reasons: Vec<Option<&str>> = hits.iter().map(|e| e.field("reason")).collect();
    assert_eq!(
        reasons,
        vec![Some("empty_url"), Some("empty_url"), Some("empty_data_url")]
    );
    assert!(hits.iter().all(|e| e.field("block_type") == Some("image")));
}

#[test]
fn responses_function_call_output_image_drops_are_logged() {
    let body = m(json!({
        "model": "m",
        "input": [{"type": "function_call_output", "call_id": "call_1", "output": [
            7,
            {"type": "input_image", "image_url": 7},
            {"type": "input_image", "image_url": "data:image/png;base64,"},
            {"type": "input_image"},
        ]}],
    }));
    let (events, req) = capture_events(|| decode_request(&body, None).unwrap());
    assert_eq!(req.messages.len(), 1);
    let seq: Vec<&str> = events.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(
        seq,
        vec![
            "responses_malformed_content_block",
            "responses_unsupported_content_block",
            "responses_unsupported_content_block",
            "responses_unsupported_content_block",
        ]
    );
    let reasons: Vec<Option<&str>> = events[1..].iter().map(|e| e.field("reason")).collect();
    assert_eq!(
        reasons,
        vec![
            Some("malformed_url"),
            Some("empty_data_url"),
            Some("empty_url")
        ]
    );
    assert!(events[1..]
        .iter()
        .all(|e| e.field("block_type") == Some("image")));
}

// -- decode: shape ---------------------------------------------------

#[test]
fn responses_decode_stateless() {
    // test_codecs.py::test_responses_decode_stateless
    let req = decode_request(
        &m(json!({
            "model": "claude-sonnet",
            "instructions": "be terse",
            "input": [{"type": "message", "role": "user",
                       "content": [{"type": "input_text", "text": "hi"}]}],
            "tools": [{"type": "function", "name": "f", "description": "",
                       "parameters": {"type": "object"}}],
        })),
        None,
    )
    .unwrap();
    assert_eq!(text_part(&req.messages[0].parts[0]), "be terse");
    assert_eq!(req.messages[0].role, ir::Role::System);
    assert_eq!(text_part(&req.messages[1].parts[0]), "hi");
    assert_eq!(req.tools[0].name, "f");
    assert!(!req.stream);
}

#[test]
fn responses_string_input_is_one_user_message() {
    let req = decode_request(&m(json!({"model": "m", "input": "hi"})), None).unwrap();
    assert_eq!(req.messages.len(), 1);
    assert_eq!(req.messages[0].role, ir::Role::User);
    assert_eq!(text_part(&req.messages[0].parts[0]), "hi");
}

#[test]
fn responses_malformed_input_is_rejected() {
    // AUDIT #352: the gateway must not bill for an empty prompt.
    for bad in [json!({"q": 1}), json!(123), json!(true)] {
        let e = decode_request(&m(json!({"model": "m", "input": bad})), None).unwrap_err();
        assert!(e.0.contains("input"), "{e:?}");
    }
}

#[test]
fn responses_missing_input_means_empty() {
    let req = decode_request(&m(json!({"model": "m"})), None).unwrap();
    assert!(req.messages.is_empty());
}

#[test]
fn responses_rejects_unknown_previous_response_id() {
    // test_codecs.py: without previous_output the id cannot resolve.
    let e = decode_request(
        &m(json!({"model": "x", "previous_response_id": "resp_old", "input": []})),
        None,
    )
    .unwrap_err();
    assert!(e.0.contains("previous_response_id"));
    // A falsy id (empty string) is not a reference: no error.
    decode_request(
        &m(json!({"model": "x", "previous_response_id": "", "input": "hi"})),
        None,
    )
    .unwrap();
}

#[test]
fn responses_previous_output_is_decoded_into_history() {
    // test_codecs.py::test_responses_previous_output_is_decoded_into_history
    let out = json!([
        {"type": "message", "id": "msg_1", "role": "assistant",
         "content": [{"type": "output_text", "text": "prior answer"}]},
        {"type": "function_call", "id": "fc_1", "call_id": "call_1",
         "name": "lookup", "arguments": "{\"q\": 1}"},
    ]);
    // `previous_output` is the stored response's ITEMS list (its `output`
    // array), not one wrapper item around it.
    let items = out.as_array().expect("output items");
    let req = decode_request(
        &m(json!({"model": "x", "previous_response_id": "resp_old", "input": "next"})),
        Some(items.as_slice()),
    )
    .unwrap();
    assert_eq!(text_part(&req.messages[0].parts[0]), "prior answer");
    let names: Vec<&str> = req
        .messages
        .iter()
        .filter_map(|msg| match msg.parts.first() {
            Some(ir::Part::ToolUse(t)) => Some(t.name.as_str()),
            _ => None,
        })
        .collect();
    assert!(names.contains(&"lookup"), "{names:?}");
    // The caller's string input is the continuation, after the history.
    let last = req.messages.last().unwrap();
    assert_eq!(text_part(&last.parts[0]), "next");
    assert_eq!(last.role, ir::Role::User);
}

#[test]
fn with_history_merges_string_and_list_input() {
    // test_codecs.py::test_with_history_merges_a_string_and_a_list_input
    let prev = json!([{"type": "message", "role": "assistant",
                           "content": [{"type": "output_text", "text": "a"}]}]);
    let body = with_history(
        &m(json!({"model": "x", "previous_response_id": "resp_1", "input": "b"})),
        prev.as_array().unwrap(),
        None,
    );
    let input = body.get("input").unwrap().as_array().unwrap();
    assert_eq!(input[0], prev[0]);
    assert_eq!(input[1].get("content"), Some(&json!("b")));
    assert!(!body.contains_key("previous_response_id"));
    let body2 = with_history(
        &m(json!({"model": "x", "input": [{"type": "message"}]})),
        prev.as_array().unwrap(),
        None,
    );
    assert_eq!(body2.get("input").unwrap().as_array().unwrap().len(), 2);
    // previous_input is prepended BEFORE the previous turn's output
    // (AUDIT #350).
    let body3 = with_history(
        &m(json!({"model": "x", "input": "b"})),
        prev.as_array().unwrap(),
        Some(&[json!({"type": "message", "role": "user", "content": "a"})]),
    );
    let input3 = body3.get("input").unwrap().as_array().unwrap();
    assert_eq!(input3.len(), 3);
    assert_eq!(input3[0].get("role"), Some(&json!("user")));
    assert_eq!(input3[2].get("content"), Some(&json!("b")));
}

#[test]
fn with_history_leaves_malformed_input_alone() {
    // round 182 W7: the caller's turn must reach decode_request's own
    // rejection (AUDIT #352), not be silently replaced by the history.
    let prev = json!([{"type": "message", "role": "assistant", "content": "a"}]);
    let body = with_history(
        &m(json!({"model": "x", "input": {"q": 1}})),
        prev.as_array().unwrap(),
        None,
    );
    assert_eq!(body.get("input"), Some(&json!({"q": 1})));
}

// -- decode: item kinds ----------------------------------------------

#[test]
fn function_call_output_missing_call_id_rejected() {
    // round 118 (AUDIT #331): a result with no call_id cannot be paired.
    let e = decode_request(
        &m(json!({"model": "m", "input": [{"type": "function_call_output", "output": "ok"}]})),
        None,
    )
    .unwrap_err();
    assert!(e.0.contains("call_id"));
    let e = decode_request(
        &m(json!({"model": "m", "input": [
                {"type": "function_call_output", "call_id": "", "output": "ok"}]})),
        None,
    )
    .unwrap_err();
    assert!(e.0.contains("call_id"));
}

#[test]
fn function_call_output_valid_id_accepted() {
    let req = decode_request(
        &m(json!({"model": "m", "input": [
                {"type": "function_call_output", "call_id": "call_1", "output": "ok"}]})),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::ToolResult(t) => {
            assert_eq!(t.tool_use_id, "call_1");
            assert_eq!(t.content, "ok");
        }
        p => panic!("expected tool result, got {p:?}"),
    }
}

#[test]
fn function_call_output_images_ride_the_result() {
    let req = decode_request(
        &m(json!({"model": "m", "input": [{
        "type": "function_call_output", "call_id": "c1",
        "output": [
            {"type": "input_image", "image_url": "https://x/y.png"},
            {"type": "text", "text": "caption"},
            {"type": "computer_screenshot", "file_data": "data:image/png;base64,QQ=="},
        ]}]})),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::ToolResult(t) => {
            assert_eq!(t.images.len(), 2);
            assert_eq!(t.images[0].url.as_deref(), Some("https://x/y.png"));
            assert_eq!(t.images[1].b64.as_deref(), Some("QQ=="));
            // Text blocks flatten into the content string.
            assert_eq!(t.content, "caption");
        }
        p => panic!("expected tool result, got {p:?}"),
    }
}

#[test]
fn function_call_missing_call_id_rejected() {
    // AUDIT #368: a call with no id can never be paired with a result.
    let e = decode_request(
        &m(json!({"model": "m", "input": [
                {"type": "function_call", "name": "f", "arguments": "{}"}]})),
        None,
    )
    .unwrap_err();
    assert!(e.0.contains("call_id"));
}

#[test]
fn function_call_args_as_object_gateway_shape() {
    // Some gateways emit the arguments as a JSON object, not a string.
    let req = decode_request(
        &m(json!({"model": "m", "input": [
                {"type": "function_call", "call_id": "call_1", "name": "lookup",
                 "arguments": {"q": 1}}]})),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::ToolUse(t) => {
            assert_eq!(t.id, "call_1");
            assert_eq!(t.name, "lookup");
            assert_eq!(t.args.get("q"), Some(&json!(1)));
            // raw_args carries the re-serialized string form.
            assert_eq!(t.raw_args.as_deref(), Some("{\"q\":1}"));
        }
        p => panic!("expected tool use, got {p:?}"),
    }
}

#[test]
fn function_call_truncated_args_repaired() {
    // A client replaying history may send arguments the upstream stream
    // never closed; parse them rather than dropping the whole call.
    let req = decode_request(
        &m(json!({"model": "m", "input": [
                {"type": "function_call", "call_id": "call_1", "name": "f",
                 "arguments": "{\"city\": \"San Fran"}]})),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::ToolUse(t) => {
            assert_eq!(t.args.get("city"), Some(&json!("San Fran")));
        }
        p => panic!("expected tool use, got {p:?}"),
    }
}

#[test]
fn function_call_truthy_non_string_args_become_empty_object() {
    // AUDIT #184/#124: 5/true/["a"] is not a JSON argument string.
    for bad in [json!(5), json!(true), json!(["a"]), json!(null)] {
        let req = decode_request(
            &m(json!({"model": "m", "input": [
                    {"type": "function_call", "call_id": "c", "name": "f",
                     "arguments": bad}]})),
            None,
        )
        .unwrap();
        match &req.messages[0].parts[0] {
            ir::Part::ToolUse(t) => assert!(t.args.is_empty(), "{:?}", t.args),
            p => panic!("expected tool use, got {p:?}"),
        }
    }
}

#[test]
fn function_call_non_string_name_coerced() {
    // AUDIT #184/#186: the IR field is typed str; junk becomes "".
    let req = decode_request(
        &m(json!({"model": "m", "input": [
                {"type": "function_call", "call_id": "c", "name": 5,
                 "arguments": "{}"}]})),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::ToolUse(t) => assert_eq!(t.name, ""),
        p => panic!("expected tool use, got {p:?}"),
    }
}

#[test]
fn reasoning_item_carries_encrypted_content() {
    // round 162 (AUDIT #355): the blob must survive decode → IR.
    let req = decode_request(
        &m(json!({"model": "gpt-test", "input": [{
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "plan"}],
                "encrypted_content": "BLOB-123"}]})),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::Thinking(t) => {
            assert_eq!(t.text, "plan");
            assert_eq!(t.encrypted_content.as_deref(), Some("BLOB-123"));
        }
        p => panic!("expected thinking, got {p:?}"),
    }
}

#[test]
fn reasoning_blob_only_still_emits_and_empty_decodes_to_nothing() {
    let req = decode_request(
        &m(json!({"model": "m", "input": [{
                "type": "reasoning", "summary": [], "encrypted_content": "BLOB"}]})),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::Thinking(t) => {
            assert_eq!(t.text, "");
            assert_eq!(t.encrypted_content.as_deref(), Some("BLOB"));
        }
        p => panic!("expected thinking, got {p:?}"),
    }
    // No text and no blob: nothing to replay, no message.
    let req = decode_request(
        &m(json!({"model": "m", "input": [{"type": "reasoning", "summary": []}]})),
        None,
    )
    .unwrap();
    assert!(req.messages.is_empty());
}

#[test]
fn reasoning_summary_flattens_and_skips_junk() {
    let req = decode_request(
        &m(json!({"model": "m", "input": [{
        "type": "reasoning",
        "summary": [
            {"type": "summary_text", "text": "step one"},
            {"text": "step two"},       // type-less entry still has text
            {"type": "summary_text", "text": 7},  // non-string text: skipped
            "junk",                     // non-dict entry: skipped
        ]}]})),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::Thinking(t) => assert_eq!(t.text, "step one step two"),
        p => panic!("expected thinking, got {p:?}"),
    }
    // A non-list summary flattens to nothing.
    let req = decode_request(
        &m(json!({"model": "m", "input": [{
                "type": "reasoning", "summary": "all done"}]})),
        None,
    )
    .unwrap();
    assert!(req.messages.is_empty());
}

#[test]
fn web_search_call_decodes_as_hosted_call() {
    // round 196 (AUDIT #575): hosted-call replay decodes, not drops.
    let req = decode_request(
        &m(json!({"model": "gpt-x", "input": [{
                "type": "web_search_call", "id": "ws_1", "status": "completed",
                "action": {"type": "search", "query": "wiwi proxy"}}]})),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::ToolUse(t) => {
            assert_eq!(t.id, "ws_1");
            assert_eq!(t.name, "web_search");
            assert_eq!(t.builtin.as_deref(), Some("web_search"));
            assert_eq!(t.block_type, ir::ToolUseBlockType::ServerToolUse);
            assert_eq!(t.args.get("query"), Some(&json!("wiwi proxy")));
        }
        p => panic!("expected hosted tool use, got {p:?}"),
    }
}

#[test]
fn tool_search_call_decodes_as_bm25_owner() {
    // round 196: the call_id is preferred over the id when present, and
    // bm25 owns the shared tool_search wire type (round trip lands back
    // on tool_search_call).
    let req = decode_request(
        &m(json!({"model": "gpt-x", "input": [{
                "type": "tool_search_call", "id": "ts_1", "call_id": "call_1",
                "status": "completed", "execution": "server",
                "arguments": {"query": "weather api"}}]})),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::ToolUse(t) => {
            assert_eq!(t.id, "call_1");
            assert_eq!(t.name, "tool_search_bm25");
            assert_eq!(t.builtin.as_deref(), Some("tool_search_bm25"));
            assert_eq!(t.args.get("query"), Some(&json!("weather api")));
        }
        p => panic!("expected hosted tool use, got {p:?}"),
    }
}

#[test]
fn hosted_call_without_id_is_dropped() {
    // An id-less hosted call pairs with nothing; drop, don't mint.
    let req = decode_request(
        &m(json!({"model": "m", "input": [
                {"type": "web_search_call", "action": {"query": "x"}}]})),
        None,
    )
    .unwrap();
    assert!(req.messages.is_empty());
}

#[test]
fn input_file_file_id_reaches_the_ir_as_a_document() {
    // round 198 (AUDIT #583): file_id decodes, not disappears.
    let req = decode_request(
        &m(json!({"model": "gpt", "input": [{
        "role": "user", "content": [
            {"type": "input_text", "text": "summarize this PDF"},
            {"type": "input_file", "file_id": "file-123", "filename": "spec.pdf"},
        ]}]})),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[1] {
        ir::Part::Document(d) => {
            assert_eq!(d.file_id.as_deref(), Some("file-123"));
            assert_eq!(d.name.as_deref(), Some("spec.pdf"));
        }
        p => panic!("expected document, got {p:?}"),
    }
}

#[test]
fn input_file_data_url_decodes() {
    let req = decode_request(
        &m(json!({"model": "gpt", "input": [{
        "role": "user", "content": [
            {"type": "input_file", "file_data": "data:application/pdf;base64,QQ==",
             "filename": "a.pdf"},
            {"type": "input_file", "file_url": "https://e.com/a.pdf", "filename": 5},
        ]}]})),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::Document(d) => {
            assert_eq!(d.b64.as_deref(), Some("QQ=="));
            assert_eq!(d.mime, "application/pdf");
            assert_eq!(d.name.as_deref(), Some("a.pdf"));
        }
        p => panic!("expected document, got {p:?}"),
    }
    // A non-string filename becomes absent (AUDIT #184); a junk ref is
    // skipped rather than 500-ing.
    match &req.messages[0].parts[1] {
        ir::Part::Document(d) => {
            assert_eq!(d.url.as_deref(), Some("https://e.com/a.pdf"));
            assert_eq!(d.name, None);
        }
        p => panic!("expected document, got {p:?}"),
    }
}

#[test]
fn image_blocks_decode_data_url_remote_and_file_id() {
    let req = decode_request(
        &m(json!({"model": "m", "input": [{
        "role": "user", "content": [
            {"type": "input_image", "image_url": "data:image/jpeg;base64,AA"},
            {"type": "input_image", "image_url": "https://x/y.png"},
            {"type": "input_image", "file_id": "file-img"},
            {"type": "input_image", "image_url": ""},
            {"type": "input_image", "image_url": {"url": "nope"}},
        ]}]})),
        None,
    )
    .unwrap();
    let parts = &req.messages[0].parts;
    assert_eq!(parts.len(), 3); // empty url (AUDIT #168) and junk skipped
    match (&parts[0], &parts[1], &parts[2]) {
        (ir::Part::Image(a), ir::Part::Image(b), ir::Part::Image(c)) => {
            assert_eq!(a.b64.as_deref(), Some("AA"));
            assert_eq!(a.mime, "image/jpeg");
            assert_eq!(b.url.as_deref(), Some("https://x/y.png"));
            assert_eq!(c.file_id.as_deref(), Some("file-img"));
        }
        p => panic!("expected images, got {p:?}"),
    }
}

#[test]
fn input_audio_format_guard() {
    // round 206 (AUDIT #599): a truthy non-string format must not become
    // audio/5 on the IR.
    let req = decode_request(
        &m(
            json!({"model": "gpt-4o", "input": [{"type": "message", "role": "user",
                "content": [{"type": "input_audio",
                             "input_audio": {"data": "AAAA", "format": 5}}]}]}),
        ),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::Audio(a) => assert_eq!(a.mime, "audio/wav"),
        p => panic!("expected audio, got {p:?}"),
    }
    let req = decode_request(
        &m(
            json!({"model": "gpt-4o", "input": [{"type": "message", "role": "user",
                "content": [{"type": "input_audio",
                             "input_audio": {"data": "AAAA", "format": "mp3"}}]}]}),
        ),
        None,
    )
    .unwrap();
    match &req.messages[0].parts[0] {
        ir::Part::Audio(a) => assert_eq!(a.mime, "audio/mp3"),
        p => panic!("expected audio, got {p:?}"),
    }
    // Empty/junk data: skipped with a debug log, not a 500.
    let req = decode_request(
        &m(
            json!({"model": "gpt-4o", "input": [{"type": "message", "role": "user",
                "content": [{"type": "input_audio", "input_audio": {"data": ""}}]}]}),
        ),
        None,
    )
    .unwrap();
    assert!(req.messages[0].parts.is_empty());
}

#[test]
fn text_block_non_string_text_is_coerced() {
    // AUDIT #184: junk text becomes "", not a 500 on the estimator path.
    let req = decode_request(
        &m(
            json!({"model": "m", "input": [{"type": "message", "role": "user",
                "content": [{"type": "input_text", "text": 5}]}]}),
        ),
        None,
    )
    .unwrap();
    assert_eq!(text_part(&req.messages[0].parts[0]), "");
    // An assistant output_text block defaults the type when missing.
    let req = decode_request(
        &m(
            json!({"model": "m", "input": [{"type": "message", "role": "assistant",
                "content": [{"text": "hello"}]}]}),
        ),
        None,
    )
    .unwrap();
    assert_eq!(text_part(&req.messages[0].parts[0]), "hello");
    assert_eq!(req.messages[0].role, ir::Role::Assistant);
}

#[test]
fn unsupported_item_is_skipped_with_a_warning() {
    // computer_call / mcp_call / a null type: warn, don't reject.
    let req = decode_request(
        &m(json!({"model": "m", "input": [
                {"type": "computer_call", "action": {}},
                {"type": null},
                "not-an-object",
                {"type": "message", "role": "user", "content": "hi"}]})),
        None,
    )
    .unwrap();
    assert_eq!(req.messages.len(), 1);
}

// -- decode: tools / params / extras ---------------------------------

#[test]
fn function_tool_decode_coerces_and_guards() {
    let req = decode_request(
        &m(json!({"model": "m", "input": "hi", "tools": [
                {"type": "function", "name": "f", "description": "d",
                 "parameters": {"type": "object"}, "strict": true,
                 "defer_loading": true}]})),
        None,
    )
    .unwrap();
    let t = &req.tools[0];
    assert_eq!(t.name, "f");
    assert_eq!(t.description, "d");
    assert_eq!(t.parameters_json_schema.get("type"), Some(&json!("object")));
    assert_eq!(t.strict, Some(true));
    assert_eq!(t.defer_loading, Some(true));
    // A junk schema is coerced to the empty-object default (AUDIT #124's
    // class); a junk name/description to "" (AUDIT #184/#186).
    let req = decode_request(
        &m(json!({"model": "m", "input": "hi", "tools": [
                {"type": "function", "name": null, "description": 5,
                 "parameters": "oops", "strict": "yes"}]})),
        None,
    )
    .unwrap();
    let t = &req.tools[0];
    assert_eq!(t.name, "");
    assert_eq!(t.description, "");
    assert_eq!(t.parameters_json_schema.get("type"), Some(&json!("object")));
    // round 213: strict typed wrong is dropped, not forwarded.
    assert_eq!(t.strict, None);
}

#[test]
fn hosted_tool_filters_collapse_into_config() {
    let req = decode_request(
        &m(json!({"model": "m", "input": "hi", "tools": [
                {"type": "web_search", "search_context_size": "medium",
                 "filters": {"allowed_domains": ["a.com"], "blocked_domains": ["b.net"]}}]})),
        None,
    )
    .unwrap();
    let t = &req.tools[0];
    assert_eq!(t.builtin.as_deref(), Some("web_search"));
    let cfg = t.builtin_config.as_ref().unwrap();
    assert_eq!(cfg.get("search_context_size"), Some(&json!("medium")));
    assert_eq!(cfg.get("allowed_domains"), Some(&json!(["a.com"])));
    assert_eq!(cfg.get("blocked_domains"), Some(&json!(["b.net"])));
}

#[test]
fn unknown_hosted_tool_keeps_wire_type_and_surface() {
    // round 179: the raw spelling rides builtin_config so the surface
    // that owns it can re-emit it verbatim.
    let req = decode_request(
        &m(json!({"model": "m", "input": "hi", "tools": [
                {"type": "file_search", "name": "files"}]})),
        None,
    )
    .unwrap();
    let t = &req.tools[0];
    assert_eq!(t.name, "files");
    assert_eq!(t.builtin.as_deref(), Some("file_search"));
    let cfg = t.builtin_config.as_ref().unwrap();
    assert_eq!(cfg.get(bt::WIRE_TYPE_KEY), Some(&json!("file_search")));
    assert_eq!(
        cfg.get(bt::WIRE_SURFACE_KEY),
        Some(&json!("openai_responses"))
    );
    // passthrough is surface-gated: only openai_responses re-emits it.
    assert_eq!(
        bt::passthrough_wire_type("openai_responses", Some(cfg)),
        Some("file_search".to_string())
    );
    assert_eq!(bt::passthrough_wire_type("anthropic", Some(cfg)), None);
}

#[test]
fn tools_must_be_a_list() {
    let e = decode_request(
        &m(json!({"model": "m", "input": "hi", "tools": {"a": 1}})),
        None,
    )
    .unwrap_err();
    assert!(e.0.contains("tools"));
    // null tools means none; non-dict entries are skipped.
    let req = decode_request(
        &m(json!({"model": "m", "input": "hi", "tools": null})),
        None,
    )
    .unwrap();
    assert!(req.tools.is_empty());
    let req = decode_request(
            &m(json!({"model": "m", "input": "hi", "tools": ["junk", {"type": "function", "name": "f"}]})),
            None,
        )
        .unwrap();
    assert_eq!(req.tools.len(), 1);
}

#[test]
fn tool_choice_decode() {
    let dec = |v| {
        decode_request(
            &m(json!({"model": "m", "input": "hi", "tool_choice": v})),
            None,
        )
        .unwrap()
        .tool_choice
    };
    assert_eq!(dec(json!("auto")), Some(ir::ToolChoice::Auto));
    assert_eq!(dec(json!("none")), Some(ir::ToolChoice::None));
    assert_eq!(dec(json!("required")), Some(ir::ToolChoice::Required));
    assert_eq!(
        dec(json!({"type": "function", "name": "f"})),
        Some(ir::ToolChoice::Named("f".into()))
    );
    // A non-string name is coerced like a missing one (AUDIT #184/#186).
    assert_eq!(
        dec(json!({"type": "function", "name": 5})),
        Some(ir::ToolChoice::Named("".into()))
    );
    // Named HOSTED tool choice is preserved, not dropped.
    assert_eq!(
        dec(json!({"type": "web_search"})),
        Some(ir::ToolChoice::Named("web_search".into()))
    );
    // 2025 allowed_tools form: only the mode survives.
    assert_eq!(
        dec(json!({"type": "allowed_tools", "mode": "required"})),
        Some(ir::ToolChoice::Required)
    );
    assert_eq!(
        dec(json!({"type": "allowed_tools", "mode": "auto"})),
        Some(ir::ToolChoice::Auto)
    );
    assert_eq!(dec(json!("junk")), None);
    assert_eq!(dec(json!({"type": 5})), None);
    assert_eq!(dec(json!(null)), None);
}

#[test]
fn gen_params_are_coerced_at_the_boundary() {
    let req = decode_request(
        &m(json!({
            "model": "m", "input": "hi",
            "temperature": 0.5, "top_p": 0.9,
            "max_output_tokens": 4096, "seed": 7, "top_k": 40,
            "stop": ["END", "STOP"], "parallel_tool_calls": false,
            "reasoning": {"effort": "high", "summary": "detailed"},
        })),
        None,
    )
    .unwrap();
    let g = &req.gen_params;
    assert_eq!(g.temperature, Some(0.5));
    assert_eq!(g.top_p, Some(0.9));
    assert_eq!(g.max_tokens, Some(4096));
    assert_eq!(g.seed, Some(7));
    assert_eq!(g.top_k, Some(40));
    assert_eq!(g.stop, vec!["END".to_string(), "STOP".to_string()]);
    assert_eq!(g.parallel_tool_calls, Some(false));
    assert_eq!(g.disable_parallel_tool_use, Some(true));
    assert_eq!(g.reasoning_effort.as_deref(), Some("high"));
    // A bare string stop is ONE sequence (AUDIT #127); junk is dropped
    // (AUDIT #185); a non-int top_k / max_output_tokens is dropped
    // (AUDIT #187/#83).
    let req = decode_request(
        &m(
            json!({"model": "m", "input": "hi", "stop": "END", "top_k": "40",
                       "max_output_tokens": "x", "seed": true, "temperature": "warm",
                       "parallel_tool_calls": 0}),
        ),
        None,
    )
    .unwrap();
    let g = &req.gen_params;
    assert_eq!(g.stop, vec!["END".to_string()]);
    assert_eq!(g.top_k, None);
    assert_eq!(g.max_tokens, None);
    assert_eq!(g.seed, None);
    assert_eq!(g.temperature, None);
    assert_eq!(g.parallel_tool_calls, None);
    assert_eq!(g.disable_parallel_tool_use, None);
    // AUDIT #351: a non-string effort is dropped, not forwarded.
    let req = decode_request(
        &m(json!({"model": "m", "input": "hi", "reasoning": {"effort": ["high"]}})),
        None,
    )
    .unwrap();
    assert_eq!(req.gen_params.reasoning_effort, None);
}

#[test]
fn text_verbosity_and_reasoning_summary_ride_extras() {
    // round 120 (AUDIT #369).
    let req = decode_request(
        &m(json!({"model": "m", "input": "hi",
                       "text": {"verbosity": "low", "format": {"type": "json_object"}}})),
        None,
    )
    .unwrap();
    assert_eq!(req.extras.get("verbosity"), Some(&json!("low")));
    assert!(req.gen_params.response_format.is_some());
    let req = decode_request(
        &m(json!({"model": "m", "input": "hi", "reasoning": {"summary": "detailed"}})),
        None,
    )
    .unwrap();
    assert_eq!(
        req.extras.get("reasoning_summary"),
        Some(&json!("detailed"))
    );
    // A junk verbosity/summary is dropped, not forwarded.
    let req = decode_request(
        &m(json!({"model": "m", "input": "hi",
                       "text": {"verbosity": 5}, "reasoning": {"summary": ""}})),
        None,
    )
    .unwrap();
    assert!(req.extras.get("verbosity").is_none());
    assert!(req.extras.get("reasoning_summary").is_none());
}

#[test]
fn extras_carry_unknown_keys_only() {
    // Unmapped Responses params (prompt_cache_key, store, metadata, ...)
    // ride extras so the openai adapter can forward them upstream.
    let req = decode_request(
        &m(json!({"model": "m", "input": "hi", "prompt_cache_key": "k",
                       "store": false, "metadata": {"a": "b"}})),
        None,
    )
    .unwrap();
    assert_eq!(req.extras.get("prompt_cache_key"), Some(&json!("k")));
    assert_eq!(req.extras.get("store"), Some(&json!(false)));
    assert_eq!(req.extras.get("metadata"), Some(&json!({"a": "b"})));
    // A typed-wrong value is None-dropped (AUDIT #629).
    let req = decode_request(
        &m(json!({"model": "m", "input": "hi",
                       "prompt_cache_key": "k", "metadata": {"a": 1}})),
        None,
    )
    .unwrap();
    assert_eq!(req.extras.get("prompt_cache_key"), Some(&json!("k")));
    assert!(!req.extras.contains_key("metadata"));
    for known in ["model", "input", "tools", "text", "reasoning", "stream"] {
        assert!(
            !req.extras.contains_key(known),
            "{known} must be denylisted"
        );
    }
}

#[test]
fn stream_flag_is_a_wire_bool() {
    // round 213: only `true` and `1` stream.
    for (v, want) in [
        (json!(true), true),
        (json!(1), true),
        (json!("true"), false),
        (json!(0), false),
        (json!(null), false),
    ] {
        let req =
            decode_request(&m(json!({"model": "m", "input": "hi", "stream": v})), None).unwrap();
        assert_eq!(req.stream, want, "{v}");
    }
}

#[test]
fn response_format_decode_guards() {
    let dec = |v| {
        decode_request(&m(json!({"model": "m", "input": "hi", "text": v})), None)
            .unwrap()
            .gen_params
            .response_format
    };
    match dec(json!({"format": {"type": "json_schema", "name": "s",
                                      "schema": {"type": "object"}, "strict": true}}))
    {
        Some(ir::ResponseFormat::JsonSchema { name, strict, .. }) => {
            assert_eq!(name.as_deref(), Some("s"));
            assert_eq!(strict, Some(true));
        }
        other => panic!("expected json_schema, got {other:?}"),
    }
    // A junk schema is coerced (AUDIT #359); junk name/strict dropped
    // (round 213 / AUDIT #184).
    match dec(json!({"format": {"type": "json_schema", "name": 5,
                                     "schema": "oops", "strict": "yes"}}))
    {
        Some(ir::ResponseFormat::JsonSchema {
            json_schema,
            name,
            strict,
        }) => {
            assert_eq!(json_schema.get("type"), Some(&json!("object")));
            assert_eq!(name, None);
            assert_eq!(strict, None);
        }
        other => panic!("expected json_schema, got {other:?}"),
    }
    assert!(matches!(
        dec(json!({"format": {"type": "json_object"}})),
        Some(ir::ResponseFormat::JsonObject)
    ));
    // AUDIT #100: a non-dict format is unset, not a 500.
    assert_eq!(dec(json!({"format": "text"})), None);
    assert_eq!(dec(json!({"format": null})), None);
    assert_eq!(dec(json!("text")), None);
    assert_eq!(dec(json!(null)), None);
}

#[test]
fn item_text_shapes() {
    let t = |v| item_text(&m(json!({"output": v})));
    assert_eq!(t(json!("plain")), "plain");
    assert_eq!(t(json!(null)), "");
    assert_eq!(
        t(json!([{"type": "output_text", "text": "a"},
                     {"type": "text", "text": "b"},
                     {"type": "input_text", "text": "c"},   // not an output block
                     {"text": 7},                          // non-string text
                     "junk"])),
        "a b"
    );
    // A list with no readable text falls back to the JSON dump; any other
    // payload rides as its JSON dump.
    assert_eq!(t(json!([1, 2])), "[1,2]");
    assert_eq!(t(json!({"k": 1})), "{\"k\":1}");
}

#[test]
fn item_images_needs_a_list_output() {
    assert!(item_images(&m(json!({"output": "text"}))).is_empty());
    assert!(item_images(&m(json!({}))).is_empty());
}

// -- encode_response --------------------------------------------------

fn turn(text: &str) -> ir::AssistantTurn {
    ir::AssistantTurn {
        text: text.into(),
        ..Default::default()
    }
}

#[test]
fn encode_response_shape() {
    let mut t = turn("hello");
    t.usage.prompt_tokens = 3;
    t.usage.completion_tokens = 2;
    let out = encode_response(&t, "gpt-4o", "r1");
    assert_eq!(out.get("id"), Some(&json!("resp_r1")));
    assert_eq!(out.get("object"), Some(&json!("response")));
    assert!(
        out.get("created_at").is_some(),
        "sync path stamps created_at"
    );
    assert_eq!(out.get("status"), Some(&json!("completed")));
    assert_eq!(out.get("model"), Some(&json!("gpt-4o")));
    let output = out.get("output").unwrap().as_array().unwrap();
    assert_eq!(output.len(), 1);
    assert_eq!(output[0].get("type"), Some(&json!("message")));
    assert_eq!(output[0].get("id"), Some(&json!("msg_r1")));
    assert_eq!(output[0]["content"][0]["text"], "hello");
    assert_eq!(
        out.get("usage"),
        Some(&json!({
            "input_tokens": 3, "output_tokens": 2, "total_tokens": 5,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens_details": {"reasoning_tokens": 0},
        }))
    );
    assert!(out.get("incomplete_details").is_none());
}

#[test]
fn sync_item_ids_follow_one_counter() {
    // One counter across thinking/message/tool items: a function_call's
    // item id depends on how many items preceded it (AUDIT #356's sync
    // half is the reference shape).
    let mut t = turn("hello");
    t.thinking = vec![ir::ThinkingPart {
        text: "plan".into(),
        ..Default::default()
    }];
    t.tool_calls = vec![ir::ToolUsePart::new("call_abc", "f", Map::new())];
    let out = encode_response(&t, "m", "r1");
    let output = out.get("output").unwrap().as_array().unwrap();
    let ids: Vec<&str> = output
        .iter()
        .map(|i| i.get("id").and_then(Value::as_str).unwrap())
        .collect();
    assert_eq!(ids, vec!["rs_r1_0", "msg_r1", "fc_r1_2"]);
    assert_eq!(output[2].get("call_id"), Some(&json!("call_abc")));
    assert_eq!(output[2].get("arguments"), Some(&json!("{}")));
}

#[test]
fn reasoning_only_turn_emits_no_empty_message() {
    // round 213 (AUDIT #611): a reasoning-only sync turn carries no
    // placeholder message.
    let mut t = turn("");
    t.thinking = vec![ir::ThinkingPart {
        text: "plan".into(),
        ..Default::default()
    }];
    let out = encode_response(&t, "m", "r");
    let types: Vec<&str> = out
        .get("output")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, vec!["reasoning"]);
    // With text, the message rides along.
    let mut t = turn("answer");
    t.thinking = vec![ir::ThinkingPart {
        text: "plan".into(),
        ..Default::default()
    }];
    let out = encode_response(&t, "m", "r");
    let types: Vec<&str> = out
        .get("output")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, vec!["reasoning", "message"]);
    // Empty turn: an (empty) message — the client needs output to read.
    let out = encode_response(&turn(""), "m", "r");
    let types: Vec<&str> = out
        .get("output")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, vec!["message"]);
    // Tool-only turn: the function_call item, no message.
    let mut t = turn("");
    t.tool_calls = vec![ir::ToolUsePart::new("c1", "f", Map::new())];
    let out = encode_response(&t, "m", "r");
    let types: Vec<&str> = out
        .get("output")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, vec!["function_call"]);
}

#[test]
fn refusal_becomes_its_own_content_part() {
    // round 214 (AUDIT #618).
    let mut t = turn("no");
    t.refusal = Some("no".into());
    let out = encode_response(&t, "m", "r");
    let msg = out
        .get("output")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "message")
        .unwrap();
    assert_eq!(
        msg.get("content"),
        Some(&json!([{"type": "refusal", "refusal": "no"}]))
    );
    // When text and refusal differ, both ride.
    let mut t = turn("partial");
    t.refusal = Some("can't finish".into());
    let out = encode_response(&t, "m", "r");
    let msg = out
        .get("output")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "message")
        .unwrap();
    let content = msg.get("content").unwrap().as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[1].get("type"), Some(&json!("refusal")));
}

#[test]
fn stop_sequence_and_logprobs_reach_the_caller() {
    // round 164 (AUDIT #497/#326).
    let mut t = turn("a");
    t.stop_reason = ir::StopReason::StopSequence;
    t.stop_sequence = Some("END".into());
    let out = encode_response(&t, "m", "req-164");
    assert_eq!(out.get("stop_sequence"), Some(&json!("END")));
    // No sequence: no key.
    let out = encode_response(&turn("a"), "m", "r");
    assert!(!out.contains_key("stop_sequence"));
    // logprobs: None means absent; an empty dict is emitted verbatim.
    let mut t = turn("a");
    t.logprobs = Some(m(json!({"content": [{"token": "a"}]})));
    let out = encode_response(&t, "m", "r");
    assert_eq!(
        out.get("logprobs"),
        Some(&json!({"content": [{"token": "a"}]}))
    );
    let out = encode_response(&turn("a"), "m", "r");
    assert!(!out.contains_key("logprobs"));
}

#[test]
fn usage_rebase_conventions() {
    // round 213: None — emit verbatim; Some(false) (Anthropic-shaped
    // upstream) — cached is added into the inclusive total.
    let mut t = turn("x");
    t.usage.prompt_tokens = 120;
    t.usage.completion_tokens = 5;
    t.usage.cached_tokens = 100;
    t.usage.cached_in_prompt = None;
    let out = encode_response(&t, "m", "r");
    assert_eq!(out["usage"]["input_tokens"], 120);
    assert_eq!(out["usage"]["input_tokens_details"]["cached_tokens"], 100);
    t.usage.cached_in_prompt = Some(false);
    let out = encode_response(&t, "m", "r");
    assert_eq!(out["usage"]["input_tokens"], 220);
    t.usage.prompt_tokens = 140;
    t.usage.cached_in_prompt = Some(true);
    let out = encode_response(&t, "m", "r");
    assert_eq!(out["usage"]["input_tokens"], 140);
}

#[test]
fn incomplete_reason_table() {
    // round 162 (AUDIT #358): context overflow / paused turn / length /
    // content_filter are all incomplete; a normal stop is completed.
    for (stop, detail) in [
        ("length", "max_output_tokens"),
        ("content_filter", "content_filter"),
        ("context_window_exceeded", "max_output_tokens"),
        ("pause_turn", "pause_turn"),
    ] {
        let resp = response_obj("m", "r1", stop, Vec::new(), Value::Null, None);
        assert_eq!(resp.get("status"), Some(&json!("incomplete")), "{stop}");
        assert_eq!(
            resp.get("incomplete_details"),
            Some(&json!({"reason": detail})),
            "{stop}"
        );
    }
    let resp = response_obj("m", "r1", "stop", Vec::new(), Value::Null, None);
    assert_eq!(resp.get("status"), Some(&json!("completed")));
    assert!(!resp.contains_key("incomplete_details"));
    // Key order: id, object, [created_at], status, model, output, usage.
    let resp = response_obj("m", "r1", "stop", Vec::new(), empty_obj(), Some(5));
    let keys: Vec<&str> = resp.keys().map(|k| k.as_str()).collect();
    assert_eq!(
        keys,
        vec![
            "id",
            "object",
            "created_at",
            "status",
            "model",
            "output",
            "usage"
        ]
    );
}

#[test]
fn hosted_tool_calls_render_as_hosted_items() {
    // round 196 I2: the sync encoder re-emits the same hosted item keyed
    // off the builtin flag (AUDIT #156), not a phantom function call.
    let mut t = turn("");
    let mut web = ir::ToolUsePart::new("ws_1", "web_search", Map::new());
    web.args.insert("query".into(), json!("wiwi proxy"));
    web.builtin = Some("web_search".into());
    web.block_type = ir::ToolUseBlockType::ServerToolUse;
    let mut ts = ir::ToolUsePart::new("ts_1", "tool_search_bm25", Map::new());
    ts.args.insert("query".into(), json!("weather"));
    ts.builtin = Some("tool_search_bm25".into());
    t.tool_calls = vec![web, ts];
    let out = encode_response(&t, "gpt-x", "r196");
    let output = out.get("output").unwrap().as_array().unwrap();
    assert_eq!(output.len(), 2);
    assert_eq!(output[0].get("type"), Some(&json!("web_search_call")));
    assert_eq!(output[0]["action"]["query"], "wiwi proxy");
    assert_eq!(output[1].get("type"), Some(&json!("tool_search_call")));
    assert_eq!(output[1]["arguments"]["query"], "weather");
}

#[test]
fn reasoning_item_builder_only_grows_a_blob_when_present() {
    // round 162 (AUDIT #355).
    let item = reasoning_item("plan", "req1", 0, Some("BLOB-123"));
    assert_eq!(item.get("encrypted_content"), Some(&json!("BLOB-123")));
    let item = reasoning_item("plan", "req1", 0, None);
    assert!(!item.contains_key("encrypted_content"));
    assert_eq!(item.get("id"), Some(&json!("rs_req1_0")));
    assert_eq!(item["summary"][0]["type"], "summary_text");
}

#[test]
fn error_body_shape() {
    let out = error_body(429, "rate_limit_error", "Slow down");
    assert_eq!(
        out.get("error"),
        Some(&json!({"message": "Slow down", "type": "rate_limit_error",
                          "code": "rate_limit_error", "param": null}))
    );
}

// -- stream encoder: text / reasoning ---------------------------------

#[test]
fn created_frame_shape() {
    let mut enc = ResponsesStreamEncoder::new("gpt-4o", "r1");
    let raw = enc.feed(&start());
    let ev = &events(&raw)[0];
    assert_eq!(ev.get("type"), Some(&json!("response.created")));
    assert_eq!(ev.get("sequence_number"), Some(&json!(0)));
    let resp = ev.get("response").unwrap();
    assert_eq!(resp.get("id"), Some(&json!("resp_r1")));
    assert_eq!(resp.get("object"), Some(&json!("response")));
    assert_eq!(resp.get("status"), Some(&json!("in_progress")));
    assert_eq!(resp.get("model"), Some(&json!("gpt-4o")));
    assert_eq!(resp.get("output"), Some(&json!([])));
}

#[test]
fn output_index_increments_per_item() {
    // round 2 (M5): distinct output_index per item.
    let mut enc = ResponsesStreamEncoder::new("m", "abc");
    let mut raw = Vec::new();
    for d in [
        start(),
        td("hi"),
        close(0),
        open(0, "c1", "f"),
        args(0, "{}"),
        close(0),
    ] {
        raw.extend_from_slice(&enc.feed(&d));
    }
    let added: Vec<i64> = events(&raw)
        .into_iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("response.output_item.added"))
        .map(|e| e.get("output_index").and_then(Value::as_i64).unwrap())
        .collect();
    assert_eq!(added, vec![0, 1]);
}

#[test]
fn message_stream_lifecycle() {
    let mut enc = ResponsesStreamEncoder::new("m", "r1");
    let mut raw = Vec::new();
    for d in [
        start(),
        td("he"),
        td("llo"),
        finish(ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ] {
        raw.extend_from_slice(&enc.feed(&d));
    }
    raw.extend_from_slice(&enc.completed());
    let types = ev_types(&raw);
    assert_eq!(types[0], "response.created");
    assert_eq!(types[1], "response.output_item.added");
    assert_eq!(types[2], "response.content_part.added");
    assert_eq!(types[3], "response.output_text.delta");
    assert_eq!(types[4], "response.output_text.delta"); // one per chunk
    assert_eq!(types[5], "response.output_text.done");
    assert_eq!(types[6], "response.content_part.done");
    assert_eq!(types[7], "response.output_item.done");
    assert_eq!(types[8], "response.completed");
    // The message item accumulates: one delta per chunk, one done.
    let deltas: Vec<String> = events(&raw)
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("response.output_text.delta"))
        .map(|e| e.get("delta").and_then(Value::as_str).unwrap().to_string())
        .collect();
    assert_eq!(deltas, vec!["he", "llo"]);
    // text_buf is a LIST of pieces joined once at close (round 10).
    let text: String = enc.text_buf.concat();
    assert_eq!(text, "hello");
}

#[test]
fn thinking_stream_emits_reasoning_item_with_blob() {
    // round 162 (AUDIT #355): the blob rides on the emitted item.
    let mut enc = ResponsesStreamEncoder::new("m", "r1");
    let mut raw = Vec::new();
    for d in [
        start(),
        th_blob("hmm", "BLOB"),
        finish(ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ] {
        raw.extend_from_slice(&enc.feed(&d));
    }
    raw.extend_from_slice(&enc.completed());
    let blob = String::from_utf8(raw.clone()).unwrap();
    assert!(blob.contains("response.reasoning_summary_text.delta"));
    assert!(blob.contains("BLOB"));
    let done = events(&raw)
        .into_iter()
        .find(|e| e.get("type").and_then(Value::as_str) == Some("response.output_item.done"))
        .unwrap();
    assert_eq!(done["item"]["type"], "reasoning");
    assert_eq!(done["item"]["encrypted_content"], "BLOB");
}

#[test]
fn blob_only_thinking_opens_the_item_without_a_delta() {
    let mut enc = ResponsesStreamEncoder::new("m", "r1");
    let mut raw = enc.feed(&start());
    raw.extend_from_slice(&enc.feed(&th_blob("", "ONLY")));
    let types = ev_types(&raw);
    assert_eq!(
        types,
        vec!["response.created", "response.output_item.added"]
    );
    // A signature-only delta (no text, no blob) has no representation.
    let raw2 = enc.feed(&IRStreamDelta::ThinkingDelta(ThinkingDelta {
        text: String::new(),
        signature: Some("SIG".into()),
        ..Default::default()
    }));
    assert!(raw2.is_empty());
}

// -- stream encoder: tool calls ----------------------------------------

#[test]
fn tool_call_lifecycle_and_colons() {
    // test_bugfix_round5: colons in tool name/ID must not break anything.
    let mut enc = ResponsesStreamEncoder::new("model", "req123");
    let mut raw = Vec::new();
    for d in [
        start(),
        open(0, "call_abc", "search:web"),
        args(0, r#"{"q":"test"}"#),
        close(0),
    ] {
        raw.extend_from_slice(&enc.feed(&d));
    }
    let text = String::from_utf8(raw.clone()).unwrap();
    assert!(text.contains("search:web"));
    let evs = events(&raw);
    let added = evs
        .iter()
        .find(|e| e["type"] == "response.output_item.added")
        .unwrap();
    assert_eq!(added["item"]["type"], "function_call");
    assert_eq!(added["item"]["arguments"], "");
    let argd = evs
        .iter()
        .find(|e| e["type"] == "response.function_call_arguments.delta")
        .unwrap();
    assert_eq!(argd["delta"], r#"{"q":"test"}"#);
    let done = evs
        .iter()
        .find(|e| e["type"] == "response.function_call_arguments.done")
        .unwrap();
    assert_eq!(done["arguments"], r#"{"q":"test"}"#);
    let item_done = evs
        .iter()
        .find(|e| e["type"] == "response.output_item.done")
        .unwrap();
    assert_eq!(item_done["item"]["name"], "search:web");
    assert_eq!(item_done["item"]["call_id"], "call_abc");
    // The streamed id keys on the OUTPUT INDEX (fc_<req>_<output_index>).
    assert_eq!(item_done["item"]["id"], "fc_req123_0");
    // An id with colons is preserved.
    let mut enc2 = ResponsesStreamEncoder::new("model", "req456");
    enc2.feed(&start());
    enc2.feed(&open(2, "my:id:1", "tool:with:colons"));
    enc2.feed(&args(2, r#"{"x":1}"#));
    let chunk = enc2.feed(&close(2));
    let text = String::from_utf8(chunk).unwrap();
    assert!(text.contains("tool:with:colons"));
    assert!(text.contains("my:id:1"));
}

#[test]
fn args_buf_is_a_list_of_fragments_per_encoder() {
    // round 182 W6 + test_bugfix_round5: per-index fragment lists, joined
    // once at close (never quadratic string +=).
    let fragments = [r#"{"a""#, r#": 1, "b""#, r#": [1, 2, 3]}"#];
    let mut enc = ResponsesStreamEncoder::new("gpt-5", "req1");
    enc.feed(&start());
    enc.feed(&open(0, "call_1", "f"));
    for frag in fragments {
        enc.feed(&args(0, frag));
    }
    assert_eq!(enc.tools.get(&0).unwrap().args, fragments);
    // Two encoders never share state.
    let mut enc2 = ResponsesStreamEncoder::new("m", "r2");
    enc2.feed(&start());
    assert!(enc2.tools.is_empty());
    let raw = enc.feed(&close(0));
    let done = events(&raw)
        .into_iter()
        .find(|e| e.get("type").and_then(Value::as_str) == Some("response.output_item.done"))
        .unwrap();
    let parsed: Map<String, Value> =
        serde_json::from_str(done["item"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(parsed.get("a"), Some(&json!(1)));
    assert_eq!(parsed.get("b"), Some(&json!([1, 2, 3])));
}

#[test]
fn repeat_open_supersedes_and_completes_both_items() {
    // round 176: the superseded item gets its output_item.done.
    let mut enc = ResponsesStreamEncoder::new("m", "r");
    let mut raw = Vec::new();
    for d in [
        start(),
        open(0, "a", "f1"),
        args(0, r#"{"x":1}"#),
        open(0, "b", "f2"), // index reuse supersedes the first call
        args(0, r#"{"y":2}"#),
        close(0),
        IRStreamDelta::StreamEnd,
    ] {
        raw.extend_from_slice(&enc.feed(&d));
    }
    let evs = events(&raw);
    let added: Vec<&str> = evs
        .iter()
        .filter(|e| e["type"] == "response.output_item.added")
        .map(|e| e["item"]["id"].as_str().unwrap())
        .collect();
    let done: Vec<&str> = evs
        .iter()
        .filter(|e| e["type"] == "response.output_item.done")
        .map(|e| e["item"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(added.len(), 2);
    assert_eq!(done.len(), 2, "{added:?} added, {done:?} done");
    assert_eq!(added, done);
}

#[test]
fn args_delta_for_unknown_index_is_dropped() {
    // The IR contract forbids an ArgsDelta without an Open; the encoder
    // drops the fragment rather than synthesizing a colliding entry.
    let mut enc = ResponsesStreamEncoder::new("m", "r");
    enc.feed(&start());
    let raw = enc.feed(&args(3, "{\"a\":"));
    assert!(raw.is_empty());
    assert!(enc.tools.is_empty());
}

// -- stream encoder: deferred content (AUDIT #367 family) --------------

#[test]
fn deferred_text_around_a_tool_call() {
    // round 120 (AUDIT #367): text arriving while a tool item is open is
    // buffered and flushed as its own item, in arrival order.
    let mut enc = ResponsesStreamEncoder::new("m", "r1");
    let mut raw = Vec::new();
    for d in [
        start(),
        td("BEFORE"),
        open(0, "c1", "f"),
        td("DURING"),
        args(0, "{}"),
        close(0),
        td("AFTER"),
        finish(ir::StopReason::ToolCall),
        IRStreamDelta::StreamEnd,
    ] {
        raw.extend_from_slice(&enc.feed(&d));
    }
    let deltas: Vec<String> = events(&raw)
        .iter()
        .filter(|e| e["type"] == "response.output_text.delta")
        .map(|e| e["delta"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(deltas, vec!["BEFORE", "DURING", "AFTER"]);
}

#[test]
fn deferred_thinking_around_a_tool_call() {
    // round 120: ThinkingDelta during an open tool is buffered, not lost.
    let mut enc = ResponsesStreamEncoder::new("m", "r1");
    let mut raw = Vec::new();
    for d in [
        start(),
        th("PLAN-A"),
        open(0, "c1", "f"),
        th("PLAN-B"),
        args(0, "{}"),
        close(0),
        finish(ir::StopReason::ToolCall),
        IRStreamDelta::StreamEnd,
    ] {
        raw.extend_from_slice(&enc.feed(&d));
    }
    let text = String::from_utf8(raw.clone()).unwrap();
    assert!(text.contains("PLAN-B"), "interleaved thinking lost");
}

#[test]
fn deferred_text_waits_for_parallel_sibling() {
    // round 120/round 200: a message item must not land between two open
    // tools' done events.
    let mut enc = ResponsesStreamEncoder::new("m", "r1");
    let mut raw = Vec::new();
    for d in [
        start(),
        open(0, "c0", "f0"),
        open(1, "c1", "f1"),
        td("MID"),
        close(0),
        close(1),
        IRStreamDelta::StreamEnd,
    ] {
        raw.extend_from_slice(&enc.feed(&d));
    }
    let done: Vec<String> = events(&raw)
        .iter()
        .filter(|e| e["type"] == "response.output_item.done")
        .map(|e| e["item"]["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(done, vec!["function_call", "function_call", "message"]);
    // Text arriving after one sibling closed but with another still open
    // also waits (round 200).
    let mut enc = ResponsesStreamEncoder::new("m", "r200");
    let mut raw = Vec::new();
    for d in [
        start(),
        open(0, "a", "alpha"),
        open(1, "b", "beta"),
        close(1),
        td("after"),
    ] {
        raw.extend_from_slice(&enc.feed(&d));
    }
    assert!(!raw.windows(6).any(|w| w == b"after"));
    assert_eq!(enc.item_open, Some("tool"));
}

#[test]
fn stream_end_closes_last_tool_before_message_done() {
    // round 200 (AUDIT #589): StreamEnd closes the remaining sibling
    // before flushing the deferred message.
    let mut enc = ResponsesStreamEncoder::new("m", "r200");
    let mut raw = Vec::new();
    for d in [
        start(),
        open(0, "a", "alpha"),
        open(1, "b", "beta"),
        close(1),
        td("after-current-close"),
        args(0, r#"{"a":1}"#),
        IRStreamDelta::StreamEnd,
    ] {
        raw.extend_from_slice(&enc.feed(&d));
    }
    let done: Vec<(i64, String)> = events(&raw)
        .into_iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("response.output_item.done"))
        .map(|e| {
            (
                e.get("output_index").and_then(Value::as_i64).unwrap(),
                e.get("item")
                    .unwrap()
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap()
                    .to_string(),
            )
        })
        .collect();
    let indexes: Vec<i64> = done.iter().map(|(i, _)| *i).collect();
    assert_eq!(indexes, vec![1, 0, 2]);
    assert_eq!(done.last().unwrap().1, "message");
    assert_eq!(enc.item_open, None);
}

#[test]
fn deferred_text_coalesces_adjacent_chunks() {
    // round 154 (AUDIT #375): same-kind runs coalesce into ONE item.
    let raw = run(&[start(), open(0, "c1", "fn"), td("AAA"), td("BBB"), close(0)]);
    let msgs: Vec<String> = events(&raw)
        .into_iter()
        .filter(|e| {
            e.get("type").and_then(Value::as_str) == Some("response.output_item.done")
                && e["item"]["type"] == "message"
        })
        .map(|e| {
            e["item"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(msgs, vec!["AAABBB"]);
}

#[test]
fn deferred_kind_change_splits_items_with_unique_ids() {
    // round 154: text→thinking is two items; ids must never repeat.
    let raw = run(&[
        start(),
        open(0, "c1", "fn"),
        td("AAA"),
        th("TTT"),
        td("BBB"),
        close(0),
    ]);
    let done_items: Vec<Value> = events(&raw)
        .into_iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("response.output_item.done"))
        .map(|e| e.get("item").unwrap().clone())
        .collect();
    let msgs: Vec<&str> = done_items
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("message"))
        .map(|i| i["content"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(msgs, vec!["AAA", "BBB"]);
    assert_eq!(
        done_items
            .iter()
            .filter(|i| i["type"] == "reasoning")
            .count(),
        1
    );
    let ids: Vec<&str> = done_items
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    let unique: std::collections::HashSet<&str> = ids.iter().copied().collect();
    assert_eq!(
        ids.len(),
        unique.len(),
        "duplicate output item ids: {ids:?}"
    );
    // The added and done ids agree (an item that never closes is a
    // truncated call from the client's point of view).
    let added: Vec<String> = events(&raw)
        .into_iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("response.output_item.added"))
        .map(|e| e["item"]["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(added, ids.iter().map(|s| s.to_string()).collect::<Vec<_>>());
}

#[test]
fn deferred_content_reaches_completed_output() {
    // round 120: flushed items ride the terminal output array, and the
    // deferred text arrives as an output_text.delta clients can render.
    let raw = run(&[
        start(),
        open(0, "c0", "f"),
        th("WHY"),
        td("SAY"),
        close(0),
        finish(ir::StopReason::ToolCall),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        IRStreamDelta::StreamEnd,
    ]);
    let deltas: Vec<String> = events(&raw)
        .iter()
        .filter(|e| e["type"] == "response.output_text.delta")
        .map(|e| e["delta"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(deltas, vec!["SAY"]);
    let completed = events(&raw)
        .into_iter()
        .find(|e| e.get("type").and_then(Value::as_str) == Some("response.completed"))
        .unwrap();
    let kinds: Vec<&str> = completed["response"]["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["function_call", "reasoning", "message"]);
}

#[test]
fn defer_cap_keeps_the_newest_content() {
    // round 154 (AUDIT #376): an oversized chunk is trimmed to its newest
    // tail, never dropped whole, and never empties prior content.
    let cap = MAX_DEFERRED_CHARS;
    let mut enc = ResponsesStreamEncoder::new("m", "R");
    enc.defer("text", &"Z".repeat(cap + 5000), None);
    assert_eq!(enc.deferred_chars, cap);
    let retained: String = enc.deferred.iter().map(|e| e.text.clone()).collect();
    assert_eq!(retained.len(), cap);
    assert_eq!(retained, "Z".repeat(cap));

    let mut enc = ResponsesStreamEncoder::new("m", "R");
    enc.defer("text", "KEEP", None);
    enc.defer("text", &"Y".repeat(cap + 10), None);
    assert!(
        !enc.deferred.is_empty(),
        "oversized chunk emptied the buffer"
    );
    assert_eq!(enc.deferred_chars, cap);
    let joined: String = enc.deferred.iter().map(|e| e.text.clone()).collect();
    assert_eq!(
        joined,
        "Y".repeat(cap),
        "newest content must win inside the cap"
    );

    // Normal eviction is from the head, and the boundary entry keeps its
    // tail.
    let mut enc = ResponsesStreamEncoder::new("m", "R");
    enc.defer("text", &"A".repeat(cap), None);
    enc.defer("text", "B", None);
    assert_eq!(enc.deferred_chars, cap);
    let joined: String = enc.deferred.iter().map(|e| e.text.clone()).collect();
    assert_eq!(joined, format!("{}B", "A".repeat(cap - 1)));

    // Invariant across assorted chunk sizes.
    let mut enc = ResponsesStreamEncoder::new("m", "R");
    for n in [10, cap / 2, cap + 1, 3, cap * 2] {
        enc.defer("text", &"x".repeat(n), None);
        assert!(enc.deferred_chars <= cap, "cap exceeded at n={n}");
        assert_eq!(
            enc.deferred_chars,
            enc.deferred
                .iter()
                .map(|e| e.text.chars().count())
                .sum::<usize>()
        );
    }
}

// -- stream encoder: hosted builtin calls ------------------------------

#[test]
fn builtin_close_flushes_deferred_text() {
    // round 154 (AUDIT #374): text written while a hosted tool call is
    // open reaches the client.
    let raw = run(&[
        start(),
        open_builtin(0, "w1", "web_search", "web_search"),
        td("SEARCHING"),
        args(0, r#"{"query": "x"}"#),
        close(0),
    ]);
    let text = String::from_utf8(raw.clone()).unwrap();
    assert!(
        text.contains("SEARCHING"),
        "deferred text dropped on the builtin close path"
    );
    let msgs: Vec<String> = events(&raw)
        .into_iter()
        .filter(|e| {
            e.get("type").and_then(Value::as_str) == Some("response.output_item.done")
                && e["item"]["type"] == "message"
        })
        .map(|e| {
            e["item"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(msgs, vec!["SEARCHING"]);
}

#[test]
fn builtin_flush_waits_for_parallel_sibling() {
    // round 154: with a second tool still open the flush must wait.
    let mut enc = ResponsesStreamEncoder::new("m", "R");
    let mut out = Vec::new();
    for d in [
        start(),
        open_builtin(0, "w1", "web_search", "web_search"),
        open(1, "c1", "fn"),
        td("NARRATIVE"),
    ] {
        out.extend_from_slice(&enc.feed(&d));
    }
    out.extend_from_slice(&enc.feed(&close(0)));
    assert!(
        !out.windows(9).any(|w| w == b"NARRATIVE"),
        "flushed while a sibling was open"
    );
    out.extend_from_slice(&enc.feed(&close(1)));
    assert!(
        out.windows(9).any(|w| w == b"NARRATIVE"),
        "never flushed after the last close"
    );
}

#[test]
fn hosted_tool_search_uses_one_id_in_added_and_done() {
    // round 182 (W5): the done half used to mint ws_ where the added half
    // minted ts_ — two items where the server had one.
    let mut enc = ResponsesStreamEncoder::new("gpt-5", "req1");
    let mut raw = Vec::new();
    for d in [
        start(),
        open_builtin(0, "", "tool_search", "tool_search_bm25"),
        args(0, r#"{"query":"rust"}"#),
        close(0),
    ] {
        raw.extend_from_slice(&enc.feed(&d));
    }
    let evs = events(&raw);
    let added = evs
        .iter()
        .find(|e| e["type"] == "response.output_item.added")
        .unwrap();
    let done = evs
        .iter()
        .find(|e| e["type"] == "response.output_item.done")
        .unwrap();
    assert_eq!(added["item"]["id"], "ts_req1_0");
    assert_eq!(done["item"]["id"], "ts_req1_0");
    assert_eq!(added["item"]["type"], "tool_search_call");
    assert_eq!(done["item"]["type"], "tool_search_call");
    // The query was extracted from the accumulated raw argument string.
    assert_eq!(done["item"]["arguments"]["query"], "rust");
    // No arguments frame referenced a phantom fc_ item.
    assert!(!raw.windows(5).any(|w| w == b"fc_re"));
}

#[test]
fn web_search_hosted_stream_round_trip() {
    // round 196: a hosted search turn re-encodes as its own item type.
    let raw = run(&[
        start(),
        open_builtin(0, "ws_1", "web_search", "web_search"),
        args(0, r#"{"query": "wiwi proxy"}"#),
        close(0),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        finish(ir::StopReason::ToolCall),
        IRStreamDelta::StreamEnd,
    ]);
    let text = String::from_utf8(raw.clone()).unwrap();
    assert!(text.contains("web_search_call"));
    assert!(text.contains("wiwi proxy"));
    let done = events(&raw)
        .into_iter()
        .find(|e| e["type"] == "response.output_item.done")
        .unwrap();
    assert_eq!(done["item"]["id"], "ws_1");
    assert_eq!(done["item"]["action"]["query"], "wiwi proxy");
}

#[test]
fn deferred_blob_only_thinking_survives_the_flush() {
    // round 172 (AUDIT #355's interleave hole): no text at all, the blob
    // alone must still open a reasoning item when flushed.
    let raw = run(&[
        start(),
        open(0, "c1", "get"),
        th_blob("", "ONLYBLOB"),
        close(0),
        finish(ir::StopReason::ToolCall),
    ]);
    let text = String::from_utf8(raw.clone()).unwrap();
    assert!(text.contains("ONLYBLOB"));
}

// -- stream encoder: terminal frames ------------------------------------

#[test]
fn terminal_output_array_is_in_output_index_order() {
    // round 162 (AUDIT #357): parallel closes may arrive in any order;
    // the terminal output array follows the added order, not close order.
    let mut enc = ResponsesStreamEncoder::new("m", "r2");
    let mut raw = Vec::new();
    for d in [
        start(),
        open(0, "c1", "f1"),
        open(1, "c2", "f2"),
        args(0, "{}"),
        args(1, "{}"),
        close(1), // closed FIRST
        close(0),
        IRStreamDelta::UsageFinal(UsageFinal::default()),
        finish(ir::StopReason::ToolCall),
        IRStreamDelta::StreamEnd,
    ] {
        raw.extend_from_slice(&enc.feed(&d));
    }
    let added: Vec<String> = events(&raw)
        .into_iter()
        .filter(|e| e["type"] == "response.output_item.added")
        .map(|e| e["item"]["id"].as_str().unwrap().to_string())
        .collect();
    let terminal: Vec<String> = enc
        .output
        .iter()
        .map(|i| i.get("id").and_then(Value::as_str).unwrap().to_string())
        .collect();
    assert_eq!(terminal, added);
    assert_eq!(added, vec!["fc_r2_0", "fc_r2_1"]);
}

#[test]
fn terminal_event_matches_its_own_payload() {
    // round 158 (AUDIT #477): the event type and the payload's status are
    // the same fact — a content-filtered turn is response.incomplete.
    for (stop, event, status) in [
        (
            ir::StopReason::ContentFilter,
            "response.incomplete",
            "incomplete",
        ),
        (ir::StopReason::Length, "response.incomplete", "incomplete"),
        (
            ir::StopReason::PauseTurn,
            "response.incomplete",
            "incomplete",
        ),
        (
            ir::StopReason::ContextWindowExceeded,
            "response.incomplete",
            "incomplete",
        ),
        (ir::StopReason::Stop, "response.completed", "completed"),
    ] {
        let mut enc = ResponsesStreamEncoder::new("gpt-4o", "r1");
        let mut blob = Vec::new();
        for d in [
            start(),
            td("part"),
            IRStreamDelta::UsageFinal(UsageFinal {
                prompt: 1,
                output: 1,
                ..Default::default()
            }),
            finish(stop),
        ] {
            blob.extend_from_slice(&enc.feed(&d));
        }
        blob.extend_from_slice(&enc.completed());
        let text = String::from_utf8(blob).unwrap();
        assert!(
            text.contains(event),
            "expected {event} for {stop:?}: {text}"
        );
        assert!(text
            .replace(' ', "")
            .contains(&format!("\"status\":\"{status}\"")));
        let other = if event == "response.incomplete" {
            "response.completed"
        } else {
            "response.incomplete"
        };
        assert!(
            !text.contains(other),
            "{other} must not appear for {stop:?}"
        );
    }
}

#[test]
fn completed_is_emitted_exactly_once() {
    // test_audit_fixes: exactly one terminal event per stream.
    let mut enc = ResponsesStreamEncoder::new("m", "abc");
    let mut blob = Vec::new();
    for d in [
        start(),
        td("hi"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 3,
            output: 1,
            ..Default::default()
        }),
        finish(ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ] {
        blob.extend_from_slice(&enc.feed(&d));
    }
    blob.extend_from_slice(&enc.completed());
    let text = String::from_utf8(blob).unwrap();
    assert_eq!(text.matches("response.completed").count(), 1);
}

#[test]
fn stream_error_frame_carries_the_classification_and_closes_items() {
    // round 158 (AUDIT #478): a mid-stream failure says what it is, and
    // every open item is closed first (AUDIT #111).
    let mut enc = ResponsesStreamEncoder::new("gpt-4o", "r1");
    enc.feed(&start());
    enc.feed(&open(0, "c1", "f"));
    enc.feed(&args(0, "{\"a\""));
    let frame = enc.feed(&IRStreamDelta::StreamError(StreamError {
        message: "Overloaded".into(),
        kind: "status".into(),
        status: Some(529),
        etype: Some("overloaded_error".into()),
    }));
    let text = String::from_utf8(frame.clone()).unwrap();
    assert!(text.contains("overloaded_error"), "{text}");
    assert!(!text.contains("api_error"), "{text}");
    // The open tool got its done event before the failure.
    let types = ev_types(&frame);
    assert_eq!(
        types,
        vec![
            "response.function_call_arguments.done",
            "response.output_item.done",
            "response.failed",
        ]
    );
    let failed = events(&frame)
        .into_iter()
        .find(|e| e["type"] == "response.failed")
        .unwrap();
    assert_eq!(failed["response"]["status"], "failed");
    assert_eq!(failed["response"]["error"]["code"], "overloaded_error");
    assert_eq!(failed["response"]["error"]["message"], "Overloaded");
    // A plain 429 mid-stream is classified too (no etype).
    let mut enc = ResponsesStreamEncoder::new("m", "r");
    enc.feed(&start());
    let frame = enc.feed(&IRStreamDelta::StreamError(StreamError {
        message: "Slow".into(),
        kind: "status".into(),
        status: Some(429),
        ..Default::default()
    }));
    assert!(String::from_utf8_lossy(&frame).contains("rate_limit_error"));
}

#[test]
fn usage_is_buffered_last_write_wins() {
    // The streaming contract: UsageFinal may repeat and may precede the
    // last content delta — the terminal frame carries the last one.
    let raw = run(&[
        start(),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 10,
            output: 2,
            ..Default::default()
        }),
        td("x"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 12,
            output: 4,
            ..Default::default()
        }),
        finish(ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ]);
    let completed = events(&raw)
        .into_iter()
        .find(|e| e.get("type").and_then(Value::as_str) == Some("response.completed"))
        .unwrap();
    assert_eq!(completed["response"]["usage"]["input_tokens"], 12);
    assert_eq!(completed["response"]["usage"]["output_tokens"], 4);
    assert_eq!(completed["response"]["usage"]["total_tokens"], 16);
}

#[test]
fn stream_usage_convention_is_rebased_like_the_sync_twin() {
    // round 213: None → verbatim; Some(false) → cached added in.
    let mk = |cip: Option<bool>| {
        run(&[
            start(),
            IRStreamDelta::UsageFinal(UsageFinal {
                prompt: 120,
                cached: 100,
                output: 5,
                cached_in_prompt: cip,
                ..Default::default()
            }),
            finish(ir::StopReason::Stop),
            IRStreamDelta::StreamEnd,
        ])
    };
    let flat = |raw: Vec<u8>| String::from_utf8(raw.clone()).unwrap().replace(' ', "");
    assert!(flat(mk(None)).contains("\"input_tokens\":120"));
    assert!(flat(mk(Some(false))).contains("\"input_tokens\":220"));
    assert!(flat(mk(Some(true))).contains("\"input_tokens\":120"));
}

#[test]
fn logprobs_merge_across_frames_and_absent_means_no_field() {
    // round 213: frames MERGE; round 172: no logprobs → no phantom field.
    let raw = run(&[
        start(),
        IRStreamDelta::LogprobsDelta(LogprobsDelta {
            logprobs: Some(m(json!({"content": [{"token": "hello", "logprob": -0.1}]}))),
        }),
        IRStreamDelta::LogprobsDelta(LogprobsDelta {
            logprobs: Some(m(
                json!({"content": [{"token": " world", "logprob": -0.2}]}),
            )),
        }),
        finish(ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ]);
    let completed = events(&raw)
        .into_iter()
        .find(|e| e["type"] == "response.completed")
        .unwrap();
    assert_eq!(
        completed["response"]["logprobs"],
        json!({"content": [
            {"token": "hello", "logprob": -0.1},
            {"token": " world", "logprob": -0.2},
        ]})
    );
    // Without any LogprobsDelta the terminal object grows no field.
    let raw = run(&[
        start(),
        td("x"),
        finish(ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ]);
    let completed = events(&raw)
        .into_iter()
        .find(|e| e["type"] == "response.completed")
        .unwrap();
    assert!(completed["response"].get("logprobs").is_none());
}

#[test]
fn stop_sequence_reaches_the_terminal_object() {
    // round 172 (AUDIT #497, streaming half).
    let mut enc = ResponsesStreamEncoder::new("m", "r1");
    for d in [
        start(),
        td("hi"),
        IRStreamDelta::Finish(Finish {
            stop_reason: Some(ir::StopReason::StopSequence),
            stop_sequence: Some("END".into()),
        }),
    ] {
        enc.feed(&d);
    }
    let tail = enc.completed();
    let flat = String::from_utf8(tail.clone()).unwrap().replace(' ', "");
    assert!(flat.contains("\"stop_sequence\":\"END\""));
}

#[test]
fn streamed_and_sync_tool_item_ids_match() {
    // round 162 (AUDIT #356): the same turn carries the same tool id on
    // both paths — the streamed id keys on the OUTPUT INDEX.
    let mut enc = ResponsesStreamEncoder::new("m", "r1");
    let mut raw = Vec::new();
    for d in [
        start(),
        td("hi"),
        open(0, "call_abc", "f"),
        args(0, "{\"a\":1}"),
        close(0),
        IRStreamDelta::UsageFinal(UsageFinal::default()),
        finish(ir::StopReason::ToolCall),
        IRStreamDelta::StreamEnd,
    ] {
        raw.extend_from_slice(&enc.feed(&d));
    }
    let stream_ids: Vec<String> = events(&raw)
        .into_iter()
        .filter(|e| {
            e["type"] == "response.output_item.added" && e["item"]["type"] == "function_call"
        })
        .map(|e| e["item"]["id"].as_str().unwrap().to_string())
        .collect();
    let mut t = ir::AssistantTurn {
        text: "hi".into(),
        tool_calls: vec![ir::ToolUsePart::new("call_abc", "f", m(json!({"a": 1})))],
        stop_reason: ir::StopReason::ToolCall,
        ..Default::default()
    };
    t.usage.prompt_tokens = 1;
    t.usage.completion_tokens = 1;
    let body = encode_response(&t, "m", "r1");
    let sync_ids: Vec<String> = body
        .get("output")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call"))
        .filter_map(|i| i.get("id").and_then(Value::as_str).map(String::from))
        .collect();
    assert_eq!(
        stream_ids, sync_ids,
        "stream minted {stream_ids:?}, sync minted {sync_ids:?}"
    );
}

#[test]
fn rebuild_stored_payload_matches_the_live_terminal_object() {
    // round 195: the stored copy is byte-identical to the live terminal
    // object — same ids, same interleaving, same blob.
    let deltas = vec![
        start(),
        td("before"),
        open(0, "c1", "f"),
        args(0, "{}"),
        close(0),
        td("after"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        finish(ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ];
    let mut enc = ResponsesStreamEncoder::new("m", "r195");
    let mut raw = Vec::new();
    for d in &deltas {
        raw.extend_from_slice(&enc.feed(d));
    }
    raw.extend_from_slice(&enc.completed());
    let live = events(&raw)
        .into_iter()
        .find(|e| e["type"] == "response.completed")
        .unwrap()
        .get("response")
        .unwrap()
        .clone();
    let stored = ResponsesStreamEncoder::rebuild_stored_payload("m", "r195", &deltas);
    assert_eq!(Value::Object(stored.clone()), live);
    let types: Vec<&str> = stored["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, vec!["message", "function_call", "message"]);
    assert_eq!(stored["output"][0]["id"], "msg_r195_0");
    assert_eq!(stored["output"][2]["id"], "msg_r195_2");
}

#[test]
fn rebuild_stored_payload_keeps_the_encrypted_blob() {
    // round 195 / AUDIT #355: the blob survives the streamed→stored
    // round trip, including when the reasoning was deferred behind a tool.
    let deltas = vec![
        start(),
        th_blob("hmm", "blob1"),
        td("answer"),
        IRStreamDelta::UsageFinal(UsageFinal {
            prompt: 1,
            output: 1,
            ..Default::default()
        }),
        finish(ir::StopReason::Stop),
        IRStreamDelta::StreamEnd,
    ];
    let stored = ResponsesStreamEncoder::rebuild_stored_payload("m", "r195b", &deltas);
    let reasoning = stored["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "reasoning")
        .unwrap();
    assert_eq!(reasoning["encrypted_content"], "blob1");
    // The deferred-behind-a-tool variant (AUDIT #355's interleave hole).
    let deltas = vec![
        start(),
        open(0, "c1", "get"),
        th_blob("", "ONLYBLOB"),
        close(0),
        finish(ir::StopReason::ToolCall),
        IRStreamDelta::StreamEnd,
    ];
    let stored = ResponsesStreamEncoder::rebuild_stored_payload("m", "r195c", &deltas);
    let text = serde_json::to_string(&stored).unwrap();
    assert!(text.contains("ONLYBLOB"));
}

#[test]
fn stored_payload_carries_the_merged_logprobs() {
    // round 213: the stored payload inherits the merge fix.
    let stored = ResponsesStreamEncoder::rebuild_stored_payload(
        "m",
        "r",
        &[
            start(),
            IRStreamDelta::LogprobsDelta(LogprobsDelta {
                logprobs: Some(m(json!({"content": [{"token": "a"}]}))),
            }),
            IRStreamDelta::LogprobsDelta(LogprobsDelta {
                logprobs: Some(m(json!({"content": [{"token": "b"}]}))),
            }),
            finish(ir::StopReason::Stop),
            IRStreamDelta::StreamEnd,
        ],
    );
    let tokens: Vec<&str> = stored["logprobs"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["token"].as_str().unwrap())
        .collect();
    assert_eq!(tokens, vec!["a", "b"]);
}

#[test]
fn explain_is_a_stable_one_line_summary() {
    // round 204: every encoder shares one state vocabulary.
    let enc = ResponsesStreamEncoder::new("m", "r");
    let out = enc.explain();
    assert!(!out.is_empty());
    assert!(out.contains("open=none"), "{out}");
    assert!(out.contains("usage=none"), "{out}");
    let mut enc = ResponsesStreamEncoder::new("m", "r");
    for d in [
        start(),
        open(0, "a", "alpha"),
        open(1, "b", "beta"),
        td("held"),
    ] {
        enc.feed(&d);
    }
    let out = enc.explain();
    assert!(out.contains("open=tool"), "{out}");
    assert!(out.contains("tool_calls=2"), "{out}");
    assert!(out.contains("open_tools=[0, 1]"), "{out}");
    assert!(out.contains("deferred=1item/4ch"), "{out}");
}

#[test]
fn buffers_are_piece_lists_that_reset_between_blocks() {
    // round 10: the accumulators are lists (join once at close), and the
    // thinking buffer resets between blocks.
    let mut enc = ResponsesStreamEncoder::new("m", "r");
    enc.feed(&start());
    for i in 0..500 {
        enc.feed(&td(&format!("piece{i} ")));
    }
    let joined: String = enc.text_buf.concat();
    let expect: String = (0..500).map(|i| format!("piece{i} ")).collect();
    assert_eq!(joined, expect);
    enc.feed(&th("think-a"));
    assert_eq!(enc.think_buf.concat(), "think-a");
    enc.feed(&td("text"));
    enc.feed(&th("think-b"));
    assert_eq!(enc.think_buf.concat(), "think-b");
}

#[test]
fn typed_passthrough_is_filtered_and_valid_values_ride() {
    let req = decode_request(
        &m(json!({
            "model": "m", "input": "hi",
            "user": 7,
            "store": "yes",
            "top_logprobs": true,
            "metadata": {"a": 1},
            "context_management": {},
            "background_options": [],
            "zqx": 3
        })),
        None,
    )
    .unwrap();
    for field in [
        "user",
        "store",
        "top_logprobs",
        "metadata",
        "context_management",
        "background_options",
    ] {
        assert!(!req.extras.contains_key(field), "{field}");
    }
    assert_eq!(req.extras.get("zqx"), Some(&json!(3)));

    let req = decode_request(
        &m(json!({
            "model": "m", "input": "hi",
            "user": "u",
            "store": false,
            "top_logprobs": 2,
            "metadata": {"a": "b"},
            "context_management": [],
            "background_options": {}
        })),
        None,
    )
    .unwrap();
    for field in [
        "user",
        "store",
        "top_logprobs",
        "metadata",
        "context_management",
        "background_options",
    ] {
        assert!(req.extras.contains_key(field), "{field}");
    }
    // The flattened forms are added after the drop, and only for strings.
    let req = decode_request(
        &m(json!({"model": "m", "input": "hi", "text": {"verbosity": 7}})),
        None,
    )
    .unwrap();
    assert!(!req.extras.contains_key("verbosity"));
}

#[test]
fn output_token_cap_has_a_range() {
    let err = decode_request(
        &m(json!({"model": "m", "input": "hi", "max_output_tokens": -1})),
        None,
    )
    .unwrap_err();
    assert!(err.0.contains("must not be negative"), "{}", err.0);
    let err = decode_request(
        &m(json!({
            "model": "m", "input": "hi", "max_output_tokens": 2147483648i64
        })),
        None,
    )
    .unwrap_err();
    assert!(err.0.contains("must be no greater than"), "{}", err.0);
    let req = decode_request(
        &m(json!({"model": "m", "input": "hi", "max_output_tokens": 0})),
        None,
    )
    .unwrap();
    assert_eq!(req.gen_params.max_tokens, Some(0));
}

#[test]
fn typeless_tool_is_decoded_as_function() {
    let req = decode_request(
        &m(json!({
            "model": "m", "input": "hi",
            "tools": [{
                "name": "foo", "description": "d",
                "parameters": {"type": "object", "properties": {"x": {"type": "string"}}}
            }]
        })),
        None,
    )
    .unwrap();
    let tool = &req.tools[0];
    assert_eq!(tool.name, "foo");
    assert_eq!(tool.description, "d");
    assert!(tool.builtin.is_none());
    assert_eq!(
        tool.parameters_json_schema["properties"]["x"]["type"],
        json!("string")
    );
}

#[test]
fn builtin_query_is_coerced_to_string() {
    let item = builtin_call_item("id", &json!(5), Some("web_search"));
    assert_eq!(item["action"]["query"], json!(""));
    let item = builtin_call_item("id", &json!("weather"), Some("web_search"));
    assert_eq!(item["action"]["query"], json!("weather"));
}

#[test]
fn empty_data_url_payloads_are_skipped() {
    assert!(decode_image(&json!("data:image/png;base64,")).is_none());
    assert!(decode_document(&m(json!({
        "file_data": "data:application/pdf;base64,"
    })))
    .is_none());
    assert!(decode_image(&json!("data:image/png;base64,QQ==")).is_some());
}

#[test]
fn deferred_blob_entries_count_toward_cap() {
    let mut enc = ResponsesStreamEncoder::new("m", "r");
    enc.feed(&open(0, "id", "f"));
    let blob = "b".repeat(10_000);
    for _ in 0..20 {
        enc.feed(&IRStreamDelta::ThinkingDelta(ThinkingDelta {
            text: "".into(),
            encrypted_content: Some(blob.clone()),
            ..Default::default()
        }));
    }
    assert!(enc.deferred_chars <= MAX_DEFERRED_CHARS);
    assert!(enc.deferred.len() <= MAX_DEFERRED_CHARS / blob.len() + 1);
}

#[test]
fn hosted_tool_decode_keeps_object_parameters_schema_default() {
    // Python `ir.Tool(name=..., builtin=..., builtin_config=...)` uses the
    // dataclass default `parameters_json_schema={"type": "object"}`.
    let req = decode_request(
        &m(json!({
            "model": "m",
            "input": "hi",
            "tools": [
                {"type": "web_search"},
                {"type": "file_search"},
                {"type": "code_interpreter"}
            ]
        })),
        None,
    )
    .unwrap();
    assert_eq!(req.tools.len(), 3);
    for t in &req.tools {
        assert_eq!(t.parameters_json_schema, m(json!({"type": "object"})));
    }
}

#[test]
fn builtin_is_tool_search_recognizes_bare_anthropic_stems() {
    assert!(builtin_is_tool_search(Some("tool_search_tool_regex")));
    assert!(builtin_is_tool_search(Some("tool_search_tool_bm25")));
    assert!(builtin_is_tool_search(Some("tool_search_regex")));
    assert!(!builtin_is_tool_search(Some("web_search")));
    assert!(!builtin_is_tool_search(Some("")));
}

#[test]
fn query_from_args_falls_back_to_pattern_only_for_tool_search() {
    let args = m(json!({"pattern": "foo.*"}));
    assert_eq!(query_from_args(&args, true), "foo.*");
    assert_eq!(query_from_args(&args, false), "");
    assert_eq!(
        builtin_query_for(r#"{"pattern":"bar.*"}"#, true),
        json!("bar.*")
    );
    assert_eq!(builtin_query(r#"{"pattern":"bar.*"}"#), json!(""));
    let non_str_q = m(json!({"query": 5, "pattern": "p"}));
    assert_eq!(query_from_args(&non_str_q, true), "p");
    let bad_both = m(json!({"query": null, "pattern": 3}));
    assert_eq!(query_from_args(&bad_both, true), "");
}

#[test]
fn tool_search_pattern_fallback_reaches_sync_and_stream_items() {
    // Sync: builtin tool_search with {"pattern": ...} args.
    let mut turn = turn("");
    turn.tool_calls.push(ir::ToolUsePart {
        id: "call_1".into(),
        name: "tool_search".into(),
        args: m(json!({"pattern": "read_file.*"})),
        builtin: Some("tool_search_regex".into()),
        ..Default::default()
    });
    let resp = encode_response(&turn, "m", "R");
    assert_eq!(resp["output"][0]["type"], json!("tool_search_call"));
    assert_eq!(
        resp["output"][0]["arguments"]["query"],
        json!("read_file.*")
    );

    // Stream: args streamed as fragments then closed on ToolCallClose.
    let raw = run(&[
        open_builtin(0, "s0", "s", "tool_search_tool_regex"),
        args(0, r#"{"pattern":"grep"#),
        args(0, r#""}"#),
        close(0),
    ]);
    let evs = events(&raw);
    let done_item = evs
        .iter()
        .filter(|e| e["type"] == json!("response.output_item.done"))
        .map(|e| &e["item"])
        .next()
        .expect("item.done emitted");
    assert_eq!(done_item["type"], json!("tool_search_call"));
    assert_eq!(done_item["arguments"]["query"], json!("grep"));
}
