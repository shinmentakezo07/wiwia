"""Round 225 — partial-JSON healing gaps, strict normalization, and performance.

Covers:
- control character following a backslash in a string is escaped by healing;
- trailing garbage after a root scalar (number/bool/string) is truncated;
- missing commas between object members / array elements are inserted;
- Python literals, non-finite numbers, comments, semicolons and single-quoted
  strings are healed consistently;
- lone surrogate escapes are dropped while valid pairs survive;
- shared ``repair_to_object`` / ``parse_repaired_json`` seam normalizes all
  repair call sites;
- repair telemetry counters and the healed-output cap;
- optional reparse throttle and a Hypothesis never-raise fuzz check;
- shared Python/Rust golden corpus fixture.
"""

from __future__ import annotations

import json
import time
from pathlib import Path

from hypothesis import given, settings
from hypothesis import strategies as st

from wiwi.streaming import partial_json as pj
from wiwi.streaming.partial_json import (
    PartialJSONParser,
    _heal_json_text,
    _repair_truncated_json,
    heal_stats,
    parse_partial,
    parse_repaired_json,
    repair_to_object,
    reset_heal_stats,
)
from wiwi.streaming.resume import StreamTape
from wiwi.streaming.validation import validate_tool_args

_CORPUS = json.loads(
    (Path(__file__).parent / "fixtures" / "partial_json_corpus.json")
    .read_text(encoding="utf-8"))


def test_shared_golden_corpus():
    for case in _CORPUS:
        value, complete = parse_partial(case["input"])
        assert value == case["expected"], case["input"]
        assert complete == case.get("complete", False), case["input"]


def test_heal_escapes_control_char_after_backslash():
    for raw, expected in [
        ('{"a": "x\\\n"}', "x\\\n"),
        ('{"a": "x\\\t"}', "x\\\t"),
        ('{"a": "x\\\x00"}', "x\\\x00"),
    ]:
        repaired = _repair_truncated_json(raw)
        assert json.loads(repaired) == {"a": expected}
        assert parse_partial(raw)[0] == {"a": expected}


def test_root_scalar_trailing_garbage_is_truncated():
    for raw, expected in [
        ("123 abc", 123),
        ("true x", True),
        ("null trailing", None),
        ('"abc" x', "abc"),
        ("[1, 2] trailing", [1, 2]),
    ]:
        value, complete = parse_partial(raw)
        assert value == expected
        assert complete is False


def test_missing_commas_are_healed():
    cases = [
        ('{"a": 1 "b": 2}', {"a": 1, "b": 2}),
        ('{"a": "x" "b": "y"}', {"a": "x", "b": "y"}),
        ("[1 2]", [1, 2]),
        ('["a" "b"]', ["a", "b"]),
        ('[{"a": 1} {"b": 2}]', [{"a": 1}, {"b": 2}]),
    ]
    for raw, expected in cases:
        assert parse_partial(raw)[0] == expected


def test_strict_normalization_matches_orjson():
    assert parse_partial('{"a": NaN}') == ({"a": None}, False)
    assert parse_partial('{"a": Infinity}') == ({"a": None}, False)
    assert parse_partial('{"a": -Infinity}') == ({"a": None}, False)
    assert parse_partial('{"a": "\\ud800"}') == ({"a": ""}, False)
    assert parse_partial('{"a": "\\ud83d\\ude00"}') == (
        {"a": "\U0001F600"}, True)
    # Healed output must be accepted by orjson too.
    import orjson

    for raw in ('{"a": NaN}', '{"a": "\\ud800"}'):
        assert orjson.loads(_repair_truncated_json(raw)) == {"a": None if "NaN" in raw else ""}


def test_extra_healing_python_literals_comments_single_quotes():
    assert parse_partial(
        '{"a": True, "b": False, "c": None, "d": undefined}'
    )[0] == {"a": True, "b": False, "c": None, "d": None}
    assert parse_partial('{"a": 1 // c\n, "b": 2}')[0] == {"a": 1, "b": 2}
    assert parse_partial('{"a": 1 /* c */, "b": 2}')[0] == {"a": 1, "b": 2}
    assert parse_partial("{'a': 'b', 'q': 'it\\'s'}")[0] == {
        "a": "b", "q": "it's"}
    assert parse_partial('{"a": 1;}')[0] == {"a": 1}


