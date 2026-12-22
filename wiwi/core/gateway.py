"""Gateway engine: executes one IR request through router -> adapter -> httpx,
pumping IR deltas to the caller's wire encoder. Surface-agnostic."""

from __future__ import annotations

import asyncio
import contextlib
import time
from collections.abc import AsyncIterator
from typing import Any

import httpx
import orjson
import structlog

from wiwi.core.context import RequestContext, context_of
from wiwi.core.recovery import build_url, parse_retry_after
from wiwi.core.telemetry import tracer
from wiwi.cost.pricing import (
    CostEngine,
    estimate_media_tokens,
    estimate_tokens_async,
)
from wiwi.ir import types as ir
from wiwi.logging_core.events import LogEvent
from wiwi.providers.base import (
    ProviderKeyRef,
    WiwiError,
    _scrub_credentials,
    error_from_provider_status,
    status_for_key_pool,
    take_adapter_warnings,
)
from wiwi.providers.registry import fresh_adapter, speaks_messages
from wiwi.router.router import (
    Deployment,
    Router,
    deployment_scoped_failure,
    execute_with_retries,
)
from wiwi.streaming import deltas as dl
from wiwi.streaming.coalesce import DeltaCoalescer
from wiwi.streaming.loopdetect import LoopDetector
from wiwi.streaming.resume import (
    StreamTape,
    build_continuation_messages,
    fold_thinking_parts,
)
from wiwi.streaming.sse import LineSSEParser, SSEEvent, iter_sse_lines
from wiwi.streaming.validation import MAX_TOOL_ARGS_BYTES, validate_tool_args

log = structlog.get_logger(__name__)


def _flag(ctx: RequestContext, msg: str) -> None:
    """Record an advisory tool-args violation on the request context."""
    ctx.metadata.setdefault("tool_args_violations", []).append(msg)


def _record_translation_warnings(ctx: RequestContext, adapter: Any) -> None:
    """Move an adapter's advisory translation warnings onto the request ctx.

    A construct the caller asked for but this provider cannot honour (Gemini's
    missing ``disable_parallel_tool_use``, its lack of ``strict``) is logged by
    the adapter, which operators see but the CALLER does not. Draining them
    here puts them where the response can surface them, so an agent that
    serializes tool calls for correctness learns its constraint was dropped
    instead of silently getting concurrency it forbade.
    """
    for msg in take_adapter_warnings(adapter):
        ctx.metadata.setdefault("translation_warnings", []).append(msg)


def _error_message_for_log(err: Any) -> str:
    """The caller-visible error message for the request log, credential-scrubbed.

    ``WiwiError.message`` is what the client received, but it is assembled from
    the provider's error body and can quote the rejected key verbatim — and the
    request log is shown to every admin (and mirrored into backups), so it gets
    the same ``_scrub_credentials`` treatment the response path applies before
    the caller ever sees it. Bounded so a pathological upstream body cannot
    balloon the log row.
    """
    if not isinstance(err, WiwiError) or not err.message:
        return ""
    return _scrub_credentials(str(err.message))[:2000]


#: Providers whose upstream answers a "streaming" request with one whole
#: JSON object per line rather than framed SSE (``data:`` / ``event:``
#: framing). The gateway's SSE parser needs ``allow_unframed`` to see
#: those lines; every other provider is parsed strictly so a stray
#: unframed JSON line (relay pretty-print, an error envelope without
#: ``data:``) is dropped before it can reach ``decode_stream_event``
#: (round 194). Keep this in step with the ``allow_unframed`` comment at
#: the two parser construction sites.
#:
#: ``opencode`` (Zen) is here too, but for the other reason: it is a
#: ``force_stream`` provider whose chat route can answer a non-streaming
#: caller with a *bare JSON completion body* (the respx-mocked 200 in the
#: round-29 tests is exactly that shape, and the Zen free tier has been
#: seen to do the same in production). The strict parser would drop the
#: whole body, and the gateway would report "upstream stream ended
#: without completion" on a healthy turn (round 194 follow-up).
_UNFRAMED_STREAM_PROVIDERS = frozenset({"cline", "opencode"})


def _allow_unframed_for(provider_type: str) -> bool:
    """Whether the SSE parser for *provider_type* must accept unframed lines."""
    return provider_type in _UNFRAMED_STREAM_PROVIDERS

#: ``force_stream`` providers the recovery probe must parse leniently: the
#: same envelope/bare-JSON shapes the gateway pump accepts, or a business
#: error riding on HTTP 200 in that shape is classified HEALTHY and a dead
#: key is restored into rotation. ``opencode`` joins for the same bare-JSON
#: reason as above (round 194 follow-up).
_UNFRAMED_PROBE_PROVIDERS = _UNFRAMED_STREAM_PROVIDERS


def _speaks_messages(dep: Deployment) -> bool:
    """True when this deployment's upstream accepts Anthropic Messages headers.

    ``anthropic`` obviously does. ``opencode`` (Zen) is multi-protocol and
    routes ``claude-*`` models to a genuine Messages endpoint, so it needs the
    caller's ``anthropic-beta`` just as much — an equality test on
    ``provider_type`` silently dropped it there (AUDIT #158). Asked through the
    adapter contract (``providers.registry.speaks_messages``, AUDIT #630):
    ``core/`` must not import a concrete adapter, and the per-model route
    table is the opencode adapter's own knowledge.
    """
    return speaks_messages(dep.provider.provider_type, dep.model_id)


def prompt_includes_cached(dep: Deployment) -> bool:
    """True when ``usage.prompt_tokens`` already *includes* the cached count.

    This decides whether pricing subtracts ``cached`` from ``prompt``. It must
    be derived from the **wire shape of the usage**, not the provider type: an
    ``opencode`` deployment serving a ``claude-*`` model speaks Anthropic
    Messages, so its ``input_tokens`` *excludes* cache reads. Keying on
    ``provider_type != "anthropic"`` took the OpenAI branch there, computed
    ``uncached = prompt - cached``, and billed the fresh-input term at $0
    whenever ``cache_read > input_tokens`` — the normal state of a long Claude
    Code session (AUDIT #227). AUDIT #9 fixed exactly this for
    ``provider_type == "anthropic"``; the discriminator was simply too narrow.
    """
    return not _speaks_messages(dep)


def _attempt_span(dep: Deployment, ctx: RequestContext) -> Any:
    """Start a client span for one upstream attempt, parented on the request.

    Returned from :meth:`Gateway._headers` rather than opened around the HTTP
    call: ``_headers`` runs for every attempt on every path (non-streaming,
    streaming, and the 401-refresh retry) and already receives both ``dep`` and
    ``ctx``, so hanging the span there covers all of them with one line each
    instead of restructuring four try blocks.

    Parented explicitly through ``ctx.span``: the streaming pump runs in a task,
    whose context is captured at creation, so it cannot be relied on to inherit
    the request span. The retry loop runs in this task's own context, where
    nothing is current either (the request span is opened with ``start_span``).

    Returns None when tracing is off, which ``tracer.propagation_headers`` and
    :func:`_end_attempt_span` both treat as "nothing to do".
    """
    span = tracer.open("wiwi.upstream", kind="client", context=context_of(ctx.span),
                       **{"wiwi.deployment": f"{dep.group}/{dep.model_id}",
                          "wiwi.provider": dep.provider.provider_type,
                          "wiwi.attempt": len(ctx.attempts) + 1})
    ctx.attempt_span = span
    return span


def _end_attempt_span(span: Any, ctx: RequestContext, before: int) -> None:
    """End an attempt span with the outcome the attempt just recorded.

    The outcome is read back from ``ctx.attempts`` rather than tracked
    separately: every exit from an attempt appends an ``AttemptRecord`` (with
    its status and latency) as its first side effect, so the record this call
    finds is exactly this attempt's result — including the 401-refresh path,
    which appends ``ok_after_refresh`` or ``http_401``. When nothing was
    appended the attempt is still in flight or an unexpected exception escaped;
    the span then closes without those attributes rather than lying about them.
    """
    ctx.attempt_span = None
    if span is None:
        return
    record = ctx.attempts[before] if len(ctx.attempts) > before else None
    # A failed attempt must export as ERROR, not just carry a status string:
    # collectors filter on span status, so an ``http_500``/``TimeoutException``
    # recorded only as an attribute left the error rate at zero. The record's
    # status is either ``"ok"``/``"ok_after_refresh"`` or the failure's short
    # name, so anything else means this attempt did not succeed.
    ok = record.status in ("ok", "ok_after_refresh") if record else True
    tracer.close(span, status=None if ok else 500, **{
        "wiwi.attempt_status": record.status if record else None,
        "wiwi.latency_ms": record.latency_ms if record else None})


def _log_upstream_refusal(err: WiwiError, dep: Deployment) -> None:
    """Log *why the vendor refused*, not only how wiwi rendered it.

    The attempt line above says ``http_403`` and nothing else, which is the
    whole reason an OpenCode Zen request-shape refusal read as a billing problem:
    wiwi renders ``FreeTierError`` as ``402 … requires billing``, and without the
    vendor's own label in the log the two are indistinguishable from the outside.

    One debug line here turns "the provider is refusing" into a starting point:
    ``FreeTierError`` → shape or entitlement; ``CreditsError`` → account;
    ``Invalid credential`` → key; ``RegionError`` → geography. See
    ``docs/UPSTREAM_DIAGNOSIS.md``.
    """
    log.debug("upstream_refused",
              provider=dep.provider.name, model=dep.model_id,
              status=err.status, wiwi_etype=err.etype,
              upstream_type=err.upstream_type or "-",
              retryable=err.retryable)


def _log_attempt(router: Router, ctx: RequestContext, dep: Deployment,
                 key: ProviderKeyRef, status: str, latency_ms: int) -> None:
    """Emit a proxy-log line naming the provider and pool key that served an
    attempt, success included.

    The request log (and the admin UI reading it) already carries
    ``provider_key_label`` plus the per-attempt ``key``, but the live proxy
    stream only spoke up on failure — so a healthy round-robin gave no
    visible evidence of which key served a request. Same reason the failing
    paths already print ``[provider/key]``.
    """
    router.log_proxy(
        "info",
        f"{'ok' if status == 'ok' else status} on {dep.group}/{dep.model_id} "
        f"[{dep.provider.name}/{key.label}] "
        f"in {latency_ms}ms",
        ctx.request_id,
    )


def _retry_failure_error(status: int, body: str, headers: Any,
                         dep: Deployment) -> WiwiError:
    """The error to surface when a post-refresh retry *also* failed.

    Built from the **retry's** status, body and ``Retry-After`` — never the
    stale 401 that triggered the refresh. That 401 describes a token the
    rotation just replaced, so reporting it told the caller to re-authenticate
    for a credential that is already good, and charged the freshly-rotated key
    with a *credential* failure (``status_for_key_pool`` maps 401 to the key
    pool, and three of those retire a key — AUDIT #69). The stream pump has
    always done this inline; both non-streaming arms share this construction so
    the three paths cannot drift again (AUDIT #533).
    """
    err = error_from_provider_status(status, body, dep.provider.name)
    _log_upstream_refusal(err, dep)
    ra = _parse_retry_after(headers.get("retry-after"))
    if ra is not None:
        err.retry_after = ra
    return err


def _decode_response_guarded(adapter, status_code: int, content: bytes,
                             provider_name: str):
    """Decode a 200 body, converting any decode failure into a retryable 502.

    ``adapter.decode_response`` runs outside the transport try/except: a
    provider that returns 200 with a non-JSON body (Cloudflare HTML
    interstitial, truncated payload) or a wrong-shaped one (array, ``null``)
    raises ``JSONDecodeError``/``AttributeError``/``TypeError`` — none of which
    are ``WiwiError``, so ``execute_with_retries`` (which only catches
    ``WiwiError``) never retries, never fails over, and never cools the key
    (AUDIT #92). Normalize it into a retryable ``WiwiError`` so the router's
    existing failover machinery handles a bad body exactly like a bad status.
    """
    try:
        return adapter.decode_response(status_code, content)
    except WiwiError:
        raise
    except Exception as e:
        raise WiwiError(
            502, "api_error",
            f"upstream {provider_name} returned an undecodable 200 response: "
            f"{type(e).__name__}",
            retryable=True,
        ) from e


# How long the consumer waits, after setting `ctx.cancel`, for the pump to
# notice the flag and release the upstream connection itself before falling
# back to cancelling it. Long enough to cover a socket teardown, short enough
# that a client disconnect is not held up. When the pump is configured to drain
# remaining content for `stream_grace_drain_s`, the wait must cover that drain
# or the configured grace is silently truncated (AUDIT #99).
_PUMP_CANCEL_GRACE_S = 1.0

# Bound on a pump's `queue.put` when the consumer's queue is genuinely full.
# The terminal frame must reach the client: `put_nowait` is tried first (it is
# the only form that cannot hang), and this only covers the case where the
# consumer is so far behind that the 4096-slot queue has no room. Dropping the
# terminal frame there would hang the client exactly as an unguarded handler
# does (AUDIT #211).
_QUEUE_PUT_TIMEOUT_S = 5.0


def _is_terminal_delta(d: dl.IRStreamDelta) -> bool:
    """True for a frame that ends the stream and must never be dropped.

    ``StreamEnd``/``StreamError`` are the two legal terminals; ``Finish`` is
    not terminal on its own but is the point after which the consumer has a
    stop reason to report, so it is queued with the same guarantee (AUDIT #277).
    """
    return isinstance(d, (dl.Finish, dl.StreamEnd, dl.StreamError))


def _reserve_terminal_slot(queue: asyncio.Queue) -> None:
    """Keep one free slot so a terminal frame can always be enqueued.

    ``_put_frame`` guarantees a terminal frame reaches the consumer, and this
    is the other half of that guarantee: whenever the consumer takes something
    off the queue, if the queue has again grown to its full capacity the
    producer is one put behind — drop one queued content frame so the terminal
    slot stays open (AUDIT #277). Called by the consumer, so it can never race
    the producer's own ``put_nowait`` in a way that matters: worst case the
    reserve is a no-op for one iteration.

    Operates on the ``QueueFull`` boundary only; below capacity nothing is
    dropped, so the fast path is a single ``full()`` check.
    """
    if not queue.full():
        return
    try:
        queue.get_nowait()  # a content frame the consumer is not keeping up with
    except asyncio.QueueEmpty:  # pragma: no cover — full() implies non-empty
        return


def pump_cancel_grace(grace_drain_s: float) -> float:
    """Cancel grace for the stream consumer: at least 1 s, and never shorter
    than the configured grace drain."""
    return max(_PUMP_CANCEL_GRACE_S, float(grace_drain_s or 0.0))


def _fmt_secs(seconds: float) -> str:
    """Render a duration for an operator-facing message.

    ``f"{30.0:.0f}"`` reads fine but ``f"{0.5:.0f}"`` is ``"0"``, so a
    sub-second watchdog reported itself as ``upstream idle >0s`` — a message
    that names no duration at all. Whole seconds stay integral (the common
    case, and what operators grep for); anything else keeps one decimal.
    """
    return f"{seconds:.0f}" if seconds >= 10 else f"{seconds:.1f}"


def _transport_message(e: Exception) -> str:
    """A non-empty, useful message for an httpx transport failure.

    httpx maps its httpcore exceptions with ``mapped_exc(str(exc))``, and
    httpcore raises its timeouts with no arguments — so ``str(e)`` is ``""`` for
    exactly the failures this message exists to explain. Both stream arms passed
    that through, so a client whose upstream timed out mid-stream received a
    ``StreamError`` with a *blank* message: indistinguishable from a gateway bug,
    and useless in a log (AUDIT #356).

    There is no ``.message`` attribute to fall back to — httpx keeps the text in
    ``args`` — so a blank one is described from the class name instead, which at
    least says *what kind* of transport failure occurred.
    """
    detail = str(e).strip()
    return f"upstream {type(e).__name__}" + (f": {detail}" if detail else "")


def stream_read_timeout(dep: Deployment, watchdog_s: float) -> Any:
    """httpx timeout for a *streamed* upstream body.

    A scalar timeout makes httpx apply the same value to the **read** timeout,
    so the provider's blanket request deadline pre-empted the gateway's own
    no-progress watchdog: a stream that legitimately went quiet for longer than
    that deadline was killed by httpx, and ``httpx.ReadTimeout`` carries no
    message of its own (``str(e) == ""``), so the client received an
    unexplained blank ``StreamError`` instead of the watchdog's own retryable
    one — and, because the fault arrived mid-stream, no failover (AUDIT #356).

    The watchdog is the single authority for "no progress" on these arms, so
    the read timeout is lifted here. connect/write/pool keep the configured
    value; that part is what a scalar was actually good for. A non-positive
    watchdog disables the authority, so the configured read deadline is kept
    rather than leaving the body unbounded.
    """
    base = float(dep.timeout or dep.provider.timeout_s or 0.0) or None
    if watchdog_s <= 0:
        return base
    return httpx.Timeout(connect=base, read=None, write=base, pool=base)


