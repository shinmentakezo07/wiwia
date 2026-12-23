"""Round 229: streaming hardening — contract terminals, journal records,
tape sizing, and partial-JSON trailing whitespace.

Four defects found while reviewing ``wiwi/streaming`` against its own contract
and its Rust port:

* ``DeltaStreamState`` accepted ``StreamError`` after the stream had already
  reached a terminal phase (``StreamEnd`` or a prior ``StreamError``), though
  the contract says "exactly one of StreamEnd | StreamError".
* The journal reader (``_parse_records`` / ``JournalTail.read_next``) crashed
  on a syntactically valid JSON line that was not a record object or carried
  invalid base64 — the Rust port already skips those lines.
* ``StreamTape.append`` sized a ``LogprobsDelta`` with an unguarded
  ``orjson.dumps``, so a lone surrogate in provider logprobs raised out of the
  live stream loop.
* ``parse_partial`` / ``PartialJSONParser.finalize`` stripped the whole buffer,
  losing trailing spaces inside an unterminated string value.
* A journal that hit its byte cap never wrote its ``done`` marker, so a
  reconnecting tail loop waited for the TTL instead of terminating.
"""

from wiwi.streaming import deltas as dl
from wiwi.streaming.machine import validate_stream
from wiwi.streaming.partial_json import (
    PartialJSONParser,
    parse_partial,
    repair_to_object,
)
from wiwi.streaming.resume import StreamTape
from wiwi.streaming.tape_store import JournalStore, StreamJournal

# -- the delta-stream contract ------------------------------------------------

def test_stream_error_after_stream_end_is_a_violation():
    seq = [dl.StreamStart("m"), dl.Finish("stop"), dl.StreamEnd(),
           dl.StreamError("late")]
    problem = validate_stream(seq)
    assert problem is not None
    assert "already ended" in problem


def test_second_stream_error_is_a_violation():
    seq = [dl.StreamStart("m"), dl.StreamError("first"),
           dl.StreamError("second")]
    problem = validate_stream(seq)
    assert problem is not None
    assert "already ended" in problem


def test_stream_error_before_terminal_remains_legal():
    # The abnormal terminal may still follow a Finish or occur mid-body.
    assert validate_stream(
        [dl.StreamStart("m"), dl.Finish("stop"), dl.StreamError("x")]) is None
    assert validate_stream(
        [dl.StreamStart("m"), dl.TextDelta("x"), dl.StreamError("x")]) is None


# -- journal record parsing ---------------------------------------------------

def _write_lines(store: JournalStore, request_id: str, lines: list[bytes]) -> None:
    path = store.path_for(request_id)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"".join(
        line if line.endswith(b"\n") else line + b"\n" for line in lines))


async def test_journal_reader_skips_malformed_records(tmp_path):
    store = JournalStore(tmp_path / "j", ttl_s=600, max_bytes=1 << 20)
    rid = "rid-corrupt"
    good = StreamJournal._encode_record(1, b"data: hi\n\n", False, 1)
    _write_lines(store, rid, [
        StreamJournal.owner_record("kid"),
        b"123",
        b'["not", "a", "record"]',
        b'{"seq": true, "data": ""}',
        b'{"seq": 2, "data": "!!!not-base64!!!"}',
        b'{"seq": 3, "data": 123}',
        good,
    ])
    assert store.owner_of(rid) == "kid"
    assert store.read_after(rid, 0) == [(1, b"data: hi\n\n")]
    state = await store.replay_state(rid, 0)
    assert state.owner == "kid"
    assert state.frames == [(1, b"data: hi\n\n")]
    assert state.complete is False
    tail = store.tail_reader(rid, 0)
    assert tail.read_next() == [(1, b"data: hi\n\n", False)]


async def test_journal_overflow_still_writes_done_marker(tmp_path):
    store = JournalStore(tmp_path / "j", ttl_s=600, max_bytes=1024)
    j = await store.open("rid-overflow", key_id="kid")
    await j.append(1, b"data: ok\n\n")
    await j.flush()
    await j.append(2, b"data: " + b"x" * 2000 + b"\n\n")
    await j.finish(2)
    assert j.last_seq == 2
    assert store.is_complete("rid-overflow")
    # The over-cap chunk did not land; the earlier one still replays.
    assert store.read_after("rid-overflow", 0) == [(1, b"data: ok\n\n")]


# -- tape sizing --------------------------------------------------------------

def test_tape_sizes_unserializable_logprobs_without_raising():
    tape = StreamTape()
    bad = dl.LogprobsDelta(logprobs={"content": [{"token": "\ud800"}]})
    assert tape.append(bad) == 1
    assert tape.replay(0) == [bad]
    # A serializable frame still charges its real size.
    tape.append(dl.LogprobsDelta(logprobs={"content": [{"token": "hi"}]}))
    assert tape.bytes > 0


# -- partial JSON trailing whitespace ----------------------------------------

def test_partial_json_preserves_trailing_spaces_in_open_string():
    assert parse_partial('{"a": "hello  ') == ({"a": "hello  "}, False)
    assert repair_to_object('{"a": "hello  ') == {"a": "hello  "}

    parser = PartialJSONParser()
    assert parser.feed('{"a": "hello  ') == {"a": "hello  "}
    assert parser.feed('world"}') == {"a": "hello  world"}
    assert parser.finalize() == {"a": "hello  world"}


def test_partial_json_trailing_whitespace_outside_string_is_handled():
    assert parse_partial('{"a": 1}   \n') == ({"a": 1}, True)
    assert parse_partial('{"a": 1,   ')[0] == {"a": 1}
    assert parse_partial("  ")[0] == {}
