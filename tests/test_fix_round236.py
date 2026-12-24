"""Round 236 — response cache & singleflight concurrency/clock regressions.

1. Singleflight waiters rebased the shared ``FlightResult.payload`` dict in
   place via ``rebase_cached_body`` and then awaited ``response_store.put``
   before serializing it. Leader and waiters crossed response ``id``s across
   that await (AUDIT #626). Waiters now pass a shallow copy of the dict.
2. ``x-wiwi-no-cache`` (cache bypass) skipped the cache lookup but still joined
   singleflight, deduplicating a caller who explicitly asked not to share.
3. A failed singleflight leader with zero waiters called ``fut.set_exception``
   on a future nobody ever awaited, logging "Future exception was never
   retrieved" on GC.
4. ``MemoryResponseCache`` computed TTL from wall-clock ``time.time()``; a
   backward clock step extended entry lifetimes indefinitely. Expiry now uses
   monotonic deadlines.
"""

from __future__ import annotations

import asyncio
import gc
import time

import httpx
import respx
from asgi_lifespan import LifespanManager

from wiwi.cache.interface import CacheEntry
from wiwi.cache.response_cache import MemoryResponseCache
from wiwi.cache.singleflight import FlightResult, SingleFlight
from wiwi.config import (
    CacheSettings,
    DeploymentParams,
    GeneralSettings,
    KeyDef,
    ModelEntry,
    ProviderDef,
    WiwiConfig,
    WiwiSettings,
)
from wiwi.server.app import create_app

UPSTREAM_CHAT = {
    "id": "chatcmpl-upstream", "object": "chat.completion", "model": "gpt-4o",
    "choices": [{"index": 0, "message": {"role": "assistant", "content": "hello"},
                 "finish_reason": "stop"}],
    "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7},
}


def _cfg(*, cache_enabled: bool = True) -> WiwiConfig:
    return WiwiConfig(
        providers=[ProviderDef(name="p1", provider="openai",
                               keys=[KeyDef(label="a", key="k")])],
        model_list=[ModelEntry(
            model_name="gpt-4o",
            wiwi_params=DeploymentParams(provider="p1", model="gpt-4o"))],
        general_settings=GeneralSettings(
            master_key="sk-master", database_url="sqlite+aiosqlite:///:memory:",
            store_responses=True),
        cache_settings=CacheSettings(enabled=cache_enabled, ttl_s=300),
        wiwi_settings=WiwiSettings(singleflight_enabled=True),
    )


async def test_singleflight_callers_get_their_own_response_ids():
    # Cache disabled so only singleflight can dedupe the concurrent requests.
    app = create_app(_cfg(cache_enabled=False))
    async with LifespanManager(app):
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport,
                                     base_url="http://test") as c:
            state = app.state.wiwi

            orig_put = state.response_store.put

            async def slow_put(*args, **kwargs):
                # Widen the window where a rebased payload sits while its
                # caller awaits persistence.
                await asyncio.sleep(0.02)
                return await orig_put(*args, **kwargs)

            state.response_store.put = slow_put

            with respx.mock:
                route = respx.post("https://api.openai.com/v1/chat/completions")

                async def slow_upstream(request):
                    await asyncio.sleep(0.05)
                    return httpx.Response(200, json=UPSTREAM_CHAT)

                route.mock(side_effect=slow_upstream)
                body = {"model": "gpt-4o", "input": "hi", "store": True,
                        "temperature": 0}
                headers = {"Authorization": "Bearer sk-master"}
                results = await asyncio.gather(*[
                    c.post("/v1/responses", json=body, headers=headers)
                    for _ in range(4)
                ])

            assert all(r.status_code == 200 for r in results)
            assert route.call_count == 1, "singleflight should dedupe the calls"
            ids = [r.json()["id"] for r in results]
            assert len(set(ids)) == len(ids), f"crossed ids: {ids}"
            for r in results:
                expected = f"resp_{r.headers['x-wiwi-request-id']}"
                assert r.json()["id"] == expected
                assert r.json()["created_at"]
            # Every handle must resolve to an object carrying that same id.
            for resp_id in ids:
                got = await c.get(f"/v1/responses/{resp_id}", headers=headers)
                assert got.status_code == 200
                assert got.json()["id"] == resp_id


async def test_cache_bypass_header_also_bypasses_singleflight():
    app = create_app(_cfg(cache_enabled=True))
    async with LifespanManager(app):
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport,
                                     base_url="http://test") as c:
            with respx.mock:
                route = respx.post("https://api.openai.com/v1/chat/completions")

                async def slow_upstream(request):
                    await asyncio.sleep(0.05)
                    return httpx.Response(200, json=UPSTREAM_CHAT)

                route.mock(side_effect=slow_upstream)
                body = {"model": "gpt-4o", "input": "hi", "temperature": 0}
                headers = {"Authorization": "Bearer sk-master",
                           "x-wiwi-no-cache": "1"}
                results = await asyncio.gather(*[
                    c.post("/v1/responses", json=body, headers=headers)
                    for _ in range(3)
                ])
            assert all(r.status_code == 200 for r in results)
            assert route.call_count == 3
            assert all("x-wiwi-singleflight" not in r.headers for r in results)


async def test_leader_failure_without_waiters_sets_no_unretrieved_exception():
    sf = SingleFlight()
    loop = asyncio.get_running_loop()
    errors: list[BaseException] = []
    loop.set_exception_handler(lambda _l, ctx: errors.append(ctx.get("exception")))

    async def boom() -> FlightResult:
        raise RuntimeError("upstream failed")

    try:
        try:
            await sf.run("k", boom)
        except RuntimeError:
            pass
        assert sf.leaders == 1
        gc.collect()
        await asyncio.sleep(0)
        assert errors == []
    finally:
        loop.set_exception_handler(None)


async def test_leader_failure_with_waiter_still_propagates():
    sf = SingleFlight()
    started = asyncio.Event()
    release = asyncio.Event()

    async def boom() -> FlightResult:
        started.set()
        await release.wait()
        raise ValueError("boom")

    async def joiner():
        await started.wait()
        await release.wait()
        return await sf.run("k", boom)

    leader_task = asyncio.create_task(sf.run("k", boom))
    waiter_task = asyncio.create_task(joiner())
    await asyncio.sleep(0.01)
    release.set()
    results = await asyncio.gather(leader_task, waiter_task, return_exceptions=True)
    assert all(isinstance(r, ValueError) for r in results)


async def test_memory_cache_ttl_survives_backward_wall_clock_jump(monkeypatch):
    c = MemoryResponseCache(ttl_s=10)
    entry = CacheEntry(payload=b"1", stored_at=time.time())
    await c.set("k", entry)

    # Wall clock jumps backwards by an hour: entry must still be live...
    real_time = time.time
    monkeypatch.setattr("wiwi.cache.response_cache.time.time",
                        lambda: real_time() - 3600)
    assert await c.get("k") is not None

    # ...and its monotonic deadline still expires it once 10s elapse.
    real_mono = time.monotonic
    monkeypatch.setattr("wiwi.cache.response_cache.time.monotonic",
                        lambda: real_mono() + 11)
    assert await c.get("k") is None
