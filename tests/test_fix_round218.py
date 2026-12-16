"""Round 218 — AUDIT #629: typed-wrong passthrough scalars rode to the upstream
verbatim, and the output-token cap had no range.

A modelled sampling param is coerced and a malformed value is treated as unset
(AUDIT #83). The fields each surface forwarded *without* modelling — ``user``,
``frequency_penalty``, ``logit_bias``, ``store``, ``metadata``, ... — escaped
that: they rode ``Request.extras`` to the provider exactly as sent, which
either 400'd upstream naming nothing the caller could find in its own request
or was ignored by a lenient server. They now get the same None-drop.

The output-token cap was an integer with no range, so ``max_tokens: 10**18``
was forwarded for the provider to refuse. Out of range is now a 400 at the
gateway. ``0`` stays a real cap (UPDATE.md Round 198, AUDIT #584).

Each codec's table states the type its provider's wire defines. Three guesses
at those types were wrong when this was written and would have dropped a
legitimate value silently, so the tables are tested entry by entry against a
real value, and the traps are pinned by name:

- ``logprobs`` is an integer 0-5 on the legacy Completions API and a boolean
  on Chat — the two surfaces cannot share a table.
- Anthropic's ``fallbacks`` takes a list of request objects OR the literal
  ``"default"``; ``container`` an id or a parameters object.
- Chat's ``prediction.content`` is a string OR an array of text parts.
"""

import httpx
import orjson
import pytest
import respx
from asgi_lifespan import LifespanManager
from httpx import ASGITransport, AsyncClient

from wiwi.config import load_config_from_string
from wiwi.ir import translation as tr
from wiwi.server.app import create_app
from wiwi.wire import anthropic_messages as am
from wiwi.wire import openai_chat as oc
from wiwi.wire import openai_completions as comp
from wiwi.wire import openai_responses as orp

URL = "https://up.test/v1/chat/completions"
MASTER = "sk-wiwi-master-test"
ANTH = {"x-api-key": MASTER, "anthropic-version": "2023-06-01"}
BIG = 10 ** 18
OK_BODY = {
    "id": "cmpl-1",
    "object": "chat.completion",
    "created": 1,
    "model": "gpt",
    "choices": [{"index": 0,
                 "message": {"role": "assistant", "content": "ok"},
                 "finish_reason": "stop"}],
    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
}

CONFIG = f"""
general_settings:
  master_key: {MASTER}
  database_url: "sqlite+aiosqlite:///:memory:"
providers:
  - name: p
    provider: openai
    base_url: https://up.test/v1
    keys: [{{label: k1, key: sk-a}}]
model_list:
  - model_name: m
    wiwi_params: {{provider: p, model: gpt}}
"""

JUNK = [None, 0, -7, BIG, 1.234567, "zzqx", True, False, [], [None], [""],
        {}, {"a": 1}, {"a": "b"}, {"a": None}, {"a": [1]}]
PREDICATES = (tr.wire_str, tr.wire_int, tr.wire_number, tr.wire_bool_ok,
              tr.wire_str_map, tr.wire_number_map, tr.wire_str_list,
              tr.wire_object, tr.wire_array, tr.wire_str_or_object,
              tr.wire_array_or_str)

MSG = [{"role": "user", "content": "hi"}]


# ---------------------------------------------------------------------------
# the helpers
# ---------------------------------------------------------------------------

@pytest.mark.parametrize("value", JUNK)
def test_type_predicates_are_total(value):
    """They run on the request hot path for every carried param: any value
    yields a boolean, never an exception."""
    for pred in PREDICATES:
        assert isinstance(pred(value), bool), (pred.__name__, value)


def test_a_bool_is_not_a_number_or_an_integer():
    """``isinstance(True, int)`` is True; ``top_logprobs: true`` is a client
    bug, not ``1`` — the same rule ``coerce_int`` already applies."""
    assert not tr.wire_int(True) and not tr.wire_number(True)
    assert tr.wire_int(1) and tr.wire_number(0) and tr.wire_number(-0.5)


