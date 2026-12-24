"""Router: model groups of deployments, provider key pools with smooth weighted
round-robin, cooldowns, retries, fallbacks (docs/ADMIN.md §2, ARCHITECTURE.md §4.3)."""

from __future__ import annotations

import asyncio
import contextlib
import hashlib
import math
import random
import time
from collections import deque
from dataclasses import dataclass, field
from typing import Any

import orjson
import structlog

from wiwi.cache.prefix_index import PrefixAffinityIndex, prefix_hashes
from wiwi.config import PROVIDER_TYPES, ModelAliasEntry, RouterSettings, WiwiConfig
from wiwi.core.context import RequestContext
from wiwi.core.recovery import Backoff
from wiwi.ir import types as ir
from wiwi.providers.base import (
    ProviderKeyRef,
    WiwiError,
    status_for_key_pool,
)
from wiwi.server.stats import percentile

log = structlog.get_logger("wiwi.router")


# The key lifecycle, declared once so every transition is visible in one place
# instead of inferred from six call sites. A key is either serving traffic
# (ACTIVE/PROBATION), waiting out a window (COOLING), retired until an operator
# or the healer acts (INVALID with no window), or switched off by config.
#
#   active           --mark_cooling-->      cooling
#   active           --mark_invalid(t)-->   invalid  (timed: revives itself)
#   active           --mark_invalid(None)--> invalid (terminal: operator/healer)
#   cooling/invalid  --recover-->           active   (timed only)
#   any              --recover(force)-->    active   (admin reset)
#   cooling/invalid  --mark_recovered-->    probation --success--> active
#
# Every transition goes through these methods; a direct ".status =" write
# bypasses the streak and WRR bookkeeping that makes the transition stick -
# which is exactly how AUDIT #199 happened (see recover()).
KEY_STATUSES = frozenset({"active", "cooling", "invalid", "disabled", "probation"})


@dataclass
class ProviderKey:
    label: str
    secret: str
    weight: int = 1
    enabled: bool = True
    status: str = "active"          # active | cooling | invalid | disabled | probation
    cooldown_until: float = 0.0
    last_used: float = 0.0
    current_weight: float = 0.0     # smooth WRR state
    req_count: int = 0
    err_count: int = 0

    @property
    def available(self) -> bool:
        return self.available_at(time.monotonic())

    def available_at(self, now: float) -> bool:
        """``available`` as of the monotonic time *now*.

        Split out so the retry loop can ask whether a cooling key has revived
        by the time a backoff would end (AUDIT #628) instead of sleeping and
        then finding nothing to pick.
        """
        # A credential-less key cannot build an outbound request at all:
        # ``Authorization: Bearer `` is rejected by httpx *before* connect
        # (``LocalProtocolError``), which surfaced as a generic 502 on the
        # admin model-list fetch and would fail every real request routed to
        # it. Empty-secret rows are placeholders a no-secrets backup import
        # deliberately creates (``backup._apply_keys``); they must stay out of
        # rotation until an operator supplies the secret.
        if not self.secret or not self.secret.strip():
            return False
        if not self.enabled or self.status not in (
                "active", "cooling", "invalid", "probation"):
            return False
        if self.status in ("cooling", "invalid"):
            # A timed cooldown (bounded retirement, AUDIT #69) revives itself
            # once the window elapses. A terminal ``invalid`` —
            # ``mark_invalid(None)`` — has ``cooldown_until == 0.0`` and stays
            # out of rotation until the healer or an admin resets it. The
            # pre-#115 shape excluded ``invalid`` unconditionally, so an
            # expired bounded retirement was never available and
            # ``pick_key``/``recover()`` was unreachable: the revival the #69
            # fix documented could not fire on the live path.
            return self.cooldown_until > 0.0 and now >= self.cooldown_until
        return True

    def mark_cooling(self, seconds: float) -> None:
        self.status = "cooling"
        self.cooldown_until = time.monotonic() + seconds

    def mark_invalid(self, seconds: float | None = None) -> None:
        """Retire a key after a failure streak.

        ``invalid`` used to be terminal: ``recover()`` only revived ``cooling``
        keys, so a transient provider-side 5xx storm permanently removed a key
        from rotation with no recovery path (AUDIT #69). The retirement is now
        a timed cooldown — when *seconds* is given the key revives itself once
        the window elapses, exactly like a cooling key. Passing ``None`` keeps
        the historical terminal behaviour for genuinely dead credentials (the
        healer / admin reset paths still handle those).
        """
        self.status = "invalid"
        if seconds is not None and seconds > 0:
            self.cooldown_until = time.monotonic() + seconds
        else:
            self.cooldown_until = 0.0

    def recover(self, force: bool = False) -> None:
        """Revive a key whose timed cooldown window has elapsed.

        A terminal ``invalid`` — ``mark_invalid(None)``, ``cooldown_until ==
        0.0`` — is deliberately NOT revived here: genuinely dead credentials
        return to service only through the healer or an admin reset, per
        :meth:`mark_invalid`'s contract (AUDIT #115: pick_key's sweep used to
        resurrect them unconditionally).

        ``force`` is that admin reset — the operator's explicit "this key is
        fine now". It skips the cooldown gate entirely (reviving a terminal
        ``invalid`` too) and always clears the failure streak and WRR deficit.
        Without the streak reset the reset is a no-op in practice: the admin
        path used to set ``status``/``cooldown_until`` by hand, leaving
        ``err_count`` at its retirement value, so the very next non-200
        re-retired the key through ``on_result``'s
        ``err_count >= key_max_consecutive_fails`` (AUDIT #199).
        """
        if force:
            self.status = "active"
            self.cooldown_until = 0.0
            self.err_count = 0
            self.current_weight = 0.0
            return
        expired = time.monotonic() >= self.cooldown_until
        timed = (self.status == "cooling"
                 or (self.status == "invalid" and self.cooldown_until > 0.0))
        if not (timed and expired):
            return
        self.status = "active"
        # Reset the streak so a recovered key isn't immediately retired
        # again by the failure count that put it here.
        if self.err_count:
            self.err_count = 0
        # Reset WRR weight so the recovered key isn't starved by the
        # deficit it accumulated while cooling.
        self.current_weight = 0.0

    def mark_recovered(self) -> None:
        """Healer restore: enter probation with a fresh slate (cooldown cleared,
        fail streak and WRR deficit reset). Graduates to active on the first
        credited success; a failure demotes via the normal cooldown path."""
        self.status = "probation"
        self.cooldown_until = 0.0
        self.err_count = 0
        self.current_weight = 0.0
    def explain(self) -> str:
        """One-line human/agent-readable state, for logs and /admin responses.

        The key machine used to be legible only by reading four fields and
        knowing how they interact (a terminal INVALID and a timed INVALID are
        both status="invalid"; only cooldown_until tells them apart). This
        states the derived meaning so a log line or an operator does not have
        to re-derive it.
        """
        if not self.enabled:
            return f"{self.label}: disabled (switch off, not a failure)"
        if self.status == "cooling":
            return f"{self.label}: cooling for {self.cooldown_until - time.monotonic():.0f}s more"
        if self.status == "invalid":
            if self.cooldown_until > 0.0:
                return (f"{self.label}: retired, revives in "
                        f"{self.cooldown_until - time.monotonic():.0f}s")
            return f"{self.label}: retired until an operator or the healer resets it"
        if self.status == "probation":
            return f"{self.label}: probation (reduced weight until it graduates)"
        return f"{self.label}: active"

