"""Opt-in semantic response cache: paraphrased prompts can reuse an answer.

Exact-match caching (``keygen.response_cache_key``) only hits byte-identical IR.
This module layers an embedding index on top of a ``CacheBackend``:

- callers embed the last user message text via an OpenAI-compatible
  ``/embeddings`` endpoint (:class:`OpenAIEmbedder`);
- lookup finds the most similar previously stored vector **within the same
  namespace (surface + model group) and same virtual key** whose cosine
  similarity is >= ``threshold`` (default 0.96, high on purpose);
- on a candidate match, the underlying exact cache is checked fresh-only, so
  TTL semantics are identical to exact caching and no expired entry is ever
  served through the semantic index;
- the vector index itself lives in memory (bounded by ``max_entries``), while
  cached response bodies live in whichever backend is configured.

The vector math is pure Python over unit-normalized vectors (dot product =
cosine similarity), avoiding a numpy hard dependency. Scopes never cross
``key_id``, so one tenant's cached answer cannot be served to another.
"""

from __future__ import annotations

import math
import time
from collections import OrderedDict
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from operator import mul
from typing import Any

import httpx
import structlog

from wiwi.cache.interface import CacheBackend, CacheEntry
from wiwi.ir import types as ir

log = structlog.get_logger("wiwi.cache.semantic")


def _unit_vector(vec: list[float]) -> list[float]:
    norm = math.sqrt(sum(x * x for x in vec))
    if norm <= 0.0:
        return []
    inv = 1.0 / norm
    return [x * inv for x in vec]


def _dot(u: list[float], v: list[float]) -> float:
    if len(u) != len(v):
        return -1.0
    return sum(map(mul, u, v))


def semantic_prompt_text(req: ir.Request, max_chars: int = 8000) -> str:
    """Text of the last user message (whitespace-normalized), capped in size.

    Using the last user turn (rather than the whole transcript) means a follow-
    up phrasing question can match an earlier identical-question answer, while
    scoping to ``namespace`` (surface+group) and ``key_id`` keeps context safe.
    Returns ``""`` when there is no usable user text (caller skips semantic).
    """
    for msg in reversed(req.messages):
        if msg.role != "user":
            continue
        text = " ".join(
            " ".join(p.text.split())
            for p in msg.parts if isinstance(p, ir.TextPart) and p.text.strip()
        )
        text = text.strip()
        if text:
            return text[:max_chars]
    return ""


@dataclass(frozen=True)
class SemanticLookup:
    entry: CacheEntry | None
    similarity: float = 0.0
    vector: tuple[float, ...] | None = None


class SemanticCache:
    def __init__(self, backend: CacheBackend,
                 embed: Callable[[str], Awaitable[list[float]]],
                 *, threshold: float = 0.96, max_entries: int = 256,
                 ttl_s: float = 3600.0) -> None:
        self.backend = backend
        self._embed = embed
        self.threshold = min(max(threshold, 0.0), 1.0)
        self.max_entries = max(1, max_entries)
        self.ttl_s = ttl_s
        # cache_key -> (namespace, key_id, unit_vector, stored_monotonic)
        self._index: OrderedDict[str, tuple[str, str, tuple[float, ...], float]] = (
            OrderedDict())
        self.hits = 0
        self.misses = 0
        self.embed_errors = 0

    def _remember(self, cache_key: str, namespace: str, key_id: str,
                  vec: tuple[float, ...]) -> None:
        if not vec:
            return
        self._index.pop(cache_key, None)
        self._index[cache_key] = (namespace, key_id, vec, time.monotonic())
        while len(self._index) > self.max_entries:
            self._index.popitem(last=False)

    async def lookup(self, text: str, *, namespace: str,
                     key_id: str) -> SemanticLookup:
        if not text:
            self.misses += 1
            return SemanticLookup(None)
        try:
            raw_vec = await self._embed(text)
        except Exception as e:  # noqa: BLE001 — embedding failure = miss
            self.embed_errors += 1
            log.warning("semantic_cache_embed_failed",
                        detail=f"{type(e).__name__}: {e}")
            return SemanticLookup(None)
        unit = _unit_vector(list(raw_vec))
        if not unit:
            self.misses += 1
            return SemanticLookup(None)

        now_mono = time.monotonic()
        candidates: list[tuple[float, str]] = []
        expired_keys: list[str] = []
        for ck, (ns, kid, vec, stored_mono) in self._index.items():
            if ns != namespace or kid != key_id:
                continue
            if self.ttl_s > 0 and (now_mono - stored_mono) > self.ttl_s:
                expired_keys.append(ck)
                continue
            sim = _dot(unit, list(vec))
            if sim >= self.threshold:
                candidates.append((sim, ck))
        for ck in expired_keys:
            self._index.pop(ck, None)
        candidates.sort(key=lambda item: item[0], reverse=True)

        # Check only the best candidate (at most one backend read per lookup).
        # If its exact entry expired or was evicted, drop the stale vector and
        # fall back to a normal upstream dispatch.
        if candidates:
            sim, ck = candidates[0]
            try:
                entry = await self.backend.get(ck)
            except Exception:  # noqa: BLE001
                entry = None
            if entry is not None:
                self.hits += 1
                return SemanticLookup(entry, round(sim, 6), unit)
            self._index.pop(ck, None)
        self.misses += 1
        return SemanticLookup(None, vector=unit)

    def record(self, cache_key: str, vector: tuple[float, ...] | None, *,
               namespace: str, key_id: str) -> None:
        if vector is None:
            return
        self._remember(cache_key, namespace, key_id, tuple(vector))

    def clear_index(self) -> None:
        self._index.clear()

    def stats_snapshot(self) -> dict[str, Any]:
        return {
            "enabled": True,
            "hits": self.hits,
            "misses": self.misses,
            "embed_errors": self.embed_errors,
            "indexed": len(self._index),
            "max_entries": self.max_entries,
            "threshold": self.threshold,
        }


class OpenAIEmbedder:
    """Async callable hitting an OpenAI-compatible ``POST {base_url}/embeddings``.

    ``embed(text) -> list[float]``; raises on non-200 or malformed payload so
    ``SemanticCache.lookup`` degrades to a miss instead of failing requests.
    """

    def __init__(self, base_url: str, api_key: str, model: str,
                 timeout_s: float = 10.0) -> None:
        self.url = f"{base_url.rstrip('/')}/embeddings"
        self.api_key = api_key
        self.model = model
        self.timeout_s = timeout_s
        self._client: httpx.AsyncClient | None = None

    def _http(self) -> httpx.AsyncClient:
        if self._client is None:
            self._client = httpx.AsyncClient(timeout=self.timeout_s)
        return self._client

    async def __call__(self, text: str) -> list[float]:
        resp = await self._http().post(
            self.url,
            json={"model": self.model, "input": text},
            headers={"Authorization": f"Bearer {self.api_key}"},
        )
        if resp.status_code != 200:
            raise RuntimeError(f"embeddings returned HTTP {resp.status_code}")
        body = resp.json()
        data = body.get("data") if isinstance(body, dict) else None
        if not data or not isinstance(data[0].get("embedding"), list):
            raise ValueError("embeddings response missing data[0].embedding")
        return [float(x) for x in data[0]["embedding"]]

    async def aclose(self) -> None:
        if self._client is not None:
            await self._client.aclose()
            self._client = None