def test_an_integral_float_is_an_integer_like_every_modelled_param():
    """``ir.coerce_int`` accepts ``max_tokens: 5.0``; the passthrough integers
    follow that rule rather than a stricter one of their own."""
    body = {"model": "m", "messages": MSG}
    assert oc.decode_request({**body, "top_logprobs": 5.0}).extras["top_logprobs"] == 5.0
    assert "top_logprobs" not in oc.decode_request({**body, "top_logprobs": 5.5}).extras


def test_drop_malformed_keeps_well_typed_and_unlisted_values():
    extras = {"user": "u-1", "frequency_penalty": "zzqx",
              "logit_bias": {"50256": -100}, "store": "zzqx",
              "zz_future_param": {"a": [1]}}
    out = tr.drop_malformed(extras, {
        "user": tr.wire_str, "frequency_penalty": tr.wire_number,
        "logit_bias": tr.wire_number_map, "store": tr.wire_bool_ok})
    assert out == {"user": "u-1", "logit_bias": {"50256": -100},
                   "zz_future_param": {"a": [1]}}


@pytest.mark.parametrize("value,expected", [
    (None, None), ("50", None), (1.5, None), (True, None), ([], None),
    (0, 0), (16, 16), (tr.MAX_OUTPUT_TOKENS, tr.MAX_OUTPUT_TOKENS)])
def test_wire_output_cap(value, expected):
    """Malformed is None-dropped like every modelled param; ``0`` and anything
    a 32-bit integer can hold pass."""
    assert tr.wire_output_cap(value, "max_tokens") == expected


@pytest.mark.parametrize("value", [-1, tr.MAX_OUTPUT_TOKENS + 1, BIG])
def test_wire_output_cap_rejects_out_of_range(value):
    """A cap is never dropped silently — that would uncap the completion — and
    never forwarded for the provider to refuse."""
    with pytest.raises(ValueError, match="'max_tokens'"):
        tr.wire_output_cap(value, "max_tokens")


# ---------------------------------------------------------------------------
# every table entry, against a real value
# ---------------------------------------------------------------------------

