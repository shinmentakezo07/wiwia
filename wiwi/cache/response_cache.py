"""Exact-match response cache: memory LRU + TTL backend (docs/CORE.md §6).

Non-streaming requests only. The app registers one shared instance; the
request path calls ``get`` before dispatching upstream and ``set`` after the
encoded response exists. Eviction: lazy TTL check on read, LRU cap on write,
plus optional ``max_bytes`` payload budget (0 = unbounded bytes). Supports
monotonic fresh/stale deadlines for stale-while-revalidate and tag-indexed
invalidation.
"""

from __future__ import annotations

import time
from collections import OrderedDict
from typing import Any

from wiwi.cache.interface import CacheBackend, CacheEntry
from wiwi.cache.policy import classify_entry_age
from wiwi.cache.stats import CacheStats


class MemoryResponseCache(CacheBackend):
    def __init__(self, ttl_s: float = 3600.0, max_entries: int = 256,
                 max_bytes: int = 0) -> None:
        self.ttl_s = ttl_s
        self.max_entries = max(1, max_entries)
        self.max_bytes = max(0, max_bytes)
        self._entries: OrderedDict[str, CacheEntry] = OrderedDict()
        # key -> (insert_monotonic, age_at_insert, fresh_deadline_monotonic).
        # Deadlines use monotonic time so a wall-clock step cannot extend or
        # shrink TTLs, while age_at_insert still honours a backdated stored_at.
        self._meta: dict[str, tuple[float, float, float]] = {}
        self._tag_index: dict[str, set[str]] = {}
        self._bytes = 0
        self.stats = CacheStats()

    def _drop(self, key: str) -> bool:
        entry = self._entries.pop(key, None)
        if entry is None:
            self._meta.pop(key, None)
            return False
        self._bytes -= len(entry.payload)
        self._meta.pop(key, None)
        for tag in entry.tags:
            members = self._tag_index.get(tag)
            if members is not None:
                members.discard(key)
                if not members:
                    self._tag_index.pop(tag, None)
        return True

    async def get(self, key: str) -> CacheEntry | None:
        entry, _ = await self.get_for_freshness(key, stale_grace_s=0.0)
        return entry

    async def get_for_freshness(
            self, key: str, *,
            stale_grace_s: float | None = None,
    ) -> tuple[CacheEntry | None, str]:
        entry = self._entries.get(key)
        if entry is None:
            self.stats.misses += 1
            return None, "miss"
        meta = self._meta.get(key)
        if meta is None:
            # Defensive: entries without metadata are treated as expired.
            self._drop(key)
            self.stats.misses += 1
            return None, "miss"
        insert_mono, age_at_insert, _ = meta
        grace = 0.0 if stale_grace_s is None else stale_grace_s
        age = age_at_insert + (time.monotonic() - insert_mono)
        state = classify_entry_age(age, self.ttl_s, grace)
        if state == "miss":
            self._drop(key)
            self.stats.misses += 1
            return None, "miss"
        self._entries.move_to_end(key)
        if state == "stale":
            self.stats.stale_hits += 1
        else:
            self.stats.hits += 1
        return entry, state

    async def set(self, key: str, entry: CacheEntry) -> None:
        payload_size = len(entry.payload)
        self._drop(key)
        if self.max_bytes > 0 and payload_size > self.max_bytes:
            # Never let one oversized response consume the whole budget (and
            # evict every smaller entry on the way out).
            self.stats.store_skipped += 1
            return
        now_mono = time.monotonic()
        age = max(0.0, time.time() - entry.stored_at) if entry.stored_at else 0.0
        self._entries[key] = entry
        self._meta[key] = (now_mono, age, now_mono + (self.ttl_s - age))
        self._bytes += payload_size
        for tag in entry.tags:
            self._tag_index.setdefault(tag, set()).add(key)
        while self._entries and (
                len(self._entries) > self.max_entries
                or (self.max_bytes > 0 and self._bytes > self.max_bytes)):
            oldest = next(iter(self._entries))
            self._drop(oldest)
        self.stats.stores += 1

    async def delete(self, key: str) -> None:
        # Used to drop an entry the request path could not decode: leaving it
        # in place would re-pay the failure on every identical request for the
        # rest of the TTL.
        if self._drop(key):
            self.stats.deletes += 1

    async def delete_by_tag(self, tag: str) -> int:
        keys = list(self._tag_index.get(tag, ()))
        removed = sum(1 for k in keys if self._drop(k))
        self._tag_index.pop(tag, None)
        self.stats.invalidations += removed
        return removed

    async def clear(self) -> int:
        count = len(self._entries)
        self._entries.clear()
        self._meta.clear()
        self._tag_index.clear()
        self._bytes = 0
        self.stats.invalidations += count
        return count

    def record_fill(self, seconds: float) -> None:
        self.stats.record_fill(seconds)

    def stats_snapshot(self) -> dict[str, Any]:
        snap = self.stats.snapshot()
        snap["entries"] = len(self._entries)
        snap["bytes"] = self._bytes
        snap["max_entries"] = self.max_entries
        snap["max_bytes"] = self.max_bytes
        snap["backend"] = "memory"
        return snap

    async def aclose(self) -> None:
        self._entries.clear()
        self._meta.clear()
        self._tag_index.clear()
        self._bytes = 0

    def __len__(self) -> int:
        return len(self._entries)
