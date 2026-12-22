"""Round 226 — core telemetry, retry-after, healer, and stream-pump fixes."""

from __future__ import annotations

import asyncio
import builtins
import json
import math
import time
from types import SimpleNamespace

import httpx
import pytest
import respx

from wiwi.config import (
    DeploymentParams,
    GeneralSettings,
    HealerSettings,
    KeyDef,
    ModelEntry,
    ProviderDef,
    RouterSettings,
    TelemetrySettings,
    WiwiConfig,
)
from wiwi.core import gateway as gateway_mod
from wiwi.core import recovery as recovery_mod
from wiwi.core.context import AttemptRecord, RequestContext
from wiwi.core.gateway import Gateway, _end_attempt_span
from wiwi.core.recovery import (
    Backoff,
    CircuitBreaker,
    HealthHealer,
    ProbeVerdict,
    parse_retry_after,
)
from wiwi.core.telemetry import Tracer, _NoopSpan
from wiwi.cost.pricing import CostEngine
from wiwi.ir import types as ir
from wiwi.providers import registry as registry_mod
from wiwi.providers.base import WiwiError
from wiwi.router.router import Router
from wiwi.streaming import deltas as dl

URL = "https://round226.example/v1/chat/completions"


def _config(**router_over) -> WiwiConfig:
    return WiwiConfig(
        providers=[ProviderDef(name="p1", provider="openai",
                               base_url="https://round226.example/v1",
                               keys=[KeyDef(label="k1", key="sk-1")])],
        model_list=[ModelEntry(model_name="gpt-x",
                               wiwi_params=DeploymentParams(provider="p1",
                                                            model="gpt-x"))],
        general_settings=GeneralSettings(
            master_key="sk-wiwi-master-test",
            database_url="sqlite+aiosqlite:///:memory:"),
        router_settings=RouterSettings(num_retries=0, allowed_fails=1,
                                       cooldown_time=60.0, **router_over),
    )


def _req(stream: bool = True) -> ir.Request:
    return ir.Request(model="gpt-x",
                      messages=[ir.Message(role="user", parts=[ir.TextPart("hi")])],
                      stream=stream)


def _ctx(**kw) -> RequestContext:
    base = {"surface": "chat", "ir_req": _req(), "group": "gpt-x"}
    base.update(kw)
    return RequestContext(**base)


def _gateway(**router_over):
    cfg = _config(**router_over)
    router = Router(cfg)
    gw = Gateway(router, CostEngine())
    dep = router.groups["gpt-x"][0]
    return gw, dep, dep.provider.keys[0]


def _sse(*frames: str) -> str:
    return "".join(f"data: {frame}\n\n" for frame in frames)


def _chat_ok() -> dict:
    return {"id": "x", "object": "chat.completion",
            "choices": [{"index": 0, "finish_reason": "stop",
                         "message": {"role": "assistant", "content": "hi"}}]}


class _ScriptAdapter:
    """Minimal adapter stub for the force-stream and pump paths."""

    def __init__(self, script: dict[str, list[dl.IRStreamDelta]]) -> None:
        self._script = script

    def build_url(self, base_url: str, model_id: str, stream: bool) -> str:
        return base_url.rstrip("/") + "/chat/completions"

    def headers(self, key) -> dict[str, str]:
        return {}

    def encode_request(self, req, model_id, params) -> dict:
        return {"model": model_id}

    def decode_stream_event(self, event: str, data: str) -> list[dl.IRStreamDelta]:
        if data == "[DONE]":
            return [dl.StreamEnd()]
        return self._script.get(data, [])


# -- 1. attempt spans use the final record ------------------------------------


def test_end_attempt_span_uses_last_record_for_success(monkeypatch):
    calls = []
    monkeypatch.setattr(
        gateway_mod.tracer, "close",
        lambda span, status=None, **attrs: calls.append((status, attrs)))
    ctx = _ctx()
    ctx.attempts.extend([
        AttemptRecord("gpt-x/gpt-x", "p1", "k1", "http_401", 10, model_id="gpt-x"),
        AttemptRecord("gpt-x/gpt-x", "p1", "k1", "ok_after_refresh", 25,
                      model_id="gpt-x"),
    ])
    _end_attempt_span(object(), ctx, 0)
    assert calls == [(None, {"wiwi.attempt_status": "ok_after_refresh",
                             "wiwi.latency_ms": 25})]