def merge_resume_context(origin: RequestContext,
                         resumed: RequestContext | None) -> None:
    """Fold a resumed stream's usage/cost back into the originating context.

    ``_attempt_resume`` runs the continuation on a fresh ``RequestContext``
    (its ``ir_req`` differs), and the pump prices into that context. Without
    this the resumed tokens are never charged and the originating request's
    log reports only the pre-failure usage (AUDIT #106). Usage is summed
    (the first attempt's tokens + the resumed attempt's tokens) and cost
    accumulated, so a mid-stream failover is billed for everything the client
    received.
    """
    if resumed is None:
        return
    # The fallback's attempt record lands on the resumed context. Without
    # folding it in, a request served by two upstreams logs an empty
    # attempts[] (AUDIT #360). Appended after the origin's own records, so
    # insertion order is already chronological.
    origin.attempts.extend(getattr(resumed, "attempts", None) or [])
    ru = getattr(resumed, "usage", None)
    if ru is not None:
        ou = getattr(origin, "usage", None)
        if ou is None:
            origin.usage = ru
        else:
            ou.prompt_tokens += ru.prompt_tokens
            ou.completion_tokens += ru.completion_tokens
            ou.cached_tokens += ru.cached_tokens
            ou.reasoning_tokens += ru.reasoning_tokens
            ou.cache_creation_tokens += ru.cache_creation_tokens
            # A merged total that includes ANY estimated tokens is itself an
            # estimate — leaving the flag off would present the sum as
            # provider-reported (AUDIT #131).
            ou.estimated = ou.estimated or ru.estimated
    origin.cost = float(getattr(origin, "cost", 0.0) or 0.0) + \
        float(getattr(resumed, "cost", 0.0) or 0.0)
    # ``cache_hit`` is a property of the request, not of one attempt: the
    # resumed attempt's ``_price_stream`` sets it from its own cached tokens,
    # and the usage merged above already includes those tokens. Leaving the
    # origin's flag alone made ``wiwi_prompt_cache_hits_total`` undercount a
    # failover whose second attempt read the provider's prompt cache. OR, never
    # overwrite: a hit on either attempt means the client's prompt was cached.
    origin.cache_hit = bool(getattr(origin, "cache_hit", False)
                            or getattr(resumed, "cache_hit", False))
    # The encoder reports the stream usage from `_stream_usage`; sum the
    # resumed attempt's UsageFinal into it. Assigning it wholesale showed the
    # client only the last attempt's tokens while `cost`/`usage` above billed
    # every attempt, so with `stream_resume_max_retries > 1` the usage block
    # and the spend disagreed (AUDIT_REPORT M5).
    su = getattr(resumed, "_stream_usage", None)
    if su is not None:
        ou_su = getattr(origin, "_stream_usage", None)
        if ou_su is None:
            origin._stream_usage = su  # type: ignore[attr-defined]
        else:
            origin._stream_usage = dl.UsageFinal(  # type: ignore[attr-defined]
                prompt=ou_su.prompt + su.prompt,
                cached=ou_su.cached + su.cached,
                reasoning=ou_su.reasoning + su.reasoning,
                output=ou_su.output + su.output,
                cache_creation=ou_su.cache_creation + su.cache_creation,
                # Same OR-ing as `origin.usage` above: a sum containing any
                # estimated tokens is itself an estimate (AUDIT #131).
                estimated=ou_su.estimated or su.estimated,
                cost=ou_su.cost + su.cost,
                # Same convention rides the merged total: the originating
                # attempt's record wins, falling back to the resumed one when
                # only it spoke. Both normally come from the same deployment
                # wire, so a disagreement is already a bug worth keeping
                # visible rather than averaging.
                cached_in_prompt=(ou_su.cached_in_prompt
                                  if ou_su.cached_in_prompt is not None
                                  else su.cached_in_prompt),
            )
    # Advisory channels are per-REQUEST, not per-attempt: a resumed attempt
    # that dropped a construct the caller asked for must still say so, and the
    # only readers (`build_log_event`, the `x-wiwi-*` response headers) look at
    # the originating context. Without this, a mid-stream failover silently
    # swallowed the warnings of the attempt that served the client — the exact
    # "the caller learns nothing" shape AUDIT #498 fixed for the primary path
    # (AUDIT #535). Deduped, because both attempts usually translate the same
    # request and would otherwise repeat every message.
    resumed_meta = getattr(resumed, "metadata", None) or {}
    for key in ("translation_warnings", "tool_args_violations"):
        extra = resumed_meta.get(key)
        if not isinstance(extra, list) or not extra:
            continue
        bucket = origin.metadata.setdefault(key, [])
        for msg in extra:
            if msg not in bucket:
                bucket.append(msg)
    # Dollars saved by prompt caching are a per-attempt figure and the log
    # reports one total, so they add. (`unpriced_model` needs no merge: pricing
    # logs it per attempt and the caller's surface is a response header, so
    # nothing reads it off the context — AUDIT #536.)
    resumed_savings = resumed_meta.get("cache_savings")
    if isinstance(resumed_savings, (int, float)) and resumed_savings:
        origin.metadata["cache_savings"] = (
            float(origin.metadata.get("cache_savings") or 0.0)
            + float(resumed_savings))


def accumulated_stream_usage(ctx: RequestContext) -> dl.UsageFinal | None:
    """The usage block the client should be sent for *ctx*, resumed attempts
    included — or ``None`` when nothing has been priced yet.

    The client-visible half of AUDIT #106. ``merge_resume_context`` reconciles
    the resume *after* the pump finished, which is too late for the usage frame
    already yielded to the encoder: the client was told the last attempt's
    tokens while the spend log billed every attempt. Reconstructing the total
    from the context instead — the originating attempt priced into ``ctx.usage``
    and each resumed attempt into its own ``usage`` — lets ``stream`` emit one
    correct ``UsageFinal`` in place of the raw per-attempt one.

    ``ctx.usage`` is set by ``_price_stream`` from the same ``UsageFinal`` the
    encoder was handed, so it is the right source for the originating attempt;
    the sum is the same arithmetic ``merge_resume_context`` applies.
    """
    total: dl.UsageFinal | None = None
    pending = getattr(ctx, "_pending_resume_ctxs", None) or []
    for source in (ctx, *pending):
        u = getattr(source, "usage", None)
        if u is None:
            continue
        if total is None:
            total = dl.UsageFinal(
                prompt=u.prompt_tokens, cached=u.cached_tokens,
                reasoning=u.reasoning_tokens, output=u.completion_tokens,
                cache_creation=u.cache_creation_tokens, estimated=u.estimated,
                cost=getattr(source, "cost", 0.0) or 0.0,
                cached_in_prompt=u.cached_in_prompt)
        else:
            total = dl.UsageFinal(
                prompt=total.prompt + u.prompt_tokens,
                cached=total.cached + u.cached_tokens,
                reasoning=total.reasoning + u.reasoning_tokens,
                output=total.output + u.completion_tokens,
                cache_creation=total.cache_creation + u.cache_creation_tokens,
                # Same rule as `merge_resume_context`: a total containing any
                # estimated tokens is itself an estimate (AUDIT #131).
                estimated=total.estimated or u.estimated,
                # And the summed cost, for the same reason as the tokens: the
                # frame replaces the per-attempt one every encoder sees, so a
                # total that omitted cost would report $0.00 for a request
                # that was billed for two attempts. ``merge_resume_context``
                # sums the same field.
                cost=total.cost + (getattr(source, "cost", 0.0) or 0.0),
                # And the usage convention is inherited, not recomputed — the
                # summed tokens all came from the same deployment wire.
                cached_in_prompt=(total.cached_in_prompt
                                  if total.cached_in_prompt is not None
                                  else u.cached_in_prompt))
    return total


