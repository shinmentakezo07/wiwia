"""Round 234 — SSE charset decoding, admin-stream replay cursor, idle budget.

1. Upstream SSE bodies must always be decoded as UTF-8 (WHATWG §9.2.6), never
   with ``resp.encoding``: an intermediary ``charset=utf-16`` header crashed the
   incremental decoder (``UnicodeError`` even with ``errors="replace"``) and
   ``charset=windows-1251`` silently mojibake'd every non-ASCII character.
2. ``/admin/stream`` trusted a client ``Last-Event-ID`` ahead of the sink's
   current sequence counter (normal after a process restart, where ``_seq``
   resets to 0): ``last_sent`` stayed at that high value and every new request
   frame was dropped by ``seq <= last_sent`` forever.
3. Empty ``TextDelta("")`` / signature-only ``ThinkingDelta`` set the pump's
   ``saw_content`` flag, switching the upstream idle budget from the generous
   pre-content budget (300 s default) to the tight between-content budget
   (30 s default) before any real token arrived.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import time

import httpx
import pytest
import respx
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
from wiwi.core.gateway import Gateway
from wiwi.cost.pricing import CostEngine
from wiwi.ir import types as ir
from wiwi.logging_core.events import LogEvent
from wiwi.logging_core.subsystem import SSEBroadcastSink
from wiwi.providers.base import ProviderKeyRef
from wiwi.router.router import Deployment, ProviderAccount, Router
from wiwi.server.app import create_app
from wiwi.streaming import deltas as dl

MASTER = "sk-wiwi-master-test"
AUTH = {"x-api-key": MASTER, "anthropic-version": "2023-06-01"}
ANTH_URL = "https://ant.example/v1/messages"


def _config(tmp_path, **router_kw) -> WiwiConfig:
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
        router_settings=RouterSettings(**router_kw),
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
    data = json.dumps(payload, ensure_ascii=False)
    return (f"event: {event}\ndata: {data}\n\n").encode()


def _anth_body(text: str) -> bytes:
    return b"".join([
        _frame("message_start", {
            "type": "message_start",
            "message": {"model": "claude-x",
                        "usage": {"input_tokens": 5, "output_tokens": 0}},
        }),
        _frame("content_block_start", {
            "type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""},
        }),
        _frame("content_block_delta", {
            "type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": text},
        }),
        _frame("content_block_stop", {"type": "content_block_stop", "index": 0}),
        _frame("message_delta", {
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn"},
            "usage": {"output_tokens": 1},
        }),
        _frame("message_stop", {"type": "message_stop"}),
    ])


@pytest.mark.parametrize("charset", ["utf-16", "utf-32", "windows-1251"])
@respx.mock
async def test_live_stream_decodes_utf8_regardless_of_charset_header(
        app_client, charset):
    client, _ = app_client
    text = "héllo 世界"
    respx.post(ANTH_URL).mock(return_value=httpx.Response(
        200, content=_anth_body(text),
        headers={"content-type": f"text/event-stream; charset={charset}"}))
    r = await client.post("/v1/messages", headers=AUTH, json={
        "model": "claude-x", "max_tokens": 32, "stream": True,
        "messages": [{"role": "user", "content": "hi"}],
    })
    assert r.status_code == 200, r.text
    body = r.text
    assert '"error"' not in body, body
    assert text in body, body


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
        if delta.get("content"):
            out.append(dl.TextDelta(delta["content"]))
        if (chunk.get("choices") or [{}])[0].get("finish_reason"):
            out.append(dl.Finish("stop"))
        return out


@respx.mock
async def test_force_stream_reassembly_decodes_utf8_with_utf16_charset(tmp_path):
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
    payload = ("data: " + json.dumps({"choices": [{"delta": {"content": "héllo"},
                                                      "index": 0}]})
               + "\n\ndata: " + json.dumps({"choices": [{"delta": {},
                                                        "finish_reason": "stop",
                                                        "index": 0}]})
               + "\n\ndata: [DONE]\n\n").encode("utf-8")

    async def _body():
        yield payload

    respx.post("https://a.example/v1/chat/completions").mock(
        side_effect=lambda _r: httpx.Response(
            200, content=_body(),
            headers={"content-type": "text/event-stream; charset=utf-16"}))
    try:
        turn = await gw._complete_via_stream(
            dep, ProviderKeyRef(label="ka", secret="sk-a"), ctx, _ForceAdapter())
    finally:
        await gw.aclose()

    assert turn.text == "héllo"


@pytest.mark.parametrize("empty_kind", ["text_delta", "signature_delta"])
async def test_empty_content_delta_keeps_pre_content_idle_budget(
        tmp_path, empty_kind):
    """An empty control-like delta must not cut the 5s pre-content budget to 0.15s."""
    app = create_app(_config(
        tmp_path,
        stream_idle_timeout_s=0.15,
        stream_first_chunk_timeout_s=5.0,
    ))

    async def _body():
        yield _frame("message_start", {
            "type": "message_start",
            "message": {"model": "claude-x",
                        "usage": {"input_tokens": 5, "output_tokens": 0}},
        })
        yield _frame("content_block_start", {
            "type": "content_block_start", "index": 0,
            "content_block": {"type": "thinking" if empty_kind == "signature_delta"
                              else "text", "thinking": "", "text": ""},
        })
        if empty_kind == "text_delta":
            yield _frame("content_block_delta", {
                "type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": ""},
            })
        else:
            yield _frame("content_block_delta", {
                "type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "sig-1"},
            })
        # Longer than stream_idle_timeout_s (0.15s), well inside
        # stream_first_chunk_timeout_s (5.0s).
        await asyncio.sleep(0.4)
        yield _frame("content_block_delta", {
            "type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "real-token"},
        })
        yield _frame("content_block_stop", {"type": "content_block_stop", "index": 0})
        yield _frame("message_delta", {
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn"},
            "usage": {"output_tokens": 2},
        })
        yield _frame("message_stop", {"type": "message_stop"})

    with respx.mock:
        respx.post(ANTH_URL).mock(side_effect=lambda _r: httpx.Response(
            200, content=_body(),
            headers={"content-type": "text/event-stream"}))
        async with LifespanManager(app):
            transport = httpx.ASGITransport(app=app)
            async with httpx.AsyncClient(transport=transport,
                                         base_url="http://test") as client:
                r = await client.post("/v1/messages", headers=AUTH, json={
                    "model": "claude-x", "max_tokens": 32, "stream": True,
                    "messages": [{"role": "user", "content": "hi"}],
                })
                assert r.status_code == 200, r.text
                body = r.text
    assert '"error"' not in body, body
    assert "real-token" in body, body


def _make_log(idx: int) -> LogEvent:
    return LogEvent(stream="request", ts=time.time(), status=200,
                    model_group=f"g{idx}", request_id=f"r{idx}")


async def test_replay_cursor_clamps_ahead_of_seq_and_keeps_normal_resume():
    sink = SSEBroadcastSink()
    for i in range(3):
        await sink.publish("request", _make_log(i))

    # Normal cursor: replay only the tail.
    cursor, items = await sink.replay_cursor("request", 1)
    assert cursor == 1
    assert [seq for seq, _ in items] == [2, 3]

    # Cursor ahead of the process's counter (restart / bogus header): reset to
    # 0 and deliver the ring from the start so live frames are not muted.
    cursor, items = await sink.replay_cursor("request", 99999)
    assert cursor == 0
    assert [seq for seq, _ in items] == [1, 2, 3]

    # Negative cursor also resets to 0 rather than replaying everything with
    # a negative last_sent.
    cursor, items = await sink.replay_cursor("request", -5)
    assert cursor == 0


@respx.mock
async def test_admin_stream_with_ahead_last_event_id_still_delivers_live_rows(tmp_path):
    app = create_app(_config(tmp_path))
    async with LifespanManager(app):
        state = app.state.wiwi
        # Simulate pre-restart traffic that left the client with cursor 5000,
        # while the new process's sink is only at seq 2.
        for i in range(2):
            await state.logs.sse.publish("request", _make_log(i))

        scope = {
            "type": "http", "asgi": {"version": "3.0"}, "http_version": "1.1",
            "method": "GET", "scheme": "http", "path": "/admin/stream",
            "raw_path": b"/admin/stream", "query_string": b"", "root_path": "",
            "headers": [
                (b"authorization", f"Bearer {MASTER}".encode()),
                (b"last-event-id", b"5000"),
            ],
            "client": ("127.0.0.1", 1234), "server": ("test", 80),
        }
        body_parts: list[bytes] = []
        got_live = asyncio.Event()
        req_sent = False

        async def receive():
            nonlocal req_sent
            if not req_sent:
                req_sent = True
                return {"type": "http.request", "body": b"", "more_body": False}
            await asyncio.Event().wait()
            return {"type": "http.disconnect"}

        async def send(message):
            if message["type"] == "http.response.body":
                body_parts.append(message.get("body", b""))
                if b'"live-after-restart"' in b"".join(body_parts):
                    got_live.set()

        task = asyncio.create_task(app(scope, receive, send))
        try:
            deadline = time.monotonic() + 3.0
            while (time.monotonic() < deadline
                   and not state.logs.sse._subs["request"]):
                await asyncio.sleep(0.01)
            # Give the handler one turn to pass replay and enter its live wait.
            await asyncio.sleep(0.05)
            live_evt = _make_log(99)
            live_evt.model_group = "live-after-restart"
            await state.logs.sse.publish("request", live_evt)
            await asyncio.wait_for(got_live.wait(), timeout=3.0)
        finally:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task
