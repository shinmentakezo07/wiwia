"""Response cache subsystem (docs/CORE.md §6): keygen + backend + entry.

``hit_rebase`` is imported by module path (``wiwi.cache.hit_rebase``) from the
hit branch in ``wiwi/server/app.py``, like the other single-consumer helpers
here (``keygen``), so it is deliberately not re-exported below.
"""

import structlog

from wiwi.cache.interface import CacheBackend, CacheEntry
from wiwi.cache.keygen import is_cacheable_request, response_cache_key
from wiwi.cache.redis_cache import RedisResponseCache
from wiwi.cache.response_cache import MemoryResponseCache

log = structlog.get_logger("wiwi.cache")

__all__ = [
    "CacheBackend",
    "CacheEntry",
    "MemoryResponseCache",
    "RedisResponseCache",
    "build_response_cache",
    "is_cacheable_request",
    "response_cache_key",
]


def build_response_cache(settings, redis_url: str = "") -> CacheBackend:
    """Pick the response-cache backend from config.

    Redis is used when *redis_url* is set AND the ``redis`` package imports;
    otherwise memory. A configured-but-uninstalled Redis extra must not stop
    the gateway from starting, so the miss falls through to the memory
    backend with a warning — silently degrading would leave an operator who
    set ``general_settings.redis_url`` believing a shared, restart-durable
    cache was serving traffic while every request was actually a miss.
    """
    if settings.ttl_s <= 0:
        # Both backends treat a non-positive TTL as "disabled: never serve,
        # never store" (see RedisResponseCache.__init__). Say so once at
        # startup: a cache the operator enabled but that can never hit is the
        # same silent-cost trap as an unreachable Redis, one config field over.
        # Checked before backend selection so it fires for Redis too.
        log.warning("response_cache_disabled_by_ttl", ttl_s=settings.ttl_s)
    if redis_url:
        # The probe must happen here, not inside RedisResponseCache: that class
        # defers its own import to the first get(), so constructing it proves
        # nothing and the dead ``except ImportError`` around the constructor
        # selected Redis forever, missing silently.
        try:
            import redis.asyncio  # noqa: F401 — availability probe only
        except ImportError as e:
            log.warning("redis_cache_unavailable", detail=str(e))
        else:
            # Pass only the original constructor arguments and set newer knobs
            # on the instance: callers/subclasses monkeypatching ``__init__``
            # with the legacy signature must not break on added kwargs.
            rc = RedisResponseCache(url=redis_url, ttl_s=settings.ttl_s)
            rc.stale_grace_s = max(0.0, getattr(settings, "stale_grace_s", 0.0))
            rc.compress_min_bytes = max(
                0, getattr(settings, "compress_min_bytes", 1024))
            return rc
    return MemoryResponseCache(ttl_s=settings.ttl_s,
                               max_entries=settings.max_entries,
                               max_bytes=getattr(settings, "max_bytes", 0))