@dataclass
class ProviderAccount:
    name: str
    provider_type: str
    base_url: str
    timeout_s: float = 120.0
    extra_headers: dict[str, str] = field(default_factory=dict)
    round_robin: bool = True
    # Account-level switch: False removes the whole provider from rotation
    # (its deployments become unavailable) without deleting keys or a DB row.
    enabled: bool = True
    keys: list[ProviderKey] = field(default_factory=list)
    # Optional caller-facing alias id.  Mirrors ProviderDef.alias_id from
    # wiwi.yaml; admin API mutations keep it in sync.  Used by the router's
    # alias-to-provider registry so request bodies may name the alias.
    alias_id: str | None = None
    _rr_lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    _seq_idx: int = 0  # sequential key cursor (when round_robin=False)

    @property
    def healthy(self) -> bool:
        return self.healthy_at(time.monotonic())

    def healthy_at(self, now: float) -> bool:
        # An account-level disable is a hard stop: even a pool full of live
        # keys must not make the provider routable while the switch is off.
        return self.enabled and any(k.available_at(now) for k in self.keys)

    def _has_live_sibling(self, key: ProviderKey) -> bool:
        """True when a key other than *key* could take the next pick."""
        return any(k is not key and k.available for k in self.keys)

    def get_key(self, label: str) -> ProviderKey | None:
        """Resolve the live pool entry for a key reference (by label)."""
        for k in self.keys:
            if k.label == label:
                return k
        return None

    async def pick_key(self, exclude_labels: set[str] | None = None,
                       probation_weight: float = 1.0) -> tuple[ProviderKey | None, float]:
        """Pick the next key to use.

        When ``round_robin`` is True (default): smooth weighted round-robin
        over available keys (nginx algorithm).
        When ``round_robin`` is False: sequential selection — the first
        available key in list order, advancing the cursor only when the
        current key is unavailable (cooldown/disabled).

        ``exclude_labels`` lets cycle-3 / any-error failover skip a specific
        key (e.g. the one that just served N consecutive requests) without
        having to temporarily mark it unavailable.
        ``probation_weight`` scales the effective WRR weight of keys in
        ``probation`` status so a just-healed key earns back traffic gradually.
        """
        if not self.enabled:
            return None, 0.0
        async with self._rr_lock:
            for k in self.keys:
                k.recover()
            exclude_labels = exclude_labels or set()
            avail = [k for k in self.keys if k.available and k.label not in exclude_labels]
            if not avail:
                # fall back to the full available list if every key is excluded
                avail = [k for k in self.keys if k.available]
                if not avail:
                    soonest = min((k.cooldown_until for k in self.keys
                                   if k.status in ("cooling", "invalid")
                                   and k.cooldown_until > time.monotonic()),
                                  default=None)
                    return None, (soonest - time.monotonic() if soonest else 5.0)

            if not self.round_robin:
                # Sequential: find the first available key at/after the cursor.
                # This keeps using the same key until it becomes unavailable,
                # then advances to the next one in list order.
                n = len(self.keys)
                for offset in range(n):
                    idx = (self._seq_idx + offset) % n
                    k = self.keys[idx]
                    if k.available and k.label not in exclude_labels:
                        self._seq_idx = idx
                        k.last_used = time.monotonic()
                        return k, 0.0
                # Fallback (should not reach here since avail is non-empty)
                k = avail[0]
                k.last_used = time.monotonic()
                return k, 0.0

            # Smooth WRR (nginx algorithm) over the (possibly excluded) avail
            # list.  Probation keys carry a reduced effective weight so a
            # just-healed key earns back traffic gradually.
            weights = [k.weight * (probation_weight if k.status == "probation" else 1.0)
                       for k in avail]
            total = sum(weights)
            for k, w in zip(avail, weights, strict=True):
                k.current_weight += w
            best = max(avail, key=lambda k: k.current_weight)
            best.current_weight -= total
            best.last_used = time.monotonic()
            return best, 0.0

    def on_result(self, key: ProviderKey | None, status: int | None,
                  retry_after: float | None,
                  failover_mode: str = "any_error",
                  key_max_consecutive_fails: int = 5) -> None:
        """Update a key's health counters after a request completes.

        Synchronous callers (e.g. retry paths inside the same task) use this
        directly.  Async paths that can race with :meth:`pick_key` should
        call :meth:`on_result_locked` so the mutation serializes under the
        same lock.

        ``failover_mode`` is one of:

        - "standard": historical behaviour: 429 -> cooldown, 5xx -> let
          ``Deployment.record_fail`` handle it, 401/403 -> mark_invalid.
        - "any_error": every non-200 applies a short cooling window so the
          next pick rotates to a different key. When the failed key is the
          pool's only live key there is nothing to rotate to, so a deployment
          fault (``deployment_scoped_failure``: 408/5xx/529) is left to
          ``Deployment.record_fail``, exactly as "standard" charges it
          (AUDIT #627). A credential or quota signal still cools the key: every
          model on it would fail the same way. Auth errors (401/403) count as
          2 consecutive failures; when err_count reaches
          ``key_max_consecutive_fails`` the key is retired for a bounded window.
        """
        if key is None or status is None:
            return
        if status == 200:
            key.req_count += 1
            # any consecutive-fail streak is broken on success
            key.err_count = 0
            if key.status == "probation":
                key.status = "active"
                log.info("healer_probation_graduated", kind="key",
                         provider=self.name, key=key.label)
            return
        if status == 429 and not (retry_after and retry_after > 0):
            # A 429 that states no Retry-After is an availability signal about
            # the DEPLOYMENT, not a quota statement about the credential: the
            # caller charges it to the deployment (``deployment_scoped_failure``)
            # and the key stays in rotation (AUDIT #469). Cooling the key here
            # retired every sibling deployment sharing it, and the OpenCode free
            # tier's single ``anonymous`` sentinel is shared by every free
            # model — so one model's 429 answered 503 for the whole tier for the
            # length of the cooldown. A 429 WITH a Retry-After is a quota
            # statement and still cools the key, below.
            return
        if failover_mode == "any_error":
            # The cooling window exists to move the next pick to another key.
            # When this is the pool's only live key there is nothing to move
            # to, and cooling it merely removed the credential: the request
            # lost its retry, and every deployment sharing the key — every
            # model on the account — answered ``503 no healthy deployment``
            # for the window (AUDIT #627). A deployment fault is what
            # "standard" charges to ``Deployment.record_fail`` instead, so the
            # key is left alone. A credential or quota signal is different: it
            # says every model on this key would fail the same way.
            if deployment_scoped_failure(status, retry_after) and not self._has_live_sibling(key):
                return
            key.err_count += 2 if status in (401, 403) else 1
            if key.err_count >= key_max_consecutive_fails:
                # Retire for a bounded window rather than forever: a transient
                # 5xx storm must not permanently remove a provider's only key
                # from rotation (AUDIT #69). Auth errors keep a longer window
                # because a bad credential is less likely to self-heal, but
                # still recover so a rotated/repaired key returns to service.
                key.mark_invalid(min(60.0 * (2 if status in (401, 403) else 1),
                                     600.0))
            else:
                # short cooldown so the next request rotates to a different key
                # (5xx retry-after honored when present, else a default).
                ra = retry_after if (retry_after and retry_after > 0) else 5.0
                key.mark_cooling(min(ra, 30.0))
            return
        # standard mode
        if status == 429:
            key.err_count += 1
            key.mark_cooling(retry_after if retry_after and retry_after > 0 else 30.0)
        elif status in (401, 403):
            key.err_count += 1
            key.mark_invalid(600.0)

    async def on_result_locked(self, key: ProviderKey | None, status: int | None,
                               retry_after: float | None,
                               failover_mode: str = "any_error",
                               key_max_consecutive_fails: int = 5) -> None:
        """Async variant that takes ``_rr_lock`` so it cannot interleave with
        :meth:`pick_key`'s read of the same state.  Use this from any path
        that may run concurrently with a fresh pick_key for the same account.
        """
        async with self._rr_lock:
            self.on_result(key, status, retry_after,
                           failover_mode=failover_mode,
                           key_max_consecutive_fails=key_max_consecutive_fails)

#: Per-deployment rpm/tpm windows are 60s sliding windows, matching the
#: virtual-key limiter (wiwi/ratelimit/memory.py) so both caps describe the
#: same "per minute" interval.
_WINDOW_S = 60.0


@dataclass
class _DepEvent:
    """One reservation inside a deployment's sliding window."""
    ts: float
    tokens: int
    estimated: bool = False
    request_id: str = ""


@dataclass
class _DepWindow:
    """60s sliding window over ``_DepEvent``s with an O(1) running total.

    ``rpm`` windows hold one event per admitted request (``tokens == 1``);
    ``tpm`` windows hold one event per request carrying its token cost.
    """
    events: deque = field(default_factory=deque)
    total: int = 0

    def prune(self, now: float) -> None:
        cutoff = now - _WINDOW_S
        while self.events and self.events[0].ts < cutoff:
            self.total -= self.events.popleft().tokens

    def add(self, event: _DepEvent) -> None:
        self.events.append(event)
        self.total += event.tokens

    def newest_estimated(self) -> _DepEvent | None:
        """Newest *estimated* reservation — the fallback for id-less callers.

        Deliberately takes no request id. The previous helper here was
        ``find_estimated(request_id)``, which "preferred an exact request-id
        match" but silently fell back to the newest estimated event when the
        id was not found; ``settle_tokens`` called it *first*, so a request
        whose own reservation had aged out of the window while it was still
        streaming adopted **another live request's** reservation — overwriting
        that request's token count and flipping it to confirmed. The window
        then under-counted (admitting past the cap) and the rightful owner
        became unrefundable (AUDIT #190). Callers that carry an id must resolve
        it with :meth:`find_event` and, when that misses, *append* — never
        reach for another request's estimate. Mirrors
        :meth:`wiwi.ratelimit.memory.RateLimiter._newest_estimated`.
        """
        for e in reversed(self.events):
            if e.estimated:
                return e
        return None

    def find_event(self, request_id: str) -> _DepEvent | None:
        """Newest event for *request_id*, estimated or already settled.

        Used by :meth:`Deployment.settle_tokens` so a second settle for the
        same request *adjusts* the existing charge instead of appending a
        duplicate. That path is real: the pump prices a completed stream and
        can then be cancelled while blocking on the output queue, and its
        cancellation handler prices the same request again.
        """
        if request_id:
            for e in reversed(self.events):
                if e.request_id == request_id:
                    return e
        return None

    def drop_matching(self, request_id: str, estimated_only: bool = False) -> bool:
        """Remove this request's reservation from the window.

        With a ``request_id`` the match is strict — an id that has no event
        (already refunded, or a request whose usage was confirmed) removes
        nothing. That strictness is what makes a double release harmless: the
        second call cannot fall through and evict an unrelated request's slot.
        ``estimated_only`` additionally refuses to refund confirmed usage, so a
        stream that delivered tokens and then died stays billed.
        """
        if request_id:
            for e in reversed(self.events):
                if e.request_id == request_id and (e.estimated or not estimated_only):
                    self.events.remove(e)
                    self.total = max(0, self.total - e.tokens)
                    return True
            return False
        # No id to match on: fall back to the newest eligible event.
        for e in reversed(self.events):
            if e.estimated or not estimated_only:
                self.events.remove(e)
                self.total = max(0, self.total - e.tokens)
                return True
        return False


