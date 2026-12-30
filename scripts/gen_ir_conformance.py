"""Generate the IR conformance fixture shared by the Python and Rust suites.

The fixture is a golden-vector table: each case names an IR helper and a list
of inputs, and "expect" records what the PYTHON implementation returns. Python
is the source of truth for the canonical IR (the Rust port is derived from it),
so this script is the only writer. Both suites then assert their own
implementation against the recorded expectations:

* tests/test_ir_conformance.py runs every case against wiwi.ir
  (a self-check that catches a careless regeneration).
* wiwi-rust/crates/wiwi-ir/tests/conformance.rs runs the same cases against
  wiwi-ir (the actual cross-language parity gate).

Usage:

    python3 scripts/gen_ir_conformance.py          # rewrite the fixture
    python3 scripts/gen_ir_conformance.py --check  # verify it is current

A --check failure means someone changed an IR helper without regenerating,
which is exactly the drift this file exists to catch.
"""

from __future__ import annotations

import argparse
import json
import math
import sys
from collections.abc import Callable
from pathlib import Path
from typing import Any

from wiwi.ir import builtin_tools as bt
from wiwi.ir import translation as tr
from wiwi.ir import types as t

FIXTURE = Path("tests/fixtures/ir_conformance.json")

# Values chosen to hit every guard the helpers carry (AUDIT
# #83/#194/#351/#388/#562/#563/#564/#591/#592/#593/#629/#681/#682/#683):
# hostile types, bools where ints are expected, integral vs fractional floats,
# empty strings, and values just inside/outside each documented boundary.
HOSTILE: list[Any] = [
    True, False, 0, 1, -1, 2, 1.0, 0.0, -0.0, 5.0, 5.5, -5.5,
    "5", "0", "true", "", "  ", None, [], [1], {}, {"a": 1},
    1024, 2048, 2049, 8000, 16000, 16001, 32000, 48000, 48001, 64000,
    2 ** 31 - 1, 2 ** 31, -2 ** 31, 2 ** 53, 2 ** 62,
]


def _jsonable(value: Any) -> Any:
    """Every probe input and output must survive json.dumps UNCHANGED.

    Inputs outside the i64 range are rejected rather than baked in as a known
    difference: serde_json parses integers as i64/u64 only, so a Python bignum
    would saturate on the Rust side and every reader of this fixture would have
    to re-justify the row.
    """
    if isinstance(value, bool):
        return value
    if isinstance(value, int) and not -(2 ** 63) <= value < 2 ** 63:
        raise ValueError(f"not JSON-portable: {value}")
    if isinstance(value, float) and (
        math.isnan(value) or math.isinf(value)
    ):
        raise ValueError(f"not JSON-portable: {value}")
    if isinstance(value, list):
        return [_jsonable(v) for v in value]
    if isinstance(value, tuple):
        return [_jsonable(v) for v in value]
    if isinstance(value, dict):
        return {str(k): _jsonable(v) for k, v in value.items()}
    return value


def _safe(fn: Callable[..., Any], *args: Any) -> dict[str, Any]:
    """Run a helper, encoding a raise as {"raise": [type, message]}.

    Rust represents failure as Err(String) rather than a panic, so the fixture
    records the error TEXT and the Rust test compares against it.
    """
    try:
        return {"ok": _jsonable(fn(*args))}
    except Exception as exc:  # noqa: BLE001 - deliberately total
        return {"raise": [type(exc).__name__, str(exc)]}


