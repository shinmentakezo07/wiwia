"""Realtime WebSocket relay and session billing helpers.

Extracted from ``server/app.py`` so the route, the relay, and the billing tail
live together in a module that does not import the app factory. The public
names are re-exported by ``server/app.py`` because existing tests and the
system router read ``_RT_COUNTERS`` / ``_bill_realtime_session`` from there.
"""

from __future__ import annotations

import asyncio
import contextlib

import orjson
import structlog

from wiwi.core.gateway import build_log_event
from wiwi.ir import types as ir

_rt_log = structlog.get_logger("wiwi.realtime")

# Process-lifetime realtime loss counters, surfaced on /health next to
# ``spend_charge_failures``. They cannot be derived from the request-log ring:
# a session wiwi could not price is precisely one that is *absent* from it, so
# without a counter the gap between wiwi's books and the upstream's is
# invisible (AUDIT #347). Module-level rather than on ``AppState`` so the
# realtime relay — which runs on both the HTTP and the WebSocket path — has one
# counter regardless of which surface is looking.
_RT_COUNTERS: dict[str, int] = {"usage_missing": 0}

# How long the upstream pump is given to deliver a trailing frame after
# ``max_session_s`` cuts the session. ``response.done`` — the frame that carries
# the turn's usage, and always the LAST frame of that turn — is exactly the one
# a cap firing mid-turn is likely to interrupt, so cancelling both pumps the
# instant the cap fires bills real tokens at $0.
_RT_USAGE_GRACE_S = 0.75


async def _close_quietly(ws) -> None:
    """Close *ws*, tolerating an already-closed peer.

    Both relay directions close the other socket as they finish, so a peer that
    ended first will already be closed here — and Starlette's ``websockets``
    client raises rather than no-op in that case.
    """
    with contextlib.suppress(Exception):
        await ws.close()


def _realtime_usage(text: str) -> tuple[int, int] | None:
    """Extract ``(prompt, completion)`` from a usage-bearing session event.

    Reads defensively: a frame that is not JSON, or that carries no ``usage``,
    yields None instead of raising. A malformed frame must never tear down a
    live audio session — the relay's job is to carry bytes, and failing to bill
    one event under-counts one turn, while raising drops the call.
    """
    try:
        event = orjson.loads(text)
    except orjson.JSONDecodeError:
        return None
    if not isinstance(event, dict):
        return None
    response = event.get("response")
    usage = event.get("usage")
    if not isinstance(usage, dict) and isinstance(response, dict):
        usage = response.get("usage")
    if not isinstance(usage, dict):
        return None
    try:
        return (int(usage.get("input_tokens") or 0),
                int(usage.get("output_tokens") or 0))
    except (TypeError, ValueError):
        return None


async def _realtime_relay(client_ws, upstream_ws,
                          rt_settings) -> tuple[int, int] | None:
    """Pump text frames both ways until either side closes or the cap fires.

    Frames pass through byte-for-byte in both directions. The realtime session
    protocol is stateful and ordered — ``session.update`` mutates server-side
    state that later turns depend on, and conversation items are referenced
    rather than resent — so wiwi reads it and never rewrites it.

    Returns the session's peak ``(prompt, completion)`` pair, or None.
    """
    peak: list[tuple[int, int]] = []

    async def absorb_upstream_frame(frame) -> None:
        """Forward one upstream frame verbatim, remembering any usage it bears.

        ``websockets.connect`` is opened without ``decode=True``, so ``recv()``
        yields ``str | bytes`` — and the realtime protocol is not all-JSON:
        audio responses arrive as binary frames. The two pump directions used
        to disagree about that: the client side iterated ``iter_text()`` while
        the upstream side assumed ``str``. One binary frame therefore raised
        ``TypeError: a bytes-like object is required`` on ``'"usage"' in frame``,
        the blanket ``except`` swallowed it, and the ``finally`` closed the
        *client* socket — a single audio chunk killed a live session, logged at
        ``debug`` where nothing in a default configuration could see it
        (AUDIT #347). Only a ``str`` can carry a JSON usage event.
        """
        if isinstance(frame, (bytes, bytearray, memoryview)):
            await client_ws.send_bytes(bytes(frame))
            return
        # Bill on the peak, never the sum. response.done and the
        # preceding item-done events restate overlapping windows of the
        # same conversation, and a resumed response restates its input,
        # so summing inflates every multi-turn session.
        if '"usage"' in frame:
            got = _realtime_usage(frame)
            if got is not None and (
                    not peak or got[0] + got[1] > peak[0][0] + peak[0][1]):
                peak[:] = [got]
        await client_ws.send_text(frame)

    async def from_client() -> None:
        try:
            async for frame in client_ws.iter_text():
                await upstream_ws.send(frame)
        except Exception as exc:  # noqa: BLE001 — ends this direction only
            # A client disconnecting mid-session is the normal end of a
            # realtime call, not an error worth a stack trace. Recorded as
            # debug so an operator can still see *why* a session ended.
            _rt_log.debug("realtime client stream ended", error=str(exc)[:200])
        finally:
            await _close_quietly(upstream_ws)

    async def from_upstream() -> None:
        try:
            async for frame in upstream_ws:
                await absorb_upstream_frame(frame)
        except Exception as exc:  # noqa: BLE001
            # Raised to info from debug (AUDIT #347): an unexpected end of the
            # upstream direction closes the client socket from under a live
            # session, and at debug it was indistinguishable from silence.
            _rt_log.info("realtime upstream stream ended",
                         error=str(exc)[:200], error_type=type(exc).__name__)
        finally:
            await _close_quietly(client_ws)

    tasks = [asyncio.ensure_future(from_client()),
             asyncio.ensure_future(from_upstream())]
    try:
        await asyncio.wait(tasks, timeout=rt_settings.max_session_s,
                           return_when=asyncio.FIRST_COMPLETED)
        # ``max_session_s`` fired with both directions still live: the turn in
        # flight is cut mid-stream, and the usage event pricing it may be
        # trailing right behind. Give the upstream pump a short grace window
        # before cancelling, or a session cut at the cap bills real tokens at
        # $0 and leaves no row to reconcile (AUDIT #347). Only on the timeout
        # path — when a direction genuinely finished, there is nothing to wait
        # for and holding the session open would be a behaviour change.
        if all(not task.done() for task in tasks):
            await asyncio.wait([tasks[1]], timeout=_RT_USAGE_GRACE_S)
    finally:
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
    return peak[0] if peak else None