def test_end_attempt_span_uses_last_record_for_retry_failure(monkeypatch):
    calls = []
    monkeypatch.setattr(
        gateway_mod.tracer, "close",
        lambda span, status=None, **attrs: calls.append((status, attrs)))
    ctx = _ctx()
    ctx.attempts.extend([
        AttemptRecord("gpt-x/gpt-x", "p1", "k1", "http_401", 10, model_id="gpt-x"),
        AttemptRecord("gpt-x/gpt-x", "p1", "k1", "http_500", 30, model_id="gpt-x"),
    ])
    _end_attempt_span(object(), ctx, 0)
    assert calls == [(500, {"wiwi.attempt_status": "http_500",
                            "wiwi.latency_ms": 30})]


# -- 2. refresh attempt records agree across all three call paths -------------


@respx.mock
async def test_call_once_refresh_records_two_attempts():
    gw, dep, key = _gateway()
    ctx = _ctx()

    async def hook(provider, label):
        return True

    gw._on_demand_refresh_hooks["openai"] = hook
    route = respx.post(URL)
    route.side_effect = [
        httpx.Response(401, json={"error": {"message": "expired"}}),
        httpx.Response(200, json=_chat_ok()),
    ]
    try:
        turn = await gw._call_once(dep, key, ctx)
    finally:
        await gw.aclose()
    assert turn.text == "hi"
    assert [a.status for a in ctx.attempts] == ["http_401", "ok_after_refresh"]


@respx.mock
async def test_complete_via_stream_refresh_records_two_attempts():
    gw, dep, key = _gateway()
    ctx = _ctx()
    adapter = _ScriptAdapter({
        "1": [dl.StreamStart(model="gpt-x", prompt=3), dl.TextDelta("hi")],
        "2": [dl.UsageFinal(prompt=3, output=1), dl.Finish("stop"),
              dl.StreamEnd()],
    })

    async def hook(provider, label):
        return True

    gw._on_demand_refresh_hooks["openai"] = hook
    route = respx.post(URL)
    route.side_effect = [
        httpx.Response(401, json={"error": {"message": "expired"}}),
        httpx.Response(200, text=_sse("1", "2"),
                       headers={"content-type": "text/event-stream"}),
    ]
    try:
        turn = await gw._complete_via_stream(dep, key, ctx, adapter)
    finally:
        await gw.aclose()
    assert turn.text == "hi"
    assert [a.status for a in ctx.attempts] == ["http_401", "ok_after_refresh"]


@respx.mock
async def test_pump_refresh_records_two_attempts():
    gw, _dep, _key = _gateway()
    ctx = _ctx()
    rotated = []

    async def hook(provider, label):
        rotated.append((provider, label))
        return True

    gw._on_demand_refresh_hooks["openai"] = hook

    def responder(request: httpx.Request) -> httpx.Response:
        if not rotated:
            return httpx.Response(401, json={"error": {"message": "expired"}})
        body = (
            json.dumps({"choices": [{"index": 0, "delta": {"content": "hi"}}]})
            + "\n" + json.dumps({"choices": [{"index": 0, "delta": {},
                                              "finish_reason": "stop"}]})
            + "\n[DONE]\n"
        )
        return httpx.Response(
            200,
            text="".join(f"data: {line}\n\n" for line in body.strip().splitlines()),
            headers={"content-type": "text/event-stream"})

    route = respx.post(URL).mock(side_effect=responder)
    text = ""
    try:
        async for d in gw.stream(ctx):
            if isinstance(d, dl.TextDelta):
                text += d.text
    finally:
        await gw.aclose()
    assert route.call_count >= 2
    assert text == "hi"
    assert [a.status for a in ctx.attempts] == ["http_401", "ok_after_refresh"]


# -- 3. retry-after and backoff overflow --------------------------------------


def test_parse_retry_after_rejects_non_finite_and_clamps_negative():
    assert parse_retry_after("inf") is None
    assert parse_retry_after("Infinity") is None
    assert parse_retry_after("NaN") is None
    assert parse_retry_after("-inf") is None
    assert parse_retry_after("-5") == 0.0
    assert parse_retry_after("12.5") == 12.5


def test_infinite_retry_after_cannot_make_a_key_immortal():
    router = Router(_config(failover_mode="standard"))
    acct = router.providers["p1"]
    key = acct.keys[0]
    acct.on_result(key, 429, parse_retry_after("inf"),
                   failover_mode="standard")
    assert math.isfinite(key.cooldown_until), (
        f"infinite Retry-After made the key cooldown {key.cooldown_until!r}")


