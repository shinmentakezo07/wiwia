"""Regression tests for bug-fix round 232 — TTFT measurement and reporting.

Covers five TTFT defects:

1. Empty content deltas (Anthropic ``signature_delta``, Gemini empty text
   parts) stamped ``first_token_at`` before the model produced a token.
2. ``ctx.started`` was created after auth/rate-limit/budget admission, so
   logged TTFT/latency excluded what the client actually waited for.
3. ``_complete_via_stream`` (force-stream providers answering a non-streaming
   caller) never stamped ``first_token_at``, so those rows reported TTFT 0.
4. Overview/metrics published p95 TTFT without the share of traffic that had
   a TTFT sample; now ``ttft_sample_ratio`` / ``wiwi_ttft_sample_ratio``.
5. Frontend nearest-rank p95 used ``floor`` while the backend uses
   ``ceil``; both now agree (covered by the web unit tests).
"""

from __future__ import annotations

import asyncio
import json
import time

import httpx
import pytest
import respx
import sqlalchemy.ext.asyncio as saa
from asgi_lifespan import LifespanManager

from wiwi.config import (
    DeploymentParams,
    GeneralSettings,
    KeyDef,
    ModelEntry,
    ProviderDef,
    RouterSettings,
    WiwiConfig,
)
from wiwi.core.context import RequestContext
from wiwi.core.gateway import Gateway, build_log_event
from wiwi.cost.pricing import CostEngine
from wiwi.ir import types as ir
from wiwi.logging_core.db_sink import DBSink
from wiwi.logging_core.events import LogEvent
from wiwi.providers.base import ProviderKeyRef
from wiwi.router.router import Deployment, ProviderAccount, Router
from wiwi.server import metrics as metrics_mod
from wiwi.server import stats as stats_mod
from wiwi.server.app import create_app
from wiwi.streaming import deltas as dl

MASTER = "sk-wiwi-master-test"
AUTH = {"x-api-key": MASTER, "anthropic-version": "2023-06-01"}
ANTH_URL = "https://ant.example/v1/messages"
GAP = 0.15


def _config(tmp_path) -> WiwiConfig:
    return WiwiConfig(
        providers=[ProviderDef(
            name="ant", provider="anthropic",
            base_url="https://ant.example/v1",
            keys=[KeyDef(label="k", key="sk-ant-test")])],
        model_list=[ModelEntry(
            model_name="claude-x",
            wiwi_params=DeploymentParams(provider="ant", model="claude-x"))],
        general_settings=GeneralSettings(
            master_key=MASTER,
            database_url=f"sqlite+aiosqlite:///{tmp_path}/s.db"),
        router_settings=RouterSettings(
            stream_idle_timeout_s=30.0, stream_first_chunk_timeout_s=60.0),
    )


@pytest.fixture
async def app_client(tmp_path):
    app = create_app(_config(tmp_path))
    async with LifespanManager(app):
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport,
                                     base_url="http://test") as client:
            yield client, app


def _frame(event: str, payload: dict) -> bytes:
    return (f"event: {event}\ndata: {json.dumps(payload)}\n\n").encode()


async def _stream(empty_first: bool = False, auth_delay: float = 0.0):
    yield _frame("message_start", {
        "type": "message_start",
        "message": {"model": "claude-x",
                    "usage": {"input_tokens": 5, "output_tokens": 0}},
    })
    yield _frame("content_block_start", {
        "type": "content_block_start", "index": 0,
        "content_block": {"type": "text", "text": ""},
    })
    if empty_first:
        yield _frame("content_block_delta", {
            "type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": ""},
        })
    await asyncio.sleep(auth_delay or GAP)
    yield _frame("content_block_delta", {
        "type": "content_block_delta", "index": 0,
        "delta": {"type": "text_delta", "text": "hi"},
    })
    yield _frame("content_block_stop", {
        "type": "content_block_stop", "index": 0,
    })
    yield _frame("message_delta", {
        "type": "message_delta",
        "delta": {"stop_reason": "end_turn"},
        "usage": {"output_tokens": 1},
    })
    yield _frame("message_stop", {"type": "message_stop"})


async def _await_rows(client, expected: int, timeout: float = 8.0) -> list[dict]:
    deadline = time.time() + timeout
    rows: list[dict] = []
    while time.time() < deadline:
        r = await client.get("/admin/logs/requests", headers=AUTH)
        assert r.status_code == 200, r.text
        rows = r.json()["logs"]
        if len(rows) >= expected:
            return rows
        await asyncio.sleep(0.02)
    raise AssertionError(f"expected {expected} request rows, got {len(rows)}")


async def _post_stream(client) -> None:
    r = await client.post("/v1/messages", headers=AUTH, json={
        "model": "claude-x", "max_tokens": 32, "stream": True,
        "messages": [{"role": "user", "content": "hi"}],
    })
    assert r.status_code == 200, r.text
    await r.aread()


@respx.mock
async def test_empty_delta_does_not_stamp_ttft(app_client):
    """An empty text delta before the first real token must not start TTFT."""
    client, _app = app_client
    respx.post(ANTH_URL).mock(side_effect=lambda _r: httpx.Response(
        200, content=_stream(empty_first=True),
        headers={"content-type": "text/event-stream"}))

    await _post_stream(client)
    row = (await _await_rows(client, 1))[0]
    assert row["ttft_ms"] >= GAP * 1000 * 0.7, row
    assert row["ttft_ms"] <= row["latency_ms"], row