#: A value the wire really accepts, for every entry of every table — taken
#: from the provider's own definition of the field (openai-python
#: ``chat/completion_create_params`` and ``response_create_params``;
#: anthropic-sdk-python ``beta/message_create_params``). Keyed on the FIELD,
#: not on the predicate: a wrong type fails here on the real value.
#: ``fallbacks`` typed as model names, ``prediction`` as a string map and
#: ``container`` as an object each dropped a legitimate request.
REAL = {
    ("openai_chat", "user"): "user-abc123",
    ("openai_chat", "service_tier"): "auto",
    ("openai_chat", "safety_identifier"): "u-7f3a",
    ("openai_chat", "prompt_cache_key"): "cache-1",
    ("openai_chat", "prompt_cache_retention"): "24h",
    ("openai_chat", "verbosity"): "low",
    ("openai_chat", "store"): False,
    ("openai_chat", "logprobs"): True,
    ("openai_chat", "top_logprobs"): 5,
    ("openai_chat", "frequency_penalty"): 0.5,
    ("openai_chat", "presence_penalty"): -0.5,
    ("openai_chat", "logit_bias"): {"50256": -100},
    ("openai_chat", "metadata"): {"a": "b"},
    ("openai_chat", "modalities"): ["text", "audio"],
    ("openai_chat", "prediction"): {"type": "content",
                                    "content": [{"type": "text", "text": "x"}]},
    ("openai_chat", "audio"): {"voice": "alloy", "format": "wav"},
    ("openai_chat", "moderation"): {"model": "omni-moderation-latest"},
    ("openai_chat", "prompt_cache_options"): {"mode": "explicit"},
    ("openai_chat", "web_search_options"): {"search_context_size": "medium"},
    ("openai_completions", "user"): "user-abc123",
    ("openai_completions", "frequency_penalty"): 0.5,
    ("openai_completions", "presence_penalty"): -0.5,
    ("openai_completions", "logit_bias"): {"50256": -100},
    ("openai_responses", "user"): "user-abc123",
    ("openai_responses", "service_tier"): "priority",
    ("openai_responses", "truncation"): "auto",
    ("openai_responses", "prompt_cache_key"): "cache-1",
    ("openai_responses", "prompt_cache_retention"): "24h",
    ("openai_responses", "safety_identifier"): "u-7f3a",
    ("openai_responses", "store"): False,
    ("openai_responses", "background"): True,
    ("openai_responses", "top_logprobs"): 5,
    ("openai_responses", "metadata"): {"a": "b"},
    ("openai_responses", "context_management"): [{"type": "compaction",
                                                  "compact_threshold": 100}],
    ("openai_responses", "background_options"): {"completion_window": "2h"},
    ("openai_responses", "image"): {"context_compression": "disabled"},
    ("openai_responses", "moderation"): {"model": "omni-moderation-latest"},
    ("openai_responses", "prompt_cache_options"): {"mode": "explicit"},
    ("openai_responses", "storage_routing"): {"routing_key": "rk"},
    ("openai_responses", "stream_options"): {"include_obfuscation": False},
    ("openai_responses", "access_programs"): {"cyber": "standard"},
    ("anthropic_messages", "service_tier"): "standard_only",
    ("anthropic_messages", "speed"): "fast",
    ("anthropic_messages", "metadata"): {"user_id": "u1"},
    ("anthropic_messages", "cache_control"): {"type": "ephemeral"},
    # An id, OR a parameters object: the sample is the spelling a guess gets
    # wrong. Same for ``fallbacks`` above — a list, OR that literal string.
    ("anthropic_messages", "container"): "c_1",
    ("anthropic_messages", "context_management"): {
        "edits": [{"type": "clear_tool_uses_20250919"}]},
    ("anthropic_messages", "mcp_servers"): [
        {"type": "url", "url": "https://mcp.example/sse"}],
    # A list of request objects, OR the literal string.
    ("anthropic_messages", "fallbacks"): "default",
}

CODECS = (oc, comp, orp, am)
BASE = {
    oc: {"model": "m", "messages": MSG},
    comp: {"model": "m", "prompt": "hi"},
    orp: {"model": "m", "input": "hi"},
    am: {"model": "m", "max_tokens": 10, "messages": MSG},
}


def _name(codec) -> str:
    return codec.__name__.split(".")[-1]


def _typed_wrong(pred) -> object:
    """A value the predicate rejects, out of the two spellings of junk."""
    for junk in (7, "zzqx"):
        if not pred(junk):
            return junk
    raise AssertionError(f"{pred.__name__} accepts both junk values")


@pytest.mark.parametrize("codec", CODECS, ids=_name)
def test_every_table_entry_has_a_sample(codec):
    """No entry without a real value to be tested against: a field added to a
    table must come with one the wire accepts."""
    assert {f for c, f in REAL if c == _name(codec)} == set(codec._TYPED_PASSTHROUGH)


@pytest.mark.parametrize("codec", CODECS, ids=_name)
def test_every_table_entry_drops_a_typed_wrong_value(codec):
    for field, pred in codec._TYPED_PASSTHROUGH.items():
        bad = _typed_wrong(pred)
        req = codec.decode_request({**BASE[codec], field: bad})
        assert field not in req.extras, (field, bad)


@pytest.mark.parametrize("codec", CODECS, ids=_name)
def test_every_table_entry_carries_what_the_wire_accepts(codec):
    """The predicate must accept the field's real value, so a wrong type fails
    here. Where the wire allows a field more than one spelling, the sample is
    the one a naive guess gets wrong; the other spelling has a named test
    below. A leniency rule of this gateway (``5.0`` for an integer) is not a
    wire definition and has a named test too."""
    for field in codec._TYPED_PASSTHROUGH:
        real = REAL[(_name(codec), field)]
        req = codec.decode_request({**BASE[codec], field: real})
        assert req.extras.get(field) == real, (field, real)


