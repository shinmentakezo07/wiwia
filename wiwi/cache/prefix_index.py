"""Longest-prefix prompt-cache affinity index for the router.

Provider prompt caches (Anthropic cache_control, OpenAI prompt caching) reuse
KV cache along the longest matching prefix of ``system + tools + messages``.
The legacy pin hashed only leading system text + tool schemas, so:

- conversations with neither a system prompt nor tools never pinned at all;
- two turns sharing a long message history but differing in later messages
  did not pin by shared conversation prefix.

This index builds a chain of cumulative prefix hashes (base system+tools, then
each successive message) and pins all of them to the serving deployment. On
lookup it walks **longest prefix first**, yielding candidate deployment ids so
the router can pick the closest available one, falling back to a shorter shared
prefix when the exact-prefix deployment is cooling down or saturated.
"""

from __future__ import annotations

import hashlib
import time
from collections import OrderedDict
from collections.abc import Iterator
from typing import Any

import orjson

from wiwi.cache.keygen import _encode
from wiwi.ir import types as ir


def _part_proj(p: Any) -> Any:
    return _encode(p)


def prefix_hashes(req: ir.Request, max_chain: int = 64) -> list[str]:
    """Cumulative prefix hashes, ordered shortest (base) to longest.

    Index 0 covers model + leading system messages + tools (matching the
    legacy pin's base); subsequent entries extend by non-system messages.
    """
    system: list[str] = []
    body_msgs: list[ir.Message] = []
    for m in req.messages:
        if m.role == "system" and not body_msgs:
            system.extend(p.text for p in m.parts if isinstance(p, ir.TextPart))
        else:
            body_msgs.append(m)
    tools = [{"name": t.name, "description": t.description,
              "parameters": t.parameters_json_schema, "builtin": t.builtin}
             for t in req.tools]
    base = hashlib.sha256(orjson.dumps(
        {"model": req.model, "system": system, "tools": tools},
        option=orjson.OPT_SORT_KEYS)).digest()
    out = [base.hex()]
    digest = base
    for m in body_msgs[:max_chain]:
        proj = {"r": m.role, "p": [_part_proj(p) for p in m.parts]}
        digest = hashlib.sha256(
            digest + orjson.dumps(proj, option=orjson.OPT_SORT_KEYS)).digest()
        out.append(digest.hex())
    return out


class PrefixAffinityIndex:
    def __init__(self, max_entries: int = 4096) -> None:
        self.max_entries = max(64, max_entries)
        self._max_per_prefix = 4
        # prefix hash -> [(dep_id, expiry_monotonic), ...] (append = most recent).
        self._pins: OrderedDict[str, list[tuple[int, float]]] = OrderedDict()

    def record(self, hashes: list[str], dep_id: int, ttl_s: float) -> None:
        expiry = time.monotonic() + max(0.0, ttl_s)
        # Bound per-request fan-out; keep the tail (longer conversation
        # prefixes are more specific and more valuable to pin).
        for h in hashes[-32:]:
            lst = [p for p in self._pins.get(h, ()) if p[0] != dep_id]
            lst.append((dep_id, expiry))
            self._pins[h] = lst[-self._max_per_prefix:]
            self._pins.move_to_end(h)
        while len(self._pins) > self.max_entries:
            self._pins.popitem(last=False)

    def iter_candidates(self, hashes: list[str]) -> Iterator[int]:
        """Yield pinned deployment ids, longest prefix first (deduped)."""
        now = time.monotonic()
        seen: set[int] = set()
        for h in reversed(hashes):
            entries = self._pins.get(h)
            if not entries:
                continue
            live = [e for e in entries if e[1] > now]
            if live:
                self._pins[h] = live
            else:
                self._pins.pop(h, None)
            for dep_id, _ in reversed(live):
                if dep_id not in seen:
                    seen.add(dep_id)
                    yield dep_id

    def clear(self) -> None:
        self._pins.clear()
