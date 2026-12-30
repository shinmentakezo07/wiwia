"""Round 242 — the live-stream keep-alive covers every surface, not just Messages.

The keep-alive frame (`stream_ping_interval_s`) was built only for the
Anthropic surface:

    ping_frame = (b'event: ping\\ndata: {"type": "ping"}\\n\\n'
                  if ctx.surface == "messages" and ping_s > 0 else None)

On OpenAI Chat / Responses / Completions surfaces that left `_wait_timeout()`
returning None, so a client waiting for a cold first token received no bytes at
all and an idle proxy/ALB could reap the connection — the exact window the
keep-alive exists for. The replay tail already sends `: keep-alive\\n\\n` SSE
comment frames to every surface; the live path now matches it: the Anthropic
surface keeps its named `ping` event, the others get the comment form.
"""

from __future__ import annotations

import asyncio

import httpx
import respx

from wiwi.config import (
    DeploymentParams,
    GeneralSettings,
    KeyDef,
    ModelEntry,
    ProviderDef,
    RouterSettings,
    WiwiConfig,
)

AUTH = {"Authorization": "Bearer sk-wiwi-master-test"}


@respx.mock
async def test_keep_alive_comment_fires_on_the_openai_chat_surface(tmp_path):
    """A silent OpenAI Chat upstream must still emit the SSE comment keep-alive.

    Pre-fix the chat surface emitted nothing at all while the upstream took a
    long time to produce its first byte.
    """
    from wiwi.server.app import create_app

    async def _slow_chat() -> None:
        # Several ping intervals of total silence before anything arrives.
        await asyncio.sleep(0.9)
        yield (b'data: {"id":"c1","object":"chat.completion.chunk","created":1,'
               b'"model":"gpt-x","choices":[{"index":0,"delta":{"content":"hi"},'
               b'"finish_reason":null}]}\n\n')
        yield (b'data: {"id":"c1","object":"chat.completion.chunk","created":1,'
               b'"model":"gpt-x","choices":[{"index":0,"delta":{},'
               b'"finish_reason":"stop"}]}\n\n')
        yield b"data: [DONE]\n\n"

    cfg = WiwiConfig(
        providers=[ProviderDef(
            name="oai", provider="openai",
            base_url="https://oai.example/v1",
            keys=[KeyDef(label="k", key="sk-oai-test")])],
        model_list=[ModelEntry(
            model_name="gpt-x",
            wiwi_params=DeploymentParams(provider="oai", model="gpt-x"))],
        general_settings=GeneralSettings(
            master_key="sk-wiwi-master-test",
            database_url=f"sqlite+aiosqlite:///{tmp_path}/s.db"),
        router_settings=RouterSettings(
            stream_ping_interval_s=0.15,
            # Budgets outlast the 0.9 s silence so only the keep-alive can be
            # responsible for what the client sees.
            stream_idle_timeout_s=30.0, stream_first_chunk_timeout_s=60.0),
    )
    respx.post("https://oai.example/v1/chat/completions").mock(
        side_effect=lambda r: httpx.Response(
            200, content=_slow_chat(),
            headers={"content-type": "text/event-stream"}))

    app = create_app(cfg)
    from asgi_lifespan import LifespanManager
    async with LifespanManager(app):
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport,
                                     base_url="http://t") as c:
            r = await asyncio.wait_for(c.post(
                "/v1/chat/completions", headers=AUTH, json={
                    "model": "gpt-x", "max_tokens": 64, "stream": True,
                    "messages": [{"role": "user", "content": "think"}]}), 20)

    body = r.text
    assert r.status_code == 200, body
    assert ": keep-alive\n\n" in body, (
        "the keep-alive did not fire on the chat surface while the upstream "
        f"was still silent; an idle proxy can reap such a connection\n{body}")
    # The comment form, not the Anthropic named event, on this surface.
    assert "event: ping" not in body, body
    # And the turn still completes normally around it.
    assert '"content":"hi"' in body, body
    assert "[DONE]" in body, body
