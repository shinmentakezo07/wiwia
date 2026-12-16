"""Round 217 — AUDIT #626/#627/#628: a typed-wrong response id, and the only
live key charged for a deployment fault.

#626 — ``previous_response_id`` was checked for truthiness only and then bound
straight into the store's SELECT, so a list or object escaped as a 500.

#627 — under the default ``failover_mode: any_error`` every non-200 cooled the
key it arrived on. With one live key there is nothing to rotate to, so one
transient ``5xx`` (or a dropped stream) removed the only credential: the
request lost its retry and every model on the account answered ``503 no
healthy deployment`` for the whole cooling window.

#628 — the retry backoff slept even when nothing could be picked when it ended,
so a refusal whose cooling window outlasted the backoff cap held the request
for five seconds before reporting the very error it already had.

The tests drive the real app through ``run_chat_like``: one provider, one key,
no fallbacks — the most common shape, and the one the old cooling hurt most.
"""

import time

import httpx
import orjson
import pytest
import respx
from asgi_lifespan import LifespanManager
from httpx import ASGITransport, AsyncClient
from sqlalchemy.ext.asyncio import create_async_engine

from wiwi.config import load_config_from_string
from wiwi.router.router import ProviderAccount, ProviderKey
from wiwi.server.app import create_app
from wiwi.server.response_store import ResponseStore

URL = "https://up.test/v1/chat/completions"
MASTER = "sk-wiwi-master-test"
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


def _config(num_retries: int = 2, keys: str = "{label: k1, key: sk-a}",
            models: tuple[str, ...] = ("m",), failover_mode: str = "any_error") -> str:
    model_list = "\n".join(
        f"  - model_name: {name}\n    wiwi_params: {{provider: p, model: {name}}}"
        for name in models)
    return f"""
general_settings:
  master_key: {MASTER}
  database_url: "sqlite+aiosqlite:///:memory:"
providers:
  - name: p
    provider: openai
    base_url: https://up.test/v1
    keys: [{keys}]
router_settings:
  num_retries: {num_retries}
  failover_mode: {failover_mode}
model_list:
{model_list}
"""


async def _chat(c, content: str) -> httpx.Response:
    return await c.post("/v1/chat/completions",
                        json={"model": "m",
                              "messages": [{"role": "user", "content": content}]})


async def _with_client(config: str, upstream, body):
    """Run `body(client)` against a real app whose upstream is `upstream`."""

    @respx.mock
    async def _run():
        respx.post(URL).mock(side_effect=upstream)
        app = create_app(load_config_from_string(config))
        async with LifespanManager(app), AsyncClient(
                transport=ASGITransport(app=app),
                base_url="http://t",
                headers={"Authorization": f"Bearer {MASTER}"}) as c:
            return await body(c)

    return await _run()


# ---------------------------------------------------------------------------
# #626 — previous_response_id must be a string before it reaches the store
# ---------------------------------------------------------------------------

@pytest.mark.parametrize("bad", [[None], [{}], {"a": 1}, {"a": [1, {"b": None}]},
                                 17, 1.5, True, 0, False, [], {}])
async def test_non_string_previous_response_id_is_a_400(bad):
    """A truthy list/object used to be bound into the SELECT and escape as a
    500; a scalar was looked up and reported as a 404. Neither is an id.
    Falsy non-strings are still typed-wrong values, not an absent field."""
    r = await _with_client(
        _config(), lambda request: httpx.Response(200, json=OK_BODY),
        lambda c: c.post("/v1/responses",
                         json={"model": "m", "input": "hi", "previous_response_id": bad}))
    assert r.status_code == 400, r.text
    assert "previous_response_id" in r.json()["error"]["message"]


async def test_an_unknown_string_id_is_still_a_404():
    """The fix must not narrow the lookup: a well-typed id that does not exist
    keeps its documented answer."""
    r = await _with_client(
        _config(), lambda request: httpx.Response(200, json=OK_BODY),
        lambda c: c.post("/v1/responses",
                         json={"model": "m", "input": "hi",
                               "previous_response_id": "resp_missing"}))
    assert r.status_code == 404, r.text