def test_anthropic_types_every_param_it_carries():
    assert set(am._TYPED_PASSTHROUGH) == set(am._PASSTHROUGH_KEYS)


def test_an_inner_bad_value_drops_the_whole_field():
    """``logit_bias`` is a map of token id to number: one bad entry makes the
    provider reject the whole field, so the whole field is unset."""
    req = oc.decode_request({"model": "m", "messages": MSG,
                             "logit_bias": {"50256": -100, "42": "zzqx"},
                             "metadata": {"a": "b", "c": 1}})
    assert "logit_bias" not in req.extras and "metadata" not in req.extras


def test_an_unknown_key_is_never_touched():
    """A field no table mentions is carried as sent — the tables are a ratchet,
    not a gate on what a client may send."""
    req = oc.decode_request({"model": "m", "messages": MSG, "zz_future_param": 7})
    assert req.extras["zz_future_param"] == 7


# ---------------------------------------------------------------------------
# the traps, by name
# ---------------------------------------------------------------------------

def test_legacy_logprobs_is_refused_not_dropped():
    """``logprobs`` is an integer 0-5 on the legacy API and a boolean on Chat.
    A truthy request is a loud 400 — the surface cannot render logprobs — and
    must never be dropped by a table borrowed from Chat."""
    with pytest.raises(comp.DialectError, match="logprobs"):
        comp.decode_request({"model": "m", "prompt": "hi", "logprobs": 5})
    # The no-op spelling rides as before.
    assert comp.decode_request({"model": "m", "prompt": "hi", "logprobs": False}
                               ).extras["logprobs"] is False


def test_anthropic_fallbacks_also_takes_a_chain_of_request_objects():
    """The other spelling of the field: ``REAL`` pins the literal string."""
    chain = [{"model": "m2", "max_tokens": 64}]
    req = am.decode_request({**BASE[am], "fallbacks": chain})
    assert req.extras["fallbacks"] == chain


def test_anthropic_container_is_also_a_parameters_object():
    """The other spelling of the field: ``REAL`` pins the bare id."""
    params = {"id": "c_1", "skills": [{"type": "anthropic", "skill_id": "s"}]}
    req = am.decode_request({**BASE[am], "container": params})
    assert req.extras["container"] == params


def test_a_cap_or_output_selector_is_not_none_dropped():
    """``include`` decides what the response carries and ``max_tool_calls`` is
    a cap: treating a malformed value as unset would answer a request the
    caller did not make. They are deliberately in no table, so they keep
    today's behaviour — forwarded for the provider to refuse by name."""
    body = BASE[orp]
    assert orp.decode_request({**body, "include": "zzqx"}).extras["include"] == "zzqx"
    assert orp.decode_request(
        {**body, "max_tool_calls": "zzqx"}).extras["max_tool_calls"] == "zzqx"


def test_anthropic_digit_string_cap_is_range_checked_too():
    """This codec accepts digit strings (AUDIT #325); the range rule applies
    to what they resolve to."""
    assert am.decode_request({"model": "m", "max_tokens": "77", "messages": MSG}
                             ).gen_params.max_tokens == 77
    with pytest.raises(ValueError, match="'max_tokens'"):
        am.decode_request({"model": "m", "max_tokens": str(BIG), "messages": MSG})
    with pytest.raises(ValueError, match="'max_output_tokens'"):
        orp.decode_request({"model": "m", "input": "hi", "max_output_tokens": -1})
    with pytest.raises(ValueError, match="'max_completion_tokens'"):
        oc.decode_request({"model": "m", "messages": MSG,
                           "max_completion_tokens": tr.MAX_OUTPUT_TOKENS + 1})


# ---------------------------------------------------------------------------
# through the real app
# ---------------------------------------------------------------------------

