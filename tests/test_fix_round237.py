"""Round 237 — cache subsystem feature expansion.

Covers: byte-budgeted memory cache, zlib compression + legacy format
compatibility in Redis, tag invalidation + /admin/cache/stats and
/admin/cache/invalidate endpoints, XFetch probabilistic early refresh,
stale-while-revalidate (serving STALE + background refresh), semantic cache
(unit + E2E with mocked embeddings), longest-prefix affinity index in the
router, Prometheus cache backend metrics, /health cache status, and the
singleflight ``joined`` counter.
"""

from __future__ import annotations

import asyncio
import base64
import json
import math
import time

import httpx
import orjson
import respx
from asgi_lifespan import LifespanManager

from wiwi.cache.interface import CacheEntry
from wiwi.cache.policy import classify_entry_age, should_xfetch_recompute
from wiwi.cache.prefix_index import PrefixAffinityIndex, prefix_hashes
from wiwi.cache.redis_cache import RedisResponseCache
from wiwi.cache.response_cache import MemoryResponseCache
from wiwi.cache.semantic import SemanticCache
from wiwi.cache.singleflight import FlightResult, SingleFlight
from wiwi.config import (
    CacheSettings,
    DeploymentParams,
    GeneralSettings,
    KeyDef,
    ModelEntry,
    ProviderDef,
    RouterSettings,
    WiwiConfig,
)
from wiwi.core.context import RequestContext
from wiwi.ir import types as ir
from wiwi.router.router import Router
from wiwi.server.app import create_app
from wiwi.server.metrics import render_metrics

UPSTREAM_CHAT = {
    "id": "chatcmpl-upstream", "object": "chat.completion", "model": "gpt-4o",
    "choices": [{"index": 0, "message": {"role": "assistant", "content": "v1"},
                 "finish_reason": "stop"}],
    "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7},
}


def _cfg(*, cache: CacheSettings | None = None,
         router: RouterSettings | None = None) -> WiwiConfig:
    return WiwiConfig(
        providers=[
            ProviderDef(name="p1", provider="openai",
                        keys=[KeyDef(label="a", key="k")]),
            ProviderDef(name="p2", provider="openai",
                        keys=[KeyDef(label="b", key="k2")]),
        ],
        model_list=[
            ModelEntry(model_name="gpt-4o",
                       wiwi_params=DeploymentParams(provider="p1", model="gpt-4o")),
            ModelEntry(model_name="gpt-4o",
                       wiwi_params=DeploymentParams(provider="p2", model="gpt-4o")),
        ],
        general_settings=GeneralSettings(
            master_key="sk-master", database_url="sqlite+aiosqlite:///:memory:"),
        cache_settings=cache or CacheSettings(enabled=False),
        router_settings=router or RouterSettings(),
    )


class _FakeRedis:
    """Async Redis double with sets, scan_iter and error injection."""

    def __init__(self) -> None:
        self.store: dict[str, bytes] = {}
        self.expiries: dict[str, int] = {}
        self.sets: dict[str, set[str]] = {}
        self.fail = False
        self.closed = False

    def _check(self) -> None:
        if self.fail:
            raise ConnectionError("redis unreachable")

    async def get(self, k: str):
        self._check()
        return self.store.get(k)

    async def setex(self, k: str, ttl: int, v: bytes):
        self._check()
        self.store[k] = v
        self.expiries[k] = ttl

    async def delete(self, *keys: str) -> int:
        self._check()
        n = 0
        for k in keys:
            if self.store.pop(k, None) is not None:
                n += 1
            self.sets.pop(k, None)
        return n

    async def sadd(self, k: str, member: str):
        self._check()
        self.sets.setdefault(k, set()).add(str(member))

    async def expire(self, k: str, ttl: int):
        self._check()
        self.expiries[k] = ttl

    async def smembers(self, k: str):
        self._check()
        return set(self.sets.get(k, set()))

    async def scan_iter(self, match: str = "*", count: int = 200):
        import fnmatch
        for k in list(self.store):
            if fnmatch.fnmatch(k, match):
                yield k

    async def aclose(self):
        self.closed = True


