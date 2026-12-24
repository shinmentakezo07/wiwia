"""Process-lifetime response-cache statistics (backend-local, monotonic).

Kept on each backend instance rather than derived from the request-log ring
buffer (whose values shrink on eviction, AUDIT #180). Counters are plain
ints/floats because all updates run on the single asyncio loop with no awaits
inside a counter update.
"""

from __future__ import annotations

from typing import Any


class CacheStats:
    def __init__(self, *, initial_fill_s: float = 1.0) -> None:
        self.hits = 0
        self.stale_hits = 0
        self.misses = 0
        self.stores = 0
        self.store_skipped = 0
        self.deletes = 0
        self.invalidations = 0
        self.errors = 0
        self.degraded = False
        self.entries = 0
        self.bytes = 0
        # Exponentially weighted moving average of upstream fill latency
        # (seconds), used by XFetch to estimate how early to recompute.
        self.avg_fill_s = initial_fill_s
        self.fills_recorded = 0

    def record_fill(self, seconds: float) -> None:
        if seconds <= 0:
            return
        self.fills_recorded += 1
        # Smooth over ~5 observations: responsive to model changes, not noisy.
        self.avg_fill_s = 0.8 * self.avg_fill_s + 0.2 * min(seconds, 600.0)

    def snapshot(self) -> dict[str, Any]:
        return {
            "hits": self.hits,
            "stale_hits": self.stale_hits,
            "misses": self.misses,
            "stores": self.stores,
            "store_skipped": self.store_skipped,
            "deletes": self.deletes,
            "invalidations": self.invalidations,
            "errors": self.errors,
            "degraded": self.degraded,
            "entries": self.entries,
            "bytes": self.bytes,
            "avg_fill_s": round(self.avg_fill_s, 4),
            "fills_recorded": self.fills_recorded,
        }
