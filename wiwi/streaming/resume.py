"""StreamTape: bounded ring-buffer of emitted deltas for mid-stream failover
and client-side SSE resumption.

Two roles:
1. **Mid-stream failover**: on upstream death after content has flowed, the tape
   holds the text deltas already emitted so a retry can prepend them as an
   assistant-prefix continuation request (Anthropic capture-and-resume pattern).
2. **Last-Event-ID replay**: when a client reconnects with ``Last-Event-ID``,
   the tape replays missed deltas.

The tape is bounded by max_bytes (default 256 KiB). When full, oldest deltas
are evicted — this means only the most recent ~256 KiB of streamed content is
available for resume/replay, which is sufficient for continuation requests.
"""

from __future__ import annotations

from collections import deque
from dataclasses import dataclass

import orjson

from wiwi.streaming import deltas as dl

# Sentinel for deltas that don't carry client-visible content (control only).
_SKIP_TAPE_TYPES = (dl.StreamStart, dl.StreamEnd, dl.StreamError)


@dataclass
class TapeEntry:
    """One delta + the monotonic event id assigned at emission time."""
    seq: int
    delta: dl.IRStreamDelta


def fold_thinking_parts(deltas) -> list:
    """Fold a delta sequence into structured ThinkingParts.

    THE thinking-block fold, shared by the resume tape
    (``StreamTape.replay_thinking_parts``) and the force-stream turn
    (``Gateway._complete_via_stream``): consecutive ThinkingDeltas form one
    block, a delta carrying a signature ENDS it (Anthropic signs at block
    end, so two signed blocks must not fuse into one part whose signature
    is the second one's), a ``redacted_thinking`` delta is its own opaque
    block, and any other delta — or an explicit ``None`` a caller feeds as
    a boundary — ends the run. A bare-text part drops signatures, and a
    signed thinking block replayed without its signature 400s upstream
    (AUDIT #118).
    """
    from wiwi.ir import types as ir

    parts: list[ir.ThinkingPart] = []
    text_bits: list[str] = []
    signature: str | None = None
    encrypted: str | None = None

    def _flush() -> None:
        nonlocal text_bits, signature, encrypted
        joined = "".join(text_bits)
        if joined or encrypted:
            parts.append(ir.ThinkingPart(joined, signature=signature,
                                         encrypted_content=encrypted))
        text_bits = []
        signature = None
        encrypted = None

    for d in deltas:
        if not isinstance(d, dl.ThinkingDelta):
            # A content delta ends the thinking run: the next thinking
            # delta opens a NEW block whose signature must not be glued
            # onto the previous run's text.
            _flush()
            continue
        if d.block_type == "redacted_thinking":
            _flush()
            parts.append(ir.ThinkingPart("", block_type="redacted_thinking",
                                         data=d.data))
            continue
        if d.text:
            text_bits.append(d.text)
        if d.encrypted_content:
            encrypted = d.encrypted_content
        if d.signature:
            signature = d.signature
            # The signature is the block's END marker: this run is complete,
            # so the next thinking text opens a new part. Without the flush
            # two signed blocks fused and the first block's text went
            # upstream unsigned on replay.
            _flush()
    _flush()
    return parts