# ---------------------------------------------------------------------------
# Policy (XFetch + age classification)
# ---------------------------------------------------------------------------

def test_age_classification_and_xfetch_math():
    assert classify_entry_age(5, 10, 5) == "fresh"
    assert classify_entry_age(12, 10, 5) == "stale"
    assert classify_entry_age(16, 10, 5) == "miss"
    assert classify_entry_age(12, 10, 0) == "miss"
    assert classify_entry_age(0, 0, 10) == "miss"

    # rand=0.9 -> window = -ln(0.9) ~= 0.105s
    assert should_xfetch_recompute(10.0, 1.0, 1.0, rand=0.9) is False
    assert should_xfetch_recompute(0.05, 1.0, 1.0, rand=0.9) is True
    assert should_xfetch_recompute(10.0, 1.0, 0.0, rand=0.9) is False


# ---------------------------------------------------------------------------
# Memory backend: max_bytes + tags
# ---------------------------------------------------------------------------

async def test_memory_byte_budget_and_tag_invalidation():
    c = MemoryResponseCache(ttl_s=60, max_entries=10, max_bytes=100)
    await c.set("a", CacheEntry(payload=b"x" * 40, stored_at=time.time(),
                                tags=("model:m1",)))
    await c.set("b", CacheEntry(payload=b"y" * 40, stored_at=time.time(),
                                tags=("model:m2",)))
    await c.set("c", CacheEntry(payload=b"z" * 40, stored_at=time.time(),
                                tags=("model:m2",)))
    # 120 bytes > 100 budget -> oldest ("a") evicted.
    assert await c.get("a") is None
    assert await c.get("b") is not None
    assert await c.get("c") is not None
    assert c.stats_snapshot()["bytes"] == 80

    # Oversized single entry is refused, not allowed to evict everything.
    await c.set("huge", CacheEntry(payload=b"h" * 200, stored_at=time.time()))
    assert await c.get("huge") is None
    assert await c.get("b") is not None

    # Tag purge only removes matching entries.
    assert await c.delete_by_tag("model:m2") == 2
    assert await c.get("b") is None and await c.get("c") is None
    assert c.stats_snapshot()["bytes"] == 0
    assert await c.clear() == 0  # already empty
    assert await c.delete_by_tag("model:m2") == 0


# ---------------------------------------------------------------------------
# Redis backend: compression, tags, stale_grace, degraded gauge
# ---------------------------------------------------------------------------

async def test_redis_compression_tags_and_stale_grace():
    fake = _FakeRedis()
    c = RedisResponseCache(url="redis://unused", ttl_s=10, client=fake,
                           stale_grace_s=30, compress_min_bytes=512)
    big_payload = json.dumps({"text": "abcdefgh" * 2000}).encode()
    entry = CacheEntry(payload=big_payload, stored_at=time.time() - 15,
                       model="m", tags=("model:m",))
    await c.set("k1", entry)
    stored = fake.store["wiwi:rsp:k1"]
    doc = orjson.loads(stored)
    assert doc["comp"] == "zlib"
    assert len(stored) < len(big_payload) // 4
    assert fake.expiries["wiwi:rsp:k1"] == 40  # ttl 10 + grace 30

    # Plain get() is fresh-only: this 15s-old entry (ttl 10) is stale.
    assert await c.get("k1") is None
    got, state = await c.get_for_freshness("k1")
    assert state == "stale" and got.payload == big_payload
    assert got.tags == ("model:m",)

    # Tag invalidation removes both body and tag set.
    assert await c.delete_by_tag("model:m") == 1
    assert "wiwi:rsp:k1" not in fake.store

    # clear() wipes namespace via scan_iter.
    await c.set("k2", CacheEntry(payload=b'{"a":1}', stored_at=time.time()))
    assert await c.clear() >= 1
    assert fake.store == {}

    # Legacy uncompressed JSON entries still decode.
    legacy = orjson.dumps({"payload": base64.b64encode(b'{"ok":true}').decode(),
                          "stored_at": 0.0})
    fake.store["wiwi:rsp:legacy"] = legacy
    legacy_got = await c.get("legacy")
    assert legacy_got is not None and legacy_got.payload == b'{"ok":true}'

    # Degraded flag tracks Redis reachability and recovers.
    fake.fail = True
    assert await c.get("x") is None
    snap = c.stats_snapshot()
    assert snap["degraded"] is True and snap["errors"] >= 1
    fake.fail = False
    await c.set("ok", CacheEntry(payload=b"{}", stored_at=time.time()))
    assert c.stats_snapshot()["degraded"] is False