def test_backoff_and_circuit_breaker_do_not_overflow():
    assert Backoff(1.0, 5.0).delay(2000) == 5.0
    cb = CircuitBreaker(1.0, 5.0, clock=lambda: 100.0)
    for _ in range(1100):
        cb.trip("target")
    assert cb.streak("target") == 1100
    assert cb.blocked("target")
    assert cb._until["target"] <= 105.0


def test_circuit_breaker_prune_drops_removed_targets():
    cb = CircuitBreaker(1.0, 5.0, clock=lambda: 100.0)
    cb.trip("keep")
    cb.trip("drop")
    cb.mark_dead("drop")
    cb.prune({"keep"})
    assert cb.streak("keep") == 1
    assert cb.streak("drop") == 0
    assert not cb.dead("drop")


# -- 4. tracer never breaks serving ------------------------------------------


class _BadTracer:
    def start_span(self, *a, **k):
        raise RuntimeError("sdk boom")

    def start_as_current_span(self, *a, **k):
        raise RuntimeError("sdk boom")


def test_tracer_open_and_span_degrade_to_noop():
    t = Tracer()
    t.is_active = True
    t._tracer = _BadTracer()
    span = t.open("wiwi.test")
    assert isinstance(span, _NoopSpan)
    assert span.is_recording() is False
    with t.span("wiwi.test") as inner:
        assert isinstance(inner, _NoopSpan)


def test_tracer_configure_exporter_failure_is_non_fatal(monkeypatch):
    created = []

    class _FakeProvider:
        def __init__(self, *a, **k):
            self.shutdown_called = False
            created.append(self)

        def add_span_processor(self, processor):
            pass

        def get_tracer(self, name):
            return object()

        def shutdown(self):
            self.shutdown_called = True

    class _BoomExporter:
        def __init__(self, *a, **k):
            raise RuntimeError("bad endpoint")

    modules = {
        "opentelemetry.exporter.otlp.proto.http.trace_exporter": {
            "OTLPSpanExporter": _BoomExporter},
        "opentelemetry.sdk.resources": {
            "Resource": SimpleNamespace(create=lambda *a, **k: None)},
        "opentelemetry.sdk.trace": {"TracerProvider": _FakeProvider},
        "opentelemetry.sdk.trace.export": {
            "BatchSpanProcessor": lambda *a, **k: None},
        "opentelemetry.sdk.trace.sampling": {
            "ParentBased": lambda *a, **k: None,
            "TraceIdRatioBased": lambda *a, **k: None},
    }
    real_import = builtins.__import__

    def fake_import(name, globals=None, locals=None, fromlist=(), level=0):
        if name in modules:
            return SimpleNamespace(**modules[name])
        return real_import(name, globals, locals, fromlist, level)

    monkeypatch.setattr(builtins, "__import__", fake_import)
    t = Tracer()
    t.configure(TelemetrySettings(enabled=True, endpoint="http://collector"))
    assert t.is_active is False
    assert t._provider is None
    assert created and created[0].shutdown_called


def test_tracer_configure_broken_import_is_non_fatal(monkeypatch):
    real_import = builtins.__import__

    def fake_import(name, globals=None, locals=None, fromlist=(), level=0):
        if name.startswith("opentelemetry"):
            raise RuntimeError("broken extra")
        return real_import(name, globals, locals, fromlist, level)

    monkeypatch.setattr(builtins, "__import__", fake_import)
    t = Tracer()
    t.configure(TelemetrySettings(enabled=True, endpoint="http://collector"))
    assert t.is_active is False


# -- 5. decode failure is not recorded as success -----------------------------


@respx.mock
async def test_call_once_decode_failure_records_decode_error():
    gw, dep, key = _gateway()
    ctx = _ctx()
    respx.post(URL).mock(return_value=httpx.Response(
        200, text="<html>cloudflare</html>",
        headers={"content-type": "text/html"}))
    try:
        with pytest.raises(WiwiError):
            await gw._call_once(dep, key, ctx)
    finally:
        await gw.aclose()
    assert [a.status for a in ctx.attempts] == ["decode_error"]


# -- 6. grace drain keeps parsing for billing --------------------------------


class _GatedResponse:
    status_code = 200
    encoding = "utf-8"

    def __init__(self, first: bytes, rest: bytes, gate: asyncio.Event) -> None:
        self._first = first
        self._rest = rest
        self._gate = gate

    async def aiter_bytes(self):
        yield self._first
        await self._gate.wait()
        yield self._rest

    async def aread(self) -> bytes:
        return self._first + self._rest


class _FakeCM:
    def __init__(self, resp) -> None:
        self._resp = resp

    async def __aenter__(self):
        return self._resp

    async def __aexit__(self, *exc):
        return False


