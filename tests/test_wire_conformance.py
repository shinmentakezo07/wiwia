"""Cross-language wire-codec conformance: the Python half.

Reads tests/fixtures/wire_conformance.json (generated from THIS implementation
by scripts/gen_wire_conformance.py) and asserts every recorded expectation.
The Rust twins are wiwi-rust/crates/wiwi-wire/tests/conformance.rs and
wiwi-rust/crates/wiwi-providers/tests/conformance.rs.

Its job is to catch a careless regeneration before the Rust tests read the
same file and report a spurious cross-language difference.
"""

from __future__ import annotations

import copy
import json
import sys
from pathlib import Path
from typing import Any

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import scripts.gen_wire_conformance as gen
from wiwi.core.context import RequestContext
from wiwi.ir import types as ir
from wiwi.providers import registry as provider_registry
from wiwi.wire import anthropic_messages as am
from wiwi.wire import openai_chat as oc
from wiwi.wire import openai_completions as ocomp
from wiwi.wire import openai_responses as ores

FIXTURE = Path(__file__).parent / "fixtures" / "wire_conformance.json"
CASES = {c["name"]: c for c in json.loads(FIXTURE.read_text())["cases"]}

DECODERS = {
    "openai_chat": oc.decode_request,
    "anthropic_messages": am.decode_request,
    "openai_responses": ores.decode_request,
    "openai_completions": ocomp.decode_request,
}

ENCODERS = {
    "openai_chat": oc.encode_response,
    "anthropic_messages": am.encode_response,
    "openai_responses": ores.encode_response,
    "openai_completions": ocomp.encode_response,
}

ERROR_BODIES = {
    "openai_chat": oc.error_body,
    "anthropic_messages": am.error_body,
    "openai_responses": ores.error_body,
    "openai_completions": oc.error_body,
}


@pytest.mark.parametrize("name", sorted(n for n in CASES if n.startswith("decode:")))
def test_decode_requests_match(name: str) -> None:
    case = CASES[name]
    fn = DECODERS[case["dialect"]]
    for body, expected in zip(case["inputs"], case["expect"]):
        assert gen._safe_decode(fn, body) == expected, body


@pytest.mark.parametrize("name", sorted(n for n in CASES if n.startswith("encode_response:")))
def test_encode_response_matches(name: str) -> None:
    case = CASES[name]
    dialect = case["dialect"]
    fn = ENCODERS[dialect]
    for inp, expected in zip(case["inputs"], case["expect"]):
        ctx = RequestContext(surface="chat", ir_req=ir.Request(model="m", messages=[]))
        got = gen._safe_call(
            lambda i=inp, c=ctx, f=fn:
                f(c, gen.parse_turn(i["turn"]), i["model"], i["req_id"])
        )
        assert got == expected, inp["req_id"]


@pytest.mark.parametrize("name", sorted(n for n in CASES if n.startswith("error_body:")))
def test_error_bodies_match(name: str) -> None:
    case = CASES[name]
    dialect = case["dialect"]
    fn = ERROR_BODIES[dialect]
    for inp, expected in zip(case["inputs"], case["expect"]):
        if dialect == "anthropic_messages":
            got = gen._safe_call(
                lambda i=inp: fn(i["status"], i["etype"], i["message"], i["request_id"])
            )
        else:
            got = gen._safe_call(
                lambda i=inp: fn(i["status"], i["etype"], i["message"])
            )
        assert got == expected, inp


@pytest.mark.parametrize("name", sorted(n for n in CASES if n.startswith("stream:")))
def test_stream_encoding_matches(name: str) -> None:
    case = CASES[name]
    dialect = case["dialect"]
    for inp, expected in zip(case["inputs"], case["expect"]):
        got = {"ok": gen._run_stream(
            dialect, inp["model"], inp["req_id"], inp["events"], inp["include_usage"],
        )}
        assert got == expected, inp["req_id"]


@pytest.mark.parametrize("name", sorted(n for n in CASES if n.startswith("provider_encode:")))
def test_provider_encode_matches(name: str) -> None:
    case = CASES[name]
    ptype = case["provider_type"]
    for inp, expected in zip(case["inputs"], case["expect"]):
        def _call(ptype: str = ptype, inp: dict[str, Any] = inp) -> Any:
            adapter = provider_registry.fresh_adapter(ptype)
            return adapter.encode_request(
                gen.parse_request(inp["request"]),
                inp["model_id"],
                copy.deepcopy(inp["deployment_params"]),
            )
        assert gen._safe_call(_call) == expected, inp


def test_every_case_is_covered() -> None:
    asserted = {
        n for n in CASES
        if n.startswith((
            "decode:", "encode_response:", "error_body:", "stream:", "provider_encode:",
        ))
    }
    assert set(CASES) == asserted, f"unasserted: {sorted(set(CASES) - asserted)}"


def test_fixture_is_not_empty() -> None:
    total = sum(len(c["inputs"]) for c in CASES.values())
    assert total >= 400, f"fixture shrank to {total} vectors"