# ---------------------------------------------------------------------------
# E2E: stale-while-revalidate + background refresh
# ---------------------------------------------------------------------------

@respx.mock
async def test_e2e_swr_serves_stale_and_refreshes_background():
    cfg = _cfg(cache=CacheSettings(enabled=True, ttl_s=0.4, stale_grace_s=30.0))
    app = create_app(cfg)
    async with LifespanManager(app):
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport,
                                     base_url="http://test") as client:
            calls = {"n": 0}

            async def respond(request):
                calls["n"] += 1
                body = dict(UPSTREAM_CHAT)
                body["choices"] = [{
                    "index": 0, "finish_reason": "stop",
                    "message": {"role": "assistant",
                                "content": f"v{calls['n']}"}}]
                await asyncio.sleep(0.05)
                return httpx.Response(200, json=body)

            respx.post("https://api.openai.com/v1/chat/completions").mock(
                side_effect=respond)
            headers = {"Authorization": "Bearer sk-master"}
            body = {"model": "gpt-4o",
                    "messages": [{"role": "user", "content": "hi"}],
                    "temperature": 0}

            r1 = await client.post("/v1/chat/completions", json=body,
                                   headers=headers)
            assert r1.status_code == 200 and calls["n"] == 1
            await asyncio.sleep(0.5)  # past ttl (0.4s), inside grace (30s)

            r2 = await client.post("/v1/chat/completions", json=body,
                                   headers=headers)
            assert r2.status_code == 200
            assert r2.headers.get("x-wiwi-cache") == "STALE"
            assert r2.json()["choices"][0]["message"]["content"] == "v1"

            # Background refresh completes and overwrites the cache entry.
            state = app.state.wiwi
            for _ in range(60):
                if not state._cache_refreshing and calls["n"] == 2:
                    break
                await asyncio.sleep(0.05)
            assert calls["n"] == 2, "stale hit must trigger one background refresh"

            r3 = await client.post("/v1/chat/completions", json=body,
                                   headers=headers)
            assert r3.headers.get("x-wiwi-cache") == "HIT"
            assert r3.json()["choices"][0]["message"]["content"] == "v2"
            assert calls["n"] == 2


# ---------------------------------------------------------------------------
# E2E: XFetch early recompute
# ---------------------------------------------------------------------------

