"""Pure cache-freshness policies: SWR age classification + XFetch early refresh."""

from __future__ import annotations

import math
import random


def classify_entry_age(age_s: float, ttl_s: float,
                       stale_grace_s: float = 0.0) -> str:
    """Classify a cached entry's age as ``"fresh"``, ``"stale"`` or ``"miss"``.

    - ``ttl_s <= 0`` → always ``"miss"`` (non-positive TTL disables caching).
    - ``age_s <= ttl_s`` → ``"fresh"`` (matches ``age > ttl`` = expired rule).
    - otherwise ``age_s <= ttl_s + stale_grace_s`` (when grace > 0) → ``"stale"``.
    - otherwise ``"miss"``.
    """
    if ttl_s <= 0:
        return "miss"
    if age_s <= ttl_s:
        return "fresh"
    if stale_grace_s > 0 and age_s <= ttl_s + stale_grace_s:
        return "stale"
    return "miss"


def should_xfetch_recompute(remaining_ttl_s: float, avg_fill_s: float,
                            beta: float = 1.0, *,
                            rand: float | None = None) -> bool:
    """XFetch (probabilistic early expiration) decision.

    Recompute early with probability increasing as ``remaining_ttl`` shrinks,
    using ``remaining - beta * avg_fill * (-ln(u)) <= 0`` for uniform ``u`` in
    (0, 1]. Once ``remaining_ttl <= 0`` this returns True deterministically.
    Returns False when disabled by ``beta <= 0``.
    """
    if beta <= 0:
        return False
    if remaining_ttl_s <= 0:
        return True
    u = random.random() if rand is None else min(max(rand, 1e-12), 1.0 - 1e-12)
    if u <= 0.0 or u >= 1.0:
        u = 0.5
    window = beta * max(avg_fill_s, 0.0) * (-math.log(u))
    return remaining_ttl_s <= window