class StreamTape:
    """Bounded ring-buffer of emitted deltas.

    Stores content-bearing deltas (TextDelta, ThinkingDelta, ToolCallOpen,
    ToolCallArgsDelta, ToolCallClose, UsageFinal, Finish) with monotonic
    sequence numbers. Control deltas (StreamStart/End/Error) are not stored.
    """

    def __init__(self, max_bytes: int = 256 * 1024) -> None:
        self._entries: deque[TapeEntry] = deque()
        self._seq = 0
        self._bytes = 0
        self._max_bytes = max_bytes

    @property
    def seq(self) -> int:
        """Next sequence number to assign."""
        return self._seq

    @property
    def bytes(self) -> int:
        return self._bytes

    def append(self, delta: dl.IRStreamDelta) -> int:
        """Record *delta* and return its assigned sequence number."""
        if isinstance(delta, _SKIP_TAPE_TYPES):
            return self._seq
        self._seq += 1
        entry = TapeEntry(self._seq, delta)
        self._entries.append(entry)
        self._bytes += _delta_size(delta)
        self._evict()
        return self._seq

    def replay(self, last_seq: int = 0) -> list[dl.IRStreamDelta]:
        """Return all deltas with seq > *last_seq* in order.

        Returns the tape **verbatim**: hosted (builtin) tool deltas are
        recorded and replayed like any other. They are charged 0 bytes by
        ``_delta_size`` so they cannot evict the client-dispatched deltas a
        continuation needs, and ``build_continuation_messages`` is what keeps
        them out of the continuation prefix (``tc.builtin is None``). Callers
        that need the client-visible subset must filter; this method does not.
        """
        return [e.delta for e in self._entries if e.seq > last_seq]

    def head_evicted(self, last_seq: int) -> bool:
        """True when eviction removed entries the continuation needs.

        AUDIT #68: a continuation request replays ``last_seq``-plus-survivors
        as the assistant prefix. If entries between ``last_seq`` and the
        first survivor were evicted, the prefix is silently partial (e.g. a
        tool call whose Open was evicted while its Args/Close survive — the
        model would re-invoke a tool the client already saw). Only provable
        when the first surviving seq is not exactly ``last_seq + 1`` AND
        the tape still has a head below it; an empty replay is vacuously
        fine (the client saw nothing it needs continued).
        """
        if not self._entries:
            return False
        first = self._entries[0].seq
        # Contiguous when replay(last_seq) starts exactly at the successor.
        return first > last_seq + 1

    def replay_text(self) -> str:
        """Concatenate all TextDelta text from the tape (for continuation)."""
        return "".join(
            e.delta.text for e in self._entries if isinstance(e.delta, dl.TextDelta)
        )

    def replay_thinking(self) -> str:
        """Concatenate all ThinkingDelta text from the tape (for continuation)."""
        return "".join(
            e.delta.text for e in self._entries
            if isinstance(e.delta, dl.ThinkingDelta) and e.delta.text
        )

    def replay_thinking_parts(self) -> list:
        """Reconstruct structured ThinkingParts from taped ThinkingDeltas.

        Continuation requests replay the partial assistant turn upstream, so
        the thinking blocks must survive with the fidelity the wire carried
        (AUDIT #118). The fold itself is ``fold_thinking_parts`` — the same
        function the force-stream turn uses, so the two cannot drift.
        """
        return fold_thinking_parts(e.delta for e in self._entries)

    def replay_tool_calls(self) -> list:
        """Reconstruct partial ToolUseParts from taped tool-call deltas.

        Folds ToolCallOpen/ArgsDelta/Close into ToolUsePart objects with
        accumulated (and auto-repaired) args, preserving order.  Used by
        build_continuation_messages so a resumed stream does not re-emit
        tool calls the client already received.
        """
        import json

        from wiwi.ir import types as ir
        from wiwi.streaming.partial_json import _repair_truncated_json
        out: list[ir.ToolUsePart] = []
        open_calls: dict[int, ir.ToolUsePart] = {}
        # List buffers joined once per close (AUDIT #104: repeated string
        # concatenation is O(n^2) on long argument streams).
        arg_bufs: dict[int, list[str]] = {}
        for e in self._entries:
            d = e.delta
            if isinstance(d, dl.ToolCallOpen):
                open_calls[d.index] = ir.ToolUsePart(
                    id=d.id, name=d.name, args={}, builtin=d.builtin,
                    block_type=d.block_type)
                arg_bufs[d.index] = []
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
                    out.append(tc)
        # Flush any still-open tool calls (stream died mid-tool-call).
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
            out.append(tc)
        return out

    def _evict(self) -> None:
        # Never evict the last entry. A single delta larger than the whole
        # budget used to be popped immediately after being appended, leaving
        # the tape EMPTY: ``bytes == 0`` and ``head_evicted`` returning False
        # for the vacuous empty case even though the client had already
        # received that content. The gateway's AUDIT #68 continuation guard
        # reads exactly that predicate, so a one-delta oversized stream turned
        # a refused resume into a silently partial one — the fallback rebuilt
        # the assistant prefix from an empty tape and replayed nothing, while
        # the client already had the content. Keeping the oversized newest
        # entry costs nothing (it is in memory regardless) and keeps the tape's
        # answer to "did anything get dropped?" honest (AUDIT #483).
        while self._bytes > self._max_bytes and len(self._entries) > 1:
            evicted = self._entries.popleft()
            self._bytes -= _delta_size(evicted.delta)

    def clear(self) -> None:
        self._entries.clear()
        self._bytes = 0