@dataclass
class Deployment:
    group: str
    provider: ProviderAccount
    model_id: str
    weight: int = 1
    rpm: int | None = None
    tpm: int | None = None
    timeout: float | None = None
    max_tokens: int | None = None
    extra_headers: dict[str, str] = field(default_factory=dict)
    extra_body: dict[str, Any] = field(default_factory=dict)
    # Anthropic prompt caching: opt-in injection of cache breakpoints on the
    # stable prefix (tools + system). Off by default.
    prompt_cache: bool = False
    prompt_cache_min_tokens: int | None = None
    # OpenCode Zen free-tier fingerprint (decoy tool injection + the call
    # filter that goes with it). On by default; the upstream gate it satisfies
    # is real. See ``wiwi/config.py`` for the rationale.
    opencode_free_tier_cloak: bool = True
    # cooldown / health
    fails: list[float] = field(default_factory=list)
    cooldown_until: float = 0.0
    inflight: int = 0
    # Concurrency ceiling for deployments of this model. ``None`` defers to
    # ``RouterSettings.max_inflight``; see ``effective_max_inflight``.
    max_inflight: int | None = None
    # Probation: set by the HealthHealer on restore. pick_deployment prefers
    # non-probation deployments; execute_with_retries graduates on success,
    # record_fail demotes.
    probation: bool = False
    latencies: deque = field(default_factory=lambda: deque(maxlen=50))
    # Per-deployment sliding windows for the optional rpm/tpm caps
    # (AUDIT #101). Created lazily on first reservation so an uncapped
    # deployment pays nothing. Every window operation below is synchronous, so
    # in asyncio's cooperative model a check-and-reserve in ``pick_deployment``
    # cannot be interleaved by another coroutine — no lock is needed.
    _rpm_window: _DepWindow | None = field(default=None, repr=False, compare=False)
    _tpm_window: _DepWindow | None = field(default=None, repr=False, compare=False)

    @property
    def limited(self) -> bool:
        """Whether this deployment declares any per-deployment cap."""
        return bool(self.rpm or self.tpm)

    def effective_max_inflight(self, settings: RouterSettings) -> int | None:
        """Resolve this deployment's concurrency ceiling.

        The model's own ``max_inflight`` wins over the router-wide default, so
        one expensive model can be capped harder than its siblings on the same
        provider. ``None`` means uncapped — the default, which keeps existing
        deployments behaving exactly as before.
        """
        if self.max_inflight is not None:
            return self.max_inflight
        return settings.max_inflight

    def _window(self, is_token: bool) -> _DepWindow:
        if is_token:
            if self._tpm_window is None:
                self._tpm_window = _DepWindow()
            return self._tpm_window
        if self._rpm_window is None:
            self._rpm_window = _DepWindow()
        return self._rpm_window

    def admissible_at(self, now: float, est_tokens: int = 0) -> bool:
        """Would admission accept a request for *est_tokens* at *now*?

        The non-mutating counterpart of :meth:`rate_limited` and
        :meth:`available_at`, used by the retry loop to decide whether a
        backoff is worth sleeping through. It asks the windows as they would
        be at *now* (events older than the window drop out) without pruning
        them, so a negative answer leaves the live state untouched.
        """
        if not self.available_at(now):
            return False
        if self.limited:
            cutoff = now - _WINDOW_S
            if self.rpm:
                lived = sum(e.tokens for e in self._window(False).events
                            if e.ts >= cutoff)
                if lived + 1 > self.rpm:
                    return False
            if self.tpm:
                lived = sum(e.tokens for e in self._window(True).events
                            if e.ts >= cutoff)
                if lived + max(0, est_tokens) > self.tpm:
                    return False
        return True

    def rate_limited(self, now: float | None = None, est_tokens: int = 0) -> bool:
        """Whether admitting *est_tokens* would cross an rpm/tpm cap.

        Admission-shaped: ``rpm`` costs one event, ``tpm`` costs *est_tokens*.
        Returns False immediately for an uncapped deployment, so the routing
        hot path is unchanged unless an operator set a cap.
        """
        if not self.limited:
            return False
        now = time.monotonic() if now is None else now
        if self.rpm:
            w = self._window(False)
            w.prune(now)
            if w.total + 1 > self.rpm:
                return True
        if self.tpm:
            w = self._window(True)
            w.prune(now)
            if w.total + max(0, est_tokens) > self.tpm:
                return True
        return False

    def reserve_slot(self, request_id: str, est_tokens: int = 0) -> None:
        """Take this deployment's rpm/tpm slot for an admitted request.

        Both events start ``estimated``: the rpm charge is a request that has
        not completed yet, and the tpm charge is an *estimate*.
        :meth:`settle_tokens` clears the flag once actual usage is known, and
        :meth:`release_slot` refunds only still-estimated events — so a
        completed request can never have its slots reclaimed by a late refund.
        """
        if not self.limited:
            return
        now = time.monotonic()
        if self.rpm:
            self._window(False).add(_DepEvent(ts=now, tokens=1,
                                              estimated=True,
                                              request_id=request_id))
        if self.tpm:
            self._window(True).add(_DepEvent(ts=now,
                                             tokens=max(0, est_tokens),
                                             estimated=True,
                                             request_id=request_id))

    def settle_tokens(self, request_id: str, tokens: int) -> None:
        """Mark this request complete: replace the tpm estimate with actual
        usage and stop either slot from being refundable.

        The reservation is resolved strictly by identity — ``id`` → any event
        carrying that id → **append** — so a request whose own reservation has
        already aged out of the 60 s window while it was still streaming writes
        its real usage as a new event instead of adopting a different in-flight
        request's estimate. The lenient newest-estimated arm is reachable only
        for id-less callers, where at most one request per deployment can be in
        flight (AUDIT #190; mirrors
        :meth:`wiwi.ratelimit.memory.RateLimiter.record_tokens`).

        Idempotent for repeated settles of the same request: the pump prices a
        completed stream and can then be cancelled while blocking on the
        output queue, and its cancellation handler prices the same request
        again. Appending a second event would double-charge the cap, so an
        existing settled event is *adjusted* to the new value instead.
        """
        if not self.limited:
            return
        now = time.monotonic()
        if self.tpm:
            w = self._window(True)
            w.prune(now)
            target = w.find_event(request_id) if request_id else None
            if target is None and not request_id:
                target = w.newest_estimated()
            if target is not None:
                w.total += max(0, tokens) - target.tokens
                target.tokens = max(0, tokens)
                target.estimated = False
            else:
                # No reservation for this id (its own aged out of the window,
                # or this is a resume attempt on a deployment that never
                # admitted the original request): record the actual usage as a
                # new event so the window still accounts for tokens the
                # provider really billed.
                w.add(_DepEvent(ts=now, tokens=max(0, tokens),
                                request_id=request_id))
        if self.rpm:
            # Settle the rpm event too, so the completed request holds its
            # slot until it ages out rather than being refundable.
            w = self._window(False)
            w.prune(now)
            for e in reversed(w.events):
                if e.request_id == request_id:
                    e.estimated = False
                    break

    def release_slot(self, request_id: str) -> None:
        """Refund an admitted-but-unpriced request's rpm/tpm slots.

        Only *estimated* events are refunded, so a request that completed (or
        a stream that delivered tokens and then died) keeps its slot and stays
        billed against the cap — mirroring
        :meth:`wiwi.ratelimit.memory.RateLimiter.release`.
        """
        if not self.limited:
            return
        now = time.monotonic()
        if self.tpm:
            w = self._window(True)
            w.prune(now)
            w.drop_matching(request_id, estimated_only=True)
        if self.rpm:
            w = self._window(False)
            w.prune(now)
            w.drop_matching(request_id, estimated_only=True)

    def retry_after_s(self, now: float | None = None) -> int:
        """Seconds until admission can succeed again, clamped to 1..60.

        Only a *saturated* window constrains the horizon, and admission needs
        every limited window to have room — so the answer is the latest of the
        saturated windows' clears. The previous scan took the globally oldest
        event across both windows, so a full ``rpm`` window whose events had
        just been admitted reported the expiry of an unrelated cheap ``tpm``
        event admitted 50 s earlier: the caller told the client "retry in 11 s",
        the client retried, and the deployment was still at its rpm cap for the
        rest of the minute (AUDIT #303).
        """
        now = time.monotonic() if now is None else now
        horizon = 0.0
        saturated = False
        for w, limit in ((self._rpm_window, self.rpm), (self._tpm_window, self.tpm)):
            if not limit or w is None:
                continue
            w.prune(now)
            if w.total < limit:
                continue  # room left: this window cannot gate admission
            saturated = True
            if w.events:
                horizon = max(horizon, _WINDOW_S - (now - w.events[0].ts))
            else:
                # Empty after pruning yet still at the cap: only reachable
                # with a nonsensical limit; nothing ages out sooner than the
                # full window.
                horizon = max(horizon, _WINDOW_S)
        if not saturated:
            return 1
        return max(1, min(60, int(horizon) + 1))

    @property
    def available(self) -> bool:
        return self.available_at(time.monotonic())

    def available_at(self, now: float) -> bool:
        """``available`` as of the monotonic time *now* (see
        ``ProviderKey.available_at``)."""
        return self.provider.healthy_at(now) and now >= self.cooldown_until

    def record_fail(self, allowed_fails: int, cooldown_time: float) -> None:
        self.probation = False  # demoted: the cooldown path re-arms from here
        now = time.monotonic()
        self.fails.append(now)
        # The window must outlast the interval at which a chronically failing
        # deployment fails, otherwise each failure is pruned before the next
        # arrives and `allowed_fails` is never reached. At the shipped
        # cooldown_time of 30s the old max(60, 2*30) == 60s window was
        # identical to the original 60s, so anything failing less often than
        # once a minute never cooled down at all. The floor keeps a
        # near-zero cooldown from making the window uselessly small; the
        # ceiling bounds how many timestamps we retain.
        window = max(300.0, min(6.0 * max(cooldown_time, 1.0), 3600.0))
        recent = [t for t in self.fails if now - t < window]
        self.fails = recent
        if len(recent) >= allowed_fails:
            self.cooldown_until = now + cooldown_time
            self.fails.clear()

    def record_success(self) -> None:
        """Decay the failure streak after a clean completion.

        Without this, ``fails`` only ever grows: a high-volume deployment with
        a tiny error rate accumulates ``allowed_fails`` timestamps over its
        window and is cooled continuously even though the overwhelming
        majority of requests succeed (AUDIT #93). A success prunes the oldest
        failure so the streak reflects the *recent* failure rate. One prune per
        success (rather than a full clear) means a genuinely flapping
        deployment still crosses the threshold, while a healthy one decays
        back to zero.
        """
        if self.fails:
            self.fails.pop(0)

    def p95_latency(self) -> float:
        return percentile(self.latencies, 0.95)

    def mark_recovered(self) -> None:
        """Healer restore: clear the cooldown and enter probation."""
        self.probation = True
        self.cooldown_until = 0.0
        self.fails.clear()


def _alias_target(v: str | ModelAliasEntry) -> str:
    """Extract the next-hop group name from a ``model_group_alias`` value.

    Plain-string values pass through; rich entries (shinway-style
    ``ModelAliasEntry``) expose their ``target`` field. This lets the alias
    chain walk in ``Router.resolve_group`` stay agnostic to the value form.
    """
    if isinstance(v, ModelAliasEntry):
        return v.target
    return v






def _min_with_tiebreak(cands: list[Deployment],
                       key: Any) -> Deployment:
    """``min(cands, key=key)``, but a tie is broken at random.

    A bare ``min`` returns the first candidate in list order whenever the key
    ties, so on the strategies that rank by a metric — ``least-busy`` by
    ``inflight``, ``latency-based`` by ``p95`` — every deployment with an equal
    metric after the first was starved permanently. Equal metrics are the
    *normal* state, not an edge case: an idle gateway has ``inflight == 0``
    everywhere, and healthy deployments converge on a similar p95.

    Random (not round-robin) because the callers already own cursor state for
    the weighted paths; a stateless tie-break keeps this helper free of
    per-group bookkeeping and is what the cold-latency arm above already does.
    """
    best = min(key(d) for d in cands)
    tied = [d for d in cands if key(d) == best]
    return tied[0] if len(tied) == 1 else random.choice(tied)


def _lane_ceiling(d: Deployment, settings: RouterSettings,
                  auth: Any | None) -> int | None:
    """Concurrency a request authenticated as *auth* may hold on *d*.

    ``None`` means uncapped — the deployment declares no ceiling, or no lanes
    are configured, and admission is governed by the cap alone. A lane's share
    is capacity it may *use*, not capacity reserved against it: an interactive
    request is admitted onto a deployment a bulk request already occupies.
    ``max(1, ...)`` keeps a tiny lane usable rather than deadlocking it out of a
    small pool, which a bare ``ceil(cap * 0.01) == 0`` would do.
    """
    cap = d.effective_max_inflight(settings)
    if cap is None:
        return None
    lanes = settings.priority_lanes
    if not lanes or auth is None:
        return cap
    # An operator's request outranks every lane: a human is waiting on a
    # console, and a lane boundary must never be what refuses it.
    if getattr(auth, "key_type", None) == "master":
        return cap
    lane = getattr(auth, "priority", None) or settings.default_lane
    share = lanes.get(lane, lanes.get(settings.default_lane))
    if share is None:
        return cap
    return max(1, math.ceil(cap * share))



