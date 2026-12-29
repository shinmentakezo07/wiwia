"""Durable stream journal: per-request JSONL of encoded SSE chunks.

Closes the restart-durability gap: StreamTape is in-process, so a wiwi kill
mid-stream left a reconnecting client with no memory of prior content. With
the journal, ``_stream_response`` appends every encoded SSE chunk (post
id-injection, base64) to ``<dir>/<request_id>.jsonl``; a reconnecting client
sends ``x-wiwi-stream-id: <request_id>`` + ``Last-Event-ID: <chunk seq>`` and
the same surface replays chunks > last_event_id from the journal, then tails
the file if the original request is still streaming. ``path_for`` owns that
id → file mapping and is injective: the id every client reads back in its
``x-wiwi-request-id`` header must never name another stream's journal, or the
per-key scoping below would be defeatable by a crafted id (AUDIT #191).

Line schema (one JSON object per line):
    {"seq": <int>, "ts": <unix seconds>, "data": "<base64 SSE chunk>",
     "done": <bool>, "fs": <int>}
``seq`` is the sequence number of the LAST frame in the chunk; ``fs`` is the
number of its FIRST frame. A chunk may carry several SSE frames (chat's
``final_frame()`` is the finish chunk plus the usage chunk), and the client
names a single FRAME in its ``Last-Event-ID`` — so the two are reconciled by
slicing the chunk at frame granularity against the cursor (see
``_frames_after``). ``fs`` is absent on records written before that field
existed, where it defaults to ``seq`` (a single-frame chunk).

The ``done`` line is written once with ``data: ""`` when the original stream
terminates. Journals expire after ``stream_journal_ttl_s`` and are swept at
startup and on a periodic background timer (see the lifespan sweep loop in
``server/app.py``); ``release()`` does not sweep.

Ownership: ``open()`` records the virtual key that originated the request in
the journal file itself (an ``owner`` line written before the first chunk
record), so replay can be scoped to that key across restarts — not just while
the journal is held in memory. ``owner_of()`` reads it back; ``is_active()``
reports same-process liveness (the half of the #66 replay gate that
``read_after`` + ``is_complete`` cannot see: an active-but-empty journal).
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import hashlib
import os
import re
import time
from dataclasses import dataclass
from pathlib import Path

import orjson
import structlog

from wiwi.streaming.sse import split_frames

# Request ids the journal directory may name directly. ``RequestContext``
# generates ``uuid4().hex[:16]``; a client-supplied ``x-wiwi-stream-id`` is
# adopted verbatim when a reconnect misses the replay gate (AUDIT #117), so
# this alphabet is the gate that keeps a crafted id out of another stream's
# file (AUDIT #191).
_ID_RE = re.compile(r"[A-Za-z0-9_-]{1,64}")

# os.fsync on a directory fd raises (NotImplementedError/OSError) on platforms
# without directory fsync (Windows); probe once at import rather than catching
# per write, so the durable path stays a straight line.
try:
    _probe = os.open(os.curdir, os.O_RDONLY)
    try:
        os.fsync(_probe)
    finally:
        os.close(_probe)
    _DIR_FSYNC = True
except OSError:  # pragma: no cover - platform-dependent
    _DIR_FSYNC = False

log = structlog.get_logger("wiwi.journals")


def _frames_after(chunk: bytes, first_seq: int,
                  cursor: int) -> list[tuple[int, bytes]]:
    """The frames of *chunk* whose sequence number is greater than *cursor*.

    A journal record holds one CHUNK, and a chunk may carry several SSE
    frames: the encoders' terminal frames do (chat's ``final_frame()`` is the
    finish chunk plus the usage chunk, Anthropic's is ``content_block_stop``
    plus ``message_delta``). The frames inside a chunk are numbered
    consecutively from *first_seq*, so a cursor that lands INSIDE the chunk
    must skip the frames the client already has — otherwise the replay hands
    back frames the client has already applied (AUDIT #493).

    The frames are returned with their blank-line terminator, so a replay can
    write them straight to the client.
    """
    out: list[tuple[int, bytes]] = []
    for i, frame in enumerate(split_frames(chunk)):
        seq = first_seq + i
        if seq > cursor:
            out.append((seq, frame + b"\n\n"))
    return out


@dataclass(frozen=True)
class ReplayState:
    """One journal read's answer to every question the reconnect gate asks.

    Frozen value type: ``replay_state`` builds it on a worker thread and
    hands it back to the event loop, so it must carry no references to
    mutable store state (AUDIT #237).
    """

    owner: str | None
    frames: list[tuple[int, bytes]]
    complete: bool
    active: bool

class JournalTail:
    """Byte-offset cursor over one journal file, for reconnect tailing.

    ``JournalStore.read_after`` re-reads and re-parses the whole file on every
    call. The reconnect tail loop polls every 50 ms per client, so with a 1 MiB
    journal that is a sustained full re-parse of the file — megabytes per second
    of event-loop time, used only to discover that nothing new was appended.
    This cursor keeps the offset already consumed and reads strictly forward,
    so an idle poll costs one ``stat`` and one empty ``read``.

    Only appends are supported (the journal is append-only by construction). A
    partial trailing line left by a concurrent append is not consumed: the
    offset is advanced only past complete lines, so the next poll re-reads it
    whole. ``truncated()`` reports the one case that would silently corrupt the
    cursor's assumption — the file shrinking (a sweep unlinking it, or the
    path being reused) — so the caller can fall back to a full read.
    """

    __slots__ = ("_last_seq", "_offset", "_path")

    def __init__(self, path: Path, last_seq: int) -> None:
        self._path = path
        self._offset = 0
        self._last_seq = last_seq

    @property
    def last_seq(self) -> int:
        return self._last_seq

    def truncated(self) -> bool:
        """True when the file is smaller than what has been consumed."""
        try:
            return self._path.stat().st_size < self._offset
        except OSError:
            return False

    def read_next(self) -> list[tuple[int, bytes, bool]]:
        """Consume complete lines appended since the last call.

        Returns ``(seq, frame, done)`` triples in order. Ownership records
        (``seq == 0``, no payload) are skipped, matching ``read_after``.

        A record holds a CHUNK that may carry several frames; like
        ``read_after`` the tail slices it at frame granularity, so a cursor
        that lands inside a chunk does not re-deliver the frames before it
        (AUDIT #493).
        """
        try:
            with open(self._path, "rb") as fh:
                fh.seek(self._offset)
                raw = fh.read()
        except OSError:
            return []
        if not raw:
            return []
        # Only consume up to the last complete line; a torn tail is re-read.
        cut = raw.rfind(b"\n")
        if cut < 0:
            return []
        consumed = raw[: cut + 1]
        self._offset += len(consumed)
        out: list[tuple[int, bytes, bool]] = []
        for line in consumed.split(b"\n"):
            if not line:
                continue
            try:
                rec = orjson.loads(line)
            except ValueError:
                continue
            if not isinstance(rec, dict):
                continue
            seq = rec.get("seq")
            if not isinstance(seq, int) or isinstance(seq, bool):
                continue
            done = bool(rec.get("done", False))
            if seq == 0 and not done:
                continue  # ownership record: no client-visible payload
            # A done record is NEVER filtered by the sequence cursor:
            # ``StreamJournal.finish(seq)`` writes it with the SAME seq as the
            # last data record, so by the time it is reached ``_last_seq``
            # already equals it and a plain ``seq <= _last_seq`` test dropped it
            # — leaving the tail loop running until the journal TTL expired
            # instead of terminating on the done record (AUDIT #282).
            # ``read_after`` never hit this because it filters against the
            # caller's fixed ``last_seq`` rather than an advancing cursor.
            if not done and seq <= self._last_seq:
                continue
            raw_data = rec.get("data", "")
            if not isinstance(raw_data, str):
                raw_data = ""
            try:
                chunk = base64.b64decode(raw_data, validate=True)
            except (ValueError, TypeError):
                # Our own writes are always valid base64; a line that fails
                # to decode is not one of ours — treat it like a torn tail.
                continue
            if done:
                self._last_seq = max(self._last_seq, seq)
                out.append((seq, chunk, True))
                continue
            first = rec.get("fs")
            if not isinstance(first, int) or isinstance(first, bool):
                first = seq
            frames = _frames_after(chunk, first, self._last_seq)
            if not frames:
                continue
            self._last_seq = max(self._last_seq, seq)
            for fseq, frame in frames:
                out.append((fseq, frame, False))
        return out

    async def read_next_async(self) -> list[tuple[int, bytes, bool]]:
        """``read_next`` off the event loop (AUDIT #237).

        The reconnect tail loop runs every 50 ms per client for the life of
        the journal; even an incremental read must not spend its syscall and
        parse time on the loop.
        """
        return await asyncio.to_thread(self.read_next)

    async def truncated_async(self) -> bool:
        """``truncated`` off the event loop (AUDIT #237)."""
        return await asyncio.to_thread(self.truncated)


class StreamJournal:
    """Append-only journal for one request's encoded SSE chunks."""

    def __init__(self, path: Path, max_bytes: int = 1_048_576) -> None:
        self.path = path
        self._max_bytes = max(1024, max_bytes)
        self._overflow = False
        self._fh = None
        self._lock = asyncio.Lock()
        self._last_seq = 0
        # Buffered append path: a per-chunk write was the streaming hot path.
        self._buf = bytearray()
        self._buf_since = 0.0
        # Bytes already written by this process; None means "stat the file
        # on the first write" (the owner line may predate us).
        self._size: int | None = None
        self._flush_bytes = 64 * 1024
        self._flush_ms = 50.0

    @staticmethod
    def owner_record(key_id: str) -> bytes:
        """The seq-0 ownership line for *key_id* (schema: see module docstring)."""
        return orjson.dumps({
            "seq": 0, "ts": time.time(), "owner": key_id,
        }) + b"\n"

    def persist_owner_sync(self, key_id: str) -> None:
        """Write the ownership line, waiting until the OS has it durably.

        Distinct from the fire-and-forget write in ``JournalStore.open``:
        ``flush`` only moves the bytes to the OS and ``open``'s call runs on a
        worker thread whose failure is survivable (the in-memory intent still
        scopes the journal). This method is for the opposite situation — the
        caller must KNOW the owner line survived, because it is about to
        promise durability (AUDIT #320): ``os.fsync`` on both the file handle
        and, where the platform supports it, the directory entry. A crash
        between "OS acked the write" and "the disk committed it" otherwise
        loses exactly the line the replay gate reads after restart.

        Raises OSError on failure — the caller decides what failing to
        persist means. Any bytes written before the failure are fine: the
        line is idempotent (same shape, fresh ts) and ``owner_of`` reads the
        first seq-0 line.
        """
        with open(self.path, "ab") as fh:
            fh.write(self.owner_record(key_id))
            fh.flush()
            os.fsync(fh.fileno())
        # The cached size no longer describes the file; re-stat on next write.
        self._size = None
        # The directory entry itself must be durable, or a crash can lose the
        # FILE RENAME/CREATION while keeping the data blocks (POSIX). Windows
        # cannot fsync a directory handle; there the create is already
        # metadata-committed by the close above, which is the best the
        # platform offers.
        if _DIR_FSYNC:
            dfd = os.open(self.path.parent, os.O_RDONLY)
            try:
                os.fsync(dfd)
            finally:
                os.close(dfd)

    @property
    def last_seq(self) -> int:
        return self._last_seq

    @staticmethod
    def _encode_record(seq: int, chunk: bytes, done: bool,
                       first_seq: int | None = None) -> bytes:
        return orjson.dumps({
            "seq": seq,
            "ts": time.time(),
            "data": base64.b64encode(chunk).decode("ascii"),
            "done": done,
            # The chunk's FIRST frame. A chunk can hold several frames, and
            # the client names a single frame in its ``Last-Event-ID``, so the
            # reader needs both ends of the range to slice at frame
            # granularity. Absent on records written before the field
            # existed, where it defaults to ``seq`` (a single-frame chunk).
            "fs": seq if first_seq is None else first_seq,
        }) + b"\n"

    def _open_sync(self):
        self.path.parent.mkdir(parents=True, exist_ok=True)
        return open(self.path, "ab")

    async def append(self, seq: int, chunk: bytes, done: bool = False,
                     first_seq: int | None = None) -> None:
        """Append one chunk to the journal.

        *seq* is the sequence number of the chunk's LAST frame and
        *first_seq* that of its FIRST frame; the two differ when the chunk
        carries several SSE frames (the encoders' terminal frames do). A
        reader that must answer "the frames after this cursor" needs both.

        Writes are buffered: a per-chunk ``to_thread`` plus a ``stat`` and a
        write syscall was the hot path for every streamed token. Records now
        accumulate in ``_buf`` and reach disk when the buffer crosses
        ``_flush_bytes``, when ``_flush_ms`` elapses, or on the terminal
        record. Replay readers flush the active journal first, so a reconnect
        never misses a record that is still in memory.
        """
        record = self._encode_record(seq, chunk, done, first_seq)
        async with self._lock:
            if done:
                # Terminal: everything before it must land first, then the
                # done marker is written directly (it must never sit behind
                # a full buffer when the reader checks completion). It also
                # bypasses the byte cap (see ``_write_locked``).
                await self._flush_locked()
                await self._write_locked(record, terminal=True)
                self._last_seq = seq
                return
            self._buf.extend(record)
            now = time.monotonic()
            if self._buf_since == 0.0:
                self._buf_since = now
            if (len(self._buf) >= self._flush_bytes
                    or (now - self._buf_since) * 1000.0 >= self._flush_ms):
                await self._flush_locked()
            self._last_seq = seq

    async def flush(self) -> None:
        """Push buffered records to disk (no-op when empty)."""
        async with self._lock:
            await self._flush_locked()

    async def _flush_locked(self) -> None:
        if not self._buf:
            self._buf_since = 0.0
            return
        payload = bytes(self._buf)
        self._buf.clear()
        self._buf_since = 0.0
        await self._write_locked(payload)

    async def _write_locked(self, payload: bytes, terminal: bool = False) -> None:
        def _write(fh, path, size) -> int:
            # Per-journal byte cap: once exceeded, stop appending DATA for the
            # rest of the stream. Replay degrades to the first max_bytes of
            # chunks. The terminal done marker is tiny and is still written
            # past the cap: dropping it left a reconnecting tail loop waiting
            # for the TTL instead of terminating (the done record is the only
            # completion signal the tail loop has).
            if self._overflow and not terminal:
                return size
            if size is None:
                try:
                    size = path.stat().st_size
                except OSError:
                    size = 0
            if size + len(payload) > self._max_bytes and not terminal:
                self._overflow = True
                return size
            fh.write(payload)
            fh.flush()
            return size + len(payload)

        if self._fh is None:
            self._fh = await asyncio.to_thread(self._open_sync)
        self._size = await asyncio.to_thread(
            _write, self._fh, self.path, self._size)

    async def finish(self, seq: int) -> None:
        await self.append(seq, b"", done=True)
        await self.aclose()

    async def aclose(self) -> None:
        async with self._lock:
            await self._flush_locked()
            if self._fh is not None:
                fh, self._fh = self._fh, None
                await asyncio.to_thread(fh.close)


class JournalStore:
    """Registry of active journals + sweep/replay operations on the journal dir."""

    def __init__(self, directory: str | Path, ttl_s: float,
                 max_bytes: int) -> None:
        self.dir = Path(directory)
        self.ttl_s = max(1.0, ttl_s)
        self.max_bytes = max_bytes
        self._active: dict[str, StreamJournal] = {}
        # request_id -> (the key id ``open`` tried to record as this journal's
        # owner, that journal's path). Bounded by the journals on disk:
        # ``sweep`` drops an entry exactly when it unlinks the file, and the
        # entry deliberately outlives ``release`` because a finished stream
        # stays replayable for its whole TTL. It exists only to disambiguate
        # two states that are identical on disk — a journal that never had an
        # owner (pre-#67, legacy, readable by anyone) and one whose owner
        # write was LOST (must be denied). See ``owner_of`` and AUDIT #317.
        self._owner_intent: dict[str, tuple[str, Path]] = {}
        # Journals whose owner line was made DURABLE (fsync'd) in THIS process
        # — see :meth:`StreamJournal.persist_owner_sync` and AUDIT #320. The
        # plain ``_owner_intent`` map records intent regardless of outcome
        # (#317); this set records the stronger fact that the line is on disk
        # to stay, so the caller that needs to PROMISE durability (before the
        # first data frame) can skip a redundant fsync without weakening it.
        self._durable_intent: set[str] = set()
        self._lock = asyncio.Lock()
        self._sweeper: asyncio.Task | None = None

    def path_for(self, request_id: str) -> Path:
        """Journal file for *request_id*.

        Injective (AUDIT #191). Stripping disallowed characters mapped
        ``'a/b'``, ``'a.b'``, ``'a b'`` and ``'a!b'`` all onto ``ab.jsonl``,
        so appending one stripped character to the request id every client
        sees in its ``x-wiwi-request-id`` header aliased the victim's exact
        journal — satisfying the #67 owner gate by varying only the stripped
        characters. A conforming id keeps the historical ``<id>.jsonl``
        name; anything else is hashed, so distinct ids never share a file
        and no crafted id can name a real journal. The ``h`` prefix pushes
        the hashed name (65 chars) outside the conforming alphabet, so the
        hashed and plain spaces cannot collide either.
        """
        if _ID_RE.fullmatch(request_id):
            return self.dir / f"{request_id}.jsonl"
        # ``surrogatepass``: the digest must stay injective over *every* str,
        # and the default handler folds distinct lone surrogates onto U+FFFD.
        digest = hashlib.sha256(
            request_id.encode("utf-8", "surrogatepass")).hexdigest()
        return self.dir / f"h{digest}.jsonl"

    def is_active(self, request_id: str) -> bool:
        """True when a journal for *request_id* is open in THIS process.

        The replay gate's missing half (AUDIT #66): an empty-but-active
        journal means the original stream is still running here, so a
        reconnect must tail it, never re-dispatch (double billing).
        """
        return request_id in self._active

    async def _flush_active(self, request_id: str) -> None:
        """Push an active journal's buffered records before a replay read.

        Appends are buffered (see ``StreamJournal.append``); a reconnect that
        arrived while the original stream was mid-buffer must still see every
        emitted frame. A no-op for journals this process does not hold.
        """
        j = self._active.get(request_id)
        if j is None:
            return
        import contextlib
        with contextlib.suppress(Exception):
            await j.flush()

    async def open(self, request_id: str,
                   key_id: str | None = None) -> StreamJournal:
        """Open (or return the existing) journal for *request_id*.

        *key_id* records the originating virtual key so replay can be scoped
        (AUDIT #67): a journal must only be readable by the key that created
        it. It is written as the FIRST record (an internal ownership line
        with ``owner`` set and no client-visible payload); ``read_after``
        ignores it like a done-marker. ``owner_of`` reads it back.

        The intent is recorded in memory *before* the write and independently
        of its outcome (AUDIT #317). A lost write used to leave the journal
        ownerless on disk, which the replay gate cannot distinguish from a
        pre-#67 legacy file — so it failed OPEN and any key could replay any
        other key's response. ``owner_of`` now consults this map, so a lost
        write denies replay instead of granting it.
        """
        async with self._lock:
            j = self._active.get(request_id)
            if j is None:
                j = StreamJournal(self.path_for(request_id),
                                  max_bytes=self.max_bytes)
                # Touch eagerly: a reconnect arriving before the first chunk
                # must find the file rather than fall through to a duplicate
                # upstream dispatch. Off-loop (AUDIT #237): mkdir/touch are
                # directory-metadata syscalls, and this runs on the request
                # path of every streamed request.
                def _touch(path: Path) -> None:
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.touch(exist_ok=True)

                try:
                    await asyncio.to_thread(_touch, j.path)
                except OSError as e:
                    log.exception("journal_touch_failed", request_id=request_id,
                                  error=f"{type(e).__name__}: {e}")
                if key_id is not None:
                    # Recorded first, and unconditionally: this is what makes a
                    # lost write distinguishable from a legacy journal.
                    self._owner_intent[request_id] = (key_id, j.path)
                    # Ownership record: seq=0 keeps it out of every data
                    # replay (read_after filters seq > last_seq with
                    # last_seq >= 0, and data records start at seq 1).
                    rec = StreamJournal.owner_record(key_id)

                    def _write_owner(path=rec) -> None:
                        with open(j.path, "ab") as fh:
                            fh.write(path)

                    try:
                        await asyncio.to_thread(_write_owner)
                    except OSError as e:
                        # No longer silent: the operator had no signal that
                        # replay scoping had degraded on a live stream. The
                        # gate still fails closed via _owner_intent, and the
                        # durable re-persist before the first data frame
                        # (AUDIT #320) writes the line again with fsync.
                        log.exception("journal_owner_write_failed",
                                      request_id=request_id, key_id=key_id,
                                      error=f"{type(e).__name__}: {e}")
                self._active[request_id] = j
            return j

    def owner_intent_durable(self, request_id: str) -> bool:
        """True when ``open``'s owner write for *request_id* is known to have
        been accepted by the OS. Callers use this to skip a redundant durable
        re-persist."""
        return request_id in self._durable_intent

    def note_owner_durable(self, request_id: str) -> None:
        """Record that the owner line for *request_id* was made durable by an
        explicit fsync (see :meth:`StreamJournal.persist_owner_sync`)."""
        self._durable_intent.add(request_id)

    def has_owner_intent(self, request_id: str) -> bool:
        """True when THIS process recorded ownership work for *request_id*.

        After a restart this is unknowable from disk alone — a lineless file
        is equally consistent with "pre-#67 legacy" and "the line never
        landed" — which is precisely why the durable owner write is made
        PRIMARY before any data frame (see ``persist_owner_sync`` and
        ``server/app.py``): a journal that carries data always carries its
        owner, so ``owner_of`` scopes it and the gate never has to guess.
        """
        return request_id in self._owner_intent

    def owner_of(self, request_id: str) -> str | None:
        """The originating key id recorded at open(), or None.

        None means "no owner" and is NOT the same as "any key may read this":
        the replay gate treats None as legacy-and-open, so a journal whose
        owner write was lost must not report None. When ``open`` recorded an
        intent for this id but no owner line made it to disk, the intent is
        returned instead — the read is then scoped to the real owner and
        denied to everyone else (AUDIT #317).

        A journal with neither an intent nor an owner line is a pre-#67 file
        (or one written by a version predating this map) and genuinely
        reports None, preserving the documented restart-replay compat.
        """
        for seq, _chunk, _done, _first, owner in self._read_records(
                request_id, -1):
            if seq == 0 and owner is not None:
                return owner
        intent = self._owner_intent.get(request_id)
        return intent[0] if intent is not None else None

    def release(self, request_id: str) -> None:
        """Drop *request_id* from the active set (the stream finished or the
        process-local journal holder is gone). The file stays on disk for
        reconnect replay until the TTL sweep removes it. Ownership survives —
        it is recorded in the file, not memory.

        The in-memory *intent* deliberately OUTLIVES the active entry. This
        is called on every normal stream completion (``server/app.py``), and
        the file stays replayable for its whole TTL, so dropping the intent
        here would re-open the #175 hole for the entire replay window — the
        common case, not the edge case. It is reclaimed by :meth:`sweep`
        instead, which removes it exactly when the file it describes is
        unlinked, so the map is bounded by the journals on disk.
        """
        self._active.pop(request_id, None)

    def forget_owner(self, request_id: str) -> None:
        """Drop *request_id*'s ownership bookkeeping entirely.

        For journals that are being DISCARDED, not merely finished —
        ``server/app.py:_drop_journal``, the AUDIT #320 path where the owner line
        could not be made durable and the file must not survive at all.

        ``release`` deliberately keeps the intent (see its own docstring: the
        file stays replayable for its whole TTL, so the intent still has a job),
        and ``_reclaim_intent`` only reclaims intents whose path appears in the
        set of files the sweep itself unlinked. A *dropped* journal's file is
        already gone, so it is never in that set and its intent was never
        reclaimed — the map grew by one entry per streamed request for the
        process lifetime in the degraded-journal state (unwritable journal dir,
        permission error, full disk), violating the "bounded by the journals on
        disk" invariant (AUDIT #395).

        Safe to call for a request with no intent: the pops are no-ops. Does not
        touch the filesystem.
        """
        self._owner_intent.pop(request_id, None)
        self._durable_intent.discard(request_id)

    async def replay_state(
            self, request_id: str, last_seq: int) -> ReplayState:
        """Everything the reconnect gate asks about one journal, from ONE
        off-loop read of the file (AUDIT #237).

        The gate used to answer four questions with four separate calls, three
        of which (``owner_of``/``read_after``/``is_complete``) each ran
        ``Path.read_bytes()`` synchronously on the event loop — three
        whole-file reads per reconnect on a feature that is on by default.
        This method reads the records once on a worker thread and answers
        owner, frames, complete and active from that single parse; ``active``
        is purely in-memory and costs no I/O.

        Same semantics as the underlying methods: frames are sliced at frame
        granularity against *last_seq* (#493), the done-marker and ownership
        records are excluded from ``frames``, and ``owner`` falls back to the
        in-process intent when no owner line made it to disk (#317).
        """
        # Buffered appends must be visible to the gate before it reads.
        await self._flush_active(request_id)
        # The owner record is ``seq == 0`` and ``_read_records`` drops every
        # record with ``seq <= last_seq``, so the frames pass must not be
        # reused for the owner scan: a cursor of 0 filtered the owner line
        # out and the gate read "no owner" — the legacy-and-open state the
        # #320/#317 gating exists to distinguish. Read the file once for
        # owner+complete (unfiltered) and once for frames (at the cursor);
        # both reads are off-loop, and this is still two reads replacing
        # the gate's former three.
        records = await asyncio.to_thread(
            self._read_records, request_id, -1)
        owner: str | None = None
        complete = False
        for seq, _chunk, done, _first, rec_owner in records:
            if seq == 0 and rec_owner is not None and owner is None:
                owner = rec_owner
            if done:
                complete = True
        frame_records = await asyncio.to_thread(
            self._read_records, request_id, last_seq)
        frames: list[tuple[int, bytes]] = []
        for _seq, chunk, done, first_seq, _owner in frame_records:
            if not done:
                frames.extend(_frames_after(chunk, first_seq, last_seq))
        if owner is None:
            intent = self._owner_intent.get(request_id)
            owner = intent[0] if intent is not None else None
        return ReplayState(owner=owner, frames=frames, complete=complete,
                           active=request_id in self._active)

    async def owner_of_async(self, request_id: str) -> str | None:
        """``owner_of`` off the event loop (AUDIT #237) — see the sync method."""
        await self._flush_active(request_id)
        records = await asyncio.to_thread(self._read_records, request_id, -1)
        for seq, _chunk, _done, _first, owner in records:
            if seq == 0 and owner is not None:
                return owner
        intent = self._owner_intent.get(request_id)
        return intent[0] if intent is not None else None

    async def read_after_async(
            self, request_id: str, last_seq: int) -> list[tuple[int, bytes]]:
        """``read_after`` off the event loop (AUDIT #237) — see the sync method."""
        await self._flush_active(request_id)
        records = await asyncio.to_thread(
            self._read_records, request_id, last_seq)
        out: list[tuple[int, bytes]] = []
        for _seq, chunk, done, first_seq, _owner in records:
            if not done:
                out.extend(_frames_after(chunk, first_seq, last_seq))
        return out

    async def is_complete_async(self, request_id: str) -> bool:
        """``is_complete`` off the event loop (AUDIT #237) — see the sync method."""
        # Cursor -1, not 0: ``_read_records`` drops ``seq <= last_seq``, so a
        # cursor of 0 skipped the done record of a stream that emitted ZERO
        # frames (``finish(0)`` writes it at seq 0) and the journal read as
        # incomplete forever. ``replay_state``/``owner_of_async`` already use
        # -1 for exactly this reason.
        await self._flush_active(request_id)
        records = await asyncio.to_thread(self._read_records, request_id, -1)
        return any(done for _, _, done, _first, _owner in records)
    def read_after(self, request_id: str,
                   last_seq: int) -> list[tuple[int, bytes]]:
        """Read the client-visible FRAMES with seq > last_seq, in order.

        The cursor the client sends (``Last-Event-ID``) names a single FRAME,
        but a journal record holds a whole CHUNK that may carry several
        frames — so the answer is sliced at frame granularity: a chunk
        straddling the cursor contributes only the frames the client has not
        seen (AUDIT #493).

        Done-marker and ownership records are internal (empty payload, not
        client-visible SSE) and are excluded — use :meth:`is_complete` for
        termination and :meth:`owner_of` for scoping. Tolerant of concurrent
        appends: partial trailing lines are ignored.
        """
        out: list[tuple[int, bytes]] = []
        records = self._read_records(request_id, last_seq)
        # A sync reader cannot await the flush that the async replay paths do,
        # so include records still sitting in the active journal's buffer.
        # Without this, ``append`` followed by a sync ``read_after`` (the
        # server's cheap ownership/completion probes) sees a stale file.
        journal = self._active.get(request_id)
        if journal is not None and journal._buf:
            records = records + self._parse_records(
                bytes(journal._buf), last_seq)
        for _seq, chunk, done, first_seq, _owner in records:
            if not done:
                out.extend(_frames_after(chunk, first_seq, last_seq))
        return out

    @staticmethod
    def _parse_records(
        raw: bytes, last_seq: int
    ) -> list[tuple[int, bytes, bool, int, str | None]]:
        out: list[tuple[int, bytes, bool, int, str | None]] = []
        for line in raw.split(b"\n"):
            if not line:
                continue
            try:
                rec = orjson.loads(line)
            except ValueError:
                continue  # torn tail from a concurrent append
            if not isinstance(rec, dict):
                # A syntactically valid JSON line that is not a record (e.g.
                # a foreign or corrupted file): skip it rather than letting
                # ``rec.get`` raise out of the reconnect gate.
                continue
            seq = rec.get("seq")
            if (not isinstance(seq, int) or isinstance(seq, bool)
                    or seq <= last_seq):
                continue
            owner = rec.get("owner")
            first = rec.get("fs")
            if not isinstance(first, int) or isinstance(first, bool):
                # A record written before the field existed: a single frame.
                first = seq
            raw_data = rec.get("data", "")
            if not isinstance(raw_data, str):
                raw_data = ""
            try:
                chunk = base64.b64decode(raw_data, validate=True)
            except (ValueError, TypeError):
                # Our own writes are always valid base64; skip anything else
                # rather than crash the reader on a line we never wrote.
                continue
            out.append((seq, chunk, bool(rec.get("done", False)), first,
                        owner if isinstance(owner, str) else None))
        return out

    def _read_records(
        self, request_id: str, last_seq: int
    ) -> list[tuple[int, bytes, bool, int, str | None]]:
        path = self.path_for(request_id)
        if not path.exists():
            return []
        try:
            raw = path.read_bytes()
        except OSError:
            return []
        return self._parse_records(raw, last_seq)


    def tail_reader(self, request_id: str, last_seq: int) -> JournalTail:
        """An incremental reader for the reconnect tail loop (AUDIT #282).

        ``read_after`` re-reads and re-parses the ENTIRE journal on every call,
        and the tail loop calls it every 50 ms per reconnecting client — with a
        1 MiB per-journal cap that is ~20 full megabyte-scale parses per second
        of event-loop time, growing with the journal. The tail cursor instead
        remembers the byte offset it has consumed, so each poll reads only the
        bytes appended since the previous one.

        A partial trailing line (a concurrent append caught mid-write) is left
        unconsumed and re-read next poll, which is the same tolerance
        ``_read_records`` documents.
        """
        return JournalTail(self.path_for(request_id), last_seq)

    def is_complete(self, request_id: str) -> bool:
        """True when the journal carries the original stream's done record.

        Reads from cursor ``-1`` so the done record of a zero-frame stream
        (written at seq 0) counts — see :meth:`is_complete_async`.
        """
        return any(done for _, _, done, _first, _owner
                   in self._read_records(request_id, -1))

    def is_expired(self, request_id: str, now: float | None = None) -> bool:
        path = self.path_for(request_id)
        if not path.exists():
            return True
        now = time.time() if now is None else now
        try:
            return now - path.stat().st_mtime > self.ttl_s
        except OSError:
            return True

    async def is_expired_async(self, request_id: str,
                               now: float | None = None) -> bool:
        """``is_expired`` off the event loop (AUDIT #237) — the reconnect
        tail loop consults it every 50 ms."""
        return await asyncio.to_thread(self.is_expired, request_id, now)

    def sweep(self, now: float | None = None) -> int:
        """Delete expired journals. Returns count removed.

        Runs on a worker thread (``sweep_forever`` hands it to
        ``asyncio.to_thread``), so the filesystem work lives in
        :meth:`_unlink_expired` and only the returned path set crosses back to
        the event loop. ``_owner_intent`` must not be mutated here: ``open``
        mutates it on the loop under ``_lock``, and a plain dict has no
        cross-thread safety, so an unsynchronised sweep could drop a live
        intent (re-opening the #175 fail-open) or corrupt the dict outright.
        """
        return len(self._unlink_expired(now))

    def _reclaim_intent(self, unlinked: set[Path]) -> None:
        """Drop intents whose journal was just unlinked. Event-loop only."""
        if not unlinked:
            return
        for rid in [r for r, (_k, p) in self._owner_intent.items()
                    if p in unlinked]:
            self._owner_intent.pop(rid, None)
        self._durable_intent -= {rid for rid in self._durable_intent
                                 if self.path_for(rid) in unlinked}

    async def sweep_async(self, now: float | None = None) -> int:
        """Sweep, reclaiming intents back on the event loop."""
        unlinked = await asyncio.to_thread(self._unlink_expired, now)
        self._reclaim_intent(unlinked)
        return len(unlinked)

    def _unlink_expired(self, now: float | None = None) -> set[Path]:
        """Delete expired journal files on a worker thread. Returns their paths."""
        now = time.time() if now is None else now
        try:
            self.dir.mkdir(parents=True, exist_ok=True)
            entries = list(self.dir.iterdir())
        except OSError:
            return set()
        unlinked: set[Path] = set()
        for p in entries:
            if not p.name.endswith(".jsonl"):
                continue
            try:
                if now - p.stat().st_mtime > self.ttl_s:
                    p.unlink(missing_ok=True)
                    unlinked.add(p)
            except OSError:
                continue
        # Reclaim each intent exactly when the journal it describes is
        # unlinked, so the map is bounded by the journals still on disk. An
        # intent whose file is merely *not active* is kept: a finished stream
        # stays replayable for its TTL and still needs its owner to gate it.
        return unlinked

    async def sweep_forever(self, interval_s: float = 60.0) -> None:
        """Background sweeper body: run :meth:`sweep` every *interval_s*.

        The startup sweep in ``server/app.py``'s lifespan only clears journals
        left by previous processes; a long-lived server would otherwise never
        expire its own journals until restart. Prefer :meth:`start` /
        :meth:`stop` for lifecycle management.
        """
        while True:
            await asyncio.sleep(interval_s)
            try:
                removed = await self.sweep_async()
            except Exception:  # the sweeper must never die
                log.warning("journal_sweep_failed", exc_info=True)
                continue
            if removed:
                log.info("swept_stale_stream_journals", removed=removed)

    def start(self, interval_s: float = 60.0) -> None:
        """Start the background TTL sweeper task (idempotent).

        Same start/stop worker convention as HermesAutoRefresh / HealthHealer;
        driven by the lifespan in ``server/app.py``.
        """
        if self._sweeper is None or self._sweeper.done():
            self._sweeper = asyncio.create_task(self.sweep_forever(interval_s))

    async def stop(self) -> None:
        """Cancel the background sweeper started by :meth:`start`."""
        task, self._sweeper = self._sweeper, None
        if task is not None:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task