@respx.mock
async def test_e2e_xfetch_recomputes_near_expiry():
    # With beta huge and avg_fill_s default 1.0, window is enormous -> every
    # fresh entry near enough (and with rand high) recomputes. Patch rand via
    # monkeypatch-free deterministic policy test plus E2E enabled flag check.
    cfg = _cfg(cache=CacheSettings(enabled=True, ttl_s=300.0,
                                   xfetch_enabled=True, xfetch_beta=1000.0))
    app = create_app(cfg)
    async with LifespanManager(app):
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport,
                                     base_url="http://test") as client:
            route = respx.post("https://api.openai.com/v1/chat/completions")
            route.respond(json=UPSTREAM_CHAT)
            headers = {"Authorization": "Bearer sk-master"}
            body = {"model": "gpt-4o",
                    "messages": [{"role": "user", "content": "xfetch me"}],
                    "temperature": 0}
            r1 = await client.post("/v1/chat/completions", json=body,
                                   headers=headers)
            # beta=1000 forces recompute window >> ttl for almost all draws;
            # patch policy rand by monkeypatching policy function locally.
            import wiwi.server.app as app_mod
            orig = app_mod.should_xfetch_recompute
            app_mod.should_xfetch_recompute = lambda *a, **k: True
            try:
                r2 = await client.post("/v1/chat/completions", json=body,
                                       headers=headers)
            finally:
                app_mod.should_xfetch_recompute = orig
            assert r1.status_code == 200 and r2.status_code == 200
            assert "x-wiwi-cache" not in r2.headers, "XFetch forced a refresh"
            assert route.call_count == 2


# ---------------------------------------------------------------------------
# E2E: admin cache stats + invalidate + /health + Prometheus metrics
# ---------------------------------------------------------------------------

@respx.mock
async def test_e2e_admin_cache_endpoints_health_and_metrics():
    cfg = _cfg(cache=CacheSettings(enabled=True, ttl_s=300.0))
    app = create_app(cfg)
    async with LifespanManager(app):
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport,
                                     base_url="http://test") as client:
            headers = {"Authorization": "Bearer sk-master"}
            # Unauthenticated admin routes are rejected.
            assert (await client.get("/admin/cache/stats")).status_code in (401, 403)
            assert (await client.post(
                "/admin/cache/invalidate", params={"all": True})).status_code in (401, 403)

            stats0 = await client.get("/admin/cache/stats", headers=headers)
            assert stats0.status_code == 200
            assert stats0.json()["enabled"] is True
            assert stats0.json()["backend"] == "memory"

            # Invalidate requires a scope selector.
            bad = await client.post("/admin/cache/invalidate", headers=headers)
            assert bad.status_code == 400

            route = respx.post("https://api.openai.com/v1/chat/completions")
            route.respond(json=UPSTREAM_CHAT)
            body = {"model": "gpt-4o",
                    "messages": [{"role": "user", "content": "tag test"}],
                    "temperature": 0}
            await client.post("/v1/chat/completions", json=body, headers=headers)
            hit = await client.post("/v1/chat/completions", json=body,
                                    headers=headers)
            assert hit.headers.get("x-wiwi-cache") == "HIT"

            # /health surfaces cache health without breaking its contract.
            h = await client.get("/health")
            assert h.status_code == 200
            assert h.json()["response_cache"]["enabled"] is True
            assert h.json()["response_cache"]["backend"] == "memory"

            inv = await client.post("/admin/cache/invalidate",
                                    params={"model": "gpt-4o"}, headers=headers)
            assert inv.status_code == 200 and inv.json()["invalidated"] == 1

            miss = await client.post("/v1/chat/completions", json=body,
                                     headers=headers)
            assert "x-wiwi-cache" not in miss.headers
            assert route.call_count == 2

            # Prometheus exposition renders backend counters even on empty ring.
            rc = app.state.wiwi.response_cache
            text = render_metrics([], cache_backend_stats=rc.stats_snapshot())
            assert "wiwi_response_cache_backend_lookups_total" in text
            assert 'backend="memory",result="hit"' in text
            assert "# TYPE wiwi_response_cache_backend_degraded gauge" in text


# ---------------------------------------------------------------------------
# Semantic cache: unit + E2E with mocked /embeddings
# ---------------------------------------------------------------------------

