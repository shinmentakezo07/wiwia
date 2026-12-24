"""CacheBackend protocol + entry types (docs/CORE.md §6 interface seam).

A Redis (or semantic) backend plugs in here without touching the request
path: implement ``get``/``set`` and register an instance where the response
cache is constructed in ``wiwi/server/app.py``.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Protocol


@dataclass(frozen=True)
class CacheEntry:
    payload: bytes  # orjson-serialized response body
    media_headers: dict[str, str] = field(default_factory=dict)
    stored_at: float = 0.0  # unix epoch seconds
    request_id: str = ""
    model: str = ""
    # Optional labels used by admin tag invalidation (e.g. "model:gpt-4o").
    tags: tuple[str, ...] = ()


class CacheBackend(Protocol):
    async def get(self, key: str) -> CacheEntry | None: ...

    async def set(self, key: str, entry: CacheEntry) -> None: ...

    async def delete(self, key: str) -> None: ...

    async def delete_by_tag(self, tag: str) -> int: ...

    async def clear(self) -> int: ...

    async def get_for_freshness(
            self, key: str, *,
            stale_grace_s: float | None = None,
    ) -> tuple[CacheEntry | None, str]: ...

    def stats_snapshot(self) -> dict[str, Any]: ...

    def record_fill(self, seconds: float) -> None: ...

    async def aclose(self) -> None: ...