async def _with_client(upstream, body):
    @respx.mock
    async def _run():
        respx.post(URL).mock(side_effect=upstream)
        app = create_app(load_config_from_string(CONFIG))
        async with LifespanManager(app), AsyncClient(
                transport=ASGITransport(app=app), base_url="http://t") as c:
            return await body(c)

    return await _run()


@pytest.mark.parametrize("path,payload,headers,field", [
    ("/v1/chat/completions", {"model": "m", "messages": MSG, "max_tokens": BIG},
     {"Authorization": f"Bearer {MASTER}"}, "max_tokens"),
    ("/v1/chat/completions",
     {"model": "m", "messages": MSG, "max_completion_tokens": -1},
     {"Authorization": f"Bearer {MASTER}"}, "max_completion_tokens"),
    ("/v1/completions", {"model": "m", "prompt": "hi", "max_tokens": 2 ** 31},
     {"Authorization": f"Bearer {MASTER}"}, "max_tokens"),
    ("/v1/responses", {"model": "m", "input": "hi", "max_output_tokens": BIG},
     {"Authorization": f"Bearer {MASTER}"}, "max_output_tokens"),
    ("/v1/messages", {"model": "m", "max_tokens": BIG, "messages": MSG},
     ANTH, "max_tokens"),
    ("/v1/messages", {"model": "m", "max_tokens": -7, "messages": MSG},
     ANTH, "max_tokens"),
])
async def test_an_out_of_range_cap_is_a_400_naming_the_field(path, payload, headers,
                                                              field):
    """Pre-fix every one of these was forwarded; the caller got whatever the
    provider chose to say about a request it could not represent."""
    hits: list[int] = []

    def _upstream(request: httpx.Request) -> httpx.Response:
        hits.append(1)
        return httpx.Response(200, json=OK_BODY)

    r = await _with_client(_upstream, lambda c: c.post(path, json=payload,
                                                       headers=headers))
    assert r.status_code == 400, r.text
    assert field in r.json()["error"]["message"]
    assert hits == [], "an unrepresentable cap must not reach the upstream"


async def test_zero_is_still_a_real_cap():
    """Anthropic documents ``max_tokens: 0`` as the cache pre-warm signal
    (UPDATE.md Round 198); the range rule must not start at one."""
    seen: list[dict] = []

    def _upstream(request: httpx.Request) -> httpx.Response:
        seen.append(orjson.loads(request.content))
        return httpx.Response(200, json=OK_BODY)

    r = await _with_client(_upstream, lambda c: c.post(
        "/v1/messages", headers=ANTH,
        json={"model": "m", "max_tokens": 0, "messages": MSG}))
    assert r.status_code == 200, r.text
    assert seen[0]["max_tokens"] == 0


async def test_typed_wrong_scalars_never_reach_the_upstream():
    seen: list[dict] = []

    def _upstream(request: httpx.Request) -> httpx.Response:
        seen.append(orjson.loads(request.content))
        return httpx.Response(200, json=OK_BODY)

    async def _both(c):
        h = {"Authorization": f"Bearer {MASTER}"}
        bad = await c.post("/v1/chat/completions", headers=h, json={
            "model": "m", "messages": MSG, "user": 7,
            "frequency_penalty": "zzqx", "logit_bias": "x", "store": "zzqx",
            "metadata": 5})
        good = await c.post("/v1/chat/completions", headers=h, json={
            "model": "m", "messages": MSG, "user": "u-1",
            "frequency_penalty": 0.5, "logit_bias": {"50256": -100},
            "store": False, "metadata": {"a": "b"}})
        return bad.status_code, good.status_code

    assert await _with_client(_upstream, _both) == (200, 200)
    for key in ("user", "frequency_penalty", "logit_bias", "store", "metadata"):
        assert key not in seen[0], key
        assert key in seen[1], key
    assert seen[1]["logit_bias"] == {"50256": -100}