class Router:
    def __init__(self, config: WiwiConfig):
        self.settings: RouterSettings = config.router_settings
        # WRR multiplier for keys in probation status (from HealerSettings).
        self.probation_weight = config.healer.probation_weight
        self.providers: dict[str, ProviderAccount] = {}
        self.groups: dict[str, list[Deployment]] = {}
        # Proxy-log emitter for gateway-op events (upstream 5xx, key cooldown,
        # retries, fallback switches). Wired to the LoggingSubsystem by the app
        # at startup. No-op by default so Router works standalone (tests/fakes).
        self.log_proxy = self._noop_log_proxy
        # alias_id -> provider_name (per-provider alias registry, distinct
        # from router_settings.model_group_alias which is a string->string
        # group name rewrite).  Built from config.providers[*].alias_id
        # so admins can expose a provider account under a stable alias.
        self.alias_to_provider: dict[str, str] = {}
        # group_name -> per-provider WRR cursor for cross-provider rotation.
        # Only populated for groups whose deployments span 2+ providers;
        # single-provider groups keep their original shuffle semantics.
        self._group_provider_rr: dict[str, _CrossProviderWRR] = {}
        # session id -> (id(deployment), expiry). Per-process by design, the
        # same single-instance-target caveat as the in-memory rate limiter and
        # response cache: a multi-instance gateway pins per instance.
        self._affinity: dict[str, tuple[int, float]] = {}
        # prefix hash -> (id(deployment), expiry). Prompt-prefix affinity:
        # the stable system+tools block keeps hitting the same account so the
        # provider's own prompt cache stays warm. A preference only — the pin
        # is honoured only while the deployment passes every health/cap/lane
        # filter, exactly like the session pin above.
        self._prefix_index = PrefixAffinityIndex(max_entries=4096)
        # Consecutive-success counters for ``cycle_every_n``. These MUST live on
        # the router, not in ``ctx.metadata``: the context is per-request, so
        # counters kept there reset to 0 before every pick and the cadence
        # could never fire (AUDIT #78). Keyed by provider name and by
        # (provider name, key label).
        self._provider_consec: dict[str, int] = {}
        self._key_consec: dict[tuple[str, str], int] = {}
        self._build(config)

    def _noop_log_proxy(self, level: str, message: str, request_id: str = "",
                        **kw: object) -> None:
        """Default proxy-log emitter: does nothing. Overridden at startup."""
        return

    def _build(self, config: WiwiConfig) -> None:
        for p in config.providers:
            acct = ProviderAccount(
                name=p.name, provider_type=p.provider,
                base_url=p.base_url or _default_base_url(p.provider),
                timeout_s=p.timeout_s, extra_headers=dict(p.extra_headers),
                round_robin=p.round_robin,
                enabled=p.enabled,
                keys=[ProviderKey(label=k.label, secret=k.key, weight=k.weight,
                                  enabled=k.enabled) for k in p.keys],
                alias_id=p.alias_id,
            )
            self.providers[p.name] = acct
            if p.alias_id:
                # Pre-existing alias_id wins; config validator already rejects
                # duplicates so this assignment is unambiguous.
                self.alias_to_provider.setdefault(p.alias_id, p.name)
        for entry in config.model_list:
            wp = entry.wiwi_params
            acct = self.providers.get(wp.provider)
            if acct is None:
                msg = (f"model {entry.model_name!r} references unknown provider"
                       f" {wp.provider!r}")
                raise ValueError(msg)
            dep = Deployment(group=entry.model_name, provider=acct, model_id=wp.model,
                             weight=wp.weight, rpm=wp.rpm, tpm=wp.tpm,
                             max_inflight=wp.max_inflight,
                             timeout=wp.timeout, max_tokens=wp.max_tokens,
                             extra_headers=dict(wp.extra_headers),
                             extra_body=dict(wp.extra_body),
                             prompt_cache=wp.prompt_cache,
                             prompt_cache_min_tokens=wp.prompt_cache_min_tokens,
                             opencode_free_tier_cloak=wp.opencode_free_tier_cloak)
            self.groups.setdefault(entry.model_name, []).append(dep)
        # Cross-provider WRR is only meaningful for groups whose deployments
        # span at least two distinct provider accounts.  Single-provider
        # groups keep their original pick_deployment shuffle semantics.
        self.rebuild_cross_provider_pools()
        # alias resolution happens at route(); aliases may point to any group name

    def resolve_group(self, requested: str) -> tuple[str | None, list[Deployment]]:
        name = requested
        seen: set[str] = {name}
        # `seen` already terminates a cycle; the old 8-hop budget cut off
        # legitimate chains instead — an alias 8 links deep (or a provider
        # alias whose name is itself a group name) silently resolved to
        # ``(None, [])`` and the caller got a 404 for a model it could serve
        # (AUDIT #304). Config validation can only reject direct cycles, so
        # chained ones still rely on `seen`.
        while True:
            nxt = _alias_target(self.settings.model_group_alias.get(name))
            if nxt is None or nxt == name:
                break
            if nxt in seen:
                # Alias cycle (a -> b -> a): fail closed instead of resolving
                # arbitrarily to whichever intermediate group the hop budget
                # happened to land on (AUDIT #109).
                log.warning("model_group_alias_cycle", requested=requested,
                            group=nxt, chain=sorted(seen))
                return None, []
            seen.add(nxt)
            name = nxt
        deps = self.groups.get(name, [])
        if deps:
            return name, deps
        # Last resort: `requested` may be a provider alias_id.  The call then
        # means "give me a model that this provider can serve" — every
        # deployment whose provider matches.  This arm runs *after* the group
        # and model_group_alias lookups so it cannot capture a real group: its
        # answer pairs the alias name with deployments drawn from unrelated
        # groups, which made a same-named group unroutable and sent admin
        # writes addressed by that name to the wrong group (AUDIT #293).
        pname = self.alias_to_provider.get(requested)
        if pname is not None:
            deps = [d for d in self.groups.values() for d in d
                    if d.provider.name == pname]
            return (requested, deps) if deps else (None, [])
        return None, []

    def pick_deployment(self, deps: list[Deployment], ctx: RequestContext,
                        exclude: set[int] | None = None) -> Deployment | None:
        """Pick a healthy deployment. `exclude` holds id()s of deployments that
        already failed this request, so retries land on a *different* deployment
        when one exists (LiteLLM semantics).

        A deployment whose per-deployment ``rpm``/``tpm`` window is full is
        skipped so traffic diverts to a sibling (AUDIT #101). When every
        candidate is saturated this returns ``None`` — the caller turns that
        into a 429 rather than silently overrunning the configured cap.
        The picked deployment's slot is reserved here, at admission, because
        this is the only point that can both see the cap and choose to avoid it.
        """
        exclude = exclude or set()
        avail = [d for d in deps if d.available and id(d) not in exclude]
        if not avail:
            avail = [d for d in deps if d.available]  # nothing fresh left: reuse allowed
        if not avail:
            return None
        est = getattr(ctx, "est_tokens", 0)
        uncapped = [d for d in avail if not d.rate_limited(est_tokens=est)]
        if not uncapped:
            # Every candidate is at its cap: refuse rather than exceed it.
            return None
        avail = uncapped
        # Concurrency shedding, lane-aware. Tested and reserved at the same
        # synchronous point as the rpm/tpm windows above, so no other
        # coroutine can slip between this check and the gateway's increment in
        # ``_call`` — the same no-lock argument ``Deployment._window`` makes.
        settings = self.settings
        auth = getattr(ctx, "auth", None)
        kept: list[Deployment] = []
        shed: list[Deployment] = []
        for d in avail:
            ceiling = _lane_ceiling(d, settings, auth)
            if ceiling is not None and d.inflight >= ceiling:
                shed.append(d)
            else:
                kept.append(d)
        if not kept and shed:
            # Everything is above this request's ceiling. Record why, so the
            # caller's 503 names the bound that refused it instead of reporting
            # the indistinguishable "no healthy deployment". Written
            # tolerantly: ``pick_deployment`` takes whatever context its
            # caller passes, and a minimal stand-in without a ``metadata``
            # dict must not turn a routine capacity refusal into an
            # AttributeError.
            getattr(ctx, "metadata", {}).setdefault("shed_reason", "inflight")
            return None
        avail = kept or avail

        # Prompt-prefix affinity: prefer the deployment that served this
        # stable (system prompt + tools) prefix last time. Evaluated after
        # every health/cap/lane filter, so it can never resurrect a deployment
        # those filters just rejected.
        prefix_pinned = self._prefix_pin(ctx, avail, exclude, auth)
        if prefix_pinned is not None:
            prefix_pinned.reserve_slot(getattr(ctx, "request_id", ""), est)
            return prefix_pinned
        # Session affinity: reuse the deployment that served this session last
        # time so upstream prompt caches stay warm. Evaluated after every health
        # and lane filter above, so a pin can never resurrect a deployment that
        # any of those filters just rejected.
        pinned = self._affinity_pin(ctx, avail, exclude, auth)
        if pinned is not None:
            pinned.reserve_slot(getattr(ctx, "request_id", ""), est)
            return pinned
        # Prefer fully-healthy deployments; probation ones only serve when no
        # fresh sibling exists (the healer restored them on a trial basis).
        fresh = [d for d in avail if not d.probation]
        if fresh:
            avail = fresh
        strategy = self.settings.routing_strategy
        chosen = self._choose(avail, deps, strategy)
        self._pin_affinity(ctx, chosen)
        # Reserve at the single exit point: every strategy path above returns
        # through here, so a new strategy cannot forget the reservation (the
        # first cut reserved inside two of the four branches, leaving
        # simple-shuffle and the cross-provider pool uncapped).
        chosen.reserve_slot(getattr(ctx, "request_id", ""), est)
        return chosen

    def _affinity_pin(self, ctx: RequestContext, avail: list[Deployment],
                      exclude: set[int], auth: Any | None) -> Deployment | None:
        """The deployment this session is pinned to, if that pin is still valid.

        A pin is honoured only while its deployment is in *avail* (so every
        health, cooldown, rpm/tpm and lane filter has already passed it), is not
        excluded as already-tried, and has not outlived the TTL. There is no
        "sticky anyway" path: a stale pin to a cooling deployment is precisely
        the failure affinity exists to prevent.
        """
        if not self.settings.session_affinity:
            return None
        session = getattr(ctx, "session_id", None)
        if not session:
            return None
        entry = self._affinity.get(session)
        if entry is None:
            return None
        dep_id, expiry = entry
        if expiry <= time.monotonic():
            # Drop on read, so a map nobody touches again cannot grow forever.
            self._affinity.pop(session, None)
            return None
        for d in avail:
            if id(d) == dep_id and id(d) not in exclude and d.available:
                ceiling = _lane_ceiling(d, self.settings, auth)
                if ceiling is None or d.inflight < ceiling:
                    return d
        return None

    def _pin_affinity(self, ctx: RequestContext, chosen: Deployment) -> None:
        """Record *chosen* as this session's deployment for the TTL window."""
        if not self.settings.session_affinity:
            return
        session = getattr(ctx, "session_id", None)
        if not session:
            return
        self._affinity[session] = (
            id(chosen),
            time.monotonic() + self.settings.session_affinity_ttl_s)

    def _prefix_key(self, ctx: RequestContext) -> str:
        """Stable hash of the leading system messages + tool definitions.

        Cached on the context: ``pick_deployment`` runs once per attempt, and
        the prefix does not change across retries. Empty when the request has
        neither a system prompt nor tools — there is nothing stable to pin.
        """
        cached = getattr(ctx, "metadata", {}).get("_prefix_key")
        if isinstance(cached, str):
            return cached
        req = getattr(ctx, "ir_req", None)
        if req is None:
            return ""
        system: list[str] = []
        for m in req.messages:
            if m.role != "system":
                break
            system.extend(p.text for p in m.parts if isinstance(p, ir.TextPart))
        tools = [{"name": t.name, "description": t.description,
                  "parameters": t.parameters_json_schema,
                  "builtin": t.builtin} for t in req.tools]
        if not system and not tools:
            return ""
        payload = {"system": system, "tools": tools, "model": req.model}
        key = hashlib.sha256(
            orjson.dumps(payload, option=orjson.OPT_SORT_KEYS)).hexdigest()
        if isinstance(getattr(ctx, "metadata", None), dict):
            ctx.metadata["_prefix_key"] = key
        return key

    def _prefix_hashes_for(self, ctx: RequestContext) -> list[str]:
        cached = ctx.metadata.get("_prefix_hashes")
        if isinstance(cached, list):
            return cached
        req = getattr(ctx, "ir_req", None)
        hashes = prefix_hashes(req) if req is not None else []
        if isinstance(getattr(ctx, "metadata", None), dict):
            ctx.metadata["_prefix_hashes"] = hashes
        return hashes

    def _prefix_pin(self, ctx: RequestContext, avail: list[Deployment],
                    exclude: set[int], auth: Any | None) -> Deployment | None:
        if not self.settings.prefix_affinity:
            return None
        hashes = self._prefix_hashes_for(ctx)
        if not hashes:
            return None
        # Walk longest shared prefix first so a multi-turn conversation pins
        # to the deployment serving its closest earlier turn, not just its
        # system prompt.
        for dep_id in self._prefix_index.iter_candidates(hashes):
            for d in avail:
                if id(d) == dep_id and id(d) not in exclude and d.available:
                    ceiling = _lane_ceiling(d, self.settings, auth)
                    if ceiling is None or d.inflight < ceiling:
                        return d
        return None

    def _pin_prefix(self, ctx: RequestContext, chosen: Deployment) -> None:
        if not self.settings.prefix_affinity:
            return
        hashes = self._prefix_hashes_for(ctx)
        if hashes:
            self._prefix_index.record(
                hashes, id(chosen), self.settings.prefix_affinity_ttl_s)

    def _choose(self, avail: list[Deployment], deps: list[Deployment],
                strategy: str) -> Deployment:
        """Apply the routing strategy to an already-filtered candidate list."""
        if strategy == "least-busy":
            # ``min`` has no tie-break, so on equal ``inflight`` — the normal
            # idle/low-QPS state — it always returned the list-order-first
            # deployment and every sibling was starved permanently (0 of 2000
            # picks, forever). Rotate among the tied set instead (AUDIT #370).
            return _min_with_tiebreak(avail, lambda d: d.inflight)
        if strategy == "latency-based":
            # p95 == 0 means "no samples yet": among cold deployments,
            # break ties randomly so they get explored instead of all
            # traffic pinning to the first one in list order.
            cold = [d for d in avail if d.p95_latency() == 0.0]
            if cold and len(cold) == len(avail):
                return random.choice(cold)
            # Same starvation on a WARM tie (all deployments equally fast),
            # which the cold arm above never covered (AUDIT #370).
            return _min_with_tiebreak(avail, lambda d: d.p95_latency())
        # Cross-provider weighted round-robin: when this group has
        # deployments on 2+ providers, rotate across providers (provider-then-key)
        # instead of weighted-shuffling every pick.  This means each provider
        # gets a contiguous burst of key rotations before we move on, which
        # matches the user's "round robin over key plus provider" requirement.
        rr = self._group_provider_rr.get(deps[0].group)
        if rr is not None and len({d.provider.name for d in avail}) >= 2:
            # Pass the full group (not just the available subset) so the WRR can
            # prune cursor keys to live membership — see ``_CrossProviderWRR.pick``.
            return rr.pick(avail, deps)
        # simple-shuffle: weight-weighted random
        total = sum(d.weight for d in avail)
        r = random.uniform(0, total)
        upto = 0.0
        for d in avail:
            upto += d.weight
            if r <= upto:
                return d
        return avail[-1]

    def fallback_targets(self, failed_group: str, ctx_kind: str = "fallbacks") -> list[str]:
        table = getattr(self.settings, ctx_kind)
        return table.get(failed_group, [])

    def set_provider_alias(self, name: str, alias_id: str | None) -> None:
        """Update the alias id on a provider account and keep the
        alias-to-provider map consistent.

        Setting an empty/None alias removes the entry.  Raises ValueError
        if ``alias_id`` is already claimed by a different provider.
        """
        acct = self.providers.get(name)
        if acct is None:
            msg = f"unknown provider {name!r}"
            raise ValueError(msg)
        # Remove any prior mapping pointing at this provider so a rename
        # of just the alias is a clean swap.
        for k, v in list(self.alias_to_provider.items()):
            if v == name:
                del self.alias_to_provider[k]
        if alias_id:
            prior = self.alias_to_provider.get(alias_id)
            if prior is not None and prior != name:
                msg = (
                    f"alias_id {alias_id!r} already used by provider {prior!r}")
                raise ValueError(msg)
            self.alias_to_provider[alias_id] = name
        acct.alias_id = alias_id

    def rebuild_cross_provider_pools(self) -> None:
        """Recompute which groups need a cross-provider WRR cursor.

        Called by the admin API after a deployment is added/removed so the
        pool layer tracks the live set of multi-provider groups exactly.
        """
        self._group_provider_rr.clear()
        for gname, deps in self.groups.items():
            providers = {d.provider.name for d in deps}
            if len(providers) >= 2:
                self._group_provider_rr[gname] = _CrossProviderWRR()