def build() -> dict[str, Any]:
    cases: list[dict[str, Any]] = []

    def case(name: str, fn: Callable[..., Any], inputs: list[Any]) -> None:
        cases.append({
            "name": name,
            "inputs": [_jsonable(v) for v in inputs],
            "expect": [_safe(fn, v) for v in inputs],
        })

    # -- unary helpers over hostile values -------------------------------
    unary = [
        ("coerce_int", t.coerce_int),
        ("coerce_float", tr.coerce_float),
        ("wire_bool", tr.wire_bool),
        ("wire_bool_opt", tr.wire_bool_opt),
        ("wire_int", tr.wire_int),
        ("wire_number", tr.wire_number),
        ("wire_bool_ok", tr.wire_bool_ok),
        ("wire_str", tr.wire_str),
        ("wire_str_map", tr.wire_str_map),
        ("wire_number_map", tr.wire_number_map),
        ("wire_str_list", tr.wire_str_list),
        ("wire_object", tr.wire_object),
        ("wire_array", tr.wire_array),
        ("wire_str_or_object", tr.wire_str_or_object),
        ("wire_array_or_str", tr.wire_array_or_str),
    ]
    for name, fn in unary:
        case(name, fn, HOSTILE)

    # -- effort / budget ladders ----------------------------------------
    levels = [
        "none", "minimal", "low", "medium", "high", "xhigh", "max",
        "hight", "NONE", "", "Low", "none ",
    ]
    case("effort_to_thinking_budget", t.effort_to_thinking_budget, levels)
    case(
        "thinking_budget_to_effort",
        t.thinking_budget_to_effort,
        [0, -5, 1, 1023, 1024, 1025, 2048, 2049, 8000, 16000, 16001,
         32000, 48000, 48001, 64000, 10 ** 6],
    )

    # -- finish reason vocabulary ---------------------------------------
    finishes = [
        "stop", "length", "tool_calls", "function_call", "tool_use",
        "max_tokens", "end_turn", "stop_sequence", "error",
        "content_filter", "junk", "",
    ]
    case("normalize_finish_reason", tr.normalize_finish_reason, finishes)
    ir_reasons = [
        "stop", "length", "tool_call", "content_filter", "pause_turn",
        "stop_sequence", "context_window_exceeded", "compaction", "junk", "",
    ]
    case("ir_to_openai_finish", tr.ir_to_openai_finish, ir_reasons)

    # -- output-token cap -----------------------------------------------
    caps = [None, -1, 0, 1, 1024, 2 ** 31 - 2, 2 ** 31 - 1, 2 ** 31]
    case("check_output_cap", lambda c: tr.check_output_cap(c, "max_tokens"), caps)
    case(
        "wire_output_cap",
        lambda c: tr.wire_output_cap(c, "max_tokens"),
        caps + ["5", True, [], {}],
    )

    # -- prompt re-base (two-way, over the three conventions) -----------
    rebase = []
    for prompt in (0, 100, -5):
        for cached in (0, 40):
            for cip in (None, True, False):
                rebase.append([prompt, cached, cip])
    cases.append({
        "name": "prompt_rebase",
        "inputs": rebase,
        "expect": [
            {
                "inclusive": _safe(tr.inclusive_prompt, p, c, cip),
                "exclusive": _safe(tr.exclusive_prompt, p, c, cip),
            }
            for p, c, cip in rebase
        ],
    })

    # -- tool-turn validity (two counts, cross product) ------------------
    tcv = []
    for stop_reason in ("tool_call", "stop", "length", "content_filter"):
        for emitted in range(3):
            for server in range(3):
                tcv.append([stop_reason, emitted, server])
    cases.append({
        "name": "tool_call_finish_is_valid",
        "inputs": tcv,
        "expect": [
            {
                "ok": tr.tool_call_finish_is_valid(
                    sr, emitted_calls=e, emitted_server_calls=s
                )
            }
            for sr, e, s in tcv
        ],
    })

    # -- effective_* precedence (the full cross product) -----------------
    eff = []
    for reasoning_effort in (None, "high", "none", "hight", ""):
        for thinking_type in (None, "enabled", "adaptive", "disabled"):
            for effort in (None, "low"):
                for budget in (None, 0, 32000):
                    eff.append([reasoning_effort, thinking_type, effort, budget])

    def _gen(row: list[Any]) -> t.GenParams:
        re_, tt, ef, tb = row
        return t.GenParams(
            reasoning_effort=re_, thinking_type=tt, effort=ef, thinking_budget=tb
        )

    cases.append({
        "name": "effective_reasoning",
        "inputs": eff,
        "expect": [
            {
                "effort": _safe(lambda r=row: _gen(r).effective_reasoning_effort()),
                "budget": _safe(lambda r=row: _gen(r).effective_thinking_budget()),
            }
            for row in eff
        ],
    })

    # -- builtin tool registry matrix ------------------------------------
    surfaces = [
        "anthropic", "openai_responses", "openai_chat", "openrouter",
        "gemini", "nope", "",
    ]
    wire_types = [
        "web_search_20250305", "web_search", "web_search_20991231",
        "web_search_preview", "web_search_2025_08_26", "tool_search",
        "tool_search_tool_bm25", "tool_search_tool_bm25_20251119",
        "tool_search_tool_regex", "tool_search_tool_regex_20251119",
        "google_search", "openrouter:web_search",
        "code_execution_20250522", "",
    ]
    canon = [[s, w] for s in surfaces for w in wire_types]
    cases.append({
        "name": "canonical_for",
        "inputs": canon,
        "expect": [_safe(bt.canonical_for, s, w) for s, w in canon],
    })

    canonicals = ["web_search", "tool_search_bm25", "tool_search_regex", "nope", ""]
    wt_for = [[s, c] for s in surfaces for c in canonicals]
    cases.append({
        "name": "wire_type_for",
        "inputs": wt_for,
        "expect": [_safe(bt.wire_type_for, s, c) for s, c in wt_for],
    })

    names = canonicals + ["Web_Search", " tool_search_bm25"]
    cases.append({
        "name": "is_builtin_name",
        "inputs": [[n] for n in names],
        "expect": [_safe(bt.is_builtin_name, n) for n in names],
    })

    # -- enum round-trip ---------------------------------------------------
    # LEGAL IR spellings only. Python's StopReason is a closed Literal, so an
    # illegal spelling ("junk") has no Python-side value to record; the Rust
    # enum's extra "degrade unknown to Stop" behaviour is a Rust-only totality
    # guarantee and is covered by that crate's own unit test, not here.
    legal = [
        "stop", "length", "tool_call", "content_filter", "pause_turn",
        "stop_sequence", "context_window_exceeded", "compaction",
    ]
    cases.append({
        "name": "stop_reason_parse",
        "inputs": [[s] for s in legal],
        "expect": [{"ok": s} for s in legal],
    })

    return {
        "_comment": (
            "Golden IR vectors. Python is the source of truth; regenerate with "
            "scripts/gen_ir_conformance.py. Asserted by "
            "tests/test_ir_conformance.py and "
            "wiwi-rust/crates/wiwi-ir/tests/conformance.rs."
        ),
        "cases": cases,
    }


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description="Regenerate the IR conformance fixture.")
    ap.add_argument(
        "--check",
        action="store_true",
        help="exit 1 when the fixture is stale instead of writing it",
    )
    args = ap.parse_args(argv)

    payload = build()
    text = json.dumps(payload, indent=2, sort_keys=True) + "\n"

    if args.check:
        current = FIXTURE.read_text() if FIXTURE.exists() else ""
        if current != text:
            print(f"{FIXTURE} is stale; rerun without --check", file=sys.stderr)
            return 1
        print(f"{FIXTURE} is current ({len(payload['cases'])} cases)")
        return 0

    FIXTURE.parent.mkdir(parents=True, exist_ok=True)
    FIXTURE.write_text(text)
    n = len(payload["cases"])
    vectors = sum(len(c["inputs"]) for c in payload["cases"])
    print(f"wrote {FIXTURE} - {n} cases, {vectors} vectors")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