async def test_an_empty_string_id_is_looked_up_and_answers_404():
    """The empty string is a string: presence is what triggers the typed gate
    and the lookup, not truthiness. It names no stored response."""
    r = await _with_client(
        _config(), lambda request: httpx.Response(200, json=OK_BODY),
        lambda c: c.post("/v1/responses",
                         json={"model": "m", "input": "hi",
                               "previous_response_id": ""}))
    assert r.status_code == 404, r.text


async def test_an_explicit_null_id_is_treated_as_absent():
    """JSON null is the absent value, not a typed-wrong one: the request runs
    as an ordinary non-chained Responses call."""
    r = await _with_client(
        _config(), lambda request: httpx.Response(200, json=OK_BODY),
        lambda c: c.post("/v1/responses",
                         json={"model": "m", "input": "hi",
                               "previous_response_id": None}))
    assert r.status_code == 200, r.text


async def test_the_store_itself_never_binds_a_non_string():
    """The store is the last line: a caller that bypasses the surface's gate
    must get "not found", not a driver error."""
    engine = create_async_engine("sqlite+aiosqlite:///:memory:")
    store = ResponseStore(engine, ttl_s=60.0)
    await store.startup()
    for bad in ([None], {"a": 1}, 17):
        assert await store.get(bad, "master") is None
    await engine.dispose()


# ---------------------------------------------------------------------------
# #627 — a deployment fault must not charge the only live key
# ---------------------------------------------------------------------------

def _account(*keys: ProviderKey) -> ProviderAccount:
    return ProviderAccount(name="p", provider_type="openai",
                           base_url="https://x/v1", keys=list(keys))


def test_a_deployment_fault_does_not_charge_the_only_live_key():
    key = ProviderKey(label="k1", secret="sk-a")
    acct = _account(key)
    for status in (408, 500, 502, 503, 504, 529):
        acct.on_result(key, status, None, failover_mode="any_error",
                       key_max_consecutive_fails=5)
        assert key.status == "active", status
        assert key.err_count == 0, status
        assert acct.healthy, status


def test_the_same_fault_still_rotates_when_a_sibling_key_exists():
    """The cooldown exists to move the next pick to another key; with one
    available, `any_error` keeps doing exactly that."""
    a, b = ProviderKey(label="k1", secret="sk-a"), ProviderKey(label="k2", secret="sk-b")
    acct = _account(a, b)
    acct.on_result(a, 500, None, failover_mode="any_error", key_max_consecutive_fails=5)
    assert a.status == "cooling"
    assert b.status == "active"
    assert acct.healthy


def test_a_dead_sibling_is_not_an_alternative():
    """Disabled, secret-less and retired keys cannot take the next pick, so
    they must not count as something to rotate to."""
    for sibling in (ProviderKey(label="k2", secret="sk-b", enabled=False),
                    ProviderKey(label="k2", secret="   "),
                    ProviderKey(label="k2", secret="sk-b", status="disabled")):
        a = ProviderKey(label="k1", secret="sk-a")
        acct = _account(a, sibling)
        acct.on_result(a, 500, None, failover_mode="any_error", key_max_consecutive_fails=5)
        assert a.status == "active", sibling


def test_credential_and_quota_signals_still_cool_the_only_key():
    """A rejected credential and a spent quota say something about the key
    itself: every model on it would fail the same way, so it still cools."""
    key = ProviderKey(label="k1", secret="sk-a")
    acct = _account(key)
    acct.on_result(key, 401, None, failover_mode="any_error", key_max_consecutive_fails=5)
    assert key.status == "cooling"
    assert key.err_count == 2
    key.recover(force=True)
    acct.on_result(key, 429, 30.0, failover_mode="any_error", key_max_consecutive_fails=5)
    assert key.status == "cooling"
    assert not acct.healthy


async def test_one_5xx_on_a_single_key_provider_is_retried():
    """The request that hit the blip is served by its own retry, and the next
    request is served too. Pre-fix: 502, then 503, one upstream hit."""
    hits: list[int] = []

    def _upstream(request: httpx.Request) -> httpx.Response:
        hits.append(1)
        if len(hits) == 1:
            return httpx.Response(500, json={"error": {"message": "transient"}})
        return httpx.Response(200, json=OK_BODY)

    async def _two(c):
        first = await _chat(c, "a")
        second = await _chat(c, "b")
        return first.status_code, second.status_code

    assert await _with_client(_config(num_retries=2), _upstream, _two) == (200, 200)
    assert len(hits) == 3