@dataclass
class _CrossProviderWRR:
    """Smooth weighted round-robin cursor over provider accounts within one
    model group.  Each provider appears once with weight = sum of its
    deployments' weights in the group.  When a provider is picked, the
    per-provider key WRR (in ProviderAccount.pick_key) picks the actual key.

    The nginx smooth-WRR algorithm keeps deficits so a temporarily-unhealthy
    provider doesn't get starved after it recovers.  Weights are recomputed
    from the *available* deployments on every pick — a provider whose keys are
    all cooling must not keep claiming its share of the cursor.
    """
    _state: dict[str, float] = field(default_factory=dict)
    # Per-deployment smooth-WRR cursor for the second level: which deployment
    # of the chosen provider actually serves.  Without it the provider's whole
    # share went to its first deployment (AUDIT #295).  Keyed by the live
    # object's ``id`` rather than ``(provider, model_id)``: a group may list the
    # *same* provider/model pair twice (the YAML ``model_list`` path allows it;
    # only the admin attach endpoint rejects it), and one tuple key made both
    # entries share a deficit so the second never won the ``max`` — it was
    # starved while the first served double its share (AUDIT #307).
    # ``rebuild_cross_provider_pools`` recreates this object whenever the admin
    # API changes the group's provider set, and ``_build`` creates it after all
    # deployments exist, so the keys stay valid for the object's lifetime.
    _dep_cursors: dict[int, float] = field(default_factory=dict)

    def pick(self, avail: list[Deployment],
             group_deps: list[Deployment] | None = None) -> Deployment | None:
        # Reconcile the cursor state against the group's *current* membership
        # before picking. ``_dep_cursors`` is keyed by ``id(deployment)`` (see
        # the field comment for why not ``(provider, model_id)``), so a key is
        # only valid while its Deployment object is alive AND still in the
        # group. The normal path guarantees both — every membership change calls
        # ``rebuild_cross_provider_pools``, which recreates this object — but
        # that is an implicit contract spread across eight call sites, and a
        # future membership edit that forgot to rebuild would leave an orphaned
        # key here. Two failures follow: the dict grows once per detached
        # deployment for the process lifetime, and CPython recycles a freed
        # object's ``id()`` for the next allocation, so a brand-new Deployment
        # could silently inherit a dead one's deficit and be mis-served.
        # Pruning to the live membership on every pick makes the object
        # self-healing instead of trusting that contract: a deployment that left
        # the group has its key dropped, while a merely-*cooling* deployment
        # keeps its deficit (it is still in ``group_deps`` — a cooldown changes
        # availability, not membership), which preserves the nginx smooth-WRR
        # "a temporarily-unhealthy peer is not starved after it recovers"
        # property. In the steady state every key is already a live member, so
        # this is a no-op and routing behaviour is unchanged.
        if group_deps is not None:
            live_ids = {id(d) for d in group_deps}
            self._dep_cursors = {k: v for k, v in self._dep_cursors.items()
                                 if k in live_ids}
            live_providers = {d.provider.name for d in group_deps}
            self._state = {k: v for k, v in self._state.items()
                           if k in live_providers}
        # Only consider providers with at least one available deployment.
        avail_providers: dict[str, int] = {}
        for d in avail:
            avail_providers[d.provider.name] = (
                avail_providers.get(d.provider.name, 0) + d.weight)
        if not avail_providers:
            return None
        # nginx smooth WRR over the available providers.
        total = sum(avail_providers.values())
        for pname, weight in avail_providers.items():
            self._state[pname] = self._state.get(pname, 0.0) + weight
        best = max(avail_providers, key=lambda p: self._state.get(p, 0.0))
        self._state[best] = self._state.get(best, 0.0) - total
        # Second level: rotate across the chosen provider's deployments in
        # this group by *their* weights, so a provider contributing several
        # models does not funnel its entire share into the first one.  Same
        # smooth-WRR as above, keyed by the live Deployment object.
        mine = [d for d in avail if d.provider.name == best]
        if len(mine) == 1:
            return mine[0]
        dep_total = sum(d.weight for d in mine)
        for d in mine:
            key = id(d)
            self._dep_cursors[key] = self._dep_cursors.get(key, 0.0) + d.weight
        chosen = max(mine, key=lambda d: self._dep_cursors.get(id(d), 0.0))
        self._dep_cursors[id(chosen)] = self._dep_cursors.get(id(chosen), 0.0) - dep_total
        return chosen


