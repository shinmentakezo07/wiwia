"""Round 230: inbound wire codec hardening (Chat, Anthropic, Responses).

Defects found while reviewing ``wiwi/wire/`` against the wire specs and the
Rust port:

* Chat decoded a tool message whose content was a dict through ``str()`` —
  Python repr (``{'a': 1}``, invalid JSON) rather than a JSON string — and
  decoded ``tool_calls`` on a non-assistant message into a ``ToolUsePart``.
* Chat and Responses accepted a ``data:`` URL with an empty payload as a real
  image/document, forwarding an empty blob upstream (the AUDIT #168 class).
* Anthropic's streaming error classification preserved an unknown vendor etype
  verbatim even when the observed status identified it, disagreeing with the
  sync ``error_body`` for the same failure.
* Anthropic opened an empty thinking block for an empty ``ThinkingDelta`` with
  no signature, while the Chat and Responses encoders dropped that shape.
* Responses dropped the parameters/description of a typeless tool entry (the
  branch only matched ``type == "function"`` despite its comment) and copied a
  non-string hosted-call ``query`` into the item.
* The Chat/Responses deferred-content buffers used a list with ``pop(0)``
  (quadratic eviction), and Anthropic/Responses did not charge opaque
  signature/blob payloads against the deferred cap.
"""

import json

from wiwi.ir import types as ir
from wiwi.streaming import deltas as dl
from wiwi.wire import anthropic_messages as am
from wiwi.wire import openai_chat as oc
from wiwi.wire import openai_responses as orp

# -- Chat decode --------------------------------------------------------------

def test_chat_tool_message_dict_content_is_json():
    req = oc.decode_request({
        "model": "m",
        "messages": [{"role": "tool", "tool_call_id": "c1",
                      "content": {"a": 1}}],
    })
    content = req.messages[0].parts[0].content
    assert content == '{"a":1}'
    assert json.loads(content) == {"a": 1}


def test_chat_non_assistant_tool_calls_are_ignored():
    req = oc.decode_request({
        "model": "m",
        "messages": [
            {"role": "user", "content": "hi",
             "tool_calls": [{"id": "c1", "type": "function",
                             "function": {"name": "f", "arguments": "{}"}}]},
            # Missing id on a tool-role message's stray tool_calls must not
            # raise: that role ignores the field entirely.
            {"role": "tool", "tool_call_id": "c1", "content": "ok",
             "tool_calls": [{"function": {"name": "g"}}]},
        ],
    })
    assert not any(isinstance(p, ir.ToolUsePart)
                   for p in req.messages[0].parts)
    assert req.messages[0].parts[0].text == "hi"
    assert isinstance(req.messages[1].parts[0], ir.ToolResultPart)


def test_chat_empty_data_url_payloads_are_skipped():
    req = oc.decode_request({
        "model": "m",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "image_url",
                 "image_url": {"url": "data:image/png;base64,"}},
                {"type": "file",
                 "file": {"file_data": "data:application/pdf;base64,"}},
            ],
        }],
    })
    assert not any(isinstance(p, (ir.ImagePart, ir.DocumentPart))
                   for p in req.messages[0].parts)


# -- Anthropic errors and stream encoder --------------------------------------

def test_anthropic_stream_and_sync_error_types_agree():
    for status in (400, 403, 429, 504, 529):
        streamed = am._stream_error_type(
            dl.StreamError("x", status=status, etype="something_new"))
        synced = am.error_body(status, "something_new", "x")["error"]["type"]
        assert streamed == synced, (status, streamed, synced)
    # Without an observed status an unknown vendor type is preserved.
    assert am._stream_error_type(
        dl.StreamError("x", etype="FreeTierError")) == "FreeTierError"
    assert am._stream_error_type(
        dl.StreamError("x", kind="timeout")) == "timeout_error"


def test_anthropic_empty_thinking_delta_does_not_open_a_block():
    enc = am.AnthropicStreamEncoder("m", "r")
    enc.feed(dl.StreamStart("m"))
    assert enc.feed(dl.ThinkingDelta("")) is None
    assert enc.explain().startswith("open=none")
    out = enc.feed(dl.TextDelta("hi"))
    assert b"content_block_start" in out


def test_anthropic_deferred_signature_entries_count_toward_cap():
    enc = am.AnthropicStreamEncoder("m", "r")
    enc.feed(dl.ToolCallOpen(0, "id", "f"))
    big = "s" * 10_000
    for _ in range(40):
        enc.feed(dl.ThinkingDelta("", signature=big))
    assert enc._deferred_chars <= am.MAX_DEFERRED_CHARS
    assert len(enc._deferred) <= am.MAX_DEFERRED_CHARS // len(big) + 1


# -- Responses decode and encoder ---------------------------------------------

def test_responses_typeless_tool_is_decoded_as_function():
    req = orp.decode_request({
        "model": "m", "input": "hi",
        "tools": [{
            "name": "foo", "description": "d",
            "parameters": {"type": "object",
                           "properties": {"x": {"type": "string"}}},
        }],
    })
    tool = req.tools[0]
    assert tool.name == "foo"
    assert tool.description == "d"
    assert tool.builtin is None
    assert tool.parameters_json_schema["properties"]["x"]["type"] == "string"


def test_responses_builtin_query_is_coerced_to_string():
    item = orp._builtin_call_item("id", 5, "web_search")
    assert item["action"]["query"] == ""
    item = orp._builtin_call_item("id", "weather", "web_search")
    assert item["action"]["query"] == "weather"


def test_responses_empty_data_url_payloads_are_skipped():
    assert orp._decode_image("data:image/png;base64,") is None
    assert orp._decode_document(
        {"file_data": "data:application/pdf;base64,"}) is None
    assert orp._decode_image("data:image/png;base64,QQ==") is not None


def test_responses_deferred_blob_entries_count_toward_cap():
    enc = orp.ResponsesStreamEncoder("m", "r")
    enc.feed(dl.ToolCallOpen(0, "id", "f"))
    blob = "b" * 10_000
    for _ in range(20):
        enc.feed(dl.ThinkingDelta("", encrypted_content=blob))
    assert enc._deferred_chars <= orp.MAX_DEFERRED_CHARS
    assert len(enc._deferred) <= orp.MAX_DEFERRED_CHARS // len(blob) + 1