@respx.mock
async def test_admission_time_is_included_in_ttft(app_client):
    """TTFT/latency start at handler entry, not after auth admission."""
    client, app = app_client
    state = app.state.wiwi
    original = state.auth.authenticate

    async def slow_auth(token):
        await asyncio.sleep(GAP)
        return await original(token)

    state.auth.authenticate = slow_auth
    respx.post(ANTH_URL).mock(side_effect=lambda _r: httpx.Response(
        200, content=_stream(auth_delay=0.001),
        headers={"content-type": "text/event-stream"}))

    await _post_stream(client)
    row = (await _await_rows(client, 1))[0]
    assert row["ttft_ms"] >= GAP * 1000 * 0.7, row
    assert row["latency_ms"] >= row["ttft_ms"], row


class _ForceAdapter:
    force_stream = True

    def build_url(self, base_url: str, model_id: str, stream: bool) -> str:
        return base_url.rstrip("/") + "/chat/completions"

    def encode_request(self, ir_req, model_id, params):
        return {}

    def headers(self, key) -> dict[str, str]:
        return {}

    def decode_stream_event(self, event: str, data: str):
        if data == "[DONE]":
            return []
        chunk = json.loads(data)
        delta = (chunk.get("choices") or [{}])[0].get("delta") or {}
        out = []
        if "content" in delta:
            out.append(dl.TextDelta(delta["content"]))
        if chunk.get("usage"):
            u = chunk["usage"]
            out.append(dl.UsageFinal(prompt=u.get("prompt_tokens", 0),
                                    output=u.get("completion_tokens", 0)))
        if (chunk.get("choices") or [{}])[0].get("finish_reason"):
            out.append(dl.Finish("stop"))
        return out


def _chunk(content: str) -> bytes:
    return (f'data: {{"choices":[{{"delta":{{"content":{json.dumps(content)}}},'
            '"index":0}]}\n\n').encode()


@respx.mock
async def test_force_stream_reassembly_records_ttft(tmp_path):
    """A non-streaming caller of a force_stream provider still gets a TTFT."""
    cfg = WiwiConfig(
        providers=[ProviderDef(name="a", provider="openai",
                               base_url="https://a.example/v1",
                               keys=[KeyDef(label="ka", key="sk-a")])],
        model_list=[ModelEntry(model_name="m",
                               wiwi_params=DeploymentParams(provider="a",
                                                            model="m"))],
        general_settings=GeneralSettings(
            master_key=MASTER,
            database_url=f"sqlite+aiosqlite:///{tmp_path}/s.db"),
    )
    gw = Gateway(Router(cfg), CostEngine())
    ctx = RequestContext(
        surface="chat",
        ir_req=ir.Request(model="m", stream=False,
                          messages=[ir.Message(role="user",
                                               parts=[ir.TextPart("hi")])]),
        group="m")
    acct = ProviderAccount(name="a", provider_type="openai",
                           base_url="https://a.example/v1")
    dep = Deployment(group="m", provider=acct, model_id="m")

    async def _body():
        await asyncio.sleep(GAP)
        yield _chunk("hi")
        await asyncio.sleep(GAP)
        yield (b'data: {"choices":[{"delta":{},"finish_reason":"stop","index":0}],'
               b'"usage":{"prompt_tokens":1,"completion_tokens":2}}\n\n'
               b'data: [DONE]\n\n')

    respx.post("https://a.example/v1/chat/completions").mock(
        side_effect=lambda _r: httpx.Response(
            200, content=_body(),
            headers={"content-type": "text/event-stream"}))
    try:
        await gw._complete_via_stream(
            dep, ProviderKeyRef(label="ka", secret="sk-a"), ctx, _ForceAdapter())
    finally:
        await gw.aclose()

    assert ctx.first_token_at is not None
    evt = build_log_event(ctx)
    assert evt.ttft_ms >= GAP * 1000 * 0.7, evt
    assert evt.ttft_ms < evt.latency_ms, evt


def test_overview_and_metrics_publish_ttft_sample_ratio():
    now = time.time()
    events = [
        LogEvent(stream="request", ts=now, ttft_ms=100.0),
        LogEvent(stream="request", ts=now, ttft_ms=200.0),
        LogEvent(stream="request", ts=now),
    ]
    ov = stats_mod.overview(events, minutes=60, now=now)
    assert round(ov["ttft_sample_ratio"], 4) == 0.6667
    out = metrics_mod.render_metrics(events, totals=None)
    assert "wiwi_ttft_sample_ratio 0.6667" in out


@pytest.fixture
async def db():
    engine = saa.create_async_engine("sqlite+aiosqlite:///:memory:")
    sink = DBSink(engine)
    await sink.startup()
    yield sink
    await engine.dispose()


async def test_db_overview_publishes_ttft_sample_ratio(db):
    now = time.time()
    await db.write_requests([
        LogEvent(stream="request", ts=now, ttft_ms=100.0),
        LogEvent(stream="request", ts=now, ttft_ms=200.0),
        LogEvent(stream="request", ts=now),
    ])
    ov = await db.read_overview(0)
    assert ov["ttft_p95_ms"] == 200.0
    assert ov["ttft_sample_ratio"] == 0.6667
    empty = await db.read_overview(0, key_ids=[])
    assert empty["ttft_sample_ratio"] == 0.0