def _default_base_url(provider_type: str) -> str:
    """Look up the default base URL from the built-in provider catalog.

    Derived from BUILTIN_PROVIDER_TYPES so there is a single source of truth —
    adding a provider type to the catalog automatically makes its default URL
    available here. Returns "" for types with no fixed default (e.g.
    openai-compatible) or unknown types.
    """
    for p in BUILTIN_PROVIDER_TYPES:
        if p["provider_type"] == provider_type:
            return p["default_base_url"]
    return ""


# Built-in provider types that ship with wiwi and can be selected by name
# in the admin UI. Mirrors registry.get_adapter's recognized types.
# Metadata sourced from each provider's official API docs as of Aug 2026.
BUILTIN_PROVIDER_TYPES: list[dict[str, str | list[str]]] = [
    {
        "provider_type": "openai",
        "label": "OpenAI",
        "default_base_url": "https://api.openai.com/v1",
        "description": (
            "GPT-5.6 family models via the OpenAI Chat Completions and "
            "Responses APIs. Supports reasoning effort, tool use, "
            "structured outputs, and vision."
        ),
        "latest_models": ["gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna"],
        "context_window": "1.05M tokens",
        "docs_url": "https://developers.openai.com/api/docs/models",
    },
    {
        "provider_type": "anthropic",
        "label": "Anthropic",
        "default_base_url": "https://api.anthropic.com/v1",
        "description": (
            "Claude models via the Anthropic Messages API. Features adaptive "
            "thinking, tool use, vision, and 1M-token context windows on "
            "Opus and Sonnet."
        ),
        "latest_models": [
            "claude-fable-5",
            "claude-opus-5",
            "claude-sonnet-5",
            "claude-haiku-4-5",
        ],
        "context_window": "1M tokens",
        "docs_url": "https://platform.claude.com/docs/en/about-claude/models/overview",
    },
    {
        "provider_type": "gemini",
        "label": "Google Gemini",
        "default_base_url": "https://generativelanguage.googleapis.com/v1beta",
        "description": (
            "Gemini models via the Google Generative Language API. "
            "Multimodal input (text, images, video, audio), structured "
            "output, function calling, and the Interactions API."
        ),
        "latest_models": [
            "gemini-3.1-pro-preview",
            "gemini-3.7-flash",
            "gemini-3.5-flash-lite",
        ],
        "context_window": "1M+ tokens",
        "docs_url": "https://ai.google.dev/gemini-api/docs",
    },
    {
        "provider_type": "openrouter",
        "label": "OpenRouter",
        "default_base_url": "https://openrouter.ai/api/v1",
        "description": (
            "Unified gateway to 400+ models from 60+ providers via a single "
            "OpenAI-compatible endpoint. Automatic fallbacks, reasoning "
            "parameter translation, and a latest-alias system."
        ),
        "latest_models": [
            "~openai/gpt-latest",
            "~anthropic/claude-sonnet-latest",
            "google/gemini-3.1-pro-preview",
            "minimax/minimax-m3",
        ],
        "context_window": "varies per model",
        "docs_url": "https://openrouter.ai/docs/quickstart",
    },
    {
        "provider_type": "openai-compatible",
        "label": "OpenAI-compatible",
        "default_base_url": "",
        "description": (
            "Any endpoint that speaks the OpenAI Chat Completions wire "
            "format (e.g. vLLM, Ollama, Together, Groq, DeepSeek). "
            "Provide a custom base URL."
        ),
        "latest_models": [],
        "context_window": "varies by endpoint",
        "docs_url": "",
    },
    {
        "provider_type": "cline",
        "label": "Cline",
        "default_base_url": "https://api.cline.bot/api/v1",
        "description": (
            "Cline's provider gateway (api.cline.bot) via an OpenAI-compatible "
            "Chat Completions API with streaming-only responses. Authenticates "
            "with a Cline account OAuth token (WorkOS) and requires Cline "
            "client-identification headers, which wiwi sends automatically."
        ),
        "latest_models": ["z-ai/glm-5.2", "claude-sonnet-5", "gpt-5.5"],
        "context_window": "varies per model",
        "docs_url": "https://cline.bot",
    },
    {
        "provider_type": "gmicloud",
        "label": "GMI Cloud",
        "default_base_url": "https://api.gmi-serving.com/v1",
        "description": (
            "Serverless and dedicated GPU inference for 70+ open-source "
            "and frontier models (DeepSeek, GLM, Llama, Qwen, Claude, "
            "GPT, Gemini, Kimi) via an OpenAI-compatible Chat Completions "
            "API. Supports streaming, tool use, vision, and reasoning "
            "models with reasoning_content."
        ),
        "latest_models": [
            "deepseek-ai/DeepSeek-V3.2",
            "zai-org/GLM-5-FP8",
            "meta-llama/Llama-4-Maverick-17B-128E-Instruct-FP8",
            "Qwen/Qwen3.6-Plus",
            "openai/gpt-5.5",
            "google/gemini-3.1-pro-preview",
            "anthropic/claude-opus-4.7",
            "moonshotai/Kimi-K2.6",
        ],
        "context_window": "varies per model",
        "docs_url": "https://docs.gmicloud.ai/quickstart",
    },
    {
        "provider_type": "bai",
        "label": "B.AI",
        "default_base_url": "https://api.b.ai/v1",
        "description": (
            "B.AI's unified LLM service (api.b.ai): one API key across the "
            "OpenAI Chat Completions, OpenAI Responses, and Anthropic "
            "Messages protocols. wiwi speaks Chat Completions and re-encodes "
            "any inbound dialect. Hosts DeepSeek thinking-mode models — the "
            "adapter replays reasoning_content on tool-call turns so their "
            "documented 400 round-trip requirement never fires."
        ),
        "latest_models": ["deepseek-v4-flash-vision-exp", "deepseek-v4-flash"],
        "context_window": "varies per model",
        "docs_url": "https://docs.b.ai/llmservice/api/",
    },
    {
        "provider_type": "nvidia-nim",
        "label": "NVIDIA NIM",
        "default_base_url": "https://integrate.api.nvidia.com/v1",
        "description": (
            "NVIDIA NIM hosts 50+ open and frontier models (Nemotron, "
            "DeepSeek, GLM, Llama, Qwen, Kimi, MiniMax, StepFun) on "
            "optimized GPU infrastructure via an OpenAI-compatible Chat "
            "Completions API. Supports streaming, tool use, reasoning "
            "via chat_template_kwargs, and reasoning_content."
        ),
        "latest_models": [
            "nvidia/nemotron-3-super-120b-a12b",
            "nvidia/nemotron-3.5-lightning-30b-a3b",
            "deepseek-ai/deepseek-v4-pro",
            "zai-org/glm-5.2",
            "moonshotai/kimi-k2.6",
            "minimaxai/minimax-m3",
            "stepfun-ai/step-3.7-flash",
        ],
        "context_window": "varies per model",
        "docs_url": "https://docs.nvidia.com/nim/large-language-models/latest/",
    },
    {
        "provider_type": "opencode",
        "label": "OpenCode Zen",
        # Must track the adapter's canonical bases: the admin UI offers this
        # as the base a new deployment gets, so a stale value here would create
        # a provider on a root the adapter no longer publishes. This base is
        # the responses/chat root; the messages and gemini wires publish their
        # own per-wire roots in the adapter (see `_ROUTE_BASES`).
        "default_base_url": "https://opencode.ai/inference/openai/v1",
        "description": (
            "OpenCode Zen gateway (opencode.ai/zen) — curated coding models "
            "over four upstream protocols routed per model: Responses API "
            "for GPT/Grok/Muse, Messages API for Claude/Qwen, Gemini "
            "generateContent for Gemini, Chat Completions for the rest. "
            "Authenticates with a Zen API key and sends a live "
            "User-Agent: opencode/<version> (refreshed every 5 min) so "
            "Cloudflare/version gates never restrict traffic."
        ),
        "latest_models": [
            "gpt-5.5",
            "claude-sonnet-5",
            "gemini-3.1-pro",
            "deepseek-v4-pro",
            "glm-5.2",
            "kimi-k2.6",
            "moonshotai-kimi-k3.1-pro-trial",
        ],
        "context_window": "varies per model",
        "docs_url": "https://opencode.ai/docs/zen",
    },
    {
        "provider_type": "hermes",
        "label": "Hermes (Nous Portal)",
        "default_base_url": "https://inference-api.nousresearch.com/v1",
        "description": (
            "Nous Portal inference API (OpenAI-compatible). Authenticate with "
            "a Nous API key or an OAuth token from Hermes Agent."
        ),
        "latest_models": ["Hermes-4-405B", "Hermes-4-70B", "Hermes-4.3-36B"],
        "context_window": "varies per model",
        "docs_url": "https://hermes-agent.nousresearch.com/docs/",
    },
    {
        "provider_type": "ifm",
        "label": "IFM (MBZUAI)",
        "default_base_url": "https://api.ifm.ai/v1",
        "description": (
            "MBZUAI's Institute of Foundation Models hosted API: K2 Horizon "
            "and Jais 3 reasoning models (512K context) over an "
            "OpenAI-compatible Chat Completions endpoint. The adapter replays "
            "reasoning_content on every assistant turn (an empty trace "
            "included), sends reasoning_effort through chat_template_kwargs, "
            "and pins conversation affinity with X-Session-ID."
        ),
        "latest_models": [
            "IFM/K2-Horizon-375B-A23B",
            "IFM/Jais-3-MoVA-36B-A4B",
        ],
        "context_window": "512K tokens",
        "docs_url": "https://docs.ifm.ai/",
    },
]


# Sanity check: every catalog entry must be a recognized provider type, and
# every provider type in PROVIDER_TYPES should have a catalog card. This fails
# at import time so a new provider type added to config.py without a matching
# catalog entry (or vice-versa) is caught immediately, not silently at runtime.
_catalog_types = {p["provider_type"] for p in BUILTIN_PROVIDER_TYPES}
assert _catalog_types == set(PROVIDER_TYPES), (
    f"BUILTIN_PROVIDER_TYPES catalog ({_catalog_types}) is out of sync with "
    f"wiwi.config.PROVIDER_TYPES ({set(PROVIDER_TYPES)}) — update both"
)


