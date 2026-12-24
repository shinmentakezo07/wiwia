"""Redis-backed response cache (docs/CORE.md §6 ``CacheBackend`` seam).

Selected when ``general_settings.redis_url`` is set. Compared with
:class:`~wiwi.cache.response_cache.MemoryResponseCache` it trades ~0.3-1ms of
latency per lookup for three properties the memory backend cannot offer:

- entries survive a restart, so a deploy does not cold-start the cache
- every replica shares one cache instead of warming N independent copies
- capacity is bounded by Redis, not by ``cache_settings.max_entries``

For a single-process deployment the memory backend is strictly faster (a dict
lookup beats a network round-trip), so it remains the default.

The client is ``decode_responses=False``: :attr:`CacheEntry.payload` is
``bytes``, and decoding to ``str`` would force a lossy round-trip through a
text encoding for any non-UTF-8 body.

Every Redis call is wrapped: a cache must never fail a request, so an
unreachable Redis degrades to "always miss" rather than raising into
``run_chat_like``.
"""

from __future__ import annotations

import base64
import time
import zlib
from typing import Any

import orjson
import structlog

from wiwi.cache.interface import CacheEntry
from wiwi.cache.policy import classify_entry_age
from wiwi.cache.stats import CacheStats

log = structlog.get_logger("wiwi.cache.redis")

_DEFAULT_PREFIX = "wiwi:rsp"


