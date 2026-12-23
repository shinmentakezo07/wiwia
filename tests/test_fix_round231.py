"""Round 231 — SSE splitter scaling and multiline frame payloads.

Two defects in ``wiwi/streaming/sse.py`` (and the Rust port):

- ``SSELineSplitter`` appended each chunk to one immutable string and rescanned
  it from index 0, so a single long ``data:`` line split across many chunks was
  O(n^2) in copying and terminator scanning.
- ``sse_frame`` wrote the payload after a single ``data: `` prefix, so a raw
  multiline payload could terminate the frame early or forge an event line.
"""

from __future__ import annotations

from wiwi.streaming.sse import (
    LineSSEParser,
    SSELineSplitter,
    iter_sse_lines,
    split_frames,
    split_sse_lines,
    sse_frame,
)


def test_long_line_split_across_many_chunks_is_reassembled():
    splitter = SSELineSplitter()
    out: list[str] = []
    for _ in range(5000):
        out.extend(splitter.feed("x"))
    out.extend(splitter.feed("\n"))
    out.extend(splitter.flush())
    assert out == ["x" * 5000]


def test_splitter_terminator_semantics_are_unchanged():
    assert split_sse_lines("a\r\nb\rc\nd") == ["a", "b", "c", "d"]
    assert split_sse_lines("abc\r") == ["abc"]
    assert split_sse_lines("\r") == [""]
    assert split_sse_lines("abc\r\r") == ["abc", ""]


def test_splitter_holds_trailing_cr_across_chunks():
    splitter = SSELineSplitter()
    assert splitter.feed("abc\r") == []
    assert splitter.feed("") == []
    assert splitter.feed("\ndef") == ["abc"]
    assert splitter.flush() == ["def"]


def test_sse_frame_multiline_payload_cannot_forge_a_frame():
    frame = sse_frame("", "a\n\nevent: x\r\nb")
    assert frame == b"data: a\ndata: \ndata: event: x\ndata: b\n\n"
    # One frame, not three: no payload line left unprefixed.
    assert split_frames(frame) == [b"data: a\ndata: \ndata: event: x\ndata: b"]


async def test_multiline_payload_roundtrips_through_parser():
    frame = sse_frame("message", "a\n\nevent: x\r\nb")

    async def source():
        yield frame

    parser = LineSSEParser()
    events = []
    async for line in iter_sse_lines(source()):
        evt = parser.feed_line(line)
        if evt is not None:
            events.append(evt)
    evt = parser.flush()
    if evt is not None:
        events.append(evt)
    assert [(e.event, e.data) for e in events] == [("message", "a\n\nevent: x\nb")]