# Historical retry sleep between failover attempts, extracted verbatim:
# min(5, max(retry_after, 0.5*2**attempt)) + uniform(0, 0.25).  Pinned by
# tests/test_recovery.py::TestBackoff::test_matches_router_inline_math.
_RETRY_BACKOFF = Backoff(base_s=0.5, cap_s=5.0, jitter_s=0.25)


async def execute_with_retries(router: Router, ctx: RequestContext,
                               call_one) -> Any:
    """call_one(dep, key) -> result; raises WiwiError on failure.
    Walks: primary group deployments (retries per settings), then fallback groups.

    Cycle-3 + any-error failover: when ``router.settings.cycle_every_n > 0``,
    after a key has served N consecutive successful requests the next pick
    excludes it (forces the WRR cursor to advance).  Same for the
    cross-provider cursor: after a provider has served N consecutive
    requests the next pick prefers a different provider.  When
    ``failover_mode == "any_error"`` (default), any non-200 applies a short
    cooldown so the next pick rotates to a different key — unless the failed
    key is the pool's only live key, in which case a deployment fault is left
    to ``Deployment.record_fail`` (AUDIT #627).  Keys are retired for a
    bounded window after ``key_max_consecutive_fails`` consecutive failures
    (auth errors count double).
    """
    cycle_n = max(0, router.settings.cycle_every_n)
    failover_mode = router.settings.failover_mode
    key_max_fails = router.settings.key_max_consecutive_fails
    # Consecutive-success counters for the cycle cadence. They live on the
    # router so they survive across requests; a per-request dict made the
    # cadence unreachable (AUDIT #78). ``getattr`` guards legacy test fakes
    # (plain classes with only a ``group`` attribute). Note: don't use
    # ``getattr(...) or {}`` here — an empty dict is falsy, so the first
    # increment would land on a throwaway local.
    provider_consec: dict[str, int] = getattr(router, "_provider_consec", None)
    key_consec: dict[tuple[str, str], int] = getattr(router, "_key_consec", None)
    if provider_consec is None or key_consec is None:
        provider_consec, key_consec = {}, {}
    first_error: WiwiError | None = None
    queue: list[str] = []
    if ctx.group:
        queue.append(ctx.group)
    seen: set[str] = set(queue)

    # Proxy-log emitter for gateway-op events. `log_proxy` defaults to a no-op
    # on Router; the app wires it to the LoggingSubsystem at startup.
    proxy_log = router.log_proxy
    req_id = getattr(ctx, "request_id", "")

    def _proxy(level: str, message: str) -> None:
        proxy_log(level, message, req_id)

    while queue:
        group_name = queue.pop(0)
        _, deps = router.resolve_group(group_name)
        if not deps:
            continue
        last_err: WiwiError | None = None
        group_first_err: WiwiError | None = None
        tried_dep_ids: set[int] = set()
        tried_key_labels: set[tuple[str, str]] = set()
        # ``num_retries`` buys attempts beyond the first, but a retry of the SAME
        # deployment on a DIFFERENT key is not an extra try — it is the failover
        # the setting is advertised to provide. A 429 from one credential now
        # leaves the pool untouched (AUDIT #469), so without the second attempt
        # ``num_retries: 0`` would report a 429 for a key the pool still had
        # while a sibling served fine (AUDIT #597). The extra attempt is
        # skipped when the only pick is a key that already failed this
        # request, so ``0`` still never contacts a key twice (AUDIT #627).
        for attempt in range(max(router.settings.num_retries + 1, 2)):
            # cycle-3: if the chosen provider has served N consecutive
            # requests already, prefer a different one this round.
            prefer_exclude: set[int] = set(tried_dep_ids)
            if cycle_n > 0:
                # Iterate PROVIDER NAMES, not deployments, and pop the credit
                # once per provider. Walking deployments instead fired the pop
                # on the first match and left the provider's other deployments
                # eligible, so with 2+ deployments per provider only one was
                # ever excluded: the credit was consumed with no effect and the
                # cadence never held (AUDIT #361 — the same class as #226/#305
                # on the axis their single-deployment tests never covered).
                for pname in {d.provider.name for d in deps}:
                    if provider_consec.get(pname, 0) >= cycle_n:
                        prefer_exclude.update(
                            id(d) for d in deps if d.provider.name == pname)
                        # Consume the credit, exactly as the key-level cadence
                        # below does. Left to climb, every provider eventually
                        # sits at >= cycle_n, the exclusion set contains them
                        # all, ``pick_deployment`` falls back to the relaxed
                        # pass, and the provider cadence joins the key cadence
                        # as a permanent no-op — the AUDIT #226 defect on the
                        # provider axis (AUDIT #305). Popping here means the
                        # exclusion is applied once per ``cycle_n`` successes.
                        provider_consec.pop(pname, None)
            dep = router.pick_deployment(deps, ctx, exclude=prefer_exclude)
            if dep is None:
                # relax cycle exclusion and try again with just the tried dep set
                dep = router.pick_deployment(deps, ctx, exclude=tried_dep_ids)
                if dep is None:
                    # Distinguish "nothing healthy" (503 — an outage) from
                    # "everything healthy but at its per-deployment rpm/tpm
                    # cap" (429 — a rate limit, retryable, with a horizon).
                    # Reporting the cap as 503 told the client to give up on a
                    # deployment that is serving fine (AUDIT #101).
                    now = time.monotonic()
                    # ``shed_reason`` is set by ``pick_deployment`` itself, so it
                    # is the authority on whether *this* request was refused for
                    # capacity. Re-deriving it from the deployments' own caps
                    # would miss a lane refusal, which fires well below the
                    # deployment's cap — the request would then be reported as
                    # an outage, telling the client the backend is down when it
                    # is merely full for this lane.
                    shed = getattr(ctx, "metadata", {}).pop("shed_reason", None)
                    capped = [d for d in deps
                              if d.available
                              and d.rate_limited(now, getattr(ctx, "est_tokens", 0))]
                    if shed:
                        # Concurrency saturation is a 503, not a 429: the cap is
                        # a horizon-free "this server is full right now", while
                        # 429 means "this quota is spent, retry in N seconds".
                        # Checked before the rpm/tpm branch so a deployment that
                        # is both full and token-capped reads as full — the
                        # client action is the same, the operator's diagnosis is
                        # not.
                        retry_after = router.settings.inflight_retry_after_s
                        last_err = WiwiError(
                            503, "server_overloaded",
                            f"all deployments for '{group_name}' are at their"
                            f" concurrency limit",
                            retry_after=float(retry_after))
                        _proxy("warn",
                               f"deployment concurrency limit reached for"
                               f" '{group_name}': retry in {retry_after}s")
                    elif capped:
                        retry_after = min(d.retry_after_s(now) for d in capped)
                        last_err = WiwiError(
                            429, "rate_limit_error",
                            f"all deployments for '{group_name}' are at their"
                            f" rpm/tpm cap", retry_after=float(retry_after))
                        _proxy("warn",
                               f"deployment cap reached for '{group_name}':"
                               f" retry in {retry_after}s")
                    else:
                        last_err = WiwiError(503, "service_unavailable",
                                             f"no healthy deployment for '{group_name}'",
                                             retryable=True)
                    break
            key_exclude = {lbl for (pn, lbl) in tried_key_labels
                           if pn == dep.provider.name}
            if cycle_n > 0:
                # Key-level cadence: after a key has served cycle_n consecutive
                # successful requests, skip it for this pick so traffic rotates
                # even when weights are lopsided (AUDIT #78). ``pick_key``
                # falls back to the full set when this excludes every key.
                #
                # The counter is *consumed* here — cleared for every key the
                # exclusion covers — rather than left climbing. Left alone it
                # saturates: once every key in the pool has served cycle_n
                # times the exclusion set contains all of them, ``pick_key``
                # hits its "every key excluded" fallback and ignores the
                # exclusion, and the counters only ever reset on error, so the
                # cadence was a permanent no-op indistinguishable from
                # cycle_every_n=0 (AUDIT #226).
                for (pn, lbl), n in list(key_consec.items()):
                    if pn == dep.provider.name and n >= cycle_n:
                        key_exclude.add(lbl)
                        key_consec.pop((pn, lbl), None)
            key, retry_in = await dep.provider.pick_key(
                exclude_labels=key_exclude,
                probation_weight=getattr(router, "probation_weight", 1.0),
            )
            if key is None:
                # The slot was reserved at pick time but no upstream call will
                # happen: refund it, or a key outage would hold the
                # deployment's rpm/tpm window for the full 60s.
                _refund_deployment_slot(dep, ctx)
                tried_dep_ids.add(id(dep))
                tried_key_labels.add((dep.provider.name, "*"))
                last_err = WiwiError(429, "rate_limit_error",
                                     f"all keys cooling for provider"
                                     f" '{dep.provider.name}'", retry_after=max(1.0, retry_in))
                fresh = any(d.available and id(d) not in tried_dep_ids for d in deps)
                if not fresh:
                    # All keys cooling and no fresh deployments: wait for a
                    # key to recover, then clear exclusions so the deployment
                    # can be retried instead of breaking with a 503.
                    if attempt < router.settings.num_retries:
                        await asyncio.sleep(min(5.0, max(1.0, retry_in)))
                        tried_dep_ids.clear()
                        tried_key_labels.clear()
                    continue
                continue  # siblings may have live keys
            if (attempt > router.settings.num_retries
                    and (dep.provider.name, key.label) in tried_key_labels):
                # The clamp's extra attempt (``num_retries: 0``) is a
                # credential failover, not a retry (AUDIT #597): it must land
                # on a key that has not already failed this request. With no
                # sibling key the relaxed pick hands the same one back, and
                # dispatching again would contact it twice. The sole key's own
                # cooling used to hide that; the rule is stated here instead
                # (AUDIT #627).
                _refund_deployment_slot(dep, ctx)
                break
            tried_key_labels.add((dep.provider.name, key.label))
            # inflight/latency accounting lives in the gateway: for streams the
            # request stays in flight until the pump finishes, not until
            # execute_with_retries returns (which happens at connect time).
            try:
                result = await call_one(
                    dep, ProviderKeyRef(label=key.label, secret=key.secret), ctx)
                # Success: account the key — except for streaming, where
                # `call_one` returns at *connect* time, long before we know
                # whether the stream will actually deliver anything. Crediting
                # here resets err_count to 0, so a key that connects and then
                # dies mid-stream never accumulates a retirement streak and
                # keeps getting picked first (AUDIT #6). The pump credits the
                # key itself once the stream completes cleanly.
                if not getattr(ctx, "_defer_key_credit", False):
                    await dep.provider.on_result_locked(key, 200, None,
                                                        failover_mode=failover_mode,
                                                        key_max_consecutive_fails=key_max_fails)
                    # A clean completion decays the deployment's failure streak
                    # so a healthy high-volume deployment is not cooled from
                    # stale timestamps (AUDIT #93).
                    dep.record_success()
                    if dep.probation:
                        dep.probation = False
                        _proxy("info",
                               f"deployment '{dep.group}/{dep.model_id}'"
                               f" graduated from probation")
                        log.info("healer_probation_graduated", kind="deployment",
                                 provider=dep.provider.name, group=dep.group)
                # bump cycle counters
                if cycle_n > 0:
                    provider_consec[dep.provider.name] = (
                        provider_consec.get(dep.provider.name, 0) + 1)
                    key_consec[(dep.provider.name, key.label)] = (
                        key_consec.get((dep.provider.name, key.label), 0) + 1)
                # Only a SUCCESSFUL attempt pins the prompt prefix; a failed
                # one is already excluded/cooldown and must not become the
                # preferred target for the next turn.
                router._pin_prefix(ctx, dep)
            except WiwiError as e:
                # The attempt failed before pricing could reconcile the
                # deployment's admission estimate: refund the rpm/tpm slot so
                # one 5xx does not throttle this deployment for the window.
                _refund_deployment_slot(dep, ctx)
                status = _status_of(e)
                # Record the credential that failed before the stream connected
                # too: a later mid-stream resume must not go back to it (AUDIT
                # #627). ``_note_stream_failure`` owns this set for failures
                # after content; the shared set rides on the originating ctx,
                # so a resume sees both halves of the stream's history.
                failed_keys = getattr(ctx, "stream_failed_keys", None)
                if failed_keys is not None:
                    failed_keys.add((dep.provider.name, key.label))
                # A 429 carrying an explicit Retry-After is the upstream naming
                # a window: it is a statement about the *credential's quota*,
                # and the pool cools the key for it (AUDIT #469). The deployment
                # is not spent, so excluding it for the rest of this request
                # would fail a healthy key pool over needlessly — and with
                # ``num_retries: 0`` the caller got a 429 for a key it still
                # had. The key is already out of the next pick (cooling), so
                # the retry lands on a sibling. A 429 with no window, a 5xx and
                # an auth refusal all stay deployment-scoped (AUDIT #597).
                if not (status == 429 and e.retry_after and e.retry_after > 0):
                    tried_dep_ids.add(id(dep))
                if group_first_err is None:
                    group_first_err = e
                last_err = e
                # any error: clear this key/provider's cycle credit so the
                # rotation cadence doesn't shield a flapping key from being
                # re-picked.
                key_consec.pop((dep.provider.name, key.label), None)
                provider_consec.pop(dep.provider.name, None)
                # `status` is the *key-pool* signal, not the HTTP status: an
                # entitlement refusal (FreeTierError/CreditsError → 402/403
                # permission_error) returns None so the key is left alone,
                # but the operator still needs the warn line — it is the only
                # trace of WHY the request failed over when the pool is never
                # touched. The pool charge itself is gated on the same signal:
                # a None means the error says nothing about key health, so
                # feeding it to the pool would be the AUDIT #174 regression.
                if status is not None:
                    await dep.provider.on_result_locked(key, status, e.retry_after,
                                                        failover_mode=failover_mode,
                                                        key_max_consecutive_fails=key_max_fails)
                # The vendor's own label leads the line. `e.message` is wiwi's
                # rendering, and for an entitlement refusal that rendering
                # ("requires billing") reads like an account problem when the
                # upstream may have meant "our request does not look like your
                # client" — which is exactly how an OpenCode Zen free-model
                # outage was misdiagnosed. `FreeTierError` and `CreditsError`
                # are both 403 and want opposite fixes.
                cause = f"{e.upstream_type}: " if e.upstream_type else ""
                if e.etype == "permission_error" and e.status in (401, 402, 403):
                    # Account-level refusal (billing/policy): the pool was not
                    # charged, so say so and give the operator the real cause.
                    # The reset window rides along when the upstream stated
                    # one — OpenCode Zen puts it in the BODY of a spent-free
                    # allowance and never in a header — because "your
                    # allowance is spent" without "and it resets in …" is the
                    # question every operator asks next.
                    reset = (f"; resets in {int(e.retry_after)}s"
                             if e.retry_after and e.retry_after > 0 else "")
                    _proxy("warn",
                           f"{dep.provider.name} refused {dep.group}/{dep.model_id} "
                           f"[{key.label}] — {cause}account entitlement "
                           f"({e.status}): {e.message}{reset}")
                elif status is not None:
                    _proxy("warn",
                           f"upstream {status} on {dep.group}/{dep.model_id} "
                           f"[{dep.provider.name}/{key.label}]: {cause}{e.message}")
                if deployment_scoped_failure(status, e.retry_after):
                    dep.record_fail(router.settings.allowed_fails,
                                    router.settings.cooldown_time)
                if not e.retryable:
                    # Non-retryable, but context-window errors should still
                    # try context_window_fallbacks (e.g. a model with a larger
                    # context window) before giving up.
                    if e.etype == "context_window_exceeded":
                        for fb in router.fallback_targets(group_name,
                                                          "context_window_fallbacks"):
                            if fb not in seen:
                                seen.add(fb)
                                queue.append(fb)
                        break  # let the while-loop process the fallback queue
                    raise
                fresh = any(d.available and id(d) not in tried_dep_ids for d in deps)
                if not fresh:
                    if entitlement_refusal(e):
                        # Wrap: the upstream refused on account/allowance
                        # grounds (a spent free allowance, no credit, a model
                        # the workspace may not use), so the same deployment
                        # answers the same way. Re-asking it spends the retry
                        # budget and the backoff sleeps to learn nothing, and
                        # the client's request dies of an upstream's billing
                        # state. Leave the group instead: the fallback queue
                        # below is where the operator's backup provider lives,
                        # and a request that lands there is served in the
                        # caller's own dialect (AUDIT #600).
                        _proxy("info",
                               f"'{group_name}' has no other deployment to try "
                               f"after an entitlement refusal — not retrying")
                        break
                    if attempt < router.settings.num_retries:
                        delay = _RETRY_BACKOFF.delay(attempt, e.retry_after)
                        # The sleep is worth taking only when something can be
                        # picked when it ends. With every key cooling past the
                        # backoff it merely delayed the error the request
                        # already had — by the 5 s cap for a refusal carrying a
                        # long Retry-After (AUDIT #628).
                        if _pickable_within(deps, delay,
                                            getattr(ctx, "est_tokens", 0)):
                            await asyncio.sleep(delay)
            except BaseException:
                # Cancellation (client gone) or an unexpected non-WiwiError
                # failure: refund the admission reservation so an aborted
                # request does not hold the deployment's rpm/tpm slot for the
                # window. A no-op when pricing already settled it, because
                # `release_slot` refunds estimated events only.
                _refund_deployment_slot(dep, ctx)
                raise
            else:
                return result
        if first_error is None:
            first_error = group_first_err or last_err
        # enqueue fallbacks for this group
        for fb in router.fallback_targets(group_name):
            if fb not in seen:
                seen.add(fb)
                queue.append(fb)
                _proxy("info",
                       f"failing over '{group_name}' to fallback group '{fb}'")
        # Context-window fallbacks: when the failure was a context-window
        # exceeded error, also enqueue groups from context_window_fallbacks
        # (e.g. a model with a larger context window).
        if last_err is not None and last_err.etype == "context_window_exceeded":
            for fb in router.fallback_targets(group_name, "context_window_fallbacks"):
                if fb not in seen:
                    seen.add(fb)
                    queue.append(fb)
                    _proxy("info",
                           f"context-window fallback for '{group_name}' -> '{fb}'")

    raise first_error or WiwiError(503, "service_unavailable", "no deployment could serve request")