def _delta_size(delta: dl.IRStreamDelta) -> int:
    """Approximate byte size of a delta for tape accounting.

    Provider-hosted (builtin) tool deltas account as zero. They ARE kept on
    the tape and returned by ``replay``, but they are excluded from the
    continuation prefix (``build_continuation_messages`` filters
    ``t.builtin is None``), so charging them against the 256 KiB budget let a
    server-tool-heavy stream — long ``web_search`` result bodies especially —
    evict the CLIENT-dispatched tool deltas the continuation actually needs.
    Accounting now matches what the continuation consumes; eviction and replay
    both still see every entry.
    """
    if isinstance(delta, dl.TextDelta):
        return len(delta.text)
    if isinstance(delta, dl.ThinkingDelta):
        return len(delta.text) + len(delta.signature or "") + len(delta.data or "")
    if isinstance(delta, dl.ToolCallOpen):
        # A hosted call never re-enters the continuation; see the docstring.
        if delta.builtin is not None:
            return 0
        return len(delta.id) + len(delta.name) + 8
    if isinstance(delta, dl.ToolCallArgsDelta):
        return len(delta.args_fragment)
    if isinstance(delta, dl.ToolCallClose):
        return 4
    if isinstance(delta, dl.ServerToolResultDelta):
        # A hosted call's result: same exclusion, same reason.
        return 0
    if isinstance(delta, dl.LogprobsDelta):
        # Per-token logprobs are large (a top-5 frame is ~270 bytes) and arrive
        # once per token. They never enter the continuation (only ``text`` and
        # tool calls do), but they ARE recorded on the tape, so charging 0 let
        # them accumulate past the budget without ever triggering eviction —
        # a 20k-token response with ``logprobs`` retained ~5 MB against a
        # ``bytes == 0`` accounting. Charge their real size so the bound holds.
        if not delta.logprobs:
            return 0
        return len(orjson.dumps(delta.logprobs))
    if isinstance(delta, dl.UsageFinal):
        return 32
    if isinstance(delta, dl.Finish):
        return 8
    return 0




def build_continuation_messages(
    tape: StreamTape,
    original_messages: list,
) -> list:
    """Build messages for a continuation request after mid-stream failure.

    Appends the partial assistant response (text, thinking, and any partial
    tool calls) as an assistant message, so the upstream continues from
    where the previous attempt left off.  Without the partial tool calls,
    the model would re-emit them on resume, duplicating tool calls the
    client already received.

    *original_messages* is a list of ``ir.Message``; the returned list is a
    new list with the assistant continuation appended.
    """
    from wiwi.ir import types as ir

    text = tape.replay_text()
    thinking_parts = tape.replay_thinking_parts()
    # Reconstruct partial tool calls from the tape deltas.
    tool_calls = tape.replay_tool_calls()
    # Provider-executed calls (server_tool_use / mcp_tool_use) are dropped from
    # the continuation: the resume may land on a different backend that cannot
    # host them, and their results came from the provider that just died. Only
    # client-dispatched calls are replayed — those are the ones the model must
    # not re-emit, because the client already received them.
    client_calls = [tc for tc in tool_calls if tc.builtin is None]
    msgs = list(original_messages)
    parts: list[ir.Part] = []
    parts.extend(thinking_parts)
    if text:
        parts.append(ir.TextPart(text))
    parts.extend(client_calls)
    if parts:
        msgs.append(ir.Message(role="assistant", parts=parts))
        # A continuation user turn must answer any tool_use in the partial
        # assistant message: Anthropic rejects an assistant turn whose tool_use
        # blocks have no matching tool_result in the following user turn
        # (AUDIT #107). Synthesize a placeholder result — the real execution
        # happens client-side, but the resume only needs a well-formed history
        # so the model can continue.
        follow_up: list[ir.Part] = [
            ir.ToolResultPart(tool_use_id=tc.id, content="(continuing)",
                              block_type="tool_result")
            for tc in client_calls]
        follow_up.append(ir.TextPart("Continue from where you left off."))
        msgs.append(ir.Message(role="user", parts=follow_up))
    return msgs