async def test_semantic_cache_unit_scoping_and_threshold():
    mem = MemoryResponseCache(ttl_s=60)
    vectors = {
        "alpha": [1.0, 0.0],
        "beta": [0.99, 0.05],
        "gamma": [0.0, 1.0],
    }

    async def embed(text: str):
        return vectors[text]

    sc = SemanticCache(mem, embed, threshold=0.95, max_entries=8, ttl_s=60)
    entry = CacheEntry(payload=b'{"id":"chatcmpl-orig"}', stored_at=time.time())
    await mem.set("ck-alpha", entry)
    v1 = await sc.lookup("alpha", namespace="chat:g", key_id="u1")
    assert v1.entry is None and v1.vector is not None
    sc.record("ck-alpha", v1.vector, namespace="chat:g", key_id="u1")

    # Paraphrase within same key + namespace hits.
    hit = await sc.lookup("beta", namespace="chat:g", key_id="u1")
    assert hit.entry is not None and hit.similarity >= 0.95
    # Different virtual key never sees it.
    miss_key = await sc.lookup("beta", namespace="chat:g", key_id="u2")
    assert miss_key.entry is None
    # Different model group / surface namespace never sees it.
    miss_ns = await sc.lookup("beta", namespace="messages:g", key_id="u1")
    assert miss_ns.entry is None
    # Below threshold does not match.
    miss_sim = await sc.lookup("gamma", namespace="chat:g", key_id="u1")
    assert miss_sim.entry is None


@respx.mock
async def test_e2e_semantic_cache_serves_paraphrase_and_rebases_id():
    cfg = _cfg(cache=CacheSettings(
        enabled=True, ttl_s=300.0, semantic_enabled=True,
        semantic_threshold=0.95, semantic_base_url="https://emb.test/v1",
        semantic_api_key="sk-emb", semantic_embedding_model="emb-1"))
    app = create_app(cfg)
    assert app.state.wiwi.semantic_cache is not None
    async with LifespanManager(app):
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport,
                                     base_url="http://test") as client:
            chat_route = respx.post("https://api.openai.com/v1/chat/completions")
            chat_route.respond(json=UPSTREAM_CHAT)

            async def embed_respond(request):
                payload = json.loads(request.content)
                text = payload["input"]
                if "alpha" in text:
                    vec = [1.0, 0.0]
                elif "beta" in text:
                    vec = [0.99, 0.05]
                else:
                    vec = [0.0, 1.0]
                assert math.hypot(*vec) > 0
                return httpx.Response(200, json={
                    "object": "list", "model": "emb-1",
                    "data": [{"object": "embedding", "index": 0,
                              "embedding": vec}],
                    "usage": {"prompt_tokens": 2, "total_tokens": 2},
                })

            respx.post("https://emb.test/v1/embeddings").mock(
                side_effect=embed_respond)
            headers = {"Authorization": "Bearer sk-master"}

            async def ask(text: str):
                return await client.post("/v1/chat/completions", json={
                    "model": "gpt-4o", "temperature": 0,
                    "messages": [{"role": "user", "content": text}],
                }, headers=headers)

            r1 = await ask("alpha question")
            assert r1.status_code == 200 and "x-wiwi-cache" not in r1.headers
            r2 = await ask("beta paraphrase of alpha")
            assert r2.status_code == 200
            assert r2.headers.get("x-wiwi-cache") == "SEMANTIC"
            assert r2.json()["id"] != r1.json()["id"]
            assert r2.json()["id"].endswith(r2.headers["x-wiwi-request-id"])
            assert chat_route.call_count == 1, (
                "paraphrase must be served from semantic cache without upstream")

            r3 = await ask("gamma unrelated topic")
            assert r3.status_code == 200 and "x-wiwi-cache" not in r3.headers
            assert chat_route.call_count == 2

            st = await client.get("/admin/cache/stats", headers=headers)
            assert st.json()["semantic"]["hits"] >= 1


# ---------------------------------------------------------------------------
# Prefix affinity: longest prefix wins + router integration
# ---------------------------------------------------------------------------

def _req_with_msgs(msgs: list[tuple[str, str]]) -> ir.Request:
    return ir.Request(model="gpt-4o", messages=[
        ir.Message(role=role, parts=[ir.TextPart(text)]) for role, text in msgs
    ])