def _status_of(e: WiwiError) -> int | None:
    return status_for_key_pool(e)


def deployment_scoped_failure(status: int | None,
                              retry_after: float | None) -> bool:
    """True when a failure must cool the DEPLOYMENT rather than the key.

    ``408``/``5xx``/``529`` are deployment faults. So is a ``429`` that states
    no ``Retry-After``: without a stated window the upstream is saying "this
    model is unavailable right now", not "this credential is over quota"
    (AUDIT #469). The credential stays in rotation, so sibling deployments that
    share it — the ``anonymous`` sentinel of the OpenCode free tier, in
    particular — keep serving instead of inheriting one model's outage.
    """
    if status is None:
        return False
    if status in (408, 500, 502, 503, 504, 529):
        return True
    return status == 429 and not (retry_after and retry_after > 0)


def _pickable_within(deps: list[Deployment], delay: float,
                     est_tokens: int = 0) -> bool:
    """True when a deployment in *deps* can be picked after *delay* seconds.

    Nothing is dispatched during a backoff, so availability only improves
    while it lasts (cooldowns and rpm/tpm windows expire; nothing new is
    marked): asking about its end answers for the whole window.
    """
    future = time.monotonic() + delay
    return any(d.admissible_at(future, est_tokens) for d in deps)


def entitlement_refusal(e: WiwiError) -> bool:
    """True when the upstream refused on account/allowance/policy grounds.

    wiwi renders these as ``permission_error`` and never as
    ``authentication_error``: the credential was accepted, and what was
    refused is the *allowance* (a spent OpenCode free allowance, no credit on
    the account), the *model* the workspace may not use, or the *address* the
    request left from. None of those changes on a retry of the same
    deployment, so the retry loop must not spend its budget re-asking it
    (AUDIT #600).

    A ``401 authentication_error`` is deliberately NOT one of these: the pool
    has just retired that key, and a sibling key of the same deployment may
    serve the request (AUDIT #597). So a credential failure still fails over
    to the next key, while an entitlement failure fails over to the next
    *group*.
    """
    return e.etype == "permission_error"


def _refund_deployment_slot(dep: Deployment, ctx: RequestContext) -> None:
    """Return an admitted-but-unpriced request's slot to *dep*.

    ``pick_deployment`` reserves the deployment's rpm/tpm slot at admission,
    but the request may never reach pricing: ``pick_key`` can find no live key,
    or ``call_one`` can fail before any usage is known. Without the refund a
    single failed attempt would hold the cap for the whole 60s window and
    refuse unrelated requests (the #70/#121 phantom-reservation class, one
    layer up). A request that *was* priced keeps its slot — ``release_slot``
    only refunds estimated reservations.
    """
    with contextlib.suppress(Exception):
        dep.release_slot(getattr(ctx, "request_id", ""))
