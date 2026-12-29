"""Shared recovery primitives: backoff, circuit breakers.

Used by the router retry loop, the Hermes auto-refresh service, and
the HealthHealer background service. Contracts only — no dialect or provider
branching (invariant: those live in wiwi/wire/ and wiwi/providers/). This
module must never import wiwi.router or wiwi.core.gateway: they import from
here, so the direction recovery -> router would create a cycle.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import math
import random
import time
from collections.abc import Callable, Hashable
from dataclasses import dataclass
from enum import Enum
from typing import Any

import httpx
import structlog

from wiwi.config import HealerSettings
from wiwi.ir import types as ir
from wiwi.providers.base import ProviderKeyRef, error_from_provider_status
from wiwi.providers.registry import (
    UNFRAMED_STREAM_PROVIDERS,
    fresh_adapter,
)
from wiwi.streaming.sse import LineSSEParser, split_sse_lines

log = structlog.get_logger("wiwi.recovery")


def _exp_backoff(base_s: float, exponent: int) -> float:
    """``base_s * 2**exponent`` without the int-to-float OverflowError.

    Attempt counts and failure streaks can grow far beyond the ~1024 exponent
    where Python's float conversion overflows. Once the result is unbounded,
    callers cap it anyway; returning infinity keeps the same capped result
    instead of raising on the retry/healing path.
    """
    try:
        return base_s * (2 ** max(0, exponent))
    except OverflowError:
        return float("inf") if base_s > 0 else float("-inf")


@dataclass(frozen=True)
class Backoff:
    """Exponential delay with jitter; honors upstream ``retry_after``.

    ``delay`` reproduces the router's historical inline math exactly:
    ``min(cap_s, max(retry_after or 0, base_s * 2**attempt)) + uniform(0, jitter_s)``
    — retry_after competes with the exponential floor and is capped.
    """

    base_s: float
    cap_s: float
    jitter_s: float = 0.0

    def delay(self, attempt: int, retry_after: float | None = None) -> float:
        exp = _exp_backoff(self.base_s, attempt)
        ra = retry_after if (retry_after is not None and retry_after > 0) else 0.0
        d = min(self.cap_s, max(ra, exp))
        if self.jitter_s > 0:
            d += random.uniform(0.0, self.jitter_s)
        return d


class CircuitBreaker:
    """Per-target failure streak with exponential backoff and a permanent-dead state.

    Replaces the ``{"streak": n, "until": t}`` dict idiom previously duplicated
    in the auto-refresh workers (streak >= 99 / until=inf meant permanently
    dead; that is ``mark_dead`` here). After a backoff window
    elapses the target is unblocked but its streak persists, so the next trip
    waits longer. Targets must be hashable.
    """

    def __init__(self, base_s: float, cap_s: float,
                 clock: Callable[[], float] = time.time) -> None:
        self._base = base_s
        self._cap = cap_s
        self._clock = clock
        self._streaks: dict[Hashable, int] = {}
        self._until: dict[Hashable, float] = {}
        self._dead: set[Hashable] = set()

    def trip(self, target: Hashable) -> None:
        streak = self._streaks.get(target, 0) + 1
        self._streaks[target] = streak
        window = min(self._cap, _exp_backoff(self._base, streak - 1))
        self._until[target] = self._clock() + window

    def clear(self, target: Hashable) -> None:
        self._streaks.pop(target, None)
        self._until.pop(target, None)
        self._dead.discard(target)

    def prune(self, valid: set[Hashable]) -> None:
        """Drop state for targets that no longer exist in the router."""
        for store in (self._streaks, self._until):
            for target in [t for t in store if t not in valid]:
                store.pop(target, None)
        self._dead.intersection_update(valid)

    def blocked(self, target: Hashable) -> bool:
        if target in self._dead:
            return True
        return self._clock() < self._until.get(target, 0.0)

    def dead(self, target: Hashable) -> bool:
        return target in self._dead

    def mark_dead(self, target: Hashable) -> None:
        self._dead.add(target)

    def streak(self, target: Hashable) -> int:
        return self._streaks.get(target, 0)


class ProbeVerdict(Enum):
    """Classification of a HealthHealer probe outcome (see specs/
    2026-09-08-recovery-healer-design.md, Part B verdict table)."""

    HEALTHY = "healthy"
    ALIVE_THROTTLED = "alive_throttled"
    CREDS_VALID_MODEL_BAD = "creds_valid_model_bad"
    CREDS_REJECTED = "creds_rejected"
    UNREACHABLE = "unreachable"


def probe_verdict(status: int | None, body: bytes | str | None = None,
                  allow_unframed: bool = False) -> ProbeVerdict:
    """Classify a probe HTTP outcome; ``status=None`` means transport failure.

    A 200 is only HEALTHY when its body is a real completion. An envelope
    provider may ride business errors on HTTP 200 as a ``{"code": N,
    "msg": …}`` envelope — a dead session would otherwise be declared
    healthy and restored into rotation (AUDIT #96).

    ``allow_unframed`` gates the lenient SSE parser used for envelope
    providers (OpenCode): without it an error envelope in the
    one-JSON-object-per-line shape is not classified as an error and the
    key is declared HEALTHY. Every other provider gets the strict parser
    (round 194), so a stray unframed line is never misread as a completion.
    """
    if status == 200:
        if _body_is_error_envelope(body, allow_unframed=allow_unframed):
            return ProbeVerdict.UNREACHABLE
        return ProbeVerdict.HEALTHY
    if status == 429:
        return ProbeVerdict.ALIVE_THROTTLED
    if status in (401, 403):
        return ProbeVerdict.CREDS_REJECTED
    if status in (400, 404):
        return ProbeVerdict.CREDS_VALID_MODEL_BAD
    return ProbeVerdict.UNREACHABLE


def _body_is_error_envelope(body: bytes | str | None,
                            allow_unframed: bool = False) -> bool:
    """True when a 200 probe body is an error, not a completion.

    Two families of shape count, because a provider riding a business error on
    HTTP 200 uses its own dialect's error object, not a shared envelope:

    * the ``{"code": <non-zero>, "msg": …}`` envelope some providers
      use for dead sessions / exhausted credit, and
    * the dialect error bodies an Anthropic- or OpenAI-shaped upstream returns —
      ``{"type": "error", "error": {...}}`` and ``{"error": {...}}``. Those
      decode into an *empty but successful* turn with no exception, so before
      AUDIT #269 the healer called such a key HEALTHY and restored it.

    A force-stream probe receives the envelope inside an SSE ``data:`` frame,
    so SSE payloads are parsed when the body is not a bare JSON object.

    Deliberately shape-based rather than adapter-based: ``probe_verdict`` is a
    pure classifier and the healer holds no adapter, and recognizing an error
    *object* cannot misfire on a bare ``{"error": null}``, which is not one.
    """
    if body is None:
        return False

    def is_error(data: object) -> bool:
        if not isinstance(data, dict):
            return False
        code = data.get("code")
        if isinstance(code, bool) or not isinstance(code, int):
            return False
        return code != 0

    def is_error_object(data: object) -> bool:
        """The Anthropic / OpenAI error-body shapes, by their own markers."""
        if not isinstance(data, dict):
            return False
        if data.get("type") == "error" and isinstance(data.get("error"), dict):
            return True
        err = data.get("error")
        if isinstance(err, dict) and err:
            # OpenAI's ``{"error": {"message": …, "type": …}}``. Require a
            # marker so a content body that merely carries an "error" key is
            # not misread.
            return any(k in err for k in ("message", "type", "code", "param"))
        return False

    def is_error_payload(payload: str) -> bool:
        try:
            data = json.loads(payload)
        except (ValueError, TypeError):
            return False
        return is_error(data) or is_error_object(data)

    try:
        data = json.loads(body)
    except (ValueError, TypeError):
        data = None
    if is_error(data) or is_error_object(data):
        return True

    # force_stream providers return SSE even for HTTP 200 business errors.
    # Parse complete frames (including multiline data and a final frame without
    # a trailing blank line) before classifying the response as healthy.
    # `allow_unframed`: envelope providers answer with one JSON object per
    # line rather than framed SSE, and an error envelope in that shape must
    # not be classified as a healthy probe (AUDIT #285). Gated on the
    # caller declaring it (round 194) — strict elsewhere.
    parser = LineSSEParser(allow_unframed=allow_unframed)
    text = body.decode("utf-8", errors="replace") if isinstance(body, bytes) else body
    # ``split_sse_lines``, not ``str.splitlines()``: the latter also splits on
    # U+2028/U+2029/U+0085, which are legal unescaped inside a JSON string, so a
    # probe frame carrying one was torn and its payload never parsed — an error
    # envelope in that shape would have been classified HEALTHY and a broken key
    # restored into rotation (AUDIT #566).
    for line in split_sse_lines(text):
        event = parser.feed_line(line)
        if event is not None and is_error_payload(event.data):
            return True
    event = parser.flush()
    return event is not None and is_error_payload(event.data)


def build_url(adapter, base_url: str, model_id: str, provider_type: str,
              stream: bool, key) -> str:
    """Resolve the upstream URL for a call, appending the credential for
    providers that need it in the querystring (Gemini) and honoring adapter-
    declared ``build_url_for_key``. Extracted
    verbatim from gateway._build_url so the healer and the gateway share one
    implementation; ``key`` is a ProviderKeyRef."""
    build = getattr(adapter, "build_url_for_key", None)
    if build is not None:
        return build(base_url, model_id, stream, key)
    url = adapter.build_url(base_url, model_id, stream)
    if provider_type == "gemini" and url.endswith(("?key=", "&key=")):
        url += key.secret
    return url


def parse_retry_after(value: str | None) -> float | None:
    """Parse an HTTP ``Retry-After`` header: delta-seconds or an HTTP-date
    (RFC 7231). Returns seconds from now (>= 0), or None when absent/garbage."""
    if not value:
        return None
    try:
        seconds = float(value)
    except ValueError:
        pass
    else:
        # Reject NaN/Infinity: a non-finite value is not a valid HTTP delay
        # and can make a cooldown never expire (`now >= inf` is always false).
        return max(0.0, seconds) if math.isfinite(seconds) else None
    # RFC 7231 also allows an HTTP-date (e.g. "Wed, 21 Oct 2026 07:28:00 GMT").
    # Parse it and compute seconds from now; clamp to >= 0.
    from email.utils import parsedate_to_datetime
    try:
        dt = parsedate_to_datetime(value)
        if dt is not None:
            return max(0.0, dt.timestamp() - time.time())
    except (TypeError, ValueError):
        pass
    return None


MODEL_BAD_DEAD_STREAK = 3  # consecutive creds-valid/model-bad probes before the
                           # escalation is logged as an error. The circuit keeps
                           # escalating its (capped) backoff rather than going
                           # permanently dead, so the deployment is re-probed
                           # once `probe_backoff_cap_s` elapses (AUDIT #537).
PROBE_MAX_TOKENS = 1
_PROBE_CONCURRENCY = 4


def _probe_request(stream: bool, model_id: str) -> ir.Request:
    """Minimal 1-token completion request; cheap on every provider.

    ``model_id`` should be the deployment's native model id. Note what it does
    *not* do: no adapter reads ``ir.Request.model`` for its wire body — each
    sets the body's model from ``encode_request``'s own ``model_id`` argument,
    which is what ``_probe`` passes. The field is therefore informational, and
    filling it correctly is consistency rather than a wire guarantee. (An
    earlier version of this docstring claimed a placeholder here reached the
    wire and caused 404/401 misclassification; that was wrong and is retracted
    in AUDIT #269.)
    """
    return ir.Request(
        model=model_id,
        messages=[ir.Message(role="user", parts=[ir.TextPart(text="ping")])],
        gen_params=ir.GenParams(max_tokens=PROBE_MAX_TOKENS),
        stream=stream,
    )


@dataclass
class _TargetState:
    streak: int = 0          # consecutive healthy probes
    last_probe: float = 0.0  # monotonic timestamp of last probe


class HealthHealer:
    """Background service that probes sick keys/deployments and restores them.

    A probe is one 1-token completion against a (deployment, key) pair built
    through the adapter seam (fresh_adapter -> encode_request -> build_url ->
    POST) on this service's own short-timeout httpx client — no RequestContext,
    no retries, no rate-limit or billing interaction, no client-request
    rewriting. Streaming-only upstreams (force_stream adapters: OpenCode)
    are probed with stream=True; HTTP 200 is the healthy signal in
    every case (the body is never decoded). A restore puts the target into
    probation; see the design spec for the verdict table. Lifecycle contract
    matches HermesAutoRefresh: start()/stop() around a named, cancellable task.
    """

    def __init__(self, router: Any, settings: HealerSettings,
                 log_proxy: Callable[..., None] | None = None) -> None:
        self._router = router
        self._s = settings
        self._log_proxy = log_proxy or (lambda *a, **k: None)
        self._stop = asyncio.Event()
        self._task: asyncio.Task | None = None
        self._client: httpx.AsyncClient | None = None
        self._circuits = {
            "key": CircuitBreaker(settings.probe_backoff_base_s,
                                  settings.probe_backoff_cap_s,
                                  clock=time.monotonic),
            "dep": CircuitBreaker(settings.probe_backoff_base_s,
                                  settings.probe_backoff_cap_s,
                                  clock=time.monotonic),
        }
        self._state: dict[tuple, _TargetState] = {}

    # -- lifecycle -----------------------------------------------------------

    def start(self) -> None:
        if not self._s.enabled:
            return
        if self._task is not None and not self._task.done():
            return
        self._stop.clear()
        self._task = asyncio.create_task(self._run(), name="health-healer")

    async def stop(self) -> None:
        self._stop.set()
        if self._task is not None:
            self._task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await self._task
            self._task = None
        if self._client is not None:
            await self._client.aclose()
            self._client = None

    async def _run(self) -> None:
        try:
            await asyncio.sleep(self._s.tick_s)  # settle at startup
            while not self._stop.is_set():
                try:
                    await self._sweep()
                except Exception:
                    log.exception("healer_sweep_error")
                with contextlib.suppress(TimeoutError):
                    await asyncio.wait_for(self._stop.wait(),
                                           timeout=self._s.tick_s)
        except asyncio.CancelledError:
            pass

    # -- sweep ---------------------------------------------------------------

    async def _sweep(self) -> int:
        """One probe pass over filtered candidates. Returns probes issued.

        Multiple sick keys of one provider each get their own probe against
        the same deployment, but only the first probe of a deployment in a
        sweep credits the deployment's restore streak (``credit_dep``), so a
        deployment heals over ``probes_to_restore`` sweeps, not probes.
        """
        batch = self._collect_pairs()[: self._s.max_probes_per_sweep]
        if not batch:
            return 0
        sem = asyncio.Semaphore(_PROBE_CONCURRENCY)
        credited: set[tuple[str, str, str]] = set()
        groups: dict[tuple[str, str, str], list[tuple]] = {}
        for dep, key in batch:
            did = (dep.group, dep.provider.name, dep.model_id)
            groups.setdefault(did, []).append((dep, key))

        async def run_group(did: tuple[str, str, str], pairs: list[tuple]):
            for dep, key in pairs:
                async with sem:
                    credit_dep = did not in credited
                    # Claim the deployment's restore credit only *as* the probe
                    # is attempted, and only if that probe actually reports
                    # back. If a sibling raised, the next pair in this group
                    # sees the credit released and can still restore the
                    # deployment on this sweep.
                    credited.add(did)
                    # One target's failure must not cost the others their probe.
                    # ``_probe`` builds the adapter, body, URL and headers
                    # outside its own ``try`` and catches only
                    # ``httpx.TransportError``, so an adapter that raises while
                    # encoding propagated out of the gather — aborting the
                    # whole batch and leaving every other sick target unprobed
                    # for that tick. Isolate per target; the sweep is
                    # best-effort by construction.
                    try:
                        await self._probe_pair(dep, key, credit_dep=credit_dep)
                    except asyncio.CancelledError:
                        raise
                    except Exception as e:  # noqa: BLE001 — see comment above
                        # Give the credit back: this probe told us nothing, so
                        # the deployment must still be creditable by a sibling.
                        credited.discard(did)
                        log.warning("healer_probe_error",
                                    deployment=f"{did[0]}/{did[2]}",
                                    provider=did[1], key=key.label,
                                    error=type(e).__name__, detail=str(e)[:200])

        await asyncio.gather(
            *(run_group(did, pairs) for did, pairs in groups.items()))
        return len(batch)

    def _collect_pairs(self) -> list[tuple]:
        """(deployment, key) pairs for every sick key and cooled deployment.

        Sick keys pair with the provider's first deployment; cooled
        deployments pair with the provider's first available key. Circuit/
        interval filters drop candidates that must not be probed yet. Reads
        router state live so admin mutations are picked up each sweep.
        """
        now = time.monotonic()
        all_deps = [d for deps in self._router.groups.values() for d in deps]
        deps_by_provider: dict[str, list] = {}
        for d in all_deps:
            deps_by_provider.setdefault(d.provider.name, []).append(d)
        # Admin mutations can remove keys/deployments; drop their circuit and
        # streak state so it does not accumulate for the process lifetime.
        valid_keys = {
            (pname, k.label)
            for pname, acct in self._router.providers.items()
            for k in acct.keys
        }
        valid_deps = {
            (d.group, d.provider.name, d.model_id) for d in all_deps
        }
        self._circuits["key"].prune(valid_keys)
        self._circuits["dep"].prune(valid_deps)
        for state_key in list(self._state):
            kind, ident = state_key
            if ((kind == "key" and ident not in valid_keys)
                    or (kind == "dep" and ident not in valid_deps)):
                self._state.pop(state_key, None)
        pairs: list[tuple] = []
        seen: set[tuple[str, str, str]] = set()

        def ok(kind: str, ident: tuple) -> bool:
            if self._circuits[kind].blocked(ident):
                return False
            st = self._state.get((kind, ident))
            return st is None or now - st.last_probe >= self._s.min_probe_interval_s

        for pname, pdeps in deps_by_provider.items():
            acct = self._router.providers.get(pname)
            if acct is None or not pdeps:
                continue
            for k in acct.keys:
                if not k.enabled:
                    continue  # admin-disabled: never probed, never restored
                if k.status not in ("cooling", "invalid"):
                    continue
                if k.status == "cooling" and now >= k.cooldown_until:
                    continue  # recover() handles natural expiry
                if not ok("key", (pname, k.label)):
                    continue
                ident = (pdeps[0].group, pname, k.label)
                if ident in seen:
                    continue
                seen.add(ident)
                pairs.append((pdeps[0], k))

        for dep in all_deps:
            if not (now < dep.cooldown_until):
                continue
            key = next((k for k in dep.provider.keys if k.available), None)
            if key is None:
                continue
            if not ok("dep", (dep.group, dep.provider.name, dep.model_id)):
                continue
            ident = (dep.group, dep.provider.name, key.label)
            if ident in seen:
                continue
            seen.add(ident)
            pairs.append((dep, key))
        return pairs

    # -- probe + verdict -----------------------------------------------------

    async def _probe_pair(self, dep, key, credit_dep: bool = True) -> None:
        """Probe one (deployment, key) pair and apply the verdict to both."""
        verdict, detail, retry_after = await self._probe(dep, key)
        now = time.monotonic()
        kid = (dep.provider.name, key.label)
        did = (dep.group, dep.provider.name, dep.model_id)
        kst = self._state.setdefault(("key", kid), _TargetState())
        dst = self._state.setdefault(("dep", did), _TargetState())
        kst.last_probe = dst.last_probe = now

        if verdict is ProbeVerdict.ALIVE_THROTTLED:
            # Alive but exhausted: extend the key's cooling per retry_after.
            # Never counts as a probe failure — streaks and circuits untouched.
            self._extend_cooling(key, retry_after)
            log.info("healer_probe_throttled", provider=dep.provider.name,
                     key=key.label, group=dep.group, retry_after=retry_after)
            return

        if verdict is ProbeVerdict.HEALTHY:
            kst.streak += 1
            if now < dep.cooldown_until:
                if credit_dep:
                    dst.streak += 1
            else:
                # A healthy probe while the deployment is NOT cooling must not
                # carry a restore streak into a future cooldown; otherwise a
                # newly cooled deployment would restore on its first probe.
                dst.streak = 0
            log.info("healer_probe_ok", provider=dep.provider.name,
                     key=key.label, group=dep.group,
                     key_streak=kst.streak, dep_streak=dst.streak)
            self._maybe_restore_key(dep, key, kst)
            if (dst.streak >= self._s.probes_to_restore
                    and now < dep.cooldown_until):
                dep.mark_recovered()
                self._circuits["dep"].clear(did)
                dst.streak = 0
                self._announce(f"healer restored deployment"
                               f" '{dep.group}/{dep.model_id}' (probation)")
            return

        if verdict is not ProbeVerdict.CREDS_VALID_MODEL_BAD:
            # CREDS_REJECTED / UNREACHABLE: streaks reset.
            kst.streak = 0
        if credit_dep or now >= dep.cooldown_until:
            dst.streak = 0

        if verdict is ProbeVerdict.CREDS_REJECTED:
            self._circuits["key"].trip(kid)
            log.warning("healer_probe_creds_rejected",
                        provider=dep.provider.name, key=key.label,
                        detail=detail)
        elif verdict is ProbeVerdict.CREDS_VALID_MODEL_BAD:
            # Creds were *not rejected*, but the probe never completed a
            # generation, so it proves nothing about whether the key can serve
            # traffic. Growing the key's restore streak here restored keys that
            # were never exercised (AUDIT #97); reset it instead. The
            # deployment still escalates.
            kst.streak = 0
            if credit_dep:
                self._circuits["dep"].trip(did)
                streak = self._circuits["dep"].streak(did)
                if streak >= MODEL_BAD_DEAD_STREAK:
                    # This used to `mark_dead`, which ``blocked()`` honours
                    # forever and nothing clears: ``_collect_pairs`` then
                    # filtered the deployment out of every later sweep, so three
                    # 400/404 probes — including a 400 caused by the probe's own
                    # shape — retired it from healing for the life of the
                    # process (AUDIT #537). Keep escalating the circuit instead:
                    # its backoff caps at ``probe_backoff_cap_s``, so a model
                    # that comes back is probed again within that window and the
                    # deployment heals through the normal restore path.
                    log.error("healer_deployment_model_bad",
                              provider=dep.provider.name, group=dep.group,
                              model=dep.model_id, detail=detail, streak=streak)
                    return
                log.warning("healer_probe_model_bad",
                            provider=dep.provider.name, key=key.label,
                            group=dep.group, detail=detail)
        else:  # UNREACHABLE
            if credit_dep:
                self._circuits["dep"].trip(did)
            log.warning("healer_probe_fail", provider=dep.provider.name,
                        key=key.label, group=dep.group, detail=detail)

    def _maybe_restore_key(self, dep, key, kst: _TargetState) -> None:
        if kst.streak < self._s.probes_to_restore:
            return
        if key.status not in ("cooling", "invalid"):
            return  # already serving (e.g. probation): nothing to restore
        key.mark_recovered()
        self._circuits["key"].clear((dep.provider.name, key.label))
        kst.streak = 0
        self._announce(f"healer restored key '{key.label}' on provider"
                       f" '{dep.provider.name}' (probation)")

    @staticmethod
    def _extend_cooling(key, retry_after: float | None) -> None:
        """Keep/extend a cooling window per upstream retry_after (never
        shortens the remaining window; caps at 300s)."""
        now = time.monotonic()
        remaining = max(0.0, key.cooldown_until - now)
        window = max(remaining, min(max(retry_after or 30.0, 1.0), 300.0))
        key.mark_cooling(window)

    async def _probe(self, dep, key) -> tuple[ProbeVerdict, str, float | None]:
        """One 1-token completion. Returns (verdict, detail, retry_after)."""
        if self._client is None:
            self._client = httpx.AsyncClient(
                timeout=httpx.Timeout(self._s.probe_timeout_s, connect=5.0))
        adapter = fresh_adapter(dep.provider.provider_type)
        stream = bool(getattr(adapter, "force_stream", False))
        key_ref = ProviderKeyRef(label=key.label, secret=key.secret)
        params: dict[str, Any] = {"max_tokens": PROBE_MAX_TOKENS,
                                  "extra_body": {}, "drop_params": True,
                                  "provider_type": dep.provider.provider_type}
        body = adapter.encode_request(_probe_request(stream, dep.model_id),
                                      dep.model_id, params)
        url = build_url(adapter, dep.provider.base_url, dep.model_id,
                        dep.provider.provider_type, stream, key_ref)
        headers = {**adapter.headers(key_ref), **dep.provider.extra_headers,
                   **dep.extra_headers}
        try:
            resp = await self._client.post(url, json=body, headers=headers)
        except httpx.TransportError as e:
            return ProbeVerdict.UNREACHABLE, type(e).__name__, None
        if resp.status_code == 200:
            verdict = probe_verdict(
                resp.status_code, resp.content,
                allow_unframed=dep.provider.provider_type
                in UNFRAMED_STREAM_PROVIDERS)
            if verdict is ProbeVerdict.HEALTHY:
                return ProbeVerdict.HEALTHY, "", None
            # A 200 whose body is a business-error envelope (dead session):
            # surface it as unreachable rather than healthy (AUDIT #96).
            return verdict, "error envelope in 200 body", None
        err = error_from_provider_status(resp.status_code, resp.text,
                                         dep.provider.name)
        ra = parse_retry_after(resp.headers.get("retry-after"))
        # The healer's verdict detail is what an operator reads when a provider
        # looks unhealthy, so it must name the vendor's own refusal, not just the
        # status: "FreeTierError" and "CreditsError" are both 403 and want
        # opposite fixes. See docs/UPSTREAM_DIAGNOSIS.md.
        detail = f"retry_after={ra}" if ra is not None else err.message
        if err.upstream_type:
            detail = f"{err.upstream_type}: {detail}"
        return probe_verdict(resp.status_code, resp.content), detail, ra

    def _announce(self, message: str) -> None:
        log.info("healer_restored", message=message)
        try:
            self._log_proxy("info", message)
        except Exception as e:  # noqa: BLE001 — announce is best-effort
            log.debug("healer_announce_failed", err=str(e))