def test_prefix_index_longest_match_and_router_fallback():
    idx = PrefixAffinityIndex(max_entries=64)
    short = prefix_hashes(_req_with_msgs([("user", "a")]))
    long = prefix_hashes(_req_with_msgs(
        [("user", "a"), ("assistant", "b"), ("user", "c")]))
    assert short[0] == long[0]  # share model+system+tools base
    assert long[1] == short[1]

    dep_short, dep_long = 101, 202
    idx.record(short, dep_short, ttl_s=600)
    idx.record(long, dep_long, ttl_s=600)
    # Longest matching candidate comes first.
    assert next(idx.iter_candidates(long)) == dep_long
    assert list(idx.iter_candidates(short)) == [dep_long, dep_short]

    # Router integration: a follow-up turn pins to dep_long; when dep_long
    # cools down it falls back to the shorter-prefix pin on dep_short.
    r_settings = RouterSettings(prefix_affinity=True, prefix_affinity_ttl_s=600)
    cfg = WiwiConfig(
        providers=[
            ProviderDef(name="p1", provider="openai", keys=[KeyDef(label="a", key="k")]),
            ProviderDef(name="p2", provider="openai", keys=[KeyDef(label="b", key="k2")]),
        ],
        model_list=[
            ModelEntry(model_name="g",
                       wiwi_params=DeploymentParams(provider="p1", model="m1")),
            ModelEntry(model_name="g",
                       wiwi_params=DeploymentParams(provider="p2", model="m2")),
        ],
        general_settings=GeneralSettings(master_key="sk-master"),
        router_settings=r_settings,
    )
    router = Router(cfg)
    deps = router.groups["g"]
    ctx_short = RequestContext(
        surface="chat",
        ir_req=_req_with_msgs([("user", "a"), ("user", "d")]), group="g")
    # First two turns match short prefix [user a], then diverge.
    router._pin_prefix(ctx_short, deps[0])
    # Pin a longer [user a, assistant b, user c] prefix to deps[1]:
    shared_long = RequestContext(
        surface="chat",
        ir_req=_req_with_msgs([("user", "a"), ("assistant", "b"),
                               ("user", "c")]), group="g")
    router._pin_prefix(shared_long, deps[1])

    q = RequestContext(
        surface="chat",
        ir_req=_req_with_msgs([("user", "a"), ("assistant", "b"),
                               ("user", "c"), ("user", "brand new turn")]),
        group="g")
    picked = router._prefix_pin(q, deps, set(), None)
    assert picked is deps[1]

    deps[1].cooldown_until = time.monotonic() + 60
    picked_fallback = router._prefix_pin(q, deps, set(), None)
    assert picked_fallback is deps[0]
    deps[1].cooldown_until = 0.0

    # Plain conversation with no system prompt and no tools also pins now.
    plain = RequestContext(
        surface="chat", ir_req=_req_with_msgs([("user", "no system here")]),
        group="g")
    assert router._prefix_hashes_for(plain)
    router._pin_prefix(plain, deps[1])
    assert router._prefix_pin(plain, deps, set(), None) is deps[1]


# ---------------------------------------------------------------------------
# Singleflight joined counter
# ---------------------------------------------------------------------------

async def test_singleflight_joined_counter_counts_only_completed_joins():
    sf = SingleFlight()
    gate = asyncio.Event()

    async def leader_work():
        await gate.wait()
        return FlightResult(payload={"id": "x"})

    async def joiner():
        await asyncio.sleep(0.01)
        return await sf.run("k", leader_work)

    t_leader = asyncio.create_task(sf.run("k", leader_work))
    t_joiner = asyncio.create_task(joiner())
    await asyncio.sleep(0.02)
    gate.set()
    (_res_l, j_l), (_res_j, j_j) = await asyncio.gather(t_leader, t_joiner)
    assert (j_l, j_j) == (False, True)
    assert sf.leaders == 1 and sf.joined == 1