def test_shared_repair_helpers():
    assert repair_to_object('{"a": 1 "b": 2}') == {"a": 1, "b": 2}
    assert repair_to_object('{"a": NaN}') == {"a": None}
    assert repair_to_object("not json") is None
    assert repair_to_object("") is None
    ok, value = parse_repaired_json("123 abc")
    assert ok is True and value == 123
    assert parse_repaired_json("not json") == (False, None)


def test_repair_call_sites_use_shared_normalization():
    from wiwi.wire.openai_responses import _load_args

    assert _load_args('{"a": 1 "b": 2}') == {"a": 1, "b": 2}
    assert _load_args('{"a": NaN}') == {"a": None}
    valid, msg = validate_tool_args(
        "f", '{"a": 1 "b": 2}',
        {"type": "object", "properties": {"a": {"type": "integer"},
                                          "b": {"type": "integer"}}})
    assert valid is True, msg
    tape = StreamTape()
    from wiwi.streaming import deltas as dl

    tape.append(dl.ToolCallOpen(index=0, id="c1", name="f"))
    tape.append(dl.ToolCallArgsDelta(index=0, args_fragment='{"a": NaN}'))
    tape.append(dl.ToolCallClose(index=0))
    assert tape.replay_tool_calls()[0].args == {"a": None}


def test_repair_telemetry_counts_categories_without_payload():
    reset_heal_stats()
    repair_to_object('{"secret": "value" "b": 2}')
    stats = heal_stats()
    assert stats.get("missing_comma", 0) >= 1
    reset_heal_stats()
    assert heal_stats() == {}


def test_healed_output_cap_returns_original(monkeypatch):
    monkeypatch.setattr(pj, "MAX_HEALED_CHARS", 20)
    original = '{"a": "' + ("\n" * 20) + '"}'
    assert _heal_json_text(original) == original


def test_reparse_throttle_skips_redundant_parses(monkeypatch):
    calls = []
    real = pj.parse_partial

    def counting(text, scanned=None):
        calls.append(text)
        return real(text, scanned)

    monkeypatch.setattr(pj, "parse_partial", counting)
    parser = PartialJSONParser(min_interval_ms=10_000.0)
    assert parser.feed('{"a": 1') == {"a": 1}
    assert parser.feed(', "b": 2') == {"a": 1}
    assert len(calls) == 1
    assert parser.finalize() == {"a": 1, "b": 2}


@given(st.text(max_size=120))
@settings(max_examples=200, deadline=None)
def test_partial_json_never_raises_on_arbitrary_text(text):
    value, complete = parse_partial(text)
    assert isinstance(complete, bool)
    if complete and value is None:
        # JSON ``null`` is a complete document, so ``(None, True)`` is the
        # correct result for it (AUDIT #684); a complete parse returning
        # ``None`` for anything else would be a sentinel leak.
        probe = text.lstrip()
        if probe.startswith("\ufeff"):
            probe = probe[1:].lstrip()
        assert probe.split() == ["null"]
    # The repair seam is also never-raise.
    repaired = _repair_truncated_json(text)
    assert isinstance(repaired, str)
    repair_to_object(text)


def test_feed_throttle_default_stays_exact():
    """Default parser (no throttle) matches parse_partial on every feed."""
    raw = '{"a": "x", "b": [1, 2, 3]}'
    parser = PartialJSONParser()
    for i in range(1, len(raw) + 1):
        assert parser.feed(raw[i - 1]) == parse_partial(raw[:i])[0]


def test_large_stream_linear_bound_remains():
    args = json.dumps({"content": "x" * 4500, "edits": [{"old": "a", "new": "b"}] * 18})
    t = time.perf_counter()
    parser = PartialJSONParser()
    for i in range(0, len(args), 16):
        parser.feed(args[i:i + 16])
    assert parser.finalize()["content"] == "x" * 4500
    assert time.perf_counter() - t < 0.25