async def test_a_failure_on_one_model_leaves_its_siblings_online():
    """Three models share the account's only key. A 502 on the first used to
    answer 503 for the other two until the key's cooling window elapsed."""
    calls: list[str] = []

    def _upstream(request: httpx.Request) -> httpx.Response:
        model = orjson.loads(request.content)["model"]
        calls.append(model)
        if model == "a":
            return httpx.Response(502, text="<html>bad gateway</html>")
        return httpx.Response(200, json=OK_BODY)

    async def _three(c):
        out = []
        for model in ("a", "b", "c"):
            r = await c.post("/v1/chat/completions",
                             json={"model": model,
                                   "messages": [{"role": "user", "content": "hi"}]})
            out.append(r.status_code)
        return tuple(out)

    cfg = _config(num_retries=0, models=("a", "b", "c"))
    assert await _with_client(cfg, _upstream, _three) == (502, 200, 200)
    assert calls == ["a", "b", "c"]


async def test_a_dropped_stream_does_not_take_the_only_key_offline():
    """The stream pump charges the pool through the same `on_result`, so a
    stream that dies mid-flight must not cool the key either."""
    truncated = 'data: {"choices":[{"delta":{"content":"He"}}]}\n\n'

    def _upstream(request: httpx.Request) -> httpx.Response:
        if orjson.loads(request.content).get("stream"):
            return httpx.Response(200, text=truncated,
                                  headers={"content-type": "text/event-stream"})
        return httpx.Response(200, json=OK_BODY)

    async def _two(c):
        first = await c.post("/v1/chat/completions",
                             json={"model": "m", "stream": True,
                                   "messages": [{"role": "user", "content": "a"}]})
        second = await _chat(c, "b")
        return first.status_code, second.status_code

    assert await _with_client(_config(), _upstream, _two) == (200, 200)


@pytest.mark.parametrize("mode", ["any_error", "standard"])
async def test_num_retries_zero_still_never_hits_the_same_key_twice(mode):
    """AUDIT #597: `num_retries: 0` means the clamp's extra attempt is a
    credential failover, not a retry. It used to be the key's cooling that
    enforced that for a single-key deployment (and nothing did in `standard`)."""
    hits: list[int] = []

    def _upstream(request: httpx.Request) -> httpx.Response:
        hits.append(1)
        return httpx.Response(500, json={"error": {"message": "down"}})

    r = await _with_client(_config(num_retries=0, failover_mode=mode), _upstream,
                           lambda c: _chat(c, "hi"))
    assert r.status_code == 502, r.text
    assert len(hits) == 1


# ---------------------------------------------------------------------------
# #628 — no backoff when nothing can be picked when it ends
# ---------------------------------------------------------------------------

@pytest.mark.parametrize("status,headers,payload", [
    (401, {"retry-after": "7"}, {"error": {"message": "invalid api key"}}),
    (429, {"retry-after": "30"}, {"error": {"message": "rate limited"}}),
])
async def test_a_refusal_is_reported_without_waiting_out_the_backoff_cap(
        status, headers, payload):
    """The only key cools for longer than the backoff cap, so the sleep could
    only delay the error the request already had. Pre-fix: ~5 s."""
    t0 = time.monotonic()
    r = await _with_client(_config(num_retries=2),
                           lambda request: httpx.Response(status, headers=headers,
                                                          json=payload),
                           lambda c: _chat(c, "hi"))
    elapsed = time.monotonic() - t0
    assert r.status_code == status, r.text
    assert elapsed < 3.0, f"the refusal took {elapsed:.1f}s to be reported"