class RedisResponseCache:
    """``CacheBackend`` over Redis ``GET``/``SETEX``/``DEL``.

    ``ttl_s`` is enforced by Redis itself (``SETEX``). When ``stale_grace_s > 0``
    keys live in Redis for ``ttl_s + stale_grace_s`` so ``get_for_freshness``
    can classify them as fresh vs. stale; fresh-only ``get`` never serves a
    stale entry.
    """

    def __init__(self, url: str, ttl_s: float = 3600.0,
                 prefix: str = _DEFAULT_PREFIX,
                 client: Any | None = None,
                 stale_grace_s: float = 0.0,
                 compress_min_bytes: int = 1024) -> None:
        # ``ttl_s <= 0`` must NOT raise here: ``build_response_cache`` runs it
        # inside ``create_app``, so a zero/negative TTL in wiwi.yaml would make
        # the whole gateway refuse to boot — but only when ``redis_url`` was
        # set. The memory backend accepts the same config and simply expires
        # everything immediately, i.e. "cache disabled by TTL". This backend
        # reproduces that meaning: never serve, never store.
        self.url = url
        self.ttl_s = ttl_s
        self.prefix = prefix
        self.disabled = ttl_s <= 0
        self.stale_grace_s = max(0.0, stale_grace_s)
        self.compress_min_bytes = max(0, compress_min_bytes)
        # An injected client is closed on aclose() like any other: the cache
        # is the sole owner of whatever it is using.
        self._client = client
        self._degraded = False
        self.errors = 0
        self.stats = CacheStats()
        # Best-effort record of tag names written so clear() can also drop
        # their set keys even if SCAN is unavailable on a test double.
        self._known_tags: set[str] = set()

    async def _redis(self) -> Any:
        """Lazily create the client so import never requires redis installed."""
        if self._client is None:
            import redis.asyncio as aioredis
            self._client = aioredis.from_url(self.url, decode_responses=False)
        return self._client

    def _key(self, key: str) -> str:
        return f"{self.prefix}:{key}"

    def _tag_key(self, tag: str) -> str:
        return f"{self.prefix}:tag:{tag}"

    def _failed(self, op: str, e: Exception) -> None:
        """Record a swallowed Redis failure; warn once per outage."""
        self.errors += 1
        self.stats.errors = self.errors
        if not self._degraded:
            self._degraded = True
            self.stats.degraded = True
            log.warning("redis_cache_error", op=op, url=self.url,
                        detail=f"{type(e).__name__}: {e}",
                        note="response cache is serving nothing; every request "
                             "misses until Redis is reachable again")

    def _succeeded(self) -> None:
        self._degraded = False
        self.stats.degraded = False

    # -- serialization ------------------------------------------------------
    # ``CacheEntry.payload`` is bytes and orjson refuses to serialize bytes
    # (TypeError: Type is not JSON serializable: bytes), so the payload is
    # base64-armored inside an otherwise-ordinary JSON document. Payloads
    # >= compress_min_bytes are zlib-compressed before base64 and marked
    # ``"comp": "zlib"``. Plain uncompressed JSON docs (including entries
    # written by older versions) decode unchanged.
    @staticmethod
    def _encode(entry: CacheEntry,
                compress_min_bytes: int = 1024) -> bytes:
        raw = entry.payload
        comp = ""
        if compress_min_bytes > 0 and len(raw) >= compress_min_bytes:
            raw = zlib.compress(raw, 6)
            comp = "zlib"
        doc: dict[str, Any] = {
            "payload": base64.b64encode(raw).decode("ascii"),
            "media_headers": entry.media_headers,
            "stored_at": entry.stored_at,
            "request_id": entry.request_id,
            "model": entry.model,
        }
        if comp:
            doc["comp"] = comp
        if entry.tags:
            doc["tags"] = list(entry.tags)
        return orjson.dumps(doc)

    @staticmethod
    def _decode(raw: bytes) -> CacheEntry | None:
        try:
            doc = orjson.loads(raw)
            if not isinstance(doc, dict):
                return None
            payload = base64.b64decode(doc["payload"])
            if doc.get("comp") == "zlib":
                payload = zlib.decompress(payload)
            return CacheEntry(
                payload=payload,
                media_headers=dict(doc.get("media_headers") or {}),
                stored_at=float(doc.get("stored_at") or 0.0),
                request_id=doc.get("request_id") or "",
                model=doc.get("model") or "",
                tags=tuple(str(t) for t in (doc.get("tags") or ())),
            )
        except Exception:  # noqa: BLE001 — a corrupt entry is just a miss
            return None

    # -- CacheBackend -------------------------------------------------------
    async def get(self, key: str) -> CacheEntry | None:
        entry, _ = await self.get_for_freshness(key, stale_grace_s=0.0)
        return entry

    async def get_for_freshness(
            self, key: str, *,
            stale_grace_s: float | None = None,
    ) -> tuple[CacheEntry | None, str]:
        if self.disabled:
            self.stats.misses += 1
            return None, "miss"
        try:
            r = await self._redis()
            raw = await r.get(self._key(key))
        except Exception as e:  # noqa: BLE001 — cache is advisory, never fatal
            self._failed("get", e)
            self.stats.misses += 1
            return None, "miss"
        self._succeeded()
        if raw is None:
            self.stats.misses += 1
            return None, "miss"
        entry = self._decode(raw)
        if entry is None:
            self.stats.misses += 1
            return None, "miss"
        grace = self.stale_grace_s if stale_grace_s is None else stale_grace_s
        if grace <= 0 or entry.stored_at <= 0:
            # Fresh-only lookup: Redis SETEX TTL is authoritative (and a key
            # stored under stale_grace_s>0 with age > ttl_s must not leak
            # through plain get()). Verify logical TTL when stored_at exists
            # and Redis keys were given a stale-extended expiry.
            if (grace <= 0 and self.stale_grace_s > 0 and entry.stored_at > 0
                    and classify_entry_age(time.time() - entry.stored_at,
                                           self.ttl_s, 0.0) != "fresh"):
                self.stats.misses += 1
                return None, "miss"
            self.stats.hits += 1
            return entry, "fresh"
        state = classify_entry_age(time.time() - entry.stored_at,
                                   self.ttl_s, grace)
        if state == "miss":
            self.stats.misses += 1
            return None, "miss"
        if state == "stale":
            self.stats.stale_hits += 1
        else:
            self.stats.hits += 1
        return entry, state

    async def set(self, key: str, entry: CacheEntry) -> None:
        if self.disabled:
            return
        # SETEX rejects a non-positive expiry, and int(0.9) == 0 would raise
        # mid-request for a sub-second TTL. Clamp instead.
        expiry_s = self.ttl_s + self.stale_grace_s
        ttl = max(1, int(expiry_s))
        stored_at = entry.stored_at or time.time()
        payload = self._encode(
            entry if entry.stored_at else CacheEntry(
                payload=entry.payload, media_headers=entry.media_headers,
                stored_at=stored_at, request_id=entry.request_id,
                model=entry.model, tags=entry.tags),
            self.compress_min_bytes)
        try:
            r = await self._redis()
            await r.setex(self._key(key), ttl, payload)
        except Exception as e:  # noqa: BLE001 — a failed write is just a miss
            self._failed("set", e)
            return
        self._succeeded()
        self.stats.stores += 1
        if entry.tags:
            # Tag index bookkeeping is strictly best-effort: a client double
            # without sadd/expire (or a failed tag write) must never fail the
            # cache write itself.
            try:
                for tag in entry.tags:
                    tkey = self._tag_key(tag)
                    await r.sadd(tkey, key)
                    await r.expire(tkey, ttl)
                    self._known_tags.add(tag)
            except Exception:  # noqa: BLE001, S110 — tag index is best-effort
                pass

    async def delete(self, key: str) -> None:
        try:
            r = await self._redis()
            await r.delete(self._key(key))
            self.stats.deletes += 1
        except Exception as e:  # noqa: BLE001
            self._failed("delete", e)

    async def delete_by_tag(self, tag: str) -> int:
        if self.disabled:
            return 0
        try:
            r = await self._redis()
            members = await r.smembers(self._tag_key(tag))
            removed = 0
            for m in members:
                k = m.decode() if isinstance(m, bytes) else str(m)
                res = await r.delete(self._key(k))
                removed += int(res or 0) if res is not None else 1
            await r.delete(self._tag_key(tag))
            self.stats.invalidations += removed
            return removed
        except Exception as e:  # noqa: BLE001
            self._failed("delete_by_tag", e)
            return 0

    async def clear(self) -> int:
        if self.disabled:
            return 0
        removed = 0
        try:
            r = await self._redis()
            pattern = f"{self.prefix}:*"
            if hasattr(r, "scan_iter"):
                batch: list[str] = []
                async for k in r.scan_iter(match=pattern, count=200):
                    batch.append(k)
                    if len(batch) >= 200:
                        for bk in batch:
                            removed += int(await r.delete(bk) or 1)
                        batch.clear()
                for bk in batch:
                    removed += int(await r.delete(bk) or 1)
            else:
                # Fallback for minimal client doubles without scan_iter:
                # clear every key reachable through our known tag sets.
                for tag in list(self._known_tags):
                    members = await r.smembers(self._tag_key(tag))
                    for m in members:
                        mk = m.decode() if isinstance(m, bytes) else str(m)
                        removed += int(await r.delete(self._key(mk)) or 0)
                    await r.delete(self._tag_key(tag))
            self._known_tags.clear()
            self.stats.invalidations += removed
            return removed
        except Exception as e:  # noqa: BLE001
            self._failed("clear", e)
            return removed

    def record_fill(self, seconds: float) -> None:
        self.stats.record_fill(seconds)

    def stats_snapshot(self) -> dict[str, Any]:
        snap = self.stats.snapshot()
        snap.update({
            "backend": "redis",
            "degraded": self._degraded,
            "errors": self.errors,
            "compress_min_bytes": self.compress_min_bytes,
            "stale_grace_s": self.stale_grace_s,
        })
        return snap

    async def aclose(self) -> None:
        if self._client is None:
            return
        try:
            await self._client.aclose()
        except Exception:  # noqa: BLE001, S110
            pass
        finally:
            self._client = None
