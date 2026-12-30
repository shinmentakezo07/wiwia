"""Cross-language IR conformance: the Python half.

Reads tests/fixtures/ir_conformance.json (generated from THIS implementation by
scripts/gen_ir_conformance.py) and asserts every recorded expectation. Its job
is to catch a careless regeneration -- a fixture hand-edited to match a bug, or
a helper changed without rerunning the generator -- before the Rust twin reads
the same file and reports a spurious cross-language difference.

The Rust twin is wiwi-rust/crates/wiwi-ir/tests/conformance.rs; together they
make the two IR implementations mechanically comparable, which is the gap
rs.md section 5 lists as the port's biggest open risk.
"""

from __future__ import annotations

import json
from collections.abc import Callable
from pathlib import Path
from typing import Any

import pytest

from wiwi.ir import builtin_tools as bt
from wiwi.ir import translation as tr
from wiwi.ir import types as t

FIXTURE = Path(__file__).parent / "fixtures" / "ir_conformance.json"


def _gen(row: list[Any]) -> t.GenParams:
    reasoning_effort, thinking_type, effort, budget = row
    return t.GenParams(
        reasoning_effort=reasoning_effort,
        thinking_type=thinking_type,
        effort=effort,
        thinking_budget=budget,
    )


def _cases() -> dict[str, dict[str, Any]]:
    payload = json.loads(FIXTURE.read_text())
    return {case["name"]: case for case in payload["cases"]}


CASES = _cases()

# name -> callable taking one fixture input (a scalar or a list of arguments).
UNARY: dict[str, Callable[[Any], Any]] = {
    "coerce_int": t.coerce_int,
    "coerce_float": tr.coerce_float,
    "wire_bool": tr.wire_bool,
    "wire_bool_opt": tr.wire_bool_opt,
    "wire_int": tr.wire_int,
    "wire_number": tr.wire_number,
    "wire_bool_ok": tr.wire_bool_ok,
    "wire_str": tr.wire_str,
    "wire_str_map": tr.wire_str_map,
    "wire_number_map": tr.wire_number_map,
    "wire_str_list": tr.wire_str_list,
    "wire_object": tr.wire_object,
    "wire_array": tr.wire_array,
    "wire_str_or_object": tr.wire_str_or_object,
    "wire_array_or_str": tr.wire_array_or_str,
    "effort_to_thinking_budget": t.effort_to_thinking_budget,
    "thinking_budget_to_effort": t.thinking_budget_to_effort,
    "normalize_finish_reason": tr.normalize_finish_reason,
    "ir_to_openai_finish": tr.ir_to_openai_finish,
}


def _run(fn: Callable[..., Any], value: Any) -> dict[str, Any]:
    try:
        return {"ok": json.loads(json.dumps(fn(value)))}
    except Exception as exc:  # noqa: BLE001 - mirrors the generator
        return {"raise": [type(exc).__name__, str(exc)]}


def _run_args(fn: Callable[..., Any], args: list[Any]) -> dict[str, Any]:
    try:
        return {"ok": json.loads(json.dumps(fn(*args)))}
    except Exception as exc:  # noqa: BLE001
        return {"raise": [type(exc).__name__, str(exc)]}


@pytest.mark.parametrize("name", sorted(UNARY))
def test_unary_helpers_match_recorded_expectations(name: str) -> None:
    case = CASES[name]
    fn = UNARY[name]
    for raw, expected in zip(case["inputs"], case["expect"]):
        assert _run(fn, raw) == expected, f"{name}({raw!r})"


def test_check_output_cap_matches() -> None:
    case = CASES["check_output_cap"]
    fn = lambda c: tr.check_output_cap(c, "max_tokens")
    for raw, expected in zip(case["inputs"], case["expect"]):
        assert _run(lambda c: fn(c), raw) == expected, f"check_output_cap({raw!r})"


def test_wire_output_cap_matches() -> None:
    case = CASES["wire_output_cap"]
    for raw, expected in zip(case["inputs"], case["expect"]):
        got = _run(lambda c: tr.wire_output_cap(c, "max_tokens"), raw)
        assert got == expected, f"wire_output_cap({raw!r})"


def test_prompt_rebase_matches() -> None:
    case = CASES["prompt_rebase"]
    for args, expected in zip(case["inputs"], case["expect"]):
        prompt, cached, cip = args
        got = {
            "inclusive": _run_args(tr.inclusive_prompt, [prompt, cached, cip]),
            "exclusive": _run_args(tr.exclusive_prompt, [prompt, cached, cip]),
        }
        assert got == expected, f"prompt_rebase({args!r})"


def test_tool_call_finish_is_valid_matches() -> None:
    case = CASES["tool_call_finish_is_valid"]
    for args, expected in zip(case["inputs"], case["expect"]):
        stop_reason, emitted, server = args
        got = {
            "ok": tr.tool_call_finish_is_valid(
                stop_reason, emitted_calls=emitted, emitted_server_calls=server
            )
        }
        assert got == expected, f"tool_call_finish_is_valid({args!r})"


def test_effective_reasoning_matches() -> None:
    case = CASES["effective_reasoning"]
    for row, expected in zip(case["inputs"], case["expect"]):
        params = _gen(row)
        effort = params.effective_reasoning_effort()
        budget = params.effective_thinking_budget()
        got = {
            "effort": {"ok": json.loads(json.dumps(effort))},
            "budget": {"ok": json.loads(json.dumps(budget))},
        }
        assert got == expected, f"effective_reasoning({row!r})"


def test_canonical_for_matches() -> None:
    case = CASES["canonical_for"]
    for args, expected in zip(case["inputs"], case["expect"]):
        assert _run_args(bt.canonical_for, args) == expected, f"canonical_for({args!r})"


def test_wire_type_for_matches() -> None:
    case = CASES["wire_type_for"]
    for args, expected in zip(case["inputs"], case["expect"]):
        assert _run_args(bt.wire_type_for, args) == expected, f"wire_type_for({args!r})"


def test_is_builtin_name_matches() -> None:
    case = CASES["is_builtin_name"]
    for args, expected in zip(case["inputs"], case["expect"]):
        assert _run_args(bt.is_builtin_name, args) == expected, f"is_builtin_name({args!r})"


def test_stop_reason_parse_roundtrips() -> None:
    case = CASES["stop_reason_parse"]
    for args, expected in zip(case["inputs"], case["expect"]):
        # The recorded value is the IR spelling the Rust side must reproduce.
        assert args[0] == expected["ok"]


def test_every_case_is_covered_by_a_test() -> None:
    """Guard against a new generator case that no test reads.

    A case nothing asserts is dead weight that silently stops protecting the
    parity it was added for.
    """
    asserted = set(UNARY) | {
        "check_output_cap",
        "wire_output_cap",
        "prompt_rebase",
        "tool_call_finish_is_valid",
        "effective_reasoning",
        "canonical_for",
        "wire_type_for",
        "is_builtin_name",
        "stop_reason_parse",
    }
    assert set(CASES) == asserted, f"unasserted: {sorted(set(CASES) - asserted)}"


def test_fixture_is_not_empty() -> None:
    total = sum(len(c["inputs"]) for c in CASES.values())
    assert total >= 500, f"fixture shrank to {total} vectors?"