async def test_a_short_quota_window_is_still_waited_out():
    """The positive control: when the key revives within the backoff, the wait
    is what lets the retry succeed, so it must still happen."""
    hits: list[int] = []

    def _upstream(request: httpx.Request) -> httpx.Response:
        hits.append(1)
        if len(hits) == 1:
            return httpx.Response(429, headers={"retry-after": "1"},
                                  json={"error": {"message": "slow down"}})
        return httpx.Response(200, json=OK_BODY)

    r = await _with_client(_config(num_retries=2), _upstream, lambda c: _chat(c, "hi"))
    assert r.status_code == 200, r.text
    assert len(hits) == 2


# ---------------------------------------------------------------------------
# #627 companion — a resume does not go back to the credential that dropped
# ---------------------------------------------------------------------------

FIRST_CHUNK = 'data: {"choices":[{"index":0,"delta":{"content":"hello "}}]}\n\n'
GOOD_TAIL = ('data: {"choices":[{"index":0,"delta":{"content":"world"}}]}\n\n'
             'data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],'
             '"usage":{"prompt_tokens":9,"completion_tokens":1}}\n\n'
             "data: [DONE]\n\n")


class _DyingStream(httpx.AsyncByteStream):
    """One real SSE chunk, then the connection dies mid-body."""

    def __init__(self, first: bytes):
        self._first = first

    async def __aiter__(self):
        yield self._first
        raise httpx.ReadError("upstream died mid-body")

    async def aclose(self) -> None:
        return None


def _resume_config(providers: str, failover_mode: str = "any_error") -> str:
    """`stream_resume: enabled`, and `m` falling back to itself — "the same
    model on another account", the shape that made the dropped deployment the
    first resume candidate."""
    model_list = "".join(
        f"  - model_name: m\n    wiwi_params: {{provider: {name}, model: gpt}}\n"
        for name in ("primary", "other") if f"name: {name}\n" in providers)
    return f"""
general_settings:
  master_key: {MASTER}
  database_url: "sqlite+aiosqlite:///:memory:"
providers:
{providers}
router_settings:
  failover_mode: {failover_mode}
  fallbacks:
    m: [m]
  stream_resume: enabled
  stream_resume_max_retries: 2
model_list:
{model_list}
"""


PRIMARY = """  - name: primary
    provider: openai
    base_url: https://p.test/v1
    keys: [{label: a, key: sk-a}]
"""
OTHER = """  - name: other
    provider: openai
    base_url: https://f.test/v1
    keys: [{label: b, key: sk-b}]
"""


async def _stream_once(config: str, primary, other) -> tuple[str, dict[str, list[str]]]:
    """One streaming chat request. Returns (response text, hits per account,
    in order, each tagged with the bearer key it carried)."""
    hits: dict[str, list[str]] = {"p": [], "f": []}

    def tag(account):
        def _note(request: httpx.Request) -> str:
            hits[account].append(request.headers.get("authorization", ""))
            return account
        return _note

    @respx.mock
    async def _run():
        respx.post("https://p.test/v1/chat/completions").mock(
            side_effect=lambda request: primary(request, tag("p")))
        respx.post("https://f.test/v1/chat/completions").mock(
            side_effect=lambda request: other(request, tag("f")))
        app = create_app(load_config_from_string(config))
        async with LifespanManager(app), AsyncClient(
                transport=ASGITransport(app=app), base_url="http://t",
                headers={"Authorization": f"Bearer {MASTER}"}) as c:
            r = await c.post("/v1/chat/completions",
                             json={"model": "m", "stream": True,
                                   "messages": [{"role": "user", "content": "hi"}]})
            return r.text

    return await _run(), hits


def _drops(_request: httpx.Request, note) -> httpx.Response:
    note(_request)
    return httpx.Response(200, headers={"content-type": "text/event-stream"},
                          stream=_DyingStream(FIRST_CHUNK.encode()))


def _serves(_request: httpx.Request, note) -> httpx.Response:
    note(_request)
    return httpx.Response(200, headers={"content-type": "text/event-stream"},
                          text=FIRST_CHUNK + GOOD_TAIL)


