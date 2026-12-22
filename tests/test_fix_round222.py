"""Round 222 — helper robustness defects in ``wiwi/streaming/``.

Four defects found reviewing the IR/streaming helpers:

1. ``validate_tool_args`` / ``parse_partial`` / ``PartialJSONParser`` promised
   never to raise, but ``json.loads`` raises ``RecursionError`` on ~10k nested
   arrays (~20 KB, well under the 1 MiB cap). The stream pump calls
   ``validate_tool_args`` on every ``ToolCallClose``, so a pathological model
   arg killed the stream instead of flagging an advisory violation.
2. ``Gateway._complete_via_stream`` / ``StreamTape.replay_tool_calls`` called
   ``json.loads(_repair_truncated_json(...))`` without catching
   ``RecursionError``, and without the ``isinstance(parsed, dict)`` guard the
   sync decoders apply — valid-but-non-object args (``[]``, ``"x"``) became a
   ``ToolUsePart.args`` of the wrong type.
3. ``fold_thinking_parts`` dropped ``ThinkingDelta.encrypted_content``, the
   Responses reasoning blob the next turn must replay (AUDIT #355).
4. ``LineSSEParser(allow_unframed=True)`` left a stale ``event:`` name on the
   parser after emitting a bare JSON payload, so it leaked onto the next framed
   event.
"""

from __future__ import annotations

from wiwi.streaming import deltas as dl
from wiwi.streaming.partial_json import PartialJSONParser, parse_partial
from wiwi.streaming.resume import StreamTape, fold_thinking_parts
from wiwi.streaming.sse import LineSSEParser, SSEEvent
from wiwi.streaming.validation import validate_tool_args

# ~20 KB: far below MAX_TOOL_ARGS_BYTES (1 MiB), deep enough that Python's
# json.loads blows the interpreter recursion limit (~10k measured on 3.12).
_DEEP = "[" * 10_000 + "]" * 10_000


# -- #634: RecursionError must not escape "never raises" helpers -------------

def test_validate_tool_args_deep_nesting_is_a_violation_not_a_raise():
    valid, msg = validate_tool_args("t", _DEEP, {"type": "array"})
    assert valid is False
    assert "not valid JSON" in msg


def test_parse_partial_deep_nesting_returns_empty_not_a_raise():
    value, complete = parse_partial(_DEEP)
    assert value == {}
    assert complete is False


def test_partial_json_parser_deep_nesting_never_raises():
    parser = PartialJSONParser()
    assert parser.feed(_DEEP) == {}
    assert parser.finalize() == {}


# -- #635/#637: tool-call args replay robustness -----------------------------

def _tape_with_tool_args(raw: str) -> StreamTape:
    tape = StreamTape()
    tape.append(dl.ToolCallOpen(index=0, id="c1", name="f"))
    tape.append(dl.ToolCallArgsDelta(index=0, args_fragment=raw))
    tape.append(dl.ToolCallClose(index=0))
    return tape


def test_replay_tool_calls_deep_nesting_does_not_raise():
    calls = _tape_with_tool_args(_DEEP).replay_tool_calls()
    assert len(calls) == 1
    assert calls[0].args == {}
    assert calls[0].raw_args == _DEEP


def test_replay_tool_calls_non_dict_args_stay_out_of_args():
    calls = _tape_with_tool_args("[]").replay_tool_calls()
    assert len(calls) == 1
    assert calls[0].args == {}
    assert calls[0].raw_args == "[]"


# -- #635: fold_thinking_parts must keep the Responses reasoning blob --------

def test_fold_thinking_parts_preserves_encrypted_content():
    parts = fold_thinking_parts(
        [dl.ThinkingDelta("plan", encrypted_content="BLOB")])
    assert len(parts) == 1
    assert parts[0].text == "plan"
    assert parts[0].encrypted_content == "BLOB"


def test_fold_thinking_parts_keeps_a_blob_only_block():
    parts = fold_thinking_parts([dl.ThinkingDelta("", encrypted_content="BLOB")])
    assert len(parts) == 1
    assert parts[0].text == ""
    assert parts[0].encrypted_content == "BLOB"


def test_fold_thinking_parts_blob_ends_at_signature_boundary():
    parts = fold_thinking_parts([
        dl.ThinkingDelta("one", encrypted_content="B1"),
        dl.ThinkingDelta("", signature="sig1"),
        dl.ThinkingDelta("two"),
    ])
    assert [(p.text, p.signature, p.encrypted_content) for p in parts] == [
        ("one", "sig1", "B1"),
        ("two", None, None),
    ]


def test_resume_tape_replay_thinking_parts_keeps_the_blob():
    tape = StreamTape()
    tape.append(dl.ThinkingDelta("plan", encrypted_content="BLOB"))
    parts = tape.replay_thinking_parts()
    assert parts[0].encrypted_content == "BLOB"


# -- #636: unframed parser must not leak a stale event name ------------------

def test_unframed_bare_payload_clears_a_stale_event_name():
    parser = LineSSEParser(allow_unframed=True)
    assert parser.feed_line("event: ping") is None
    bare = parser.feed_line('{"a": 1}')
    assert bare == SSEEvent("", '{"a": 1}')
    assert parser.feed_line("data: x") is None
    framed = parser.feed_line("")
    assert framed == SSEEvent("", "x")
