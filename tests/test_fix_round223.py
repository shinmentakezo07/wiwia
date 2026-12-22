"""Round 223 — partial-JSON auto-healing and linear trimming (AUDIT #638/#639).

The repairer used to only close truncated tokens. Complete-but-malformed JSON
that models actually emit still failed every caller's strict ``json.loads`` /
``orjson.loads`` and fell back to ``{}``: trailing/duplicate commas, raw
control characters inside strings, invalid escapes, mismatched closers, extra
closers, trailing garbage and a leading BOM. The scanner now flags those
shapes and ``_repair_truncated_json`` heals them, so all seven repair call
sites get the fix for free.

Also pinned: the trimmer's trailing-separator loop was O(n²) in string copies,
and ``parse_partial`` ran a doomed ``json.loads`` over the whole buffer on
every streamed feed even when the scanner already knew it was incomplete.
"""

from __future__ import annotations

import json
import time

import pytest

from wiwi.streaming import deltas as dl
from wiwi.streaming import partial_json as pj
from wiwi.streaming.partial_json import (
    PartialJSONParser,
    _repair_truncated_json,
    parse_partial,
)
from wiwi.streaming.resume import StreamTape
from wiwi.streaming.validation import validate_tool_args

# -- #638: malformed shapes auto-heal ----------------------------------------

_HEAL_CASES = [
    ('{"a": 1,}', {"a": 1}),
    ('{"a": [1, 2,]}', {"a": [1, 2]}),
    ('{"a": [1,, 2]}', {"a": [1, 2]}),
    ('{"a": "line1\nline2"}', {"a": "line1\nline2"}),
    ('{"a": "tab\there"}', {"a": "tab\there"}),
    (r'''{"a": "it\'s", "re": "\d+"}''', {"a": "it's", "re": r"\d+"}),
    ('{"a": "\\uZZZZ"}', {"a": "\\uZZZZ"}),
    ('{"a": [1, 2}', {"a": [1, 2]}),
    ('{"a": 1}}', {"a": 1}),
    ('{"a": 1]', {"a": 1}),
    ('{"a": 1} extra', {"a": 1}),
    ('\ufeff{"a": 1}', {"a": 1}),
    ('{"a": [1, 2,}', {"a": [1, 2]}),
    ('[1, 2}', [1, 2]),
    ('{"a": "x", "b": [1, 2', {"a": "x", "b": [1, 2]}),
]


@pytest.mark.parametrize("source,expected", _HEAL_CASES)
def test_malformed_json_is_healed(source, expected):
    repaired = _repair_truncated_json(source)
    assert json.loads(repaired) == expected


@pytest.mark.parametrize("source,expected", _HEAL_CASES)
def test_parse_partial_heals_malformed_json(source, expected):
    value, _complete = parse_partial(source)
    assert value == expected


def test_complete_malformed_json_parses_through_parser():
    parser = PartialJSONParser()
    for chunk in ('{"a": [1, 2', ",]", "}"):
        parser.feed(chunk)
    assert parser.finalize() == {"a": [1, 2]}


def test_validate_tool_args_heals_before_checking():
    """The validation seam routes failures through the repairer, so a trailing
    comma no longer produces a spurious "not valid JSON" advisory."""
    valid, msg = validate_tool_args(
        "f", '{"a": 1,}', {"type": "object", "properties": {"a": {"type": "integer"}}})
    assert valid is True, msg


def test_resume_tape_heals_malformed_tool_args():
    tape = StreamTape()
    tape.append(dl.ToolCallOpen(index=0, id="c1", name="f"))
    tape.append(dl.ToolCallArgsDelta(index=0, args_fragment='{"a": 1,}'))
    tape.append(dl.ToolCallClose(index=0))
    calls = tape.replay_tool_calls()
    assert calls[0].args == {"a": 1}


def test_invalid_escape_inside_a_valid_backslash_pair_is_not_flagged():
    """``\\\\u1234`` is a literal backslash followed by ``u1234``, not a bad
    escape; the heal must leave it alone."""
    text = '{"p": "C:\\\\u1234"}'
    assert json.loads(_repair_truncated_json(text)) == {"p": "C:\\u1234"}


# -- #639: efficiency --------------------------------------------------------

def test_long_trailing_separator_run_is_linear():
    big = "[" + "," * 50_000
    t = time.perf_counter()
    out = pj._trim_incomplete_value(big, ["]"])
    assert out == "["
    assert time.perf_counter() - t < 0.25


def test_incomplete_parse_skips_the_doomed_strict_parse(monkeypatch):
    calls = []
    real_loads = json.loads

    def counting_loads(s, *args, **kwargs):
        calls.append(s)
        return real_loads(s, *args, **kwargs)

    monkeypatch.setattr(pj.json, "loads", counting_loads)
    value, complete = parse_partial('{"a": "x')
    assert complete is False
    assert value == {"a": "x"}
    # Only the repaired text is parsed; the raw incomplete buffer is skipped.
    assert len(calls) == 1