async def test_a_resume_does_not_go_back_to_the_credential_that_dropped():
    """The deployment that dropped the stream must not be the first resume
    candidate. It used to be skipped only because the drop had cooled its key;
    with the pool's only live key no longer cooled (AUDIT #627), the same-group
    fallback put it first and the resume went straight back to it — three
    times here, never reaching the account that was waiting."""
    text, hits = await _stream_once(_resume_config(PRIMARY + OTHER), _drops, _serves)
    assert hits["p"] and hits["p"][0], "fixture: the first pick must land on primary"
    assert len(hits["p"]) == 1, f"the resume went back to the dropped key: {hits}"
    assert len(hits["f"]) == 1, hits
    assert "world" in text and '"error"' not in text, text


async def test_a_resume_never_reuses_a_credential_that_failed_this_stream():
    """Both accounts drop. The second resume has nothing clean left, so the
    error is reported rather than retrying an account that already failed."""
    text, hits = await _stream_once(_resume_config(PRIMARY + OTHER), _drops, _drops)
    assert len(hits["p"]) == 1 and len(hits["f"]) == 1, hits
    assert "world" not in text and '"error"' in text, text


async def test_the_only_credential_is_not_resumed_either():
    """One account, one key: there is no fallback to resume on, so the drop is
    reported at once — it is not retried on the key that just dropped."""
    text, hits = await _stream_once(_resume_config(PRIMARY), _drops, _serves)
    assert len(hits["p"]) == 1, hits
    assert "world" not in text and '"error"' in text, text


async def test_a_pre_connect_failure_is_not_reused_by_a_later_resume():
    """A credential that failed BEFORE the stream connected is part of this
    stream's history too. Under standard failover a pre-connect 502 leaves the
    key available; the retry moves to the sibling account, whose stream then
    drops. The resume must not return to the primary credential that failed
    first — the stream's only clean credentials are gone."""
    primary_hits = {"n": 0}

    def _primary_fails_then_serves(request: httpx.Request, note) -> httpx.Response:
        note(request)
        primary_hits["n"] += 1
        if primary_hits["n"] == 1:
            return httpx.Response(502, text="<html>bad gateway</html>")
        return _serves(request, lambda _r: None)

    text, hits = await _stream_once(
        _resume_config(PRIMARY + OTHER, failover_mode="standard"),
        _primary_fails_then_serves, _drops)
    assert len(hits["p"]) == 1, hits
    assert len(hits["f"]) == 1, hits
    assert "world" not in text and '"error"' in text, text


async def test_a_resume_may_return_to_the_same_deployment_on_its_other_key():
    """The rule is about the *credential*, not the deployment: when the dropped
    key has a live sibling, the resume still prefers the same deployment — on
    the sibling, never on the key that dropped."""
    keys = "{label: a1, key: sk-a1}, {label: a2, key: sk-a2}"
    seen: list[str] = []

    def _first_drops(request: httpx.Request, note) -> httpx.Response:
        note(request)
        seen.append(request.headers.get("authorization", ""))
        if len(seen) == 1:
            return _drops(request, lambda _r: None)
        return _serves(request, lambda _r: None)

    text, hits = await _stream_once(
        _resume_config(PRIMARY.replace("{label: a, key: sk-a}", keys) + OTHER),
        _first_drops, _serves)
    assert len(seen) == 2 and seen[0] != seen[1], seen
    assert hits["f"] == [], hits
    assert "world" in text and '"error"' not in text, text


async def test_a_stream_failure_is_still_charged_when_the_context_cannot_record():
    """The failed-credential record is best-effort. ``_note_stream_failure``
    runs under ``suppress`` in the pump, so a context that cannot take the
    record must not stop the deployment charge and the proxy event after it:
    a raise there is swallowed, and nothing gets accounted."""
    from wiwi.core.gateway import Gateway
    from wiwi.cost.pricing import CostEngine
    from wiwi.router.router import Router

    router = Router(load_config_from_string(_resume_config(PRIMARY)))
    events: list[str] = []
    router.log_proxy = lambda level, message, request_id="": events.append(message)
    gw = Gateway(router, CostEngine())
    try:
        dep = router.groups["m"][0]

        class Bare:
            request_id = "req-bare"

        await gw._note_stream_failure(dep, dep.provider.keys[0], Bare())
    finally:
        await gw.aclose()
    assert events and "stream" in events[0], "the proxy event was skipped"
    assert dep.fails or dep.cooldown_until > 0, "the deployment charge was skipped"