class _FakeClient:
    def __init__(self, resp) -> None:
        self._resp = resp

    def stream(self, *a, **k):
        return _FakeCM(self._resp)

    async def aclose(self) -> None:
        pass


async def test_grace_drain_parses_frames_for_billing(monkeypatch):
    gw, dep, _key = _gateway(stream_grace_drain_s=1.0)
    await gw._client.aclose()
    ctx = _ctx()
    gate = asyncio.Event()
    adapter = _ScriptAdapter({
        "1": [dl.StreamStart(model="gpt-x", prompt=10), dl.TextDelta("hello")],
        "2": [dl.TextDelta("world"),
              dl.UsageFinal(prompt=10, output=5, cached=0, reasoning=0,
                            cache_creation=0, estimated=False),
              dl.Finish("stop"), dl.StreamEnd()],
    })
    monkeypatch.setattr(gateway_mod, "fresh_adapter", lambda provider_type: adapter)
    resp = _GatedResponse(b"data: 1\n\n", b"data: 2\n\n", gate)
    gw._client = _FakeClient(resp)
    queue: asyncio.Queue = asyncio.Queue(maxsize=16)
    ready = asyncio.Event()
    err_box: list = [None]
    task = asyncio.create_task(
        gw._pump_once(dep, dep.provider.keys[0], ctx, queue, ready, err_box))
    try:
        await asyncio.wait_for(ready.wait(), 1.0)
        while True:
            delta = await asyncio.wait_for(queue.get(), 1.0)
            if isinstance(delta, dl.TextDelta) and delta.text == "hello":
                break
        ctx.cancel.set()
        gate.set()
        await asyncio.wait_for(task, 1.0)
    finally:
        if not task.done():
            task.cancel()
        await gw.aclose()
    assert ctx.usage is not None
    assert ctx.usage.prompt_tokens == 10
    assert ctx.usage.completion_tokens == 5, (
        "frames read during the grace drain were discarded instead of parsed")
    # The consumer is gone, so drained frames must not be queued to it.
    while not queue.empty():
        d = queue.get_nowait()
        assert not (isinstance(d, dl.TextDelta) and d.text == "world")


# -- 7. healer streak and state hygiene ---------------------------------------


async def test_healer_does_not_carry_deployment_streak_from_healthy_period():
    cfg = _config()
    router = Router(cfg)
    dep = router.groups["gpt-x"][0]
    key = dep.provider.keys[0]
    h = HealthHealer(router, HealerSettings(
        enabled=True, tick_s=1.0, min_probe_interval_s=0.0,
        probes_to_restore=2))

    async def healthy(d, k):
        return ProbeVerdict.HEALTHY, "", None

    h._probe = healthy
    key.mark_cooling(999.0)
    await h._probe_pair(dep, key, credit_dep=True)
    await h._probe_pair(dep, key, credit_dep=True)
    dst = h._state[("dep", (dep.group, dep.provider.name, dep.model_id))]
    assert dst.streak == 0, "a healthy period left a deployment restore streak"

    dep.cooldown_until = time.monotonic() + 999.0
    dep.probation = False
    await h._probe_pair(dep, key, credit_dep=True)
    assert dep.probation is False, "restored on the first cooled probe"
    await h._probe_pair(dep, key, credit_dep=True)
    assert dep.probation is True


def test_healer_collect_pairs_prunes_removed_targets():
    cfg = _config()
    router = Router(cfg)
    h = HealthHealer(router, HealerSettings(enabled=True, tick_s=1.0))
    h._state[("key", ("gone", "old"))] = recovery_mod._TargetState()
    h._state[("dep", ("gone", "p1", "old"))] = recovery_mod._TargetState()
    h._circuits["key"].trip(("gone", "old"))
    h._circuits["dep"].trip(("gone", "p1", "old"))
    h._collect_pairs()
    assert ("key", ("gone", "old")) not in h._state
    assert ("dep", ("gone", "p1", "old")) not in h._state
    assert h._circuits["key"].streak(("gone", "old")) == 0
    assert h._circuits["dep"].streak(("gone", "p1", "old")) == 0


# -- 8. shared unframed-provider list ----------------------------------------


def test_unframed_provider_list_is_shared():
    assert (gateway_mod._UNFRAMED_STREAM_PROVIDERS
            is registry_mod.UNFRAMED_STREAM_PROVIDERS)
    assert (recovery_mod.UNFRAMED_STREAM_PROVIDERS
            is registry_mod.UNFRAMED_STREAM_PROVIDERS)