async def usage_fallback(ctx: RequestContext, dep: Deployment,
                         real: dl.UsageFinal,
                         text_len: int) -> dl.UsageFinal:
    """Usage to bill/report when the provider sent no prompt count.

    The prompt is estimated locally, keeping any output/cache counts the
    provider *did* report. Binary media is added separately because
    :func:`flatten_request_text` cannot represent it (AUDIT #156).

    An attempt's own opening ``StreamStart`` wins over the estimate when it
    carried provider-reported prompt/cache numbers (Anthropic's
    ``message_start``): the consumer folds a resumed attempt's StreamStart into
    the single opening frame rather than re-emitting it (AUDIT #159), so those
    numbers are only reachable here — and an attempt that dies before its
    ``message_delta`` would otherwise be billed as an estimate it never made.

    Never raises: this runs on the stream pump's failure path, where a fault
    would leave the client with no terminal frame (AUDIT #211).
    """
    reported = getattr(ctx, "_stream_start_usage", None)
    if reported is not None and reported.prompt <= 0:
        # A `message_start` that carried no (or a zero) input count is not a
        # provider report — treating it as one would bill $0.00 and present the
        # gap as fact, the mislabelling class of AUDIT #131. Fall through to the
        # local estimate, which is what "the provider told us nothing" means.
        reported = None
    est_prompt = 0
    if reported is None:
        with contextlib.suppress(Exception):
            est_prompt = (await estimate_tokens_async(
                flatten_request_text(ctx), dep.model_id) + media_tokens(ctx))
    return dl.UsageFinal(
        prompt=reported.prompt if reported is not None else est_prompt,
        # The provider's own output/cache counts always win over an estimate:
        # the local estimate only exists to fill a gap the provider left.
        cached=real.cached or (reported.cached if reported else 0),
        reasoning=real.reasoning,
        output=real.output or max(1, text_len // 4),
        cache_creation=(real.cache_creation
                        or (reported.cache_creation if reported else 0)),
        # Unchanged from the pre-existing fallback: reaching this path at all
        # means the provider sent no usable usage, so the frame is reported as
        # an estimate even when the prompt count came from the attempt's own
        # opening frame (the output count is still synthesized).
        estimated=True,
        # The convention is the provider's, not the estimate's: carry what the
        # real usage object recorded so a locally estimated prompt count is
        # still interpreted against the right wire.
        cached_in_prompt=real.cached_in_prompt)


class Gateway:
    def __init__(self, router: Router, cost_engine: CostEngine,
                 drop_params: bool = True,
                 http_limits: httpx.Limits | None = None):
        self.router = router
        self.cost = cost_engine
        self.drop_params = drop_params
        # Explicit pool limits matter here: httpx's defaults (100 total / 20
        # keepalive) queue requests behind the pool once many concurrent
        # streams target the same provider, and the queueing shows up as
        # latency that looks upstream-caused. The app supplies configured
        # limits; ``None`` keeps httpx's defaults for direct/test use.
        client_kwargs: dict[str, Any] = {
            "timeout": httpx.Timeout(120.0, connect=10.0), "http2": True}
        if http_limits is not None:
            client_kwargs["limits"] = http_limits
        self._client = httpx.AsyncClient(**client_kwargs)
        # Optional on-demand Cline token refresh hook. Set by the app at
        # startup when a Cline provider is configured. Signature:
        #   hook(provider_name, key_label) -> bool
        # Returns True when the access token was rotated and the caller
        # should retry; False when no rotation happened (caller surfaces
        # the original 401).
        self._on_demand_cline_refresh = None
        # On-demand refresh hooks per provider type (e.g. "hermes"), set
        # by the app at startup. Cline keeps its legacy attribute above for
        # backward compatibility with existing wiring/tests.
        self._on_demand_refresh_hooks: dict[str, Any] = {}

    def _resolve_refresh_hook(self, dep: Deployment):
        """Return the on-demand 401-refresh hook for a deployment's provider.

        Cline's hook wins when set (legacy seam); otherwise the
        provider-type-keyed registry supplies the hook.
        """
        if dep.provider.provider_type == "cline":
            return self._on_demand_cline_refresh
        return self._on_demand_refresh_hooks.get(dep.provider.provider_type)

    async def aclose(self) -> None:
        await self._client.aclose()

    @staticmethod
    def _headers(adapter, key, dep, ctx: RequestContext | None) -> dict[str, str]:
        """Assemble outbound headers for one upstream call.

        Order matters, least specific first: adapter defaults (auth, version),
        then the account's configured ``extra_headers``, then per-deployment
        overrides, then the client's own forwardable headers. The client's
        headers come last so an operator cannot accidentally pin a stale beta
        list that the caller is actively negotiating — Anthropic's guidance is
        that the ``anthropic-beta`` value passes through verbatim because it
        changes per release.

        Forwarding is limited to upstreams that actually speak the Messages
        API: ``anthropic-beta`` names Anthropic's own feature gates, and
        relaying it to an unrelated provider would be meaningless at best and a
        rejected unknown header at worst. The ``opencode`` (Zen) adapter serves
        ``claude-*`` models over a genuine Anthropic Messages endpoint
        (see ``ProviderAdapter.speaks_messages``), so a provider-type equality test
        against "anthropic" alone dropped the header exactly where it was
        still needed — every beta-gated body field on that route arrived
        without its authorizing header (AUDIT #158).
        """
        headers = {**adapter.headers(key), **dep.provider.extra_headers,
                   **dep.extra_headers}
        if ctx is not None and ctx.forward_headers and _speaks_messages(dep):
            headers.update(ctx.forward_headers)
        if ctx is not None:
            # W3C propagation (spec C). The attempt span is stashed on the ctx
            # by the wrapper that owns the attempt, because ``_headers`` is the
            # one place every attempt on every path funnels through — including
            # the 401-refresh retry, which rebuilds headers from the live key.
            headers.update(tracer.propagation_headers(ctx.attempt_span))
        return headers

    async def complete(self, ctx: RequestContext) -> ir.AssistantTurn:
        async def call_one(dep: Deployment, key: ProviderKeyRef, c: RequestContext):
            return await self._call(dep, key, c)

        return await execute_with_retries(self.router, ctx, call_one)

    async def _call(self, dep: Deployment, key: ProviderKeyRef,
                    ctx: RequestContext) -> ir.AssistantTurn:
        # Inflight covers the full upstream round-trip here, and for streams the
        # pump owns it until the last delta (see _pump wrapper below).
        dep.inflight += 1
        before = len(ctx.attempts)
        # One span per attempt (spec C). ``call_one`` runs inside the retry
        # loop, so this wraps each attempt of each deployment rather than the
        # whole request. Published on the ctx so ``_headers`` can put this
        # attempt's traceparent on the outbound request.
        _aspan = _attempt_span(dep, ctx)
        try:
            return await self._call_once(dep, key, ctx)
        finally:
            dep.inflight -= 1
            _end_attempt_span(_aspan, ctx, before)

    async def _call_once(self, dep: Deployment, key: ProviderKeyRef,
                         ctx: RequestContext) -> ir.AssistantTurn:
        # Private adapter, same rationale as the stream pump below: adapters
        # stash per-request decode state (e.g. NIM's tool schemas and argument
        # aliases, set by `set_tool_context` after encode_request) that is read
        # back after the request await. A concurrent acquisition of the shared
        # singleton resets that state in between.
        adapter = fresh_adapter(dep.provider.provider_type)
        # Streaming-only upstream (Cline): the upstream has no non-streaming
        # mode, so use the streaming pump and reassemble the SSE deltas into
        # an AssistantTurn for the non-streaming caller.
        if getattr(adapter, "force_stream", False):
            return await self._complete_via_stream(dep, key, ctx, adapter)
        ctx.deployment = dep
        ctx.provider_key = key
        params: dict[str, Any] = {"max_tokens": dep.max_tokens,
                                  "extra_body": dict(dep.extra_body),
                                  "drop_params": self.drop_params,
                                  "prompt_cache": dep.prompt_cache,
                                  "prompt_cache_min_tokens": dep.prompt_cache_min_tokens,
                                  "opencode_free_tier_cloak":
                                      dep.opencode_free_tier_cloak,
                                  "provider_type": dep.provider.provider_type,
                                  # Generic request context: the caller's
                                  # session identity, for adapters whose
                                  # upstream offers session affinity (IFM's
                                  # X-Session-ID). Unused keys are ignored.
                                  "session_id": ctx.session_id}
        url = _build_url(adapter, dep, key, False)
        body = adapter.encode_request(ctx.ir_req, dep.model_id, params)
        if hasattr(adapter, "set_tool_context"):
            adapter.set_tool_context(body)
        _record_translation_warnings(ctx, adapter)
        headers = self._headers(adapter, key, dep, ctx)
        t0 = time.monotonic()
        try:
            resp = await self._client.post(url, json=body, headers=headers,
                                           timeout=dep.timeout or dep.provider.timeout_s)
        except httpx.TransportError as e:
            ctx.note_attempt(f"{dep.group}/{dep.model_id}", dep.provider.name, key.label,
                             type(e).__name__, int((time.monotonic() - t0) * 1000),
                             model_id=dep.model_id)
            _log_attempt(self.router, ctx, dep, key, type(e).__name__,
                         int((time.monotonic() - t0) * 1000))
            raise WiwiError(504 if "Timeout" in type(e).__name__ else 502,
                            "timeout" if "Timeout" in type(e).__name__
                            else "api_connection_error",
                            _transport_message(e), retryable=True) from e
        latency = int((time.monotonic() - t0) * 1000)
        if resp.status_code != 200:
            ctx.note_attempt(f"{dep.group}/{dep.model_id}", dep.provider.name, key.label,
                             f"http_{resp.status_code}", latency, model_id=dep.model_id)
            _log_attempt(self.router, ctx, dep, key, f"http_{resp.status_code}", latency)
            err = error_from_provider_status(resp.status_code, resp.text,
                                             dep.provider.name)
            _log_upstream_refusal(err, dep)
            ra = _parse_retry_after(resp.headers.get("retry-after"))
            if ra is not None:
                err.retry_after = ra
            # On-demand token refresh: 401 from an OAuth-backed provider
            # (Cline, WorkBuddy) usually means the access token was rotated
            # upstream. Refresh and retry once before surfacing the error.
            refresh_hook = self._resolve_refresh_hook(dep)
            if resp.status_code == 401 and refresh_hook is not None:
                rotated = await refresh_hook(dep.provider.name, key.label)
                if rotated:
                    # The on-demand refresh rotated every pool key's
                    # secret; rebuild the headers so the retry uses the
                    # freshly-issued access token instead of the snapshot
                    # held by this request's ProviderKeyRef.
                    live_key = dep.provider.get_key(key.label)
                    retry_key = (ProviderKeyRef(label=key.label,
                                                secret=live_key.secret)
                                 if live_key is not None else key)
                    retry_headers = self._headers(adapter, retry_key, dep, ctx)
                    try:
                        retry_resp = await self._client.post(
                            url, json=body, headers=retry_headers,
                            timeout=dep.timeout or dep.provider.timeout_s)
                    except httpx.TransportError as e:
                        retry_latency = int((time.monotonic() - t0) * 1000)
                        ctx.note_attempt(f"{dep.group}/{dep.model_id}",
                                         dep.provider.name, key.label,
                                         type(e).__name__, retry_latency,
                                         model_id=dep.model_id)
                        _log_attempt(self.router, ctx, dep, key,
                                     type(e).__name__, retry_latency)
                        raise WiwiError(502, "api_connection_error",
                                        _transport_message(e),
                                        retryable=True) from e
                    if retry_resp.status_code == 200:
                        ctx.note_attempt(f"{dep.group}/{dep.model_id}",
                                         dep.provider.name, key.label,
                                         "ok_after_refresh",
                                         int((time.monotonic() - t0) * 1000), model_id=dep.model_id)
                        _log_attempt(self.router, ctx, dep, key, "ok_after_refresh",
                                     int((time.monotonic() - t0) * 1000))
                        dep.latencies.append(int((time.monotonic() - t0) * 1000))
                        turn = _decode_response_guarded(
                            adapter, retry_resp.status_code,
                            retry_resp.content, dep.provider.name)
                        self._price(ctx, dep, turn.usage)
                        return turn
                    # The retry failed too. Record it as the second attempt it
                    # is, then surface the retry's own error — the credential
                    # was just rotated, so the 401 says nothing about this
                    # answer (AUDIT #533).
                    retry_latency = int((time.monotonic() - t0) * 1000)
                    ctx.note_attempt(f"{dep.group}/{dep.model_id}",
                                     dep.provider.name, key.label,
                                     f"http_{retry_resp.status_code}",
                                     retry_latency, model_id=dep.model_id)
                    _log_attempt(self.router, ctx, dep, key,
                                 f"http_{retry_resp.status_code}", retry_latency)
                    raise _retry_failure_error(retry_resp.status_code,
                                               retry_resp.text,
                                               retry_resp.headers, dep)
            raise err
        ctx.note_attempt(f"{dep.group}/{dep.model_id}", dep.provider.name, key.label,
                         "ok", latency, model_id=dep.model_id)
        _log_attempt(self.router, ctx, dep, key, "ok", latency)
        dep.latencies.append(latency)
        turn = _decode_response_guarded(adapter, resp.status_code,
                                        resp.content, dep.provider.name)
        self._price(ctx, dep, turn.usage)
        return turn

    async def _complete_via_stream(self, dep: Deployment, key: ProviderKeyRef,
                                   ctx: RequestContext, adapter) -> ir.AssistantTurn:
        """Reassemble a streaming-only upstream (force_stream=True) into a
        non-streaming AssistantTurn.

        Opens a streaming HTTP request, pumps SSE through the adapter's
        ``decode_stream_event``, folds the deltas into an AssistantTurn, and
        prices the result — the same outcome ``_call_once`` would produce
        for a normal JSON upstream.  Mirrors ``_pump_once``'s connect/error
        handling so retryable failures propagate to ``execute_with_retries``
        the same way.
        """
        import json

        from wiwi.ir import types as ir
        from wiwi.streaming.partial_json import _repair_truncated_json

        ctx.deployment = dep
        ctx.provider_key = key
        params: dict[str, Any] = {"max_tokens": dep.max_tokens,
                                  "extra_body": dict(dep.extra_body),
                                  "drop_params": self.drop_params,
                                  "prompt_cache": dep.prompt_cache,
                                  "prompt_cache_min_tokens": dep.prompt_cache_min_tokens,
                                  "opencode_free_tier_cloak":
                                      dep.opencode_free_tier_cloak,
                                  "provider_type": dep.provider.provider_type,
                                  # Generic request context: the caller's
                                  # session identity, for adapters whose
                                  # upstream offers session affinity (IFM's
                                  # X-Session-ID). Unused keys are ignored.
                                  "session_id": ctx.session_id}
        url = _build_url(adapter, dep, key, True)
        body = adapter.encode_request(ctx.ir_req, dep.model_id, params)
        if hasattr(adapter, "set_tool_context"):
            adapter.set_tool_context(body)
        _record_translation_warnings(ctx, adapter)
        headers = self._headers(adapter, key, dep, ctx)
        # The read loop below is watchdog-armed, so httpx's own read deadline is
        # lifted in favour of it (see `stream_read_timeout`).
        idle_s = self.router.settings.stream_idle_timeout_s
        timeout = stream_read_timeout(dep, idle_s)
        t0 = time.monotonic()
        try:
            resp_cm = self._client.stream("POST", url, json=body, headers=headers,
                                          timeout=timeout)
            resp = await resp_cm.__aenter__()
        except httpx.TransportError as e:
            ctx.note_attempt(f"{dep.group}/{dep.model_id}", dep.provider.name, key.label,
                             type(e).__name__, int((time.monotonic() - t0) * 1000),
                             model_id=dep.model_id)
            _log_attempt(self.router, ctx, dep, key, type(e).__name__,
                         int((time.monotonic() - t0) * 1000))
            raise WiwiError(504 if "Timeout" in type(e).__name__ else 502,
                            "timeout" if "Timeout" in type(e).__name__
                            else "api_connection_error",
                            f"upstream {type(e).__name__}", retryable=True) from e
        if resp.status_code != 200:
            # ``aread()`` sits before the read-loop's own guard, so a body that
            # drops mid-read raised a raw httpx.TransportError. That is not a
            # WiwiError, so ``execute_with_retries`` (which catches only
            # WiwiError) let it escape: no retry, no failover, no key cooldown,
            # no ``record_fail``, and the client got a generic 500 (AUDIT #225).
            try:
                raw = await resp.aread()
            except httpx.TransportError as e:
                with contextlib.suppress(Exception):
                    await resp_cm.__aexit__(None, None, None)
                ctx.note_attempt(f"{dep.group}/{dep.model_id}", dep.provider.name,
                                 key.label, type(e).__name__,
                                 int((time.monotonic() - t0) * 1000),
                                 model_id=dep.model_id)
                raise WiwiError(502, "api_connection_error",
                                f"upstream {type(e).__name__}",
                                retryable=True) from e
            await resp_cm.__aexit__(None, None, None)
            ctx.note_attempt(f"{dep.group}/{dep.model_id}", dep.provider.name, key.label,
                             f"http_{resp.status_code}",
                             int((time.monotonic() - t0) * 1000), model_id=dep.model_id)
            _log_attempt(self.router, ctx, dep, key, f"http_{resp.status_code}",
                         int((time.monotonic() - t0) * 1000))
            err = error_from_provider_status(resp.status_code,
                                             raw.decode(errors="replace"),
                                             dep.provider.name)
            # The force_stream path (OpenCode, Cline, WorkBuddy) lands here, so
            # without this line a structured refusal record would never exist for
            # exactly the providers whose refusals are hardest to diagnose.
            _log_upstream_refusal(err, dep)
            ra = _parse_retry_after(resp.headers.get("retry-after"))
            if ra is not None:
                err.retry_after = ra
            # On-demand token refresh on a streaming connect: 401 means
            # the access token was rotated upstream. Reconnect once with
            # the freshly-issued token before surfacing the error.
            refresh_hook = self._resolve_refresh_hook(dep)
            if resp.status_code == 401 and refresh_hook is not None:
                rotated = await refresh_hook(dep.provider.name, key.label)
                if rotated:
                    # Rebuild headers from the live (post-refresh) key
                    # secret so the reconnect carries the fresh token.
                    live_key = dep.provider.get_key(key.label)
                    retry_key = (ProviderKeyRef(label=key.label,
                                                secret=live_key.secret)
                                 if live_key is not None else key)
                    retry_headers = self._headers(adapter, retry_key, dep, ctx)
                    try:
                        retry_cm = self._client.stream(
                            "POST", url, json=body, headers=retry_headers,
                            timeout=timeout)
                        retry_resp = await retry_cm.__aenter__()
                    except httpx.TransportError as e:
                        retry_latency = int((time.monotonic() - t0) * 1000)
                        ctx.note_attempt(f"{dep.group}/{dep.model_id}",
                                         dep.provider.name, key.label,
                                         type(e).__name__, retry_latency,
                                         model_id=dep.model_id)
                        _log_attempt(self.router, ctx, dep, key,
                                     type(e).__name__, retry_latency)
                        raise WiwiError(502, "api_connection_error",
                                        f"upstream {type(e).__name__}",
                                        retryable=True) from e
                    if retry_resp.status_code == 200:
                        # Swap the failed response for the fresh one and
                        # fall through to the pump loop below.
                        resp = retry_resp
                        resp_cm = retry_cm
                        # The 401 above already recorded ``http_401`` for this
                        # attempt; a successful reconnect is a *second*
                        # attempt and must appear as one. ``_call_once`` and
                        # the pump both record ``ok_after_refresh`` here, and
                        # ``_end_attempt_span`` documents that the 401-refresh
                        # path appends it — this arm never did, so the request
                        # log credited an OAuth refresh with nothing and the
                        # attempt span closed on the failure's record.
                        ctx.note_attempt(f"{dep.group}/{dep.model_id}",
                                         dep.provider.name, key.label,
                                         "ok_after_refresh",
                                         int((time.monotonic() - t0) * 1000),
                                         model_id=dep.model_id)
                        _log_attempt(self.router, ctx, dep, key,
                                     "ok_after_refresh",
                                     int((time.monotonic() - t0) * 1000))
                    else:
                        # The refresh rotated the credential and the retry
                        # still failed: record the second attempt and surface
                        # *its* error, not the stale 401 (AUDIT #533). The body
                        # must be read before the response is released, exactly
                        # as the pump does on this arm.
                        retry_latency = int((time.monotonic() - t0) * 1000)
                        try:
                            raw = await retry_resp.aread()
                        except httpx.TransportError as e:
                            await retry_cm.__aexit__(None, None, None)
                            ctx.note_attempt(f"{dep.group}/{dep.model_id}",
                                             dep.provider.name, key.label,
                                             type(e).__name__, retry_latency,
                                             model_id=dep.model_id)
                            _log_attempt(self.router, ctx, dep, key,
                                         type(e).__name__, retry_latency)
                            raise WiwiError(502, "api_connection_error",
                                            f"upstream {type(e).__name__}",
                                            retryable=True) from e
                        ctx.note_attempt(f"{dep.group}/{dep.model_id}",
                                         dep.provider.name, key.label,
                                         f"http_{retry_resp.status_code}",
                                         retry_latency, model_id=dep.model_id)
                        _log_attempt(self.router, ctx, dep, key,
                                     f"http_{retry_resp.status_code}",
                                     retry_latency)
                        await retry_cm.__aexit__(None, None, None)
                        raise _retry_failure_error(
                            retry_resp.status_code,
                            raw.decode(errors="replace"),
                            retry_resp.headers, dep)
                else:
                    raise err
            else:
                raise err
        text_parts: list[str] = []
        think_stream: list[dl.IRStreamDelta | None] = []  # None = block boundary
        tool_calls: list[ir.ToolUsePart] = []
        open_calls: dict[int, ir.ToolUsePart] = {}
        # Accumulate arg fragments in a list and join once at Close:
        # ``buf = buf + fragment`` is O(n^2) in total bytes and unbounded
        # for a multi-MB argument payload (AUDIT #104).
        arg_bufs: dict[int, list[str]] = {}
        usage = ir.Usage()
        stop_reason: ir.StopReason = "stop"
        # Carriers this arm used to drop while the pump kept them (AUDIT #534):
        # provider-hosted tool results, per-token logprobs, and the matched stop
        # sequence. All three are IR fields the sync encoders read, so losing
        # them here meant a non-streaming caller of a force_stream provider
        # received a turn that differed from the same request streamed.
        server_blocks: list[dict[str, Any]] = []
        logprobs: dict[str, Any] | None = None
        stop_sequence: str | None = None
        # Advisory tool-arg validation, same schemas as the pump: builtin tools
        # are provider-hosted and carry no schema, so they are excluded.
        tool_schemas = {t.name: t.parameters_json_schema
                        for t in (ctx.ir_req.tools or [])
                        if t.builtin is None}
        # Repetition-loop detection (AUDIT #108/#534): the pump aborts a runaway
        # generation; without it here, a looping model on this arm burns to
        # `max_tokens` and bills for all of it.
        loop_limit = (self.router.settings.stream_loop_limit
                      if self.router.settings.stream_loop_detection else 0)
        loop_detector = LoopDetector(loop_limit)
        loop_tripped = False
        # Set once the adapter reported a real terminal (Finish or
        # StreamEnd). An abrupt upstream close without one is a
        # truncated turn, not a successful one (AUDIT #284).
        saw_terminal = False

        async def _bill_partial() -> None:
            """Price the tokens received so far on a mid-read failure.

            Mirrors the streaming arm's ``_price_partial`` so the two cannot
            drift: the provider's own counts win, and a locally estimated prompt
            fills the gap a provider leaves (which is the normal case for the
            ``force_stream`` providers this path exists for, since they pop
            ``stream_options`` and never send usage). Never raises — it runs on
            a failure path where a fault would replace the real error.
            """
            base = dl.UsageFinal(
                prompt=usage.prompt_tokens, cached=usage.cached_tokens,
                reasoning=usage.reasoning_tokens,
                output=usage.completion_tokens,
                cache_creation=usage.cache_creation_tokens)
            text_len = sum(len(p) for p in text_parts)
            self._price_stream(ctx, dep, await usage_fallback(
                ctx, dep, base, text_len))


        # Connection OK — pump the SSE stream into an AssistantTurn.
        # Accumulation is list-based and joined once: ``text += d.text`` inside a
        # closure keeps the intermediate string at refcount 2 (the cell), which
        # defeats CPython's in-place realloc and makes the total O(n^2) —
        # measured 157x/952x/2206x slower than a plain local at 20k/60k/120k
        # fragments, stalling the event loop for every concurrent request
        # (AUDIT #228). The pump path only tracks a length, and resume.py
        # already uses this pattern (#104).
        def _apply_event(evt: SSEEvent) -> bool:
            """Fold one event into the turn; True if it carried content.

            The return value drives the read loop's choice of idle budget —
            the pre-content phase is allowed to be far longer than a gap
            between content chunks (AUDIT #356).
            """
            nonlocal usage, stop_reason, saw_terminal, stop_sequence
            nonlocal logprobs, loop_tripped
            content = False
            for d in adapter.decode_stream_event(evt.event, evt.data):
                if isinstance(d, dl.StreamStart):
                    # Providers that report prompt/cache usage up front
                    # (Anthropic's ``message_start``) put it here, and a
                    # closing frame may never arrive. ``usage_fallback``
                    # reads this when the usage frame carries no prompt
                    # count — the pump records it for the same reason.
                    ctx._stream_start_usage = d  # type: ignore[attr-defined]
                elif isinstance(d, dl.TextDelta):
                    text_parts.append(d.text)
                    think_stream.append(None)
                    content = True
                    if loop_detector.feed(d.text):
                        loop_tripped = True
                elif isinstance(d, dl.ThinkingDelta):
                    think_stream.append(d)
                    content = True
                    # Reasoning text is fed too: a model can run away inside
                    # its thinking trace (AUDIT #280).
                    if loop_detector.feed(d.text):
                        loop_tripped = True
                elif isinstance(d, dl.ToolCallOpen):
                    open_calls[d.index] = ir.ToolUsePart(
                        id=d.id, name=d.name, args={}, raw_args="",
                        builtin=d.builtin,
                        block_type=d.block_type)
                    arg_bufs[d.index] = []
                    think_stream.append(None)
                    content = True
                elif isinstance(d, dl.ToolCallArgsDelta):
                    if d.index in arg_bufs:
                        arg_bufs[d.index].append(d.args_fragment)
                elif isinstance(d, dl.ToolCallClose):
                    tc = open_calls.pop(d.index, None)
                    raw = "".join(arg_bufs.pop(d.index, []))
                    if tc is not None:
                        if raw:
                            try:
                                parsed = json.loads(_repair_truncated_json(raw))
                            except (json.JSONDecodeError, ValueError, RecursionError):
                                tc.raw_args = raw
                            else:
                                if isinstance(parsed, dict):
                                    tc.args = parsed
                                else:
                                    tc.raw_args = raw
                        else:
                            tc.raw_args = raw
                        tool_calls.append(tc)
                        # Advisory, never stream-failing — the same check
                        # the pump runs at every Close (AUDIT #534).
                        self._check_tool_args(ctx, tc.name, raw,
                                              tool_schemas.get(tc.name))
                elif isinstance(d, dl.ServerToolResultDelta):
                    # A provider-hosted tool's result block, carried
                    # verbatim onto the turn so the sync encoders can
                    # re-emit it (AUDIT #534). Dropping it lost the search
                    # hits the model reasoned over.
                    if isinstance(d.block, dict):
                        server_blocks.append(d.block)
                    content = True
                    think_stream.append(None)
                elif isinstance(d, dl.LogprobsDelta):
                    # Per-token logprobs: concatenated, because a
                    # non-streaming response reports the whole turn in one
                    # ``content`` list (AUDIT #534).
                    logprobs = dl.merge_logprobs(logprobs, d.logprobs)
                elif isinstance(d, dl.UsageFinal):
                    usage = ir.Usage(
                        prompt_tokens=d.prompt,
                        completion_tokens=d.output,
                        cached_tokens=d.cached,
                        reasoning_tokens=d.reasoning,
                        cache_creation_tokens=d.cache_creation,
                        cached_in_prompt=d.cached_in_prompt,
                    )
                elif isinstance(d, dl.Finish):
                    stop_reason = d.stop_reason
                    stop_sequence = d.stop_sequence
                    saw_terminal = True
                elif isinstance(d, dl.StreamEnd):
                    saw_terminal = True
                elif isinstance(d, dl.StreamError):
                    raise WiwiError(502, "api_error", d.message,
                                    retryable=d.kind != "status")
            return content

        def _raise_loop_detected() -> None:
            raise WiwiError(
                400, "api_error",
                f"model loop detected ({loop_limit} repeating chunks)")

        try:
            # `allow_unframed`: envelope providers (Cline) answer a
            # "streaming" request with one whole JSON object per line rather
            # than framed SSE, and this arm must see those lines (AUDIT #284).
            # Gated on provider type (round 194): every other provider is
            # parsed strictly, so a stray unframed JSON line is dropped
            # before it can reach decode_stream_event.
            parser = LineSSEParser(
                allow_unframed=_allow_unframed_for(dep.provider.provider_type))



            # ``iter_sse_lines``, NOT ``resp.aiter_lines()``: httpx splits on the
            # Unicode newline family (``str.splitlines``), and U+2028/U+2029/
            # U+0085 are legal unescaped inside a JSON string — which is what
            # orjson emits. A reply containing one was torn into two half-lines,
            # both dropped by the adapter as bad JSON, so the client silently
            # lost that delta (AUDIT #566).
            line_iter = iter_sse_lines(resp.aiter_bytes(),
                                       resp.encoding or "utf-8").__aiter__()
            # Content-bearing deltas seen so far. A streaming-only upstream that
            # answers a long reasoning turn produces nothing for minutes, so the
            # pre-content phase gets the generous budget while a gap *between*
            # content chunks keeps the tight one (AUDIT #356).
            via_stream_saw_content = False
            while True:
                budget = (self.router.settings.stream_first_chunk_timeout_s
                          if not via_stream_saw_content else idle_s)
                if budget <= 0:
                    budget = idle_s
                try:
                    line = await asyncio.wait_for(
                        line_iter.__anext__(), timeout=budget)
                except TimeoutError:
                    raise WiwiError(
                        504, "timeout",
                        (f"upstream produced no output within "
                         f"{_fmt_secs(budget)}s"
                         if not via_stream_saw_content
                         else f"upstream idle >{_fmt_secs(budget)}s between chunks"),
                        retryable=True) from None
                except StopAsyncIteration:
                    break
                except httpx.TransportError as e:
                    # A peer that closes mid-body without its terminal chunk
                    # raises ``httpx.ReadError`` here. Letting it escape meant
                    # the retry loop — which catches only ``WiwiError`` — never
                    # retried, never failed over and never cooled the key, on
                    # the path Cline and WorkBuddy always take for
                    # non-streaming callers (AUDIT_REPORT H2). Same shape as
                    # the connect-time wrap above and as ``_pump_once``: the
                    # error surfaces, the accounting stays with
                    # ``execute_with_retries``' except handler.
                    latency = int((time.monotonic() - t0) * 1000)
                    ctx.note_attempt(f"{dep.group}/{dep.model_id}", dep.provider.name,
                                     key.label, type(e).__name__, latency, model_id=dep.model_id)
                    _log_attempt(self.router, ctx, dep, key, type(e).__name__, latency)
                    raise WiwiError(504 if "Timeout" in type(e).__name__ else 502,
                                    "timeout" if "Timeout" in type(e).__name__
                                    else "api_connection_error",
                                    _transport_message(e), retryable=True) from e
                evt = parser.feed_line(line)
                if evt is not None and _apply_event(evt):
                    via_stream_saw_content = True
                if loop_tripped:
                    # A repetition loop is a model-quality failure, not a
                    # provider or credential fault. 400 is the one status
                    # ``status_for_key_pool`` treats as saying nothing about the
                    # key, and ``retryable=False`` keeps the retry loop from
                    # re-burning the same prompt on another deployment — both
                    # required by AUDIT #108. The outer handler bills what was
                    # delivered before this raises (AUDIT #534).
                    _raise_loop_detected()
            # Flush any frame buffered without a trailing blank line
            # (DeepSeek/B.A.I close with "data: [DONE]\n"). Without this the
            # final content delta is silently dropped.
            _flushed = parser.flush()
            if _flushed is not None:
                _apply_event(_flushed)
                if loop_tripped:
                    _raise_loop_detected()
            # Flush still-open tool calls (stream ended mid-tool-call).
            for idx in sorted(open_calls):
                tc = open_calls[idx]
                raw = "".join(arg_bufs.get(idx, []))
                if raw:
                    try:
                        parsed = json.loads(_repair_truncated_json(raw))
                    except (json.JSONDecodeError, ValueError, RecursionError):
                        tc.raw_args = raw
                    else:
                        if isinstance(parsed, dict):
                            tc.args = parsed
                        else:
                            tc.raw_args = raw
                else:
                    tc.raw_args = raw
                tool_calls.append(tc)
                # Validate the calls that never got a Close, exactly as the
                # pump's ``_validate_leftover_tool_args`` does — otherwise the
                # advisory signal covers only cleanly-closed calls (AUDIT #534).
                self._check_tool_args(ctx, tc.name, raw,
                                      tool_schemas.get(tc.name))
        except asyncio.CancelledError:
            # Client went away mid-read. Price what was already consumed before
            # re-raising, exactly as the streaming pump does — otherwise the
            # upstream's tokens are billed to nobody while the request log shows
            # nothing (AUDIT #284). Shielded because we are already being
            # cancelled, so an unshielded await would be interrupted immediately
            # and skip the pricing it exists to perform.
            with contextlib.suppress(Exception):
                await asyncio.shield(_bill_partial())
            raise
        except Exception:
            # Any other mid-read death (idle timeout, transport error, a
            # malformed frame): the upstream already generated — and charged for
            # — the tokens received so far, so bill them before surfacing the
            # failure. The streaming arm has always done this via
            # `_price_partial` (AUDIT #284); this arm relied on the success path
            # and lost them whenever the failure was not an exception.
            with contextlib.suppress(Exception):
                await _bill_partial()
            raise
        finally:
            await resp_cm.__aexit__(None, None, None)
        if not saw_terminal:
            # The body ended with no Finish and no StreamEnd — an abrupt upstream
            # close (or a body that just stopped). Nothing raised, so the old
            # code fell through and reported a *successful* turn whose text was
            # silently truncated, with the partial tokens billed as if complete.
            # The streaming arm detects exactly this and emits an error
            # (see `saw_terminal` in `_pump_once`); this arm now matches it.
            # Bill the partial delivery first — the upstream charged for it —
            # then surface a retryable error so failover can take over.
            with contextlib.suppress(Exception):
                await _bill_partial()
            raise WiwiError(502, "api_connection_error",
                            "upstream stream ended without completion",
                            retryable=True)
        latency = int((time.monotonic() - t0) * 1000)
        ctx.note_attempt(f"{dep.group}/{dep.model_id}", dep.provider.name, key.label,
                         "ok", latency, model_id=dep.model_id)
        _log_attempt(self.router, ctx, dep, key, "ok", latency)
        dep.latencies.append(latency)
        turn = ir.AssistantTurn(text="".join(text_parts), tool_calls=tool_calls,
                                stop_reason=stop_reason, usage=usage,
                                stop_sequence=stop_sequence,
                                server_blocks=server_blocks, logprobs=logprobs)
        # Same fold as the resume tape (``fold_thinking_parts``): a signature
        # ends a block and a redacted blob stays opaque. The old flat join
        # fused every thinking block into one unsigned part, so a replayed
        # multi-block trace lost its per-block signatures upstream.
        turn.thinking.extend(fold_thinking_parts(think_stream))
        # Cline and WorkBuddy pop `stream_options`, so the upstream never sends
        # usage on the path their non-streaming callers take: a zero prompt is
        # the NORMAL case, not an anomaly. Pricing those zeros billed $0.00 and
        # reported `estimated=False`, presenting the gap as provider-reported
        # fact (AUDIT_REPORT H3, the AUDIT #131 mislabelling class). Shared with
        # the stream pump so the two fallbacks cannot drift apart.
        if turn.usage.prompt_tokens == 0:
            u = await usage_fallback(
                ctx, dep,
                dl.UsageFinal(prompt=turn.usage.prompt_tokens,
                              cached=turn.usage.cached_tokens,
                              reasoning=turn.usage.reasoning_tokens,
                              output=turn.usage.completion_tokens,
                              cache_creation=turn.usage.cache_creation_tokens),
                len(turn.text))
            turn.usage = ir.Usage(
                prompt_tokens=u.prompt, completion_tokens=u.output,
                cached_tokens=u.cached, reasoning_tokens=u.reasoning,
                cache_creation_tokens=u.cache_creation, estimated=u.estimated,
                cached_in_prompt=u.cached_in_prompt)
        self._price(ctx, dep, turn.usage)
        return turn

    # -- streaming ---------------------------------------------------------------
    async def stream(self, ctx: RequestContext) -> AsyncIterator[dl.IRStreamDelta]:
        queue: asyncio.Queue[dl.IRStreamDelta | dl.StreamError] = asyncio.Queue(maxsize=4096)
        pump_task: asyncio.Task | None = None
        retired_pumps: set[asyncio.Task] = set()
        tape = StreamTape()
        resume_mode = self.router.settings.stream_resume
        max_resumes = self.router.settings.stream_resume_max_retries

        def _track_retired_pump(task: asyncio.Task) -> None:
            """Keep ownership of cancellation-resistant pump cleanup."""
            retired_pumps.add(task)

            def _reap(done: asyncio.Task) -> None:
                retired_pumps.discard(done)
                if done.cancelled():
                    return
                exc = done.exception()
                if exc is not None:
                    log.warning(
                        "retired stream pump failed during cleanup",
                        request_id=getattr(ctx, "request_id", ""),
                        error=type(exc).__name__)

            task.add_done_callback(_reap)

        coalescer = (DeltaCoalescer(
            max_bytes=self.router.settings.stream_coalesce_max_bytes,
            max_ms=self.router.settings.stream_coalesce_max_ms,
        ) if self.router.settings.stream_coalesce else None)

        async def call_one(dep: Deployment, key: ProviderKeyRef, c: RequestContext):
            nonlocal pump_task
            ready = asyncio.Event()
            err_box: list[WiwiError | None] = [None]
            pump_task = asyncio.create_task(
                self._pump(dep, key, c, queue, ready, err_box))
            # Wait until the pump reports that the upstream actually began
            # responding (its first body byte), or that it failed before sending
            # anything.  If it failed, raise so execute_with_retries can retry on
            # a different deployment (AUDIT #356).
            await ready.wait()
            if err_box[0] is not None:
                # Do NOT cancel the pump here: it has already recorded the
                # error and is on its way out, but it may still be closing the
                # upstream response (`ready` is set *before* that await).
                # Cancelling mid-close leaves the httpx response un-released
                # and leaks the pooled connection — on every retried 429/500/
                # 401 connect.  Await it instead so cleanup completes.
                try:
                    await asyncio.wait_for(pump_task, timeout=5.0)
                except asyncio.CancelledError:
                    # The client went away while we waited for cleanup.
                    # `wait_for` has already cancelled the pump; re-raise so
                    # the disconnect propagates. Suppressing it here (as
                    # suppress(BaseException) did) reported the upstream error
                    # to a caller that no longer exists and hid the
                    # cancellation from the ASGI disconnect handler.
                    raise
                except Exception as e:  # noqa: BLE001
                    # A wedged close (TimeoutError) or a residual teardown
                    # error. The result is already known to be a failure, so
                    # neither carries information the caller needs — but
                    # neither should pass entirely unremarked.
                    log.debug("stream pump cleanup did not finish cleanly",
                              error=type(e).__name__, detail=str(e))
                raise err_box[0]
            return pump_task

        # Streaming: hold back the key credit until the pump reports a clean
        # completion. See RequestContext._defer_key_credit / AUDIT #6.
        ctx._defer_key_credit = True
        # SSE keep-alive. A long thinking phase (or a cold cache-miss prompt)
        # produces no upstream bytes for many seconds, and an idle proxy/ALB
        # reaps the connection mid-turn. Anthropic's wire has a named ``ping``
        # event for this and Claude Code's reader skips it, so emit one when the
        # pump has been quiet. ``wait_for`` on the queue get is used instead of
        # the SSE comment form because the Anthropic encoder owns its framing;
        # the timeout never cancels the pump, only this await.
        ping_s = self.router.settings.stream_ping_interval_s
        # The gateway is dialect-agnostic; only the Anthropic wire defines a
        # named ``ping`` event, so gate on the inbound surface rather than
        # leaking an encoder concept into the pump.
        ping_frame = (b'event: ping\ndata: {"type": "ping"}\n\n'
                      if ctx.surface == "messages" and ping_s > 0 else None)
        # ``execute_with_retries`` returns once the pump reports ``ready``, which
        # the pump now holds until the upstream has produced its FIRST BODY BYTE
        # rather than its response headers (AUDIT #356). That is what lets a
        # stalled pre-first-chunk upstream be failed over instead of cutting the
        # stream — but it also means the driver can wait a long time before this
        # consumer exists, and a client sitting in silence that long is exactly
        # what the keep-alive exists to prevent (AUDIT #177). So the wait is
        # interleaved with the pings instead of blocking on it outright.
        #
        # Without a ping configured there is nothing to send, so the wait is a
        # plain ``await`` on the driver.
        retry_task = asyncio.create_task(
            execute_with_retries(self.router, ctx, call_one))
        try:
            while not retry_task.done():
                # ``asyncio.wait`` rather than ``wait_for(shield(...))``: the
                # shield's outer future would be dropped unretrieved on every
                # timeout and could report the driver's exception to the loop
                # handler instead of to the ``await`` below (AUDIT #344).
                await asyncio.wait({retry_task},
                                   timeout=ping_s if ping_frame is not None else None)
                if retry_task.done() or ping_frame is None:
                    break
                # Not content, so the client's first-token timer is untouched.
                yield ping_frame
            await retry_task  # propagate the driver's result, or its exception
        except BaseException:
            # Cancellation (client gone) or exhaustion while the upstream never
            # produced a byte: without this both the driver task and the pump
            # task keep running and leak their upstream connection.
            #
            # The pump needs an owner before the cancel. The outer `finally`
            # cannot provide one — it is not in scope yet on this path, and a
            # fault raised during the pump's own teardown would otherwise reach
            # the loop exception handler as "Task exception was never retrieved"
            # (AUDIT #344, and the AUDIT #356 path that first made it
            # reachable).
            retry_task.cancel()
            if pump_task and not pump_task.done():
                _track_retired_pump(pump_task)
                pump_task.cancel()
            raise
        assert pump_task is not None
        first = True
        content_flowed = False
        # StreamStart is emitted lazily on the pump's first delta rather than
        # here, so the upstream's own StreamStart can be folded in. Anthropic
        # reports prompt/cache usage in message_start — before any content —
        # and Claude Code reads it there to drive its context meter and
        # auto-compact threshold. Emitting ours unconditionally meant the
        # adapter's numbers were discarded (`continue`) and the client's
        # running total stayed at zero for the whole session (AUDIT #156).
        started = False
        # The coalescer holds text until the NEXT delta arrives or its deadline
        # passes, and a quiet upstream is exactly when its deadline must be
        # honoured (AUDIT #277). Waiting only on the queue would leave that text
        # stranded, so bound the wait by the coalescer's remaining deadline too
        # — whichever of ping-interval / coalesce-deadline fires first.
        coalesce_ms = (self.router.settings.stream_coalesce_max_ms
                       if coalescer is not None else 0.0)

        def _wait_timeout() -> float | None:
            """Seconds to wait for the next delta, or None to wait forever.

            ``None`` is the normal case: the pump owns the terminal frame and
            the consumer has no timer of its own. A finite value is returned
            only when something must run on the wall clock — the coalescer's
            pending deadline, the SSE keep-alive, or both.
            """
            deadlines: list[float] = []
            if ping_frame is not None:
                deadlines.append(ping_s)
            if coalescer is not None and coalesce_ms > 0:
                held = coalescer.buffered_s
                if held:
                    deadlines.append(max(coalesce_ms / 1000.0 - held, 1e-3))
            return min(deadlines) if deadlines else None


        try:
            while True:
                wait_s = _wait_timeout()
                if wait_s is None:
                    d = await queue.get()
                    # Re-open the reserved slot the pump holds for its terminal
                    # frame, so a client that is falling behind can never make
                    # the stream un-terminatable (AUDIT #277).
                    _reserve_terminal_slot(queue)
                else:
                    try:
                        d = await asyncio.wait_for(queue.get(), timeout=wait_s)
                    except TimeoutError:
                        # Upstream is quiet. If the coalescer is holding text
                        # past its deadline, release it now rather than waiting
                        # for a delta that may never come; otherwise keep the
                        # client's connection alive. Neither is content, so the
                        # first-token timer is untouched.
                        released = coalescer.flush_due() if coalescer else []
                        if released:
                            for pending in released:
                                yield pending
                            continue
                        if ping_frame is not None:
                            yield ping_frame
                        continue
                    _reserve_terminal_slot(queue)
                if isinstance(d, dl.StreamStart):
                    if not started:
                        yield dl.StreamStart(model=ctx.ir_req.model,
                                             group=ctx.group or "",
                                             prompt=d.prompt, cached=d.cached,
                                             cache_creation=d.cache_creation)
                        started = True
                    # A resumed attempt runs on a NEW adapter instance, whose
                    # own ``message_start`` emits a second StreamStart. It is
                    # NOT re-emitted: the contract allows exactly one
                    # StreamStart first, and an Anthropic client reads a second
                    # ``message_start`` as a NEW message — it re-initialises its
                    # context meter and accumulator and that attempt's usage
                    # *replaces* the opening usage instead of adding to it
                    # (AUDIT #159). Nor are the counts added to the frame above:
                    # the continuation replays the original prompt plus the
                    # partial output, so summing would bill the client's own
                    # meter twice for the same tokens. The numbers are not lost
                    # — the pump holds each attempt's opening usage on its own
                    # context, and every attempt's tokens still reach the client
                    # summed into the single terminal UsageFinal
                    # (`accumulated_stream_usage`).
                    continue
                if not started:
                    # Adapter emitted no StreamStart (contract violation, but
                    # the client still needs a well-formed opening frame).
                    yield dl.StreamStart(model=ctx.ir_req.model,
                                         group=ctx.group or "")
                    started = True
                if first and isinstance(d, (dl.TextDelta, dl.ThinkingDelta,
                                             dl.ToolCallOpen)):
                    ctx.first_token_at = time.monotonic()
                    first = False
                if isinstance(d, (dl.TextDelta, dl.ThinkingDelta)):
                    ctx.last_token_at = time.monotonic()
                    content_flowed = True
                if isinstance(d, dl.ToolCallOpen):
                    content_flowed = True
                    # Tool-call-open is a content-bearing delta like text or
                    # thinking, so it bounds the generation window at both
                    # ends. ``last_token_at`` was set only on TextDelta/
                    # ThinkingDelta, so a tool-call-only stream (a
                    # function-calling agent that emits no prose) stamped
                    # ``first_token_at`` and never advanced the other, which
                    # collapsed ``stream_secs`` to 0 and dropped the request's
                    # TPS from every aggregate while still counting it in
                    # ``tps_sample_ratio``'s denominator (round 133).
                    ctx.last_token_at = time.monotonic()
                if isinstance(d, dl.ToolCallArgsDelta):
                    # Args fragments bound the window too (round 155). Leaving
                    # them out was defensible for the *window* — each is one SSE
                    # frame, not one model token — but not for the *ratio*:
                    # ``build_log_event`` divides the provider's
                    # ``completion_tokens``, which counts every token of a tool
                    # call's arguments, by this window. A call whose args carry
                    # the bulk of the output therefore divided 8000 tokens by
                    # the few hundred milliseconds up to the open and reported
                    # a rate above the request's own round-trip rate — a figure
                    # no generation could produce, growing without bound as the
                    # args grew while the window did not. The window must cover
                    # the tokens it is charged for.
                    ctx.last_token_at = time.monotonic()
                # ``ToolCallClose`` deliberately stays out of the bound:
                # providers batch the closes of sibling calls at
                # ``finish_reason``, so stamping the batch's arrival would
                # measure the batch rather than the generation.
                # Record content-bearing deltas to the tape for resume/replay.
                # Skipped when resume is off (the default): the tape is only
                # read by _attempt_resume, so recording it is pure waste.
                if resume_mode != "off":
                    tape.append(d)
                # Mid-stream failover: after content, either non-off mode may
                # resume on a fallback deployment. ``enabled`` also covers a
                # provider whose first and only SSE event is an error: the HTTP
                # 200 is already committed, so the normal pre-connect retry path
                # cannot switch deployments even though no content needs replay.
                # ``resume_mode != "off"`` is load-bearing, not redundant: with
                # the default ``off`` the tape is never recorded above, so
                # ``_attempt_resume`` would rebuild the *original* request and
                # replay a full second answer after the partial one the client
                # already received. ``_attempt_resume`` has no ``off`` guard of
                # its own (only ``content_only``), so this is the one place the
                # setting is enforced.
                if (isinstance(d, dl.StreamError)
                        and resume_mode != "off"
                        and (content_flowed or resume_mode == "enabled")
                        and max_resumes > 0):
                    # The failed pump has queued its one terminal, but it may
                    # still be closing the upstream response. Settle it before
                    # overwriting ``pump_task`` with the resumed pump; otherwise
                    # the old task is orphaned and can retain its deployment
                    # slot or enqueue stale frames into the shared queue.
                    failed_pump = pump_task
                    if failed_pump is not None:
                        # Register ownership before the first await: cancellation
                        # of this consumer must not leave the failed task without
                        # a completion callback.
                        _track_retired_pump(failed_pump)
                    if failed_pump is not None and not failed_pump.done():
                        # ``asyncio.wait``, not ``wait_for(shield(...))`` — see
                        # the outer ``finally`` for why (AUDIT #344): the
                        # shield's outer future is dropped unretrieved on
                        # timeout and a pump that dies in teardown has its
                        # exception reported to the loop exception handler
                        # instead of to ``_reap``.
                        with contextlib.suppress(TimeoutError):
                            await asyncio.wait({failed_pump},
                                               timeout=_PUMP_CANCEL_GRACE_S)
                        if not failed_pump.done():
                            failed_pump.cancel()
                            await asyncio.wait(
                                {failed_pump}, timeout=_PUMP_CANCEL_GRACE_S)
                            if not failed_pump.done():
                                # asyncio cannot force-kill a task that suppresses
                                # cancellation. Keep explicit ownership and consume
                                # its eventual result instead of orphaning it.
                                log.debug(
                                    "failed stream pump still cleaning up after resume",
                                    request_id=getattr(ctx, "request_id", ""))
                    resumed, new_pump = await self._attempt_resume(ctx, tape, queue)
                    if resumed:
                        # Update the outer pump_task reference so the finally
                        # below cancels the *active* pump (the resume pump),
                        # not the original. Without this, the resume pump
                        # leaks its upstream connection.
                        pump_task = new_pump
                        max_resumes -= 1
                        continue  # keep consuming the queue from the new pump
                if isinstance(d, dl.UsageFinal) and getattr(
                        ctx, "_pending_resume_ctxs", None):
                    # A mid-stream failover happened, so this UsageFinal covers
                    # only the attempt that just ended — the client was about
                    # to be told the last attempt's tokens while the spend log
                    # bills every attempt (AUDIT_REPORT M5). Emit the total
                    # instead. Computed here, before the `finally` merges, so
                    # the pending contexts are still the resumed attempts'.
                    merged = accumulated_stream_usage(ctx)
                    if merged is not None:
                        d = merged
                if coalescer is not None:
                    # `feed()` flushes any buffered text ahead of a
                    # non-mergeable delta at every depth, so ordering is already
                    # the coalescer's own guarantee. The one thing `feed()`
                    # cannot see is a *quiet* upstream: its deadline is only
                    # evaluated when a new delta arrives, so text held for a
                    # consumer that has stopped receiving data stayed buffered
                    # until end-of-stream. Release the deadline-expired buffer
                    # first — the delta in hand is newer than the text waiting
                    # (AUDIT #277).
                    if isinstance(d, dl.TextDelta):
                        for pending in coalescer.flush_due():
                            yield pending
                    for cd in coalescer.feed(d, queue.qsize()):
                        yield cd
                else:
                    yield d
                if isinstance(d, (dl.StreamEnd, dl.StreamError)):
                    break
            # Flush any remaining coalesced deltas.
            if coalescer is not None:
                for cd in coalescer.drain():
                    yield cd
        finally:
            # Signal the pump that the consumer is gone *before* cancelling it.
            # The pump polls `ctx.cancel` between upstream chunks so it can stop
            # pulling, run the grace drain (billing the tokens the client did
            # receive), and release the upstream connection cleanly. Without
            # this the pump only ever learns via CancelledError, which skips
            # that path entirely.
            ctx.cancel.set()
            if pump_task and not pump_task.done():
                # Install a completion owner *before* the cancel below, and
                # unconditionally. This `finally` is the last reference to
                # `pump_task` on the paths that reach it without the resume
                # branch having claimed it (a client disconnect, a driver
                # failure, cancellation before the first frame was queued), and
                # cancelling a task nobody then awaits means a fault raised
                # during its own teardown is reported to the loop exception
                # handler as "Task exception was never retrieved" instead of to
                # `_reap` — unobservable noise on the path that exists to
                # observe failures. It used to depend on the consumer happening
                # to reach the resume branch first, which the extra scheduling
                # hop in the driver wait made timing-dependent (AUDIT #356).
                _track_retired_pump(pump_task)
                # Setting the flag is not enough on its own: this is a
                # synchronous `finally`, so cancelling on the next line would
                # deliver CancelledError before the pump is ever rescheduled to
                # observe the flag. Yield first, bounded, so the pump can run
                # its own teardown; cancel only if it doesn't finish.
                #
                # ``asyncio.wait``, not ``wait_for(shield(...))``: on Python
                # 3.14 ``shield`` attaches ``_log_on_exception`` to the inner
                # task and hands the caller a separate outer future. When the
                # timeout fires that outer future is dropped unretrieved, so a
                # pump that dies during its own teardown has its exception
                # reported to the loop exception handler ("... exception in
                # shielded future") instead of to the ``_reap`` callback that
                # owns it — the failure becomes unobservable noise on a path
                # that exists precisely to observe failures (AUDIT #344).
                # ``asyncio.wait`` is bounded, does not cancel on timeout, and
                # leaves the task's own result/exception for its owner.
                with contextlib.suppress(Exception):
                    await asyncio.wait(
                        {pump_task},
                        timeout=pump_cancel_grace(
                            self.router.settings.stream_grace_drain_s))
            if pump_task and not pump_task.done():
                pump_task.cancel()
            # Fold any resumed attempt's usage/cost into this request so the
            # tokens the client received after a mid-stream failover are
            # charged and logged (AUDIT #106). Done after the pump settles so
            # its final `_price_partial` has run.
            for rctx in getattr(ctx, "_pending_resume_ctxs", []) or []:
                merge_resume_context(ctx, rctx)

    async def _attempt_resume(self, ctx: RequestContext, tape: StreamTape,
                              queue: asyncio.Queue) -> tuple[bool, asyncio.Task | None]:
        """Try to resume a failed stream on a fallback deployment.

        Appends the partial assistant output as a continuation message and
        starts a new pump. Returns ``(success, new_pump_task)``: the caller
        must update its outer ``pump_task`` reference to the returned task,
        otherwise the resume pump leaks its upstream connection when the
        consumer closes (the outer finally only cancels the original task).
        """
        from wiwi.ir import types as ir
        # AUDIT #68: if eviction removed the tape's head, the continuation
        # prefix would be silently partial (e.g. a tool call whose Open was
        # evicted while its Args/Close survive — the model re-invokes a tool
        # the client already saw). Refuse the resume; the caller retries as
        # a fresh attempt.
        #
        # `tape.seq` is the *next* sequence number to assign, so `seq - 1` is
        # the last delta ever appended — which is by construction >= the first
        # surviving seq, making `first > last_seq + 1` structurally False. The
        # guard was dead at this, its only call site (AUDIT #140). The question
        # the guard asks is whether anything *before* the first survivor was
        # dropped, so the argument must be a sequence number strictly below it
        # — 0 means "replay from the very beginning", and the tape's own first
        # surviving seq is then the thing that must be contiguous with it.
        if tape.head_evicted(0):
            return False, None
        text = tape.replay_text()
        if not text and self.router.settings.stream_resume == "content_only":
            return False, None
        # Build continuation messages with the partial output prepended.
        cont_msgs = build_continuation_messages(tape, ctx.ir_req.messages)
        resume_req = ir.Request(
            model=ctx.ir_req.model, messages=cont_msgs,
            tools=ctx.ir_req.tools, tool_choice=ctx.ir_req.tool_choice,
            gen_params=ctx.ir_req.gen_params, stream=True,
            stream_options_include_usage=ctx.ir_req.stream_options_include_usage,
            extras=ctx.ir_req.extras)
        # Find a fallback deployment.
        _group, deps = self.router.resolve_group(ctx.group or ctx.ir_req.model)
        if not deps:
            return False, None
        # Try each fallback group if configured.
        fb_targets = self.router.fallback_targets(ctx.group or "")
        candidates: list[Deployment] = []
        for fb in fb_targets:
            _, fb_deps = self.router.resolve_group(fb)
            candidates.extend(fb_deps)
        # Also try same-group deployments (excluding the one that failed).
        if ctx.deployment:
            candidates.extend(d for d in deps if d is not ctx.deployment)
        else:
            candidates.extend(deps)
        if not candidates:
            return False, None
        # A resume is a change of credential. A deployment that holds no key
        # that is still clean for this stream is not a candidate: not the one
        # that just dropped, and not one an earlier resume failed on either.
        # `dep.available` used to say that by accident — the drop cooled the
        # key. A fault on the pool's only live key no longer does (AUDIT #627),
        # so a same-group fallback (`fallbacks: {m: [m]}`, "the same model on
        # another account") put the dropped deployment first and the resume
        # went straight back to it. Where a sibling key is live, the deployment
        # is still a candidate — on that key, never on the one that dropped.
        failed = ctx.stream_failed_keys
        for dep in candidates:
            if not dep.available:
                continue
            tried = {k_label for name, k_label in failed if name == dep.provider.name}
            if not any(k.available and k.label not in tried for k in dep.provider.keys):
                continue
            # Respect the per-deployment rpm/tpm cap on resume too (AUDIT #101):
            # this path picks a deployment directly instead of going through
            # `pick_deployment`, so without the check a resume could push a
            # saturated deployment further over its cap. The originating
            # request's estimate is the best available size for the
            # continuation (the resume prompt is that request plus the partial
            # output), and the pump settles it against real usage.
            if dep.rate_limited(est_tokens=getattr(ctx, "est_tokens", 0)):
                continue
            key, _ = await dep.provider.pick_key(exclude_labels=tried)
            if key is None:
                continue
            # Create a fresh context for the resume attempt. The client's
            # forwardable headers must ride along: they gate features whose
            # body fields are in ``resume_req`` (a beta-gated thinking or
            # context-management config forwarded without its authorizing
            # ``anthropic-beta`` is a hard 400), so a failover mid-turn used to
            # turn a recoverable stream error into an unrecoverable one
            # (AUDIT #158).
            resume_ctx = RequestContext(
                surface=ctx.surface, ir_req=resume_req, auth=ctx.auth,
                group=ctx.group, cancel=ctx.cancel,
                forward_headers=dict(ctx.forward_headers),
                # The request span rides along. ``_attempt_span`` parents each
                # ``wiwi.upstream`` span on ``ctx.span`` explicitly, precisely
                # because the pump's task context cannot be relied on to
                # inherit it — so a resume context without the span parented
                # the failover attempt on nothing and emitted it as a *second
                # root trace*. One client request then appeared as two traces,
                # and an operator chasing the failure saw the half that
                # succeeded. ``session_id`` rides along for the same reason it
                # does on the original context: deployment affinity is a
                # property of the client's session, and a failover is the
                # moment it matters most.
                span=ctx.span, session_id=ctx.session_id)
            # One stream, one record of its failed credentials.
            resume_ctx.stream_failed_keys = failed
            resume_ctx.est_tokens = getattr(ctx, "est_tokens", 0)
            # Reserve under the *resume* context's id: the pump prices into
            # `resume_ctx`, so its `settle_tokens` matches this reservation.
            dep.reserve_slot(resume_ctx.request_id,
                             getattr(ctx, "est_tokens", 0))
            ready = asyncio.Event()
            err_box: list[WiwiError | None] = [None]
            new_pump_task = asyncio.create_task(
                self._pump(dep, ProviderKeyRef(label=key.label, secret=key.secret),
                           resume_ctx, queue, ready, err_box))
            await ready.wait()
            if err_box[0] is None:
                # Do NOT credit the key at connect time: `_pump_once` credits it
                # on clean completion, so crediting here would double-count
                # `req_count` and — worse — reset `err_count` for a resume that
                # connects then dies, the exact AUDIT #6 defect (AUDIT #98).
                # Remember the fresh context so the consumer can fold the
                # resumed attempt's usage/cost back into the originating
                # request once the pump finishes (AUDIT #106).
                pending = getattr(ctx, "_pending_resume_ctxs", None)
                if pending is None:
                    pending = []
                    ctx._pending_resume_ctxs = pending  # type: ignore[attr-defined]
                pending.append(resume_ctx)
                # Return the new pump task so the caller updates its outer
                # reference — otherwise the resume pump leaks its connection
                # when the consumer closes (the outer finally only cancels
                # whatever pump_task currently points to).
                return True, new_pump_task
            # Connection failed — feed the key pool and deployment cooldown
            # so a provider that keeps failing on resume cools off.
            failed.add((dep.provider.name, key.label))
            status = status_for_key_pool(err_box[0])
            await dep.provider.on_result_locked(
                key, status, err_box[0].retry_after,
                failover_mode=self.router.settings.failover_mode,
                key_max_consecutive_fails=(
                    self.router.settings.key_max_consecutive_fails))
            if deployment_scoped_failure(status, err_box[0].retry_after):
                dep.record_fail(self.router.settings.allowed_fails,
                                self.router.settings.cooldown_time)
            # This attempt may still have priced a partial delivery before it
            # failed (the pump's failure path runs `_price_partial` into
            # `resume_ctx`). Folding it into `_pending_resume_ctxs` — exactly as
            # the success path above does — is what gets those tokens into the
            # merged total the client is shown and the spend log bills. Dropping
            # the context left the resumed attempt's partial usage charged to
            # nobody while the originating request reported only its own
            # pre-failure tokens (AUDIT #281).
            if getattr(resume_ctx, "usage", None) is not None:
                pending = getattr(ctx, "_pending_resume_ctxs", None)
                if pending is None:
                    pending = []
                    ctx._pending_resume_ctxs = pending  # type: ignore[attr-defined]
                pending.append(resume_ctx)
            # The resume never delivered a token to THIS context's consumer, so
            # refund the slot reserved above — otherwise one failed resume holds
            # this deployment's cap for the window (AUDIT #101). A priced
            # partial delivery settles its own reservation; `release_slot`
            # refunds estimated events only and is a no-op for a settled one.
            dep.release_slot(resume_ctx.request_id)
            # Cancel AND await: the pump's `finally` releases the upstream
            # response, and a fire-and-forget cancel can leave the socket
            # checked out until GC. A bounded wait keeps one wedged teardown
            # from stalling the whole resume loop. ``asyncio.wait``, not
            # ``wait_for(shield(...))`` — see the outer ``finally`` for why
            # (AUDIT #344).
            new_pump_task.cancel()
            with contextlib.suppress(BaseException):
                await asyncio.wait({new_pump_task},
                                   timeout=_PUMP_CANCEL_GRACE_S)
        return False, None

    async def _pump(self, dep: Deployment, key: ProviderKeyRef,
                    ctx: RequestContext, queue: asyncio.Queue,
                    ready: asyncio.Event,
                    err_box: list) -> None:
        # The stream stays in flight — and counts toward dep.inflight — until
        # this pump finishes, not merely until the connection opens.
        dep.inflight += 1
        before = len(ctx.attempts)
        _aspan = _attempt_span(dep, ctx)
        try:
            await self._pump_once(dep, key, ctx, queue, ready, err_box)
        except asyncio.CancelledError:
            raise
        except Exception as e:  # noqa: BLE001
            # Backstop for the pump's *pre-connect* region — the code that runs
            # before `_pump_once`'s own try (adapter construction, key lookup,
            # params assembly). The caller is parked on `await ready.wait()`, so
            # an exception escaping there leaves the event unset forever and
            # strands the caller with no terminal frame and no timeout — the
            # same never-completing shape AUDIT #211 describes for the
            # mid-stream handler.
            #
            # Deliberately nothing to do once `ready` IS set: `_pump_once` owns
            # every exit after that point (it converts a fault into a terminal
            # frame, idempotently, and re-raises CancelledError), so queueing
            # anything here could only add a *second* terminal to a stream that
            # already has one.
            if not ready.is_set():
                if err_box[0] is None:
                    err_box[0] = WiwiError(
                        502, "api_connection_error",
                        f"stream pump error: {type(e).__name__}: {e}",
                        retryable=True)
                ready.set()
        finally:
            dep.inflight -= 1
            _end_attempt_span(_aspan, ctx, before)
            # The admission reservation made by `pick_deployment` is settled by
            # `_price_stream`/`_price_partial` as soon as usage is known. A pump
            # torn down before either ran (cancelled between connect and the
            # first priced chunk) would otherwise hold the deployment's rpm/tpm
            # slot until it aged out. `release_slot` refunds estimated events
            # only, so a priced stream is untouched (AUDIT #101).
            with contextlib.suppress(Exception):
                dep.release_slot(ctx.request_id)

    async def _pump_once(self, dep: Deployment, key: ProviderKeyRef,
                         ctx: RequestContext, queue: asyncio.Queue,
                         ready: asyncio.Event,
                         err_box: list) -> None:
        """Stream pump.  Sets *ready* once the upstream connection is established
        (so the caller can begin consuming the queue) or puts a WiwiError into
        *err_box* and sets *ready* if it fails before any data flows."""
        # Private adapter: this pump holds the adapter across every await for
        # the whole stream, accumulating per-stream decode state (deferred tool
        # opens, name fragments, open indices). The shared singleton is reset on
        # each acquisition, so a concurrent request that acquires the same
        # provider type mid-stream wipes this stream's state — losing
        # ToolCallOpen/Close. A fresh instance makes ownership exclusive.
        adapter = fresh_adapter(dep.provider.provider_type)
        ctx.deployment = dep
        ctx.provider_key = key
        real_key = dep.provider.get_key(key.label)  # live pool entry for on_result
        params: dict[str, Any] = {"max_tokens": dep.max_tokens,
                                  "extra_body": dict(dep.extra_body),
                                  "drop_params": self.drop_params,
                                  "prompt_cache": dep.prompt_cache,
                                  "prompt_cache_min_tokens": dep.prompt_cache_min_tokens,
                                  "opencode_free_tier_cloak":
                                      dep.opencode_free_tier_cloak,
                                  "provider_type": dep.provider.provider_type,
                                  # Generic request context: the caller's
                                  # session identity, for adapters whose
                                  # upstream offers session affinity (IFM's
                                  # X-Session-ID). Unused keys are ignored.
                                  "session_id": ctx.session_id}
        url = _build_url(adapter, dep, key, True)
        try:
            body = adapter.encode_request(ctx.ir_req, dep.model_id, params)
            if hasattr(adapter, "set_tool_context"):
                adapter.set_tool_context(body)
            _record_translation_warnings(ctx, adapter)
            headers = self._headers(adapter, key, dep, ctx)
        except Exception as e:  # noqa: BLE001
            # Box + event first: `call_one` parks on `ready.wait()`, so a fault
            # in the bookkeeping below would strand it with a dead pump
            # (AUDIT #211).
            err_box[0] = WiwiError(400, "invalid_request_error",
                                   f"failed to encode request: {e}")
            with contextlib.suppress(Exception):
                ctx.note_attempt(f"{dep.group}/{dep.model_id}", dep.provider.name,
                                 key.label, "encode_error", 0,
                                 model_id=dep.model_id)
                _log_attempt(self.router, ctx, dep, key, "encode_error", 0)
            ready.set()
            return
        t0 = time.monotonic()
        usage_final: dl.UsageFinal | None = None
        finish: dl.Finish | None = None
        text_len = 0
        # ``started`` is the "the upstream has actually begun responding"
        # boundary, and it gates THREE things that must all mean the same thing:
        #   * ``ready`` — signalling ``execute_with_retries``/``_attempt_resume``
        #     that the attempt is live. Held back until the first body line so a
        #     fault *before* the upstream produced anything lands in the
        #     pre-ready arm below, which boxes a retryable error instead of
        #     handing the client a dead stream (AUDIT #356).
        #   * ``_fail_stream`` vs. the err_box — the same boundary decides
        #     whether a retry is possible at all.
        #   * partial billing on cancellation — nothing to bill below it.
        # It used to be set the moment the 200 headers arrived, which made all
        # three fire too early: an upstream that accepted the request and then
        # went silent produced a bare StreamError on a stream the client had
        # received *nothing* on, and no deployment/key failover.
        started = False
        # The client's own view of progress, used only to pick which idle
        # budget applies to the next read. A provider may emit many non-content
        # frames first (Anthropic's ``message_start``, ``ping``; OpenRouter's
        # comments), so this is deliberately not ``started``: the watchdog must
        # tolerate a long pre-content phase that is made of real bytes.
        saw_content = False
        saw_terminal = False
        # Set once a terminal frame (StreamEnd | StreamError) has been queued,
        # so a fault raised after it cannot emit a second one (the contract
        # allows exactly one; see `_fail_stream`).
        terminal_sent = False
        # Tool-call arg validation (streaming/validation.py): buffer each
        # open call's raw args so they can be checked against the request's
        # declared tool schema at ToolCallClose. Violations are logged and
        # flagged in ctx.metadata — advisory, never stream-failing.
        # Builtin tools carry no schema (they are provider-hosted) — excluded
        # so a provider-correct web_search call is never flagged.
        _tool_schemas = {t.name: t.parameters_json_schema
                         for t in (ctx.ir_req.tools or [])
                         if t.builtin is None}
        _open_tools: dict[int, str] = {}  # index -> tool name
        # index -> arg fragments; joined at Close (AUDIT #104).
        _arg_bufs: dict[int, list[str]] = {}
        # The upstream stream context (bound only once ENTERED) and its release
        # helper are defined *before* the connect attempt because the `except`
        # handlers below release the connection on every failure path —
        # including a failure raised while opening it. Defining them after the
        # status block left those handlers referencing unbound names, so the
        # cleanup itself raised `UnboundLocalError` and destroyed the exception
        # that caused it: the real cause vanished from the traceback and the
        # client got a generic 502.
        resp_cm = None
        closed = False  # True once resp_cm.__aexit__ has been called
        # The two no-progress budgets. Silence *before* the upstream has produced
        # content is normal for a long generation (a reasoning model, a
        # cache-miss prompt), so it gets its own, far larger allowance; a gap
        # *between* content chunks keeps the tight watchdog, where that long a
        # silence really is a dead connection (AUDIT #356).
        idle_s = self.router.settings.stream_idle_timeout_s
        first_chunk_s = self.router.settings.stream_first_chunk_timeout_s
        if first_chunk_s <= 0:
            first_chunk_s = idle_s

        async def _close_upstream() -> None:
            nonlocal closed
            if not closed:
                closed = True
                if resp_cm is not None:
                    with contextlib.suppress(Exception):
                        await resp_cm.__aexit__(None, None, None)

        async def _put_frame(d: dl.IRStreamDelta) -> None:
            """Queue one delta without any chance of losing it or killing the pump.

            Two failure modes are covered here, and they need opposite
            treatment:

            * A **content** delta may legitimately be dropped when the consumer
              is hopelessly behind — ``put_nowait`` is the same call whenever
              there is room, and a bounded ``wait_for`` fallback keeps the pump
              from blocking forever on a 4096-slot queue. Losing content the
              client was never keeping up with is the intended backpressure.

            * A **terminal** frame (``StreamEnd``/``StreamError``/``Finish``)
              must never be dropped. The consumer is parked on
              ``await queue.get()`` with no timeout, so a suppressed
              ``TimeoutError`` here left it waiting for a stream that had
              already ended (AUDIT #277). Terminal frames therefore get the
              queue's reserved last slot: ``_reserve_terminal_slot`` below keeps
              one slot free so the terminal put always succeeds immediately,
              in bounded memory, with no unbounded await.

            A non-``put_nowait`` path is still used for content only, and it is
            the same bounded wait as before.
            """
            if _is_terminal_delta(d):
                # Blocking here would be the hang we are fixing; ``put_nowait``
                # succeeds because a slot is reserved. If a slow consumer has
                # raced us into the reserved slot, fall back to an unbounded
                # put: a terminal frame is worth waiting for, and waiting for
                # the consumer is strictly better than the client never
                # learning the stream ended.
                try:
                    queue.put_nowait(d)
                except asyncio.QueueFull:
                    await queue.put(d)
                return
            try:
                queue.put_nowait(d)
            except asyncio.QueueFull:
                pass
            else:
                return
            with contextlib.suppress(Exception):
                await asyncio.wait_for(queue.put(d),
                                       timeout=_QUEUE_PUT_TIMEOUT_S)

        async def _fail_stream(message: str, kind: str, *,
                               status: int | None = None,
                               etype: str | None = None,
                               note: bool = True, price: bool = True) -> None:
            """Terminate the stream with a StreamError, whatever else goes wrong.

            Every await on the failure path — ``_note_stream_failure``,
            ``_price_partial``, the queue put — is a place the pump can die
            *before* the terminal frame is queued, and nothing would notice: the
            consumer is parked on ``await queue.get()`` and its own ``finally``
            only runs once it exits, which it never does. Accounting is
            best-effort; the terminal frame is not, so each step is guarded
            independently and the frame is queued last (AUDIT #211).

            Idempotent: a fault *after* a terminal frame already went out (a
            key-pool write on the success path) must not emit a second one —
            the contract allows exactly one ``StreamEnd`` xor ``StreamError``.
            """
            nonlocal terminal_sent
            if terminal_sent:
                return
            if note:
                with contextlib.suppress(Exception):
                    await self._note_stream_failure(
                        dep, real_key, ctx, status=status, etype=etype)
            if price:
                with contextlib.suppress(Exception):
                    await self._price_partial(ctx, dep, usage_final, text_len)
            await _put_frame(dl.StreamError(
                message, kind, status=status, etype=etype))
            # Marked only once the frame is actually queued: if the put itself
            # could not complete, a later attempt may still succeed, and the
            # flag's purpose is only to stop a *second* terminal frame — never
            # to suppress the first one.
            terminal_sent = True

        try:
            # The read loop below is watchdog-armed, so httpx's own read deadline
            # is lifted in favour of it (see `stream_read_timeout`): the scalar
            # provider timeout used to pre-empt the watchdog at
            # ``router_settings.timeout`` and, because a read timeout carries no
            # message, reach the client as a blank error.
            timeout = stream_read_timeout(dep, max(first_chunk_s, idle_s))
            try:
                cm = self._client.stream("POST", url, json=body, headers=headers,
                                         timeout=timeout)
                resp = await cm.__aenter__()
                resp_cm = cm
            except httpx.TransportError as e:
                # err_box + ready first: the caller parks on `ready.wait()`, so
                # a fault in the attempt bookkeeping below would strand it with
                # a dead pump (AUDIT #211's shape, on the pre-connect path).
                err_box[0] = WiwiError(
                    504 if "Timeout" in type(e).__name__ else 502,
                    "timeout" if "Timeout" in type(e).__name__
                    else "api_connection_error",
                    _transport_message(e), retryable=True)
                with contextlib.suppress(Exception):
                    ctx.note_attempt(f"{dep.group}/{dep.model_id}", dep.provider.name,
                                     key.label, type(e).__name__,
                                     int((time.monotonic() - t0) * 1000),
                                     model_id=dep.model_id)
                    _log_attempt(self.router, ctx, dep, key, type(e).__name__,
                                 int((time.monotonic() - t0) * 1000))
                ready.set()
                return
            if resp.status_code != 200:
                raw = await resp.aread()
                err = error_from_provider_status(resp.status_code,
                                                 raw.decode(errors="replace"),
                                                 dep.provider.name)
                _log_upstream_refusal(err, dep)
                ra = _parse_retry_after(resp.headers.get("retry-after"))
                if ra is not None:
                    err.retry_after = ra
                # On-demand token refresh: a 401 from an OAuth-backed provider
                # (Cline, WorkBuddy) usually means the access token was
                # rotated upstream. `_call_once` and `_complete_via_stream`
                # already do this; without it the path that serves every
                # streaming client request fails a recoverable auth error and
                # (in any_error mode) piles err_count onto a healthy key
                # (AUDIT #91). Refresh, rebuild headers from the live key, and
                # re-issue the connect once before surfacing the error.
                refresh_hook = self._resolve_refresh_hook(dep)
                refreshed = False
                if resp.status_code == 401 and refresh_hook is not None:
                    await resp_cm.__aexit__(None, None, None)
                    rotated = await refresh_hook(dep.provider.name, key.label)
                    if rotated:
                        live_key = dep.provider.get_key(key.label)
                        retry_key = (ProviderKeyRef(label=key.label,
                                                    secret=live_key.secret)
                                     if live_key is not None else key)
                        retry_headers = self._headers(adapter, retry_key, dep, ctx)
                        try:
                            cm = self._client.stream(
                                "POST", url, json=body, headers=retry_headers,
                                timeout=timeout)
                            resp = await cm.__aenter__()
                            resp_cm = cm
                        except httpx.TransportError as e:
                            err_box[0] = WiwiError(
                                502, "api_connection_error",
                                _transport_message(e), retryable=True)
                            with contextlib.suppress(Exception):
                                _log_attempt(self.router, ctx, dep, key,
                                             type(e).__name__,
                                             int((time.monotonic() - t0) * 1000))
                            ready.set()
                            return
                        refreshed = True
                        if resp.status_code == 200:
                            ctx.note_attempt(f"{dep.group}/{dep.model_id}",
                                             dep.provider.name, key.label,
                                             "ok_after_refresh",
                                             int((time.monotonic() - t0) * 1000),
                                             model_id=dep.model_id)
                            _log_attempt(self.router, ctx, dep, key,
                                         "ok_after_refresh",
                                         int((time.monotonic() - t0) * 1000))
                        else:
                            # Refresh happened but the retry also failed:
                            # surface the *retry's* error, not the stale 401.
                            raw = await resp.aread()
                            err = error_from_provider_status(
                                resp.status_code, raw.decode(errors="replace"),
                                dep.provider.name)
                            _log_upstream_refusal(err, dep)
                            ra = _parse_retry_after(
                                resp.headers.get("retry-after"))
                            if ra is not None:
                                err.retry_after = ra
                if not refreshed or resp.status_code != 200:
                    # on_result is called by execute_with_retries' except
                    # handler — don't double-count key errors here. The box and
                    # the event go first for the same reason as the arms above:
                    # a fault in the bookkeeping must not strand the caller on
                    # `ready.wait()` (AUDIT #211).
                    err_box[0] = err
                    ready.set()
                    with contextlib.suppress(Exception):
                        ctx.note_attempt(f"{dep.group}/{dep.model_id}",
                                         dep.provider.name, key.label,
                                         f"http_{resp.status_code}",
                                         int((time.monotonic() - t0) * 1000),
                                         model_id=dep.model_id)
                        _log_attempt(self.router, ctx, dep, key,
                                     f"http_{resp.status_code}",
                                     int((time.monotonic() - t0) * 1000))
                    await _close_upstream()
                    return
            # Connection established. `started`/`ready` are deliberately NOT set
            # here — they mark the first *body line*, i.e. that the upstream has
            # begun responding (AUDIT #356).
            client_gone = False
            grace_drain_s = self.router.settings.stream_grace_drain_s
            grace_deadline: float | None = None  # monotonic deadline for grace drain
            loop_limit = (self.router.settings.stream_loop_limit
                          if self.router.settings.stream_loop_detection else 0)
            # `allow_unframed`: envelope providers (Cline) answer with
            # one whole JSON object per line rather than framed SSE; without
            # this every content delta vanished and the client saw an empty
            # turn plus a spurious "ended without completion" (AUDIT #285).
            # Gated on provider type (round 194) — see the other stream arm.
            parser = LineSSEParser(
                allow_unframed=_allow_unframed_for(dep.provider.provider_type))
            # O(1) per token: tracks repetition runs for short periods only,
            # rather than rescanning the whole window every token.
            loop_detector = LoopDetector(loop_limit)
            # See the sibling comment on the other stream arm: httpx's own line
            # splitter tears any frame whose JSON payload carries a Unicode
            # line separator (AUDIT #566).
            line_iter = iter_sse_lines(resp.aiter_bytes(),
                                       resp.encoding or "utf-8").__aiter__()

            async def _apply_delta(deltas: list[dl.IRStreamDelta]) -> bool:
                """Route one decoded event's deltas; returns True = abort pump."""
                nonlocal text_len, usage_final, finish, saw_terminal, saw_content
                for d in deltas:
                    if isinstance(d, dl.StreamStart):
                        # Providers that report prompt/cache usage up front
                        # (Anthropic's ``message_start``) put it here, and
                        # ``message_delta`` repeats it at the end. Keep the
                        # opening copy on the attempt's own context: the
                        # consumer folds a resumed attempt's StreamStart into
                        # the single opening frame (AUDIT #159) and the closing
                        # frame may never arrive, so this is the only
                        # provider-reported prompt count `_price_partial` can
                        # use for an attempt that dies mid-stream.
                        ctx._stream_start_usage = d  # type: ignore[attr-defined]
                    if isinstance(d, dl.UsageFinal):
                        usage_final = d
                    elif isinstance(d, dl.Finish):
                        finish = d
                    elif isinstance(d, dl.StreamEnd):
                        saw_terminal = True
                        continue
                    elif isinstance(d, dl.StreamError):
                        # An adapter/provider error is already terminal. Queue
                        # exactly that one error, account for the partial turn,
                        # and stop reading before EOF can manufacture a second
                        # StreamError from the missing finish/[DONE] marker.
                        await _fail_stream(
                            d.message, d.kind, status=d.status, etype=d.etype)
                        return True
                    else:
                        if isinstance(d, (dl.TextDelta, dl.ThinkingDelta)):
                            if isinstance(d, dl.TextDelta):
                                text_len += len(d.text)
                            # Reasoning text is fed too: a model can run away
                            # inside its thinking trace, and a detector that
                            # only ever saw visible text reported nothing while
                            # the turn burned to the token limit (AUDIT #280).
                            if loop_detector.feed(d.text):
                                # A repetition loop is a model-quality failure,
                                # not a provider/key fault: do NOT feed the
                                # deployment cooldown or the key's err_count, or
                                # a healthy credential is retired (AUDIT #108).
                                await _fail_stream(
                                    f"model loop detected ({loop_limit} "
                                    f"repeating chunks)", "unknown", note=False)
                                await _close_upstream()
                                return True
                        elif isinstance(d, dl.ToolCallOpen):
                            _open_tools[d.index] = d.name
                            _arg_bufs[d.index] = []
                        elif isinstance(d, dl.ToolCallArgsDelta):
                            buf = _arg_bufs.get(d.index)
                            if buf is not None:
                                # Append, join at Close: string concatenation
                                # per fragment is O(n^2) and unbounded for a
                                # large argument payload (AUDIT #104).
                                buf.append(d.args_fragment)
                        elif isinstance(d, dl.ToolCallClose):
                            self._validate_closed_tool_args(
                                ctx, _tool_schemas, _open_tools, _arg_bufs, d.index)
                        if not client_gone:
                            await queue.put(d)
                        if isinstance(d, (dl.TextDelta, dl.ThinkingDelta,
                                          dl.ToolCallOpen)):
                            saw_content = True
                return False

            while True:
                budget = first_chunk_s if not saw_content else idle_s
                try:
                    line = await asyncio.wait_for(line_iter.__anext__(),
                                                  timeout=budget)
                except TimeoutError:
                    if not started:
                        # The upstream accepted the request and then said
                        # *nothing at all* within the pre-content budget. The
                        # client has received no frame on this attempt, so a
                        # different deployment can still answer it whole: box a
                        # retryable error and signal `ready` instead of failing
                        # the stream. `execute_with_retries` owns the key-pool
                        # and cooldown accounting here — calling
                        # `_note_stream_failure` as well would charge the same
                        # failure twice, which is the AUDIT #174 double-count
                        # (AUDIT #356).
                        err = WiwiError(
                            504, "timeout",
                            f"upstream produced no output within "
                            f"{_fmt_secs(budget)}s", retryable=True)
                        err_box[0] = err
                        latency = int((time.monotonic() - t0) * 1000)
                        with contextlib.suppress(Exception):
                            ctx.note_attempt(f"{dep.group}/{dep.model_id}",
                                             dep.provider.name, key.label,
                                             "idle_timeout", latency,
                                             model_id=dep.model_id)
                            _log_attempt(self.router, ctx, dep, key,
                                         "idle_timeout", latency)
                        ready.set()
                        await _close_upstream()
                        return
                    await _fail_stream(
                        (f"upstream produced no output within "
                         f"{_fmt_secs(budget)}s" if not saw_content
                         else f"upstream idle >{_fmt_secs(budget)}s between chunks"),
                        "timeout")
                    await _close_upstream()
                    return
                except StopAsyncIteration:
                    break
                if not started:
                    # First byte off the wire: the upstream is alive and
                    # responding. Only now is the attempt committed — signal the
                    # caller to start consuming, and from here on a fault is
                    # reported to the client instead of to the retry loop
                    # (AUDIT #356).
                    started = True
                    ready.set()
                if ctx.cancel.is_set():
                    if not client_gone:
                        client_gone = True
                        if grace_drain_s > 0:
                            # Grace drain: keep pumping upstream for billing
                            # accuracy. Set a deadline so we stop after
                            # grace_drain_s seconds, not after one line.
                            grace_deadline = time.monotonic() + grace_drain_s
                            continue
                        await _put_frame(dl.StreamError("client disconnected", "cancelled"))
                        break
                    else:
                        # Already in grace drain: stop if the deadline passed.
                        if grace_deadline is not None and time.monotonic() >= grace_deadline:
                            break
                        continue
                evt = parser.feed_line(line)
                if evt is None:
                    continue
                aborted = await _apply_delta(
                    adapter.decode_stream_event(evt.event, evt.data))
                if aborted:
                    return
            if not started:
                # A 200 whose body carried nothing at all: the upstream accepted
                # the request and then produced no output whatsoever. The client
                # received no frame on this attempt, so this belongs to the retry
                # loop, not the queue — queueing a terminal frame here would put
                # attempt 1's failure in front of whichever attempt answers next
                # (AUDIT #356).
                err_box[0] = WiwiError(
                    502, "api_connection_error",
                    "upstream closed before sending any output",
                    retryable=True)
                latency = int((time.monotonic() - t0) * 1000)
                with contextlib.suppress(Exception):
                    ctx.note_attempt(f"{dep.group}/{dep.model_id}", dep.provider.name,
                                     key.label, "no_output", latency,
                                     model_id=dep.model_id)
                    _log_attempt(self.router, ctx, dep, key, "no_output", latency)
                ready.set()
                await _close_upstream()
                return
            # Flush any frame buffered without a trailing blank line
            # (DeepSeek/B.A.I close with "data: [DONE]\n"). Without this the
            # final [DONE] stays buffered, is never seen, and the stream is
            # misread as a mid-stream drop.
            _flushed = parser.flush()
            if _flushed is not None:
                aborted = await _apply_delta(adapter.decode_stream_event(_flushed.event, _flushed.data))
                if aborted:
                    return
            # Any tool call still open here never got its ToolCallClose (a
            # Finish-only or [DONE]-sentinel tail makes that reachable), so
            # validate and release it now: the fragment buffers must not
            # outlive the stream, and the advisory violation signal should
            # cover the whole turn, not just the calls that closed cleanly.
            self._validate_leftover_tool_args(
                ctx, _tool_schemas, _open_tools, _arg_bufs)
            await _close_upstream()
            # upstream closed; on_result(200) already fired in
            # execute_with_retries when the stream started — don't double count.
            if not client_gone:
                ctx.note_attempt(f"{dep.group}/{dep.model_id}", dep.provider.name,
                                 key.label, "ok", int((time.monotonic() - t0) * 1000),
                                 model_id=dep.model_id)
                _log_attempt(self.router, ctx, dep, key, "ok",
                             int((time.monotonic() - t0) * 1000))
                dep.latencies.append(int((time.monotonic() - t0) * 1000))
            real_usage = usage_final or dl.UsageFinal()
            est_usage = real_usage
            if real_usage.prompt == 0:
                est_usage = await usage_fallback(ctx, dep, real_usage, text_len)
            self._price_stream(ctx, dep, est_usage)
            if not client_gone:
                # Decide truncation BEFORE the usage frame goes out. The
                # usage frame is the client's "this request delivered N
                # tokens" signal — OpenAI clients read it as the tail of a
                # completed turn, and the Anthropic encoder keeps it for the
                # final message_delta. Emitting it and *then* declaring the
                # stream failed handed the client a contradictory terminal
                # (usage, then StreamError). Billing is unaffected either
                # way: the partial delivery was priced just above, and
                # ``_fail_stream`` carries the same usage into the log.
                if finish is None and not saw_terminal:
                    # Ended with no finish_reason and no [DONE]: the body just
                    # stopped. That is a truncation whether or not usage
                    # arrived — the client is billed for tokens it never got
                    # a finish_reason for and the key still looks healthy.
                    # [DONE] is the only clean end-of-stream marker that
                    # legitimately replaces a finish_reason (DeepSeek/B.A.I).
                    await _fail_stream(
                        "upstream stream ended without completion", "connection",
                        price=False)
                    return
                await _put_frame(est_usage)
                if finish is None:
                    # DeepSeek/B.AI and other OpenAI-compatible servers signal
                    # completion purely with [DONE], omitting a trailing
                    # finish_reason/usage chunk. Treat a [DONE]-terminated
                    # stream as a clean "stop" so the client's OpenAI SDK sees
                    # a finish_reason instead of a truncated stream.
                    finish = dl.Finish("stop")
                # The terminal pair goes out together and before any key-pool
                # bookkeeping: `on_result_locked`/`record_success` touch the
                # provider's credential store, and a fault there used to leave
                # the stream with a usage frame and no terminal at all — the
                # client parked forever on a request that had already
                # succeeded (AUDIT #211).
                await _put_frame(finish or dl.Finish("stop"))
                await _put_frame(dl.StreamEnd())
                terminal_sent = True
                # AUDIT #6: credit the key only now that the stream actually
                # completed. `execute_with_retries` used to record on_result(200)
                # at *connect* time, which reset err_count to 0 — so a key that
                # connects and then dies mid-stream never accumulated a
                # retirement streak and kept getting picked first.
                with contextlib.suppress(Exception):
                    await dep.provider.on_result_locked(
                        real_key, 200, None,
                        failover_mode=self.router.settings.failover_mode,
                        key_max_consecutive_fails=(
                            self.router.settings.key_max_consecutive_fails))
                # AUDIT #79: execute_with_retries' graduation write is skipped
                # for streams (`ctx._defer_key_credit` is True), so graduate the
                # deployment here — otherwise a streaming-only deployment that
                # the healer restored stays in probation (and demoted by the
                # fresh filter) forever.
                if getattr(dep, "probation", False):
                    dep.probation = False
                # AUDIT #93: a cleanly completed stream also decays the
                # deployment's failure streak (the non-streaming path does this
                # in execute_with_retries).
                dep.record_success()
        except asyncio.CancelledError:
            # client went away mid-stream: still release the upstream response,
            # or the pooled socket stays checked out until GC.  Price the
            # partial delivery so the log and virtual-key spend reflect
            # tokens actually consumed before the disconnect.
            if started:
                # Shielded: we are already being cancelled, so an unshielded
                # await would be interrupted immediately and skip billing.
                with contextlib.suppress(Exception):
                    await asyncio.shield(self._price_partial(
                        ctx, dep, usage_final, text_len))
                await asyncio.shield(asyncio.wait_for(_close_upstream(), timeout=5.0))
            raise
        except Exception as e:  # noqa: BLE001
            if not started:
                # Set the box and the event before anything that can fail:
                # `call_one`/`_attempt_resume` park on `await ready.wait()`, so
                # a fault raised by the bookkeeping below (a proxy-log sink, a
                # metrics hook) would strand them there with the pump already
                # dead — the same never-completing shape AUDIT #211 describes
                # for the mid-stream arm.
                #
                # Reaching here means the upstream produced *no* byte at all, so
                # this is a retryable pre-content failure and the retry loop can
                # still hand the request to a different deployment or key
                # (AUDIT #356). Classify a transport failure the way the
                # connect-time wrap does, and never emit a blank message.
                is_transport = isinstance(e, httpx.TransportError)
                timed_out = "Timeout" in type(e).__name__
                err_box[0] = WiwiError(504 if (is_transport and timed_out) else 502,
                                       "timeout" if timed_out
                                       else "api_connection_error",
                                       (_transport_message(e) if is_transport
                                        else f"stream pump error: "
                                             f"{type(e).__name__}: {e}"),
                                       retryable=True)
                with contextlib.suppress(Exception):
                    ctx.note_attempt(f"{dep.group}/{dep.model_id}", dep.provider.name,
                                     key.label, f"error:{type(e).__name__}",
                                     int((time.monotonic() - t0) * 1000),
                                     model_id=dep.model_id)
                    _log_attempt(self.router, ctx, dep, key,
                                 f"error:{type(e).__name__}",
                                 int((time.monotonic() - t0) * 1000))
                ready.set()
            else:
                # Mid-stream error — can't retry; bill partial delivery, feed
                # health stats, send error to client. `_fail_stream` guarantees
                # the terminal frame even when the accounting awaits raise: an
                # unguarded fault here killed the pump before it queued
                # anything, and the consumer — parked on `await queue.get()`
                # with no timeout — never woke (AUDIT #211).
                #
                # `str(e)` is blank for httpx's timeout exceptions, which left
                # the client with a message-less StreamError; `_transport_message`
                # names the failure and keeps the exception class visible
                # (AUDIT #356).
                await _fail_stream(
                    (_transport_message(e) if isinstance(e, httpx.TransportError)
                     else str(e) or f"stream pump error: {type(e).__name__}"),
                    "timeout" if "Timeout" in type(e).__name__ else "connection")
        finally:
            # Safety net for the `ready` contract. `call_one`/`_attempt_resume`
            # park on `await ready.wait()`, so any exit that leaves it unset
            # strands them on a pump that is already dead — the never-completing
            # shape AUDIT #211 describes. Since `ready` moved to the first
            # upstream byte (AUDIT #356) there are more ways to leave the read
            # loop before it than there were, so the guarantee is made here,
            # once, rather than re-derived per arm.
            if not ready.is_set() and err_box[0] is None:
                err_box[0] = WiwiError(
                    502, "api_connection_error",
                    "upstream produced no output", retryable=True)
            if not ready.is_set():
                ready.set()
            # Moved out of the two arms above (and out of the happy path's own
            # explicit call, which is idempotent) so the upstream connection is
            # released on EVERY exit, including a fault raised by the failure
            # handler itself (AUDIT #211).
            await _close_upstream()

    async def _note_stream_failure(self, dep: Deployment, real_key,
                                   ctx: RequestContext | None = None,
                                   status: int | None = None,
                                   etype: str | None = None) -> None:
        """Feed deployment cooldowns and key health from one stream failure.

        Most transport failures have no HTTP status and retain the historical
        502 signal. When an adapter preserved a provider type without a numeric
        status, derive the same classification used by pre-connect failures. The
        shared ``status_for_key_pool`` policy then decides whether the event says
        anything about key health at all (for example, entitlement/policy errors
        must leave the credential alone).
        """
        # First, before anything that can raise: the resume path reads this to
        # keep the dropped credential out of its next pick (AUDIT #627). Read
        # defensively, like ``request_id`` below — this runs under
        # ``suppress``, so a raise here would silently skip the accounting and
        # the proxy event that follow it.
        failed_keys = getattr(ctx, "stream_failed_keys", None)
        label = getattr(real_key, "label", None)
        if failed_keys is not None and label is not None:
            failed_keys.add((dep.provider.name, label))
        if (isinstance(status, int) and not isinstance(status, bool)
                and 400 <= status <= 599):
            health_status = status
        else:
            health_status = {
                "invalid_request_error": 400,
                "context_window_exceeded": 400,
                "content_policy_violation": 400,
                "authentication_error": 401,
                "permission_error": 403,
                "not_found_error": 404,
                "timeout": 504,
                "rate_limit_error": 429,
                "service_unavailable": 503,
                "overloaded_error": 529,
            }.get(etype or "", 502)
        pool_status = status_for_key_pool(WiwiError(
            health_status, etype or "api_error", "stream failure"))
        if deployment_scoped_failure(health_status, None):
            dep.record_fail(self.router.settings.allowed_fails,
                            self.router.settings.cooldown_time)
        self.router.log_proxy(
            "warn",
            f"stream to {dep.group}/{dep.model_id} "
            f"[{dep.provider.name}/{getattr(real_key, 'label', '?')}] "
            f"failed mid-stream",
            getattr(ctx, "request_id", ""),
        )
        if real_key is None:
            return
        # In "standard" failover mode `on_result` handles only 429/401/403 and
        # silently discards a 5xx, so the penalty below would vanish entirely.
        # Count it here for that mode only: in "any_error" (default)
        # `on_result` already increments err_count, and doing both would
        # double-count and retire keys at half the configured threshold.
        if (self.router.settings.failover_mode == "standard"
                and pool_status is not None
                and pool_status not in {401, 403, 429}):
            real_key.err_count += 1
        if pool_status is not None:
            await dep.provider.on_result_locked(
                real_key, pool_status, None,
                failover_mode=self.router.settings.failover_mode,
                key_max_consecutive_fails=self.router.settings.key_max_consecutive_fails)

    def _validate_closed_tool_args(
        self,
        ctx: RequestContext,
        tool_schemas: dict[str, dict[str, Any]],
        open_tools: dict[int, str],
        arg_bufs: dict[int, list[str]],
        index: int,
    ) -> None:
        """Validate one closed tool call's args against the request's schema.

        Violations are logged by ``validate_tool_args`` and appended to
        ``ctx.metadata["tool_args_violations"]`` — the tool call still reaches
        the client (validation is advisory; agents handle their own errors).
        Oversize args skip validation and get flagged without parsing.

        State is consumed unconditionally, *before* any early return: a Close
        for an index that never opened must not leave its fragment buffer
        behind, or a later call that reuses the index joins the stale
        fragments into its own args (the adapters' index-reuse path makes
        that reachable).
        """
        name = open_tools.pop(index, None)
        raw = "".join(arg_bufs.pop(index, []))
        if name is None:
            return  # never opened (or already handled): nothing to validate
        self._check_tool_args(ctx, name, raw, tool_schemas.get(name))

    def _check_tool_args(
        self,
        ctx: RequestContext,
        name: str,
        raw: str,
        schema: dict[str, Any] | None,
    ) -> None:
        """Validate one tool call's accumulated args; flag, never raise."""
        if not schema:
            return  # undeclared tool / no schema: nothing to check against
        if len(raw.encode("utf-8", "replace")) > MAX_TOOL_ARGS_BYTES:
            _flag(ctx, f"tool '{name}': arguments exceed "
                       f"{MAX_TOOL_ARGS_BYTES} byte cap")
            return
        valid, msg = validate_tool_args(name, raw, schema)
        if not valid:
            _flag(ctx, msg)

    def _validate_leftover_tool_args(
        self,
        ctx: RequestContext,
        tool_schemas: dict[str, dict[str, Any]],
        open_tools: dict[int, str],
        arg_bufs: dict[int, list[str]],
    ) -> None:
        """Validate any tool call still open when the stream ends.

        An adapter is supposed to emit a ``ToolCallClose`` for every open
        index, but the ``Finish``-only and ``[DONE]``-sentinel paths make a
        missing Close reachable. Validating here keeps the advisory signal
        complete and, more importantly, empties both dicts so nothing is
        retained past the stream.
        """
        for index in sorted(open_tools):
            self._validate_closed_tool_args(
                ctx, tool_schemas, open_tools, arg_bufs, index)

    async def _price_partial(self, ctx: RequestContext, dep: Deployment,
                             usage_final: dl.UsageFinal | None,
                             text_len: int) -> None:
        """Price what was delivered even when the stream failed, so virtual-key
        spend reflects tokens actually consumed.

        Async because the estimator runs tiktoken, which blocks; this is called
        from the stream pump, so the sync variant stalled the event loop for
        every concurrent request (AUDIT #33).
        """
        u = usage_final or dl.UsageFinal()
        if u.prompt == 0:
            u = await usage_fallback(ctx, dep, u, text_len)
        self._price_stream(ctx, dep, u)

    def _price(self, ctx: RequestContext, dep: Deployment, u: ir.Usage) -> None:
        model_key = f"{dep.provider.provider_type}/{dep.model_id}"
        ctx.usage = u
        # Reconcile the deployment's admission-time tpm estimate with the
        # provider-reported usage, so one request is charged once against the
        # cap, not estimate + actual (AUDIT #101).
        dep.settle_tokens(ctx.request_id, u.prompt_tokens + u.completion_tokens)
        # The adapter's own statement about its usage object wins over the
        # wire-shape inference. ``None`` keeps the historical behaviour, so a
        # decoder that has not learned to record the convention prices exactly
        # as it did before (`prompt_includes_cached`).
        includes_cached = (u.cached_in_prompt if u.cached_in_prompt is not None
                           else prompt_includes_cached(dep))
        state = self.cost.cost_with_status(
            model_key, u.prompt_tokens, u.completion_tokens, u.cached_tokens,
            u.cache_creation_tokens, includes_cached,
            provider_type=dep.provider.provider_type,
            provider_name=dep.provider.name)
        ctx.cost = state.cost
        ctx.cache_hit = u.cached_tokens > 0
        ctx.metadata["cache_savings"] = self._cache_savings(dep, model_key, u)
        if state.unpriced:
            # An unpriced model bills $0.00, which reads as "free" rather than
            # "unknown". The metadata keys this used to write had no reader
            # anywhere (AUDIT #536), so say it where an operator looks — the
            # proxy log, beside the request. The caller's own surface is the
            # ``x-wiwi-unpriced-model`` header the app sets at admission.
            log.warning("unpriced_model", model=model_key,
                        provider=dep.provider.name, group=dep.group,
                        prompt_tokens=u.prompt_tokens,
                        completion_tokens=u.completion_tokens)

    def _cache_savings(self, dep: Deployment, model_key: str,
                       u: ir.Usage) -> float:
        """Dollars saved by provider-side prompt caching at this model's rates.

        Resolves through the deployment's provider so the savings use the same
        scoped rate as the cost — otherwise the logged savings contradict the
        logged cost, and can exceed the input cost actually charged.
        """
        p = self.cost._lookup(model_key, dep.provider.provider_type,
                              dep.provider.name)
        if not p or u.cached_tokens <= 0:
            return 0.0
        input_rate = p["input_cost_per_token"]
        cache_rate = p.get("cache_read_input_cost_per_token", input_rate)
        return round(u.cached_tokens * max(0.0, input_rate - cache_rate), 8)

    def _price_stream(self, ctx: RequestContext, dep: Deployment,
                      u: dl.UsageFinal) -> None:
        model_key = f"{dep.provider.provider_type}/{dep.model_id}"
        # Publish the priced frame on the context, next to the usage it was
        # derived from. ``_stream_usage`` is what the encoder reports the
        # client's usage block from, and what ``merge_resume_context`` sums a
        # resumed attempt into — but its only other writer was the server's
        # ``_capture_delta``, which runs solely when prompt capture is on
        # (``store_prompts_in_spend_logs`` or a Responses store). Under the
        # default config that left the field None, so after a mid-stream
        # failover the merge had nothing to add: the client saw the last
        # attempt's tokens while spend billed every attempt (the same
        # divergence AUDIT_REPORT M5 records for ``> 1`` retries). Publishing
        # here, at the one place every streaming cost is finalized — the pump,
        # ``_price_partial`` and the force-stream arm all route through it —
        # makes the readers independent of an unrelated capture setting.
        ctx._stream_usage = u  # type: ignore[attr-defined]
        ctx.usage = ir.Usage(prompt_tokens=u.prompt, completion_tokens=u.output,
                             cached_tokens=u.cached, reasoning_tokens=u.reasoning,
                             estimated=u.estimated,
                             cache_creation_tokens=u.cache_creation,
                             cached_in_prompt=u.cached_in_prompt)
        # Settle the deployment's admission-time estimate against actual usage
        # (AUDIT #101) — see `_price`.
        dep.settle_tokens(ctx.request_id, u.prompt + u.output)
        # Same precedence as `_price`: the adapter's recorded convention beats
        # the deployment's wire-shape heuristic.
        includes_cached = (u.cached_in_prompt if u.cached_in_prompt is not None
                           else prompt_includes_cached(dep))
        state = self.cost.cost_with_status(
            model_key, u.prompt, u.output, u.cached, u.cache_creation,
            includes_cached,
            provider_type=dep.provider.provider_type,
            provider_name=dep.provider.name)
        ctx.cost = state.cost
        ctx.cache_hit = u.cached > 0
        ctx.metadata["cache_savings"] = self._cache_savings(dep, model_key,
                                                            ctx.usage)
        if state.unpriced:
            # Same disposition as ``_price``: the log line is the surface
            # (AUDIT #536).
            log.warning("unpriced_model", model=model_key,
                        provider=dep.provider.name, group=dep.group,
                        prompt_tokens=u.prompt, completion_tokens=u.output)


def flatten_request_text(ctx: RequestContext) -> str:
    """All request text that costs prompt tokens, as one string.

    Used by the streaming fallback estimator (when upstream omits usage) and
    by ``/v1/messages/count_tokens``, so both agree on what a prompt "costs".
    Tool *schemas* are included: they are serialized into every request and
    are a large share of a real agent prompt — omitting them undercounted
    Claude Code-style traffic by thousands of tokens (AUDIT #130).

    Text only. Binary media (``ImagePart.b64``, ``DocumentPart.b64``) is not
    representable here and is accounted separately by
    :func:`media_tokens` — see :func:`estimate_request_tokens`.
    """
    out = []
    for m in ctx.ir_req.messages:
        for p in m.parts:
            if isinstance(p, ir.TextPart):
                out.append(p.text)
            elif isinstance(p, ir.ToolResultPart):
                out.append(p.content)
                # Multimodal tool results (screenshots etc.) carry no text of
                # their own; their payload is counted by media_tokens.
                out.extend(img.url or img.file_id or "" for img in p.images)
            elif isinstance(p, ir.ThinkingPart):
                out.append(p.text)
            elif isinstance(p, ir.ToolUsePart):
                # Include the tool name and JSON-serialized args so tool-use
                # turns contribute to the prompt-token estimate.
                out.append(p.name)
                out.append(p.raw_args or orjson.dumps(p.args).decode())
            elif isinstance(p, ir.ImagePart):
                out.append(p.url or p.file_id or "")
            elif isinstance(p, ir.DocumentPart):
                out.append(p.url or p.name or "")
                out.append(p.context or "")
    for t in ctx.ir_req.tools:
        out.append(t.name)
        out.append(t.description or "")
        if t.parameters_json_schema:
            out.append(orjson.dumps(t.parameters_json_schema).decode())
    # Coerce at the join rather than at each append: a codec that failed to
    # guard a typed-wrong field (AUDIT #184: a non-string ``text``/``name`` from
    # a sloppy client) used to make this raise ``TypeError``, and the estimator
    # is called from the stream pump — so the pump died mid-stream with no
    # terminal frame and the client hung forever (AUDIT #211). The estimator
    # must be total: it is the fallback for a provider that omitted usage, i.e.
    # the normal case for streaming-only upstreams. One pass here covers every
    # field above (present and future) instead of a guard per append.
    # ``None`` contributes nothing rather than the literal "None", so an
    # optional field left unset does not add a phantom token to the estimate.
    return " ".join(
        v if isinstance(v, str) else "" if v is None else str(v) for v in out)


def media_tokens(ctx: RequestContext) -> int:
    """Prompt tokens contributed by binary media in the request.

    Separate from :func:`flatten_request_text` because base64 payloads are not
    text: they are billed by decoded size, not by character count. Counting
    only ``url``/``file_id`` (the old behaviour) made every inline image and
    PDF free — a 300 KB screenshot reported 7 tokens instead of ~1500 — which
    is what let Claude Code's auto-compact window silently overrun.
    """
    total = 0
    for m in ctx.ir_req.messages:
        for p in m.parts:
            if (isinstance(p, (ir.ImagePart, ir.DocumentPart))
                    and p.b64):
                total += estimate_media_tokens(len(p.b64), p.mime)
            elif isinstance(p, ir.ToolResultPart):
                for img in p.images:
                    if img.b64:
                        total += estimate_media_tokens(len(img.b64), img.mime)
    return total


async def estimate_request_tokens(ctx: RequestContext, model: str | None) -> int:
    """Total prompt tokens for a request: text + binary media.

    The single entry point for both ``/v1/messages/count_tokens`` and the
    stream pump's usage fallback, so the number reported to the client and the
    number the gateway bills against can never drift apart.
    """
    text = await estimate_tokens_async(flatten_request_text(ctx), model)
    return text + media_tokens(ctx)


def build_log_event(ctx: RequestContext) -> LogEvent:
    latency_ms = (time.monotonic() - ctx.started) * 1000
    ttft = ((ctx.first_token_at - ctx.started) * 1000
            if ctx.first_token_at else 0.0)
    stream_secs = ((ctx.last_token_at - ctx.first_token_at)
                   if ctx.first_token_at and ctx.last_token_at else 0.0)
    u = ctx.usage
    # Throughput (output tokens/sec) — OpenRouter's "throughput" metric, and
    # the generation phase ONLY: completion tokens over the span between the
    # first and last token, which excludes queueing and prefill.
    #
    # A non-streaming request has no separable generation phase (the whole
    # response arrives at once), so it reports tps == 0 and is excluded from
    # TPS aggregates. This used to fall back to completion_tokens / total
    # latency, which put a measure that includes prefill and queueing into the
    # same quantile family as one that does not. Consumers that need to know
    # how much of their traffic a TPS figure describes read `tps_sample_ratio`
    # alongside it.
    tps = 0.0
    if u and u.completion_tokens > 0 and stream_secs > 0.05:
        tps = u.completion_tokens / stream_secs
    auth = ctx.auth
    evt = LogEvent(
        stream="request", ts=time.time(), request_id=ctx.request_id,
        surface=ctx.surface, key_alias=getattr(auth, "alias", ""),
        key_id=getattr(auth, "key_id", ""),
        model_group=ctx.group or "", provider=(ctx.deployment.provider.name
                                               if ctx.deployment else ""),
        provider_key_label=(getattr(ctx.provider_key, "label", "") if ctx.provider_key else ""),
        status=ctx.status, error_code=(ctx.error.etype if ctx.error else ""),
        error_message=_error_message_for_log(ctx.error),
        tok_in=u.prompt_tokens if u else 0,
        tok_cached=u.cached_tokens if u else 0,
        tok_cache_creation=u.cache_creation_tokens if u else 0,
        tok_reasoning=u.reasoning_tokens if u else 0,
        tok_out=u.completion_tokens if u else 0,
        # True when the counts above came from wiwi's local estimator rather
        # than the provider (AUDIT #131) — a spend report must not present an
        # estimate as provider-reported fact.
        usage_estimated=bool(u.estimated) if u else False,
        tps=round(tps, 2), ttft_ms=round(ttft, 1), latency_ms=round(latency_ms, 1),
        cost=ctx.cost, was_stream=ctx.ir_req.stream, cache_hit=ctx.cache_hit,
        cache_savings=ctx.metadata.get("cache_savings", 0.0),
        response_cache_hit=bool(ctx.metadata.get("response_cache_hit")),
        translation_warnings=ctx.metadata.get("translation_warnings", []),
        attempts=[{"deployment": a.deployment, "provider": a.provider,
                   "key": a.provider_key_label, "status": a.status,
                   "latency_ms": a.latency_ms,
                   "model_id": a.model_id} for a in ctx.attempts],
        request_body=ctx.metadata.get("request_body"),
        response_body=ctx.metadata.get("response_body"),
    )
    return evt



def _build_url(adapter, dep: Deployment, key: ProviderKeyRef, stream: bool) -> str:
    """Build the upstream URL — delegates to the shared recovery.build_url."""
    return build_url(adapter, dep.provider.base_url, dep.model_id,
                     dep.provider.provider_type, stream, key)


def _parse_retry_after(value: str | None) -> float | None:
    """Delegate to the shared recovery primitive (delta-seconds + HTTP-date)."""
    return parse_retry_after(value)