async def _bill_realtime_session(state, info, ctx, dep,
                                 usage: tuple[int, int] | None,
                                 *, status: int = 200,
                                 stop_reason: str = "realtime_session") -> None:
    """Price one realtime session and write its single request-log row.

    Billed on the *peak* usage the upstream reported, not the sum of its events,
    and charged exactly once — at close. Per-event rows would cost a DB write per
    audio-chunk batch and make the request log unreadable; per-turn charges
    would double-count, because the realtime protocol restates overlapping
    windows of the same conversation across several events.

    *usage* is None — or a zero pair — when the session produced no usage
    event at all: the handshake failed or timed out, upstream answered 401/5xx,
    or ``max_session_s`` cut the session before a ``response.done``. This used
    to ``return`` *before* the log write, and the route additionally gated the
    whole call on ``if usage is not None``, so those sessions left no row, no
    status, no stop reason and no counter (AUDIT #347). A key whose only
    traffic was realtime then showed a permanently flat ``spend_to_date`` and
    an empty Request Logs tab, with nothing to reconcile against the upstream
    bill. Every session that passed admission is now logged; the missing usage
    is itself the thing an operator has to be able to see. Every HTTP surface
    has always logged unconditionally.
    """
    ctx.deployment = dep
    ctx.status = status
    ctx.stop_reason = stop_reason
    prompt_tokens, completion_tokens = usage if usage is not None else (0, 0)
    if prompt_tokens <= 0 and completion_tokens <= 0:
        # Nothing to price, but the session happened. The zero counts are
        # marked *estimated*: they are zero because nothing was reported, not
        # because the provider said zero, and a spend report must never present
        # the latter as fact (AUDIT #131).
        ctx.usage = ir.Usage(prompt_tokens=0, completion_tokens=0, estimated=True)
        _RT_COUNTERS["usage_missing"] += 1
        _rt_log.warning("realtime session closed with no usage",
                        request_id=ctx.request_id, status=status,
                        stop_reason=stop_reason,
                        provider=dep.provider.name,
                        key_id=getattr(info, "key_id", ""),
                        model_group=ctx.group)
        state.logs.log_request(build_log_event(ctx))
        return
    model_key = f"{dep.provider.provider_type}/{dep.model_id}"
    priced = state.cost.cost(
        model_key, prompt_tokens, completion_tokens,
        provider_type=dep.provider.provider_type,
        provider_name=dep.provider.name)
    ctx.usage = ir.Usage(prompt_tokens=prompt_tokens,
                         completion_tokens=completion_tokens)
    dep.settle_tokens(ctx.request_id, prompt_tokens + completion_tokens)
    ctx.cost = priced
    if state.auth is not None:
        # Charge the virtual key for real tokens consumed. This used to call
        # ``state.auth.record_spend(...)`` — a method AuthService never had
        # (its real surface is ``update_spend`` / ``apply_spend_trueup``), so
        # every call raised AttributeError and the surrounding
        # ``contextlib.suppress`` swallowed it: a session was priced, logged and
        # shown in the console, but spend_to_date never moved, so a
        # budget-capped key accrued realtime cost for free and its cap never
        # tripped (AUDIT #345). Use the unconditional true-up, matching what
        # ``record_spend`` applies for a request that already crossed its cap:
        # the upstream really served these tokens, so the cap must not reject
        # them; it only blocks FUTURE requests.
        try:
            await state.auth.apply_spend_trueup(info.key_id, priced)
        except Exception as e:  # noqa: BLE001 — accounting must never break a served session
            # Loud, counted, and never swallowed silently (AUDIT #179/#345): a
            # realtime session that cannot be charged is money the budget cap
            # is not enforcing, and it must be visible in /health and /metrics.
            state.spend_charge_failures += 1
            _rt_log.error("realtime_spend_charge_failed", key_id=info.key_id,
                          cost=priced, error=type(e).__name__, detail=str(e))
    state.logs.log_request(build_log_event(ctx))
    _rt_log.info("realtime_session_billed", request_id=ctx.request_id,
                 status=status, stop_reason=stop_reason,
                 model_group=ctx.group, provider=dep.provider.name,
                 key_id=getattr(info, "key_id", ""),
                 prompt_tokens=prompt_tokens,
                 completion_tokens=completion_tokens, cost=priced)
