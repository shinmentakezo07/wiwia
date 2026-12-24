"""Round 238 — wire codec logger coverage.

Every wire codec names its own structlog logger, and an unknown content block
is logged instead of dropped silently.
"""

from __future__ import annotations

from structlog.testing import capture_logs

from wiwi.wire import anthropic_messages as am
from wiwi.wire import openai_chat as oc
from wiwi.wire import openai_completions as ocp
from wiwi.wire import openai_responses as orp


def test_wire_loggers_are_named():
    assert oc.log._logger_factory_args == ("wiwi.wire.openai_chat",)
    assert ocp.log._logger_factory_args == ("wiwi.wire.openai_completions",)
    assert orp.log._logger_factory_args == ("wiwi.wire.openai_responses",)
    assert am.log._logger_factory_args == ("wiwi.wire.anthropic_messages",)


def test_chat_unknown_content_block_is_logged():
    with capture_logs() as captured:
        oc.decode_request({
            "model": "gpt-x",
            "messages": [{"role": "user",
                          "content": [{"type": "future_block", "x": 1}]}],
        })
    events = [e for e in captured
              if e.get("event") == "openai_chat_unsupported_content_block"]
    assert events and events[-1]["block_type"] == "future_block"


def test_anthropic_unknown_content_block_is_logged():
    with capture_logs() as captured:
        am.decode_request({
            "model": "claude", "max_tokens": 10,
            "messages": [{"role": "user",
                          "content": [{"type": "future_block", "x": 1}]}],
        })
    events = [e for e in captured
              if e.get("event") == "anthropic_unsupported_content_block"]
    assert events and events[-1]["block_type"] == "future_block"


def test_anthropic_non_text_system_block_is_logged():
    with capture_logs() as captured:
        am.decode_request({
            "model": "claude", "max_tokens": 10,
            "system": [{"type": "future_block", "x": 1}],
            "messages": [{"role": "user", "content": "hi"}],
        })
    events = [e for e in captured
              if e.get("event") == "anthropic_unsupported_system_block"]
    assert events and events[-1]["block_type"] == "future_block"


def test_anthropic_malformed_message_entry_is_logged():
    with capture_logs() as captured:
        am.decode_request({
            "model": "claude", "max_tokens": 10,
            "messages": ["junk", {"role": "user", "content": "hi"}],
        })
    events = [e for e in captured
              if e.get("event") == "anthropic_malformed_message_skipped"]
    assert events


def test_anthropic_empty_non_assistant_message_drop_is_logged():
    with capture_logs() as captured:
        am.decode_request({
            "model": "claude", "max_tokens": 10,
            "messages": [{"role": "user", "content": []}],
        })
    events = [e for e in captured
              if e.get("event") == "anthropic_empty_message_dropped"]
    assert events and events[-1]["role"] == "user"


def test_anthropic_malformed_tool_entry_is_logged():
    with capture_logs() as captured:
        am.decode_request({
            "model": "claude", "max_tokens": 10,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": ["junk"],
        })
    events = [e for e in captured
              if e.get("event") == "anthropic_malformed_tool_skipped"]
    assert events


def test_chat_malformed_message_entry_is_logged():
    with capture_logs() as captured:
        oc.decode_request({
            "model": "gpt-x",
            "messages": ["junk", {"role": "user", "content": "hi"}],
        })
    events = [e for e in captured
              if e.get("event") == "openai_chat_malformed_message_skipped"]
    assert events


def test_responses_malformed_input_item_is_logged():
    with capture_logs() as captured:
        orp.decode_request({
            "model": "gpt-x",
            "input": ["junk", {"type": "message", "role": "user",
                               "content": "hi"}],
        })
    events = [e for e in captured
              if e.get("event") == "responses_malformed_input_item"]
    assert events


def test_responses_malformed_tool_entry_is_logged():
    with capture_logs() as captured:
        orp.decode_request({
            "model": "gpt-x",
            "input": [{"type": "message", "role": "user", "content": "hi"}],
            "tools": ["junk"],
        })
    events = [e for e in captured
              if e.get("event") == "responses_malformed_tool_skipped"]
    assert events


def test_responses_unknown_tool_choice_is_logged():
    with capture_logs() as captured:
        orp.decode_request({
            "model": "gpt-x",
            "input": [{"type": "message", "role": "user", "content": "hi"}],
            "tool_choice": "banana",
        })
    events = [e for e in captured
              if e.get("event") == "responses_unknown_tool_choice"]
    assert events


def test_responses_unsupported_response_format_is_logged():
    with capture_logs() as captured:
        orp.decode_request({
            "model": "gpt-x",
            "input": [{"type": "message", "role": "user", "content": "hi"}],
            "text": {"format": {"type": "grammar", "grammar": "x"}},
        })
    events = [e for e in captured
              if e.get("event") == "responses_unsupported_response_format"]
    assert events and events[-1]["format_type"] == "grammar"
