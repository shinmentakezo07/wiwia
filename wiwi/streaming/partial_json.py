"""Incremental JSON parser for streaming tool-call arguments.

Ports the Vercel AI SDK ``partial-json`` approach: parse **incomplete** JSON
streams so clients can render tool arguments as they arrive, **auto-repair
truncated JSON** at close time (append missing ``"``, ``]``, ``}``), and
**heal common malformed shapes** (trailing/duplicate commas, raw control
characters in strings, invalid escapes, mismatched closers, trailing garbage,
leading BOM) instead of dropping args to ``{}``.

Usage:
    parser = PartialJSONParser()
    for fragment in stream:
        value = parser.feed(fragment)   # best-effort parse of accumulated text
    final = parser.finalize()           # repair + parse; always returns a dict

The parser never raises on malformed or truncated input; it returns the
best-effort value (``{}`` as ultimate fallback).
"""

from __future__ import annotations

import json
import re
import time
from collections import Counter
from threading import Lock
from typing import Any

import structlog

log = structlog.get_logger(__name__)

# Pairs that need closing when truncated.
_OPEN_CLOSE = {"{": "}", "[": "]", "(": ")"}
_CLOSE_CHARS = set(_OPEN_CLOSE.values())
# When we see these characters we *might* be in the middle of a string token.
_QUOTE = '"'

# Buffer cap (1 MiB) and repair-stack cap (4k) to bound memory and CPU on
# pathological inputs. A misbehaving model can otherwise send an unbounded
# stream that grows the buffer until the gateway OOMs.
MAX_BUFFER_BYTES = 1024 * 1024
MAX_REPAIR_DEPTH = 4096
# A malformed input full of raw control characters can expand up to 6x when
# healed (\u00xx). Refuse to build a healed result beyond this budget; the
# caller's strict parse then fails and falls back to {} instead of allocating
# unbounded memory.
MAX_HEALED_CHARS = MAX_BUFFER_BYTES * 2

# Repair-category counters (no raw payload ever recorded). Exposed for tests
# and operator diagnostics via heal_stats(); production callers log only the
# category names at debug level.
_HEAL_COUNTS: Counter[str] = Counter()
_HEAL_LOCK = Lock()


def _record_heal(categories: set[str]) -> None:
    if not categories:
        return
    with _HEAL_LOCK:
        _HEAL_COUNTS.update(categories)


def heal_stats() -> dict[str, int]:
    """Return a copy of the process-wide repair category counters."""
    with _HEAL_LOCK:
        return dict(_HEAL_COUNTS)


def reset_heal_stats() -> None:
    """Clear the repair category counters (tests / operator reset)."""
    with _HEAL_LOCK:
        _HEAL_COUNTS.clear()


class _ScanState:
    """Scanner state at ``pos`` — lets ``PartialJSONParser`` resume the scan
    where the previous ``feed`` stopped instead of rescanning the whole buffer
    (quadratic in the argument size; AUDIT #620)."""

    __slots__ = (
        "escaped",
        "in_bare",
        "in_string",
        "malformed",
        "open_idx",
        "open_is_key",
        "pos",
        "prev_sig",
        "root_done",
        "stack",
        "value_end",
    )

    def __init__(self) -> None:
        self.stack: list[str] = []
        self.in_string = False
        self.escaped = False
        self.prev_sig = ""
        self.open_idx = -1
        self.open_is_key = False
        self.pos = 0
        # ``malformed`` records anything the repair pass should heal once the
        # text is closed: raw control characters inside strings, a trailing
        # comma before a closer, a mismatched/extra closer, trailing garbage
        # after a completed top-level value, an invalid escape, a missing
        # comma between values, or a stray backslash outside a string.
        # ``root_done`` is the incremental half of the trailing-garbage check.
        self.malformed = False
        self.root_done = False
        # Bare-token / missing-comma tracking. ``in_bare`` is true while the
        # scanner is inside a number/literal/other unquoted token; ``value_end``
        # is true once such a token (or a string/container) has completed and a
        # comma is expected before the next value/key.
        self.in_bare = False
        self.value_end = False


_BARE_BREAK = frozenset(" \t\n\r{}[]\",:;'/\\")


def _scan_into(st: _ScanState, text: str) -> None:
    """Advance ``st`` over ``text[st.pos:]``.

    The one scanner both :class:`PartialJSONParser` (incremental) and
    ``_scan_json`` (whole-text) use, so the two cannot drift.
    """
    stack = st.stack
    in_string, escaped, prev_sig = st.in_string, st.escaped, st.prev_sig
    open_idx, open_is_key = st.open_idx, st.open_is_key
    malformed, root_done = st.malformed, st.root_done
    in_bare, value_end = st.in_bare, st.value_end
    for idx in range(st.pos, len(text)):
        ch = text[idx]
        if in_string:
            if escaped:
                escaped = False
                # Simple invalid escapes are healed by the repair pass; \u
                # validity is checked lazily only when a \u is present.
                if ch == "'" or (ch != "u" and ch not in _VALID_SIMPLE_ESCAPES):
                    malformed = True
            elif ch == "\\":
                escaped = True
            elif ch == _QUOTE:
                in_string = False
                prev_sig = ch
                value_end = True
                if not stack:
                    root_done = True
            if ch < " ":
                malformed = True
            continue
        if root_done:
            if not ch.isspace():
                malformed = True
            continue
        if in_bare:
            if not ch.isspace() and ch >= " " and ch not in _BARE_BREAK:
                prev_sig = ch
                continue
            in_bare = False
            value_end = True
            if not stack:
                root_done = True
                if not ch.isspace():
                    malformed = True
                continue
        # A completed value immediately followed by a new value/key with no
        # comma is the common missing-comma malformation; flag it for healing.
        if value_end and stack and not ch.isspace():
            top = stack[-1]
            if top == "]":
                if ch in "\"'{[-" or ch.isalpha() or ch.isdigit():
                    malformed = True
            elif top == "}" and ch in "\"'":
                malformed = True
        if ch == _QUOTE:
            in_string = True
            open_idx = idx
            open_is_key = (prev_sig in ("{", ",") and bool(stack)
                           and stack[-1] == "}")
            value_end = False
        elif ch in _OPEN_CLOSE:
            if len(stack) < MAX_REPAIR_DEPTH:
                stack.append(_OPEN_CLOSE[ch])
            # else: drop the opener on the floor; the repair will close
            # what we have but not balloon the suffix.
            prev_sig = ch
            value_end = False
        elif ch in _CLOSE_CHARS and stack and stack[-1] == ch:
            if prev_sig == ",":
                malformed = True
            stack.pop()
            prev_sig = ch
            if not stack:
                root_done = True
            else:
                value_end = True
        elif ch in _CLOSE_CHARS:
            malformed = True
            prev_sig = ch
        elif ch == ",":
            if prev_sig in "{[,:":
                malformed = True  # duplicate / leading / post-colon comma
            prev_sig = ch
            value_end = False
        elif ch == ":":
            prev_sig = ch
            value_end = False
        elif ch == "\\":
            malformed = True
            prev_sig = ch
            value_end = False
        elif ch == "/":
            # A slash outside a string is only a comment (which still needs
            # healing) or stray garbage; flag it so the heal pass runs.
            malformed = True
            prev_sig = ch
            value_end = False
        elif ch < " " and ch not in " \t\n\r":
            malformed = True
        elif not ch.isspace():
            in_bare = True
            prev_sig = ch
            value_end = False
        elif ch not in " \t\n\r":
            malformed = True
    st.in_string, st.escaped, st.prev_sig = in_string, escaped, prev_sig
    st.open_idx, st.open_is_key = open_idx, open_is_key
    st.malformed, st.root_done = malformed, root_done
    st.in_bare, st.value_end = in_bare, value_end
    st.pos = len(text)


def _scan_json(text: str) -> tuple[list[str], bool, int, bool, bool]:
    """Track JSON nesting and string state in one pass.

    Returns ``(stack, in_string, open_idx, open_is_key, malformed)``: the
    closers still owed (innermost last), whether the text ends inside a string,
    the index of that string's opening quote (``-1`` when the text ends outside
    a string), whether that string sits where an object *key* belongs — a
    string at the head of an object or right after a comma inside one, with no
    ``:`` yet — and whether the text carries a shape the heal pass fixes (raw
    control characters in a string, a trailing comma before a closer, a
    mismatched/extra closer, or trailing garbage after the root value).

    Key detection needs the last significant character seen *outside* strings
    (``prev_sig``), which is why it is tracked here rather than recovered later:
    the difference between ``{"a":`` (a dangling key) and ``{"a": "b`` (a value
    string worth closing) is exactly that character.
    """
    st = _ScanState()
    _scan_into(st, text)
    return (list(st.stack), st.in_string, st.open_idx, st.open_is_key,
            st.malformed)


# JSON's only bare literals. A truncated one is unambiguous — no other literal
# starts with ``t``/``f``/``n`` — so a half-written ``tru`` can be *completed*
# instead of dropped, keeping the value the model was in the middle of writing.
_PARTIAL_LITERALS = {"t": "true", "tr": "true", "tru": "true",
                     "f": "false", "fa": "false", "fal": "false",
                     "fals": "false", "n": "null", "nu": "null", "nul": "null"}

# A number token that cannot terminate: a trailing '.', a bare exponent, or an
# exponent whose sign arrived without its digits. The WHOLE token matches, not
# just the offending '.e+', because the digits seen so far are a prefix of the
# number the model was writing — ``12.`` is on its way to ``12.5``, so keeping
# ``12`` would assert a value that was never written. Strings are excluded by
# construction — the trimmer only ever runs on text that ends outside one.
_DANGLING_NUMBER = re.compile(r"[0-9][0-9.eE+-]*[.eE+-]$")

# The final string token of a text that ends with a closing quote. ``\\.``
# keeps an escaped quote inside the token, so ``"a\"`` does not match (it is an
# unterminated string, and the in-string path owns it).
_TRAILING_STRING = re.compile(r'"(?:[^"\\]|\\.)*"$')


def _tail_run(text: str, chars: str) -> int:
    """Start index of the maximal run of ``chars`` ending at the tail.

    Replaces ``re.search(r"[...]+$")``: an unanchored search with a ``$`` tail
    restarts at every position of a long run and is quadratic in its length,
    so a 4 KB string value cost ~4 ms per streamed fragment.
    """
    i = len(text)
    while i > 0 and text[i - 1] in chars:
        i -= 1
    return i


_HEX = frozenset("0123456789abcdefABCDEF")


class _TailMatch:
    """The slice of ``re.Match`` the repair code reads, for the linear scans."""

    __slots__ = ("_groups", "_start")

    def __init__(self, start: int, *groups: str) -> None:
        self._start, self._groups = start, groups

    def start(self) -> int:
        return self._start

    def group(self, i: int) -> str:
        return self._groups[i - 1]


def _tail_u_escape(text: str, lo: int, hi: int) -> _TailMatch | None:
    """Linear ``re.search(r'(\\\\+)u([0-9a-fA-F]{lo,hi})$', text)``."""
    n = len(text)
    h = n
    while h > 0 and n - h < hi and text[h - 1] in _HEX:
        h -= 1
    if n - h < lo or h == 0 or text[h - 1] != "u":
        return None
    u = h - 1
    s = u
    while s > 0 and text[s - 1] == "\\":
        s -= 1
    if s == u:
        return None
    return _TailMatch(s, text[s:u], text[h:])


def _trailing_string_start(text: str) -> int | None:
    """Linear ``_TRAILING_STRING.search(text).start()``: the opening quote of a
    string that ends the text. Walks back to the nearest quote not escaped by
    an odd backslash run."""
    if len(text) < 2 or text[-1] != _QUOTE:
        return None
    n_bs = 0
    i = len(text) - 2
    while i >= 0 and text[i] == "\\":
        n_bs += 1
        i -= 1
    if n_bs % 2 == 1:
        return None                      # the final quote is itself escaped
    while i >= 0:
        if text[i] == _QUOTE:
            j = i - 1
            while j >= 0 and text[j] == "\\":
                j -= 1
            if (i - 1 - j) % 2 == 0:
                return i
        i -= 1
    return None


_LETTERS = frozenset("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ")
_NUM_TAIL = frozenset("0123456789.eE+-")


def _dangling_number_start(text: str) -> int | None:
    """Linear equivalent of ``_DANGLING_NUMBER.search(text).start()``."""
    if not text or text[-1] not in ".eE+-":
        return None
    i = _tail_run(text, _NUM_TAIL)
    # The token must start with a digit: skip leading non-digits of the run.
    while i < len(text) and not text[i].isdigit():
        i += 1
    if i >= len(text) - 1 and not (i < len(text) and text[i].isdigit()):
        return None
    return i if i < len(text) - 1 else None


def _trim_incomplete_value(text: str, stack: list[str]) -> str:
    """Cut a truncated JSON text back to its last complete element.

    Appending closers is enough when the cut lands *between* tokens, which is
    not where a real token stream cuts: mid-separator (``{"a": 1,``), mid-key
    (``{"b":``), mid-literal (``{"a": tru``) and mid-number (``{"n": 1.``) are
    the common cases. Closing those produced ``{"a": 1,}`` / ``{"b": }`` /
    ``{"a": tru}`` / ``{"n": 1.}`` — none of which is JSON, so every consumer of
    a repaired tool call fell back to ``{}`` and lost EVERY argument in the
    object at exactly the boundaries that occur most in practice, while
    streamed partial views (``parse_partial``) showed the values fine
    (AUDIT #482).

    A half-written literal is *completed* — its prefix is unambiguous and the
    value is real. A trailing comma, a lone sign, a dangling colon, a dangling
    key, and a number tail that cannot terminate are *dropped*: there is no
    value to invent, and the digits seen for ``1.`` are a prefix of a number
    that had not finished arriving — this repaired text is what the call is
    executed with, so keeping them would run a tool on a value the model never
    wrote. ``stack`` is the nesting from the full text and stays valid, because
    every cut here removes a token, never a bracket.
    """
    while True:
        # Drop trailing whitespace and separator/sign characters in one scan.
        # Slicing once per character was quadratic on a long run (e.g. a
        # pathological ``[[[[,,,,…`` tail).
        end = len(text)
        while True:
            while end and text[end - 1].isspace():
                end -= 1
            if end and text[end - 1] in ",:+-":
                end -= 1
                continue
            break
        if end != len(text):
            text = text[:end]
        if not text:
            return text
        # A number tail that cannot terminate must be tested BEFORE the literal
        # branch: an exponent's ``e`` is a letter, so a text ending ``1e`` would
        # otherwise look like a half-written literal and be returned as-is.
        #
        # The whole token goes, not just the offending '.e+': the digits are a
        # prefix of a number that had not finished arriving, and this repaired
        # text is what the call is executed with — ``core/gateway.py``'s
        # ``_apply_event`` parses it and assigns ``tc.args``, as do the
        # decode-side repairs in ``wire/openai_chat.py``. Keeping the prefix
        # would run a tool on a value the model never wrote; dropping the token
        # lets the passes above drop the key that owned it, which is the honest
        # answer.
        start = _dangling_number_start(text)
        if start is not None:
            text = text[:start]
            continue
        start = _tail_run(text, _LETTERS)
        if start < len(text):
            completion = _PARTIAL_LITERALS.get(text[start:])
            if completion is None:
                return text          # true/false/null are already complete
            return text[:start] + completion
        if text.endswith(_QUOTE):
            ts = _trailing_string_start(text)
            if ts is not None:
                before = text[:ts].rstrip()
                # A complete string with nothing after it and no colon in front
                # is a KEY whose value never arrived. Only inside an object: the
                # same string inside an array is a finished value.
                if (before and before[-1] in "{," and stack
                        and stack[-1] == "}"):
                    text = before
                    continue
            return text
        return text


# Escapes JSON defines as a single backslash + char. ``u`` is handled
# separately (four hex digits follow), so an invalid ``\u`` is detected too.
_VALID_SIMPLE_ESCAPES = frozenset('"\\/bfnrt')
_HEX_SET = frozenset("0123456789abcdefABCDEF")
_CONTROL_ESCAPES = {
    "\b": "\\b", "\f": "\\f", "\n": "\\n", "\r": "\\r", "\t": "\\t",
}


_BARE_LITERAL_MAP = {
    "NaN": "null",
    "Infinity": "null",
    "-Infinity": "null",
    "True": "true",
    "False": "false",
    "None": "null",
    "undefined": "null",
}
# Shapes that may need healing even when the scanner saw no structural error.
_HEAL_HINT_RE = re.compile(r"NaN|Infinity|'|//|/\*|;|True|False|None|undefined")


class _HealOverflow(Exception):
    """Raised internally when a healed result would exceed MAX_HEALED_CHARS."""


def _has_bad_unicode_escape(text: str) -> bool:
    """True when a ``\\uXXXX`` escape is malformed or a lone surrogate.

    Simple invalid escapes are already flagged by the scanner, so this only
    walks backslash-u positions (C-speed ``str.find``); valid text with no
    ``\\u`` never reaches it.
    """
    i = text.find("\\")
    n = len(text)
    while i != -1:
        if i + 1 < n and text[i + 1] == "\\":
            i = text.find("\\", i + 2)
            continue
        if i + 1 < n and text[i + 1] == "u":
            hexpart = text[i + 2:i + 6]
            if len(hexpart) != 4 or any(c not in _HEX_SET for c in hexpart):
                return True
            code = int(hexpart, 16)
            if 0xD800 <= code <= 0xDBFF:
                if not (i + 12 <= n and text[i + 6:i + 8] == "\\u"):
                    return True
                low_hex = text[i + 8:i + 12]
                if (len(low_hex) != 4
                        or any(c not in _HEX_SET for c in low_hex)):
                    return True
                if not 0xDC00 <= int(low_hex, 16) <= 0xDFFF:
                    return True
                i = text.find("\\", i + 12)
                continue
            if 0xDC00 <= code <= 0xDFFF:
                return True
            i = text.find("\\", i + 6)
            continue
        i = text.find("\\", i + 2)
    return False


def _consume_single_quoted(
        text: str, start: int, cats: set[str]) -> tuple[str, int]:
    """Heal a single-quoted string starting at *start* into a JSON string.

    Returns ``(json_string, next_index)``. Unterminated input is closed with
    a double quote so the outer repair can finish the container.
    """
    n = len(text)
    out = ['"']
    j = start + 1
    while j < n:
        ch = text[j]
        if ch == "'":
            out.append('"')
            return "".join(out), j + 1
        if ch == '"':
            out.append('\\"')
            j += 1
        elif ch == "\\":
            if j + 1 >= n:
                j += 1
                continue
            nxt = text[j + 1]
            if nxt == "'":
                out.append("'")
                j += 2
            elif nxt == '"':
                out.append('\\"')
                j += 2
            elif nxt == "\\":
                out.append("\\\\")
                j += 2
            elif nxt in "bfnrt":
                out.append("\\" + nxt)
                j += 2
            elif (nxt == "u" and j + 6 <= n
                  and all(c in _HEX_SET for c in text[j + 2:j + 6])):
                code = int(text[j + 2:j + 6], 16)
                if 0xD800 <= code <= 0xDBFF:
                    if (j + 12 <= n and text[j + 6:j + 8] == "\\u"
                            and all(c in _HEX_SET for c in text[j + 8:j + 12])
                            and 0xDC00 <= int(text[j + 8:j + 12], 16) <= 0xDFFF):
                        out.append(text[j:j + 12])
                        j += 12
                    else:
                        cats.add("lone_surrogate")
                        j += 6
                elif 0xDC00 <= code <= 0xDFFF:
                    cats.add("lone_surrogate")
                    j += 6
                else:
                    out.append(text[j:j + 6])
                    j += 6
            else:
                cats.add("invalid_escape")
                out.append("\\\\")
                if nxt < " ":
                    out.append(_CONTROL_ESCAPES.get(nxt)
                               or f"\\u{ord(nxt):04x}")
                else:
                    out.append(nxt)
                j += 2
        elif ch < " ":
            cats.add("control_char")
            out.append(_CONTROL_ESCAPES.get(ch) or f"\\u{ord(ch):04x}")
            j += 1
        else:
            out.append(ch)
            j += 1
    out.append('"')
    return "".join(out), n


def _heal_json_text(
        text: str, categories: set[str] | None = None) -> str:
    """Best-effort repair of the malformed shapes real model output produces.

    Runs only on text the scanner already flagged as malformed (or that carries
    a repair hint), so valid/truncated JSON never pays for the extra pass.
    Heals, in one left-to-right string-aware walk:

    * raw control characters inside strings (literal newlines/tabs) → escaped
      ``\\n`` / ``\\t`` / ``\\u00XX``;
    * invalid backslash escapes: ``\\'`` drops the backslash, any other
      unknown escape keeps the backslash literally (``\\d`` → ``\\\\d``),
      and an invalid ``\\uXXXX`` becomes literal ``\\\\u``;
    * lone surrogate escapes are dropped, preserving valid surrogate pairs;
    * trailing/duplicate/leading commas and missing commas between values;
    * mismatched closers: missing inner closers are inserted before the
      closer, and unmatched extra closers are dropped;
    * trailing garbage after the root value is truncated away (including root
      scalars);
    * non-JSON control whitespace outside strings becomes a plain space;
    * Python literals (``True``/``False``/``None``/``undefined``) and
      non-finite numbers (``NaN``/``Infinity``/``-Infinity``) become JSON;
    * ``//`` and ``/* */`` comments and stray semicolons are stripped;
    * single-quoted strings become double-quoted JSON strings.

    Every transformation only turns unparseable text into parseable JSON; the
    function never raises and returns *text* unchanged when there is nothing to
    heal or the healed result would exceed :data:`MAX_HEALED_CHARS`.
    """
    cats: set[str] = categories if categories is not None else set()
    out: list[str] = []
    out_len = 0
    stack: list[str] = []
    in_string = False
    root_done = False
    last_value_end = False
    prev_sig = ""
    i = 0
    n = len(text)

    def emit(piece: str) -> None:
        nonlocal out_len
        out.append(piece)
        out_len += len(piece)
        if out_len > MAX_HEALED_CHARS:
            raise _HealOverflow

    try:
        while i < n and not root_done:
            ch = text[i]
            if in_string:
                if ch == '"':
                    in_string = False
                    emit('"')
                    prev_sig = '"'
                    last_value_end = True
                    if not stack:
                        root_done = True
                    i += 1
                elif ch == "\\":
                    if i + 1 >= n:
                        i += 1  # dangling backslash: drop it
                        continue
                    nxt = text[i + 1]
                    if nxt == "u":
                        hexpart = text[i + 2:i + 6]
                        if len(hexpart) == 4 and all(
                                c in _HEX_SET for c in hexpart):
                            code = int(hexpart, 16)
                            if 0xD800 <= code <= 0xDBFF:
                                if (i + 12 <= n
                                        and text[i + 6:i + 8] == "\\u"
                                        and all(c in _HEX_SET
                                                for c in text[i + 8:i + 12])
                                        and 0xDC00 <= int(
                                            text[i + 8:i + 12], 16) <= 0xDFFF):
                                    emit(text[i:i + 12])
                                    i += 12
                                else:
                                    cats.add("lone_surrogate")
                                    i += 6
                                continue
                            if 0xDC00 <= code <= 0xDFFF:
                                cats.add("lone_surrogate")
                                i += 6
                                continue
                            emit(text[i:i + 6])
                            i += 6
                        else:
                            cats.add("invalid_escape")
                            emit("\\\\u")  # literal backslash + "u..."
                            i += 2
                        continue
                    if nxt in _VALID_SIMPLE_ESCAPES:
                        emit(ch)
                        emit(nxt)
                        i += 2
                        continue
                    if nxt == "'":
                        cats.add("invalid_escape")
                        emit("'")  # \' inside a double-quoted string
                        i += 2
                        continue
                    cats.add("invalid_escape")
                    emit("\\\\")  # keep the backslash literally (\d -> \\d)
                    if nxt < " ":
                        cats.add("control_char")
                        emit(_CONTROL_ESCAPES.get(nxt)
                             or f"\\u{ord(nxt):04x}")
                    else:
                        emit(nxt)
                    i += 2
                elif ch < " ":
                    cats.add("control_char")
                    emit(_CONTROL_ESCAPES.get(ch) or f"\\u{ord(ch):04x}")
                    i += 1
                else:
                    emit(ch)
                    i += 1
                continue

            # Outside a string.
            if ch < " ":
                cats.add("whitespace")
                emit(" ")
                i += 1
                continue
            if ch.isspace():
                if ch not in " \t\n\r":
                    cats.add("whitespace")
                    emit(" ")
                else:
                    emit(ch)
                i += 1
                continue

            # Missing comma between two values/keys inside a container.
            if last_value_end and stack:
                top = stack[-1]
                if ((top == "]" and (ch in "\"'{[-" or ch.isalpha()
                                     or ch.isdigit()))
                        or (top == "}" and ch in "\"'")):
                    emit(",")
                    cats.add("missing_comma")
                    last_value_end = False

            if ch == '"':
                in_string = True
                last_value_end = False
                emit(ch)
                i += 1
            elif ch == "'":
                cats.add("single_quote")
                last_value_end = False
                sq, i = _consume_single_quoted(text, i, cats)
                emit(sq)
                prev_sig = '"'
                last_value_end = True
                if not stack:
                    root_done = True
            elif ch in "{[":
                stack.append("}" if ch == "{" else "]")
                emit(ch)
                prev_sig = ch
                last_value_end = False
                i += 1
            elif ch in "}]":
                if stack and stack[-1] == ch:
                    stack.pop()
                    emit(ch)
                elif ch in stack:
                    cats.add("mismatched_closer")
                    while stack and stack[-1] != ch:
                        emit(stack.pop())
                    if stack:
                        stack.pop()
                    emit(ch)
                else:
                    cats.add("mismatched_closer")
                    # unmatched extra closer — drop it
                prev_sig = ch
                if not stack:
                    root_done = True
                else:
                    last_value_end = True
                i += 1
            elif ch == ",":
                j = i + 1
                while j < n:
                    if text[j].isspace():
                        j += 1
                    elif text.startswith("//", j):
                        nl = text.find("\n", j + 2)
                        j = n if nl == -1 else nl
                    elif text.startswith("/*", j):
                        end = text.find("*/", j + 2)
                        j = n if end == -1 else end + 2
                    else:
                        break
                if (j >= n or text[j] in "}]") or prev_sig in "{[,:":
                    cats.add("comma")
                    i += 1  # trailing / duplicate / leading comma
                    continue
                emit(ch)
                prev_sig = ","
                last_value_end = False
                i += 1
            elif ch == ":":
                emit(ch)
                prev_sig = ":"
                last_value_end = False
                i += 1
            elif ch == ";":
                cats.add("semicolon")
                i += 1
            elif ch == "/":
                if i + 1 < n and text[i + 1] in "/*":
                    cats.add("comment")
                    if text[i + 1] == "/":
                        nl = text.find("\n", i + 2)
                        i = n if nl == -1 else nl
                    else:
                        end = text.find("*/", i + 2)
                        i = n if end == -1 else end + 2
                else:
                    cats.add("stray_slash")
                    i += 1
            elif ch == "\\":
                cats.add("stray_backslash")
                i += 1
            else:
                # Bare token (number, literal, or other unquoted text).
                j = i
                while j < n:
                    c = text[j]
                    if c.isspace() or c < " " or c in _BARE_BREAK:
                        break
                    j += 1
                token = text[i:j]
                mapped = _BARE_LITERAL_MAP.get(token)
                if mapped is not None:
                    if token in ("NaN", "Infinity", "-Infinity"):
                        cats.add("non_finite")
                    else:
                        cats.add("python_literal")
                    emit(mapped)
                else:
                    emit(token)
                prev_sig = token[-1] if token else ch
                last_value_end = True
                i = j
                if not stack:
                    root_done = True
        if in_string:
            emit('"')
        if i < n and text[i:].strip():
            cats.add("trailing_garbage")
    except _HealOverflow:
        _record_heal(cats)
        return text
    _record_heal(cats)
    return "".join(out)


def _repair_truncated_json(
        text: str,
        scanned: tuple[list[str], bool, int, bool, bool] | None = None,
        categories: set[str] | None = None) -> str:
    """Append missing closing characters for truncated JSON, then heal.

    Tracks nesting depth and string state, then appends whatever closers
    are needed to produce valid JSON.  The container stack is bounded by
    :data:`MAX_REPAIR_DEPTH` so deeply-nested pathological input does not
    blow memory or spend unbounded time producing an arbitrarily long suffix.

    Closers alone are only sufficient when the cut landed between tokens, so
    the tail is also trimmed of a half-written token first (AUDIT #482), and a
    cut inside a *key* drops the pair rather than closing a key that can never
    be given a value.

    When the scanner flagged a malformed shape (or the repaired text carries
    a bad unicode escape / one of the heal hints), :func:`_heal_json_text`
    fixes it — trailing/missing commas, raw control characters, bad escapes,
    lone surrogates, mismatched closers, trailing garbage, comments, single
    quotes and non-finite/Python literals are healed so the caller's strict
    ``json.loads`` / ``orjson.loads`` succeeds (AUDIT #638, #641+).
    """
    cats: set[str] = categories if categories is not None else set()
    if scanned is None:
        if text.startswith("\ufeff"):
            text = text[1:].lstrip()
            cats.add("bom")
        scanned = _scan_json(text)
    stack, in_string, open_idx, open_is_key, malformed = scanned
    # A stream cut mid-key (``{"qu``) has no value to keep: closing the key's
    # quote yields ``{"qu"}``, which is not JSON either, so drop the pair and
    # re-scan. Each pass strictly shortens the text, so this terminates.
    while in_string and open_is_key:
        text = text[:open_idx].rstrip()
        # No rescan needed: the text before the key's opening quote ends
        # outside a string, and string contents never touch the stack, so the
        # stack is unchanged and the cut text is not in a string. A full
        # rescan here made every mid-key cut O(buffer) (AUDIT #620).
        in_string = False
    suffix = ""
    if in_string:
        # Unterminated string. Count the trailing backslash run: an ODD run
        # means the last backslash is a dangling escape (1, 3, 5, ...), so
        # the string cannot be closed cleanly with just a quote — strip that
        # final backslash first. An even run is escaped backslashes and is
        # safe to leave alone. (The old endswith heuristic only handled a
        # single trailing backslash and its doubled exclusion; runs >= 3
        # fell through and produced invalid JSON.)
        n_bs = len(text) - len(text.rstrip("\\"))
        if n_bs % 2 == 1:
            text = text[:-1]
        # An incomplete ``\uXXXX`` unicode escape (a backslash followed by
        # 0-3 hex digits) likewise cannot be closed cleanly: appending `"`
        # turns the partial escape into invalid JSON. Escape-aware: only a
        # backslash run of ODD length before the ``u`` means the final
        # backslash opens a real ``\u`` escape; an even run is complete
        # escaped-backslash pairs and the trailing ``u…`` is literal text
        # (``"C:\\u0f`` must NOT be stripped). Strip only the one fresh
        # backslash + hex tail, preserving the pairs before it.
        m = _tail_u_escape(text, 0, 3)
        if m and len(m.group(1)) % 2 == 1:
            text = text[:m.start() + len(m.group(1)) - 1]
        # A *complete* \uXXXX escape at the tail may still be half of a
        # surrogate pair whose low half never arrived (the model was cut
        # mid-emoji by a token limit). Closing the string there yields a lone
        # surrogate: `json.loads` accepts it, but `orjson.dumps` and httpx
        # reject it with `TypeError: str is not valid UTF-8`, so the repaired
        # args killed the user's turn with a 500. Strip the dangling escape
        # instead — a partial pair is unusable either way, and dropping it
        # leaves valid, encodable JSON (AUDIT #139).
        #
        # Escape-aware, exactly like the partial-escape strip above: only an
        # ODD backslash run before the ``u`` means that backslash opens a real
        # escape. An even run is complete escaped-backslash pairs and the
        # trailing ``uXXXX`` is literal text (``"C:\\uD83D`` is a literal
        # ``\uD83D``), so stripping it left a dangling backslash and lost the
        # whole argument object (AUDIT #193).
        m = _tail_u_escape(text, 4, 4)
        if m and len(m.group(1)) % 2 == 1:
            # Drop only the one fresh backslash that opens the escape; the
            # complete escaped pairs before it stay (``"a\\\uD83D`` decodes
            # to one literal backslash, not to nothing).
            keep = m.group(1)[:-1]
            code = int(m.group(2), 16)
            if 0xD800 <= code <= 0xDBFF:
                # High surrogate: its low half would follow it, so a high
                # surrogate at the tail is always dangling.
                text = text[:m.start()] + keep
            elif 0xDC00 <= code <= 0xDFFF:
                # Low surrogate: only valid when a high surrogate escape
                # immediately precedes it. A bare low surrogate is as
                # unencodable as a bare high one. The predecessor must be a
                # *real* escape too — an even run before its ``u`` makes it
                # literal text, and treating it as the pair's high half kept
                # the lone low surrogate alive (AUDIT #193).
                prev = _tail_u_escape(text[:m.start()], 4, 4)
                if not (prev and len(prev.group(1)) % 2 == 1
                        and 0xD800 <= int(prev.group(2), 16) <= 0xDBFF):
                    text = text[:m.start()] + keep
        suffix += _QUOTE
    else:
        text = _trim_incomplete_value(text, stack)
    # Close open containers in reverse order.
    suffix += "".join(reversed(stack))
    result = text + suffix
    if (malformed
            or ("\\u" in result and _has_bad_unicode_escape(result))
            or _HEAL_HINT_RE.search(result)):
        result = _heal_json_text(result, cats)
    elif cats:
        _record_heal(cats)
    return result


def _parse_repaired(
        text: str, categories: set[str] | None = None) -> tuple[bool, Any]:
    if not isinstance(text, str) or not text.strip():
        return False, None
    repaired = _repair_truncated_json(text, categories=categories)
    try:
        return True, json.loads(repaired)
    except (json.JSONDecodeError, RecursionError, ValueError, TypeError):
        return False, None


def parse_repaired_json(text: str) -> tuple[bool, Any]:
    """Parse *text* after repairing/healing it; returns ``(ok, value)``.

    One consistent seam for every tool-arg parse path: strict JSON is not
    assumed, healing runs first, and Python's non-JSON extensions (NaN,
    Infinity, lone surrogates) are normalized so ``json.loads`` and
    ``orjson.loads`` agree.
    """
    return _parse_repaired(text)


def repair_to_object(text: str) -> dict[str, Any] | None:
    """Repair/heal *text* and return it as a JSON object, or ``None``.

    Logs only repair categories and length at debug level — never the payload
    (tool arguments often contain user secrets).
    """
    cats: set[str] = set()
    ok, value = _parse_repaired(text, cats)
    if ok and isinstance(value, dict):
        if cats:
            log.debug("tool_args_repaired", categories=sorted(cats),
                      chars=len(text))
        return value
    return None


def _reject_json_constant(value: str) -> Any:
    """Reject Python's non-JSON NaN/Infinity extensions during strict parse."""
    raise ValueError(f"non-standard JSON constant: {value}")


def parse_partial(
        text: str,
        scanned: tuple[list[str], bool, int, bool, bool] | None = None,
) -> tuple[Any, bool]:
    """Parse potentially-incomplete JSON.

    Returns ``(value, complete)``.  When *complete* is ``False`` the JSON
    is still being streamed and *value* is the best-effort parse of the
    accumulated text so far (may be truncated/empty).  When ``True`` the
    JSON parsed without needing repair.

    Never raises on truncated or malformed input; returns ``({}, False)``
    as the ultimate fallback.
    """
    if not text or not text.strip():
        return {}, False
    # Strip LEADING whitespace only. Trailing whitespace inside an
    # unterminated string is content (``{"a": "x  `` is the model writing a
    # value that ends in spaces); stripping it here lost those spaces from
    # both the streamed partial view and ``finalize()``. Trailing whitespace
    # outside a string is handled by the repair pass and accepted by
    # ``json.loads``, so there is nothing to gain by stripping it.
    text = text.lstrip()
    if scanned is None:
        if text.startswith("\ufeff"):
            text = text[1:].lstrip()
            if not text:
                return {}, False
        scanned = _scan_json(text)
    stack, in_string, _open_idx, _open_is_key, malformed = scanned
    # An unbalanced container, an open string, or a shape the scanner already
    # flagged cannot be strict JSON, so skip the doomed whole-buffer parse on
    # the streaming hot path. Also reject Python-only NaN/Infinity and lone
    # surrogates so json and orjson paths agree.
    if (not stack and not in_string and not malformed
            and not ("\\u" in text and _has_bad_unicode_escape(text))):
        try:
            return json.loads(
                text, parse_constant=_reject_json_constant), True
        except (json.JSONDecodeError, RecursionError, ValueError):
            pass
    # Try repairing (and healing) truncated/malformed JSON.
    repaired = _repair_truncated_json(text, scanned)
    try:
        return json.loads(repaired), False
    except (json.JSONDecodeError, RecursionError):
        return {}, False


class PartialJSONParser:
    """Stateful accumulator for streaming JSON tool-call arguments.

    Call :meth:`feed` with each fragment as it arrives; call :meth:`finalize`
    when the tool call closes to get the repaired final value.

    The internal buffer is bounded by :data:`MAX_BUFFER_BYTES` so a
    misbehaving model cannot grow it without limit.
    """

    def __init__(self, *, min_interval_ms: float = 0.0) -> None:
        self._buf = ""
        self._scan = _ScanState()
        self._last_value: Any = {}
        self._last_parse_at = 0.0
        self._min_interval_s = max(0.0, min_interval_ms) / 1000.0

    def _scanned(self) -> tuple[list[str], bool, int, bool, bool]:
        """The scan of ``self._buf.lstrip()``, resumed from the last feed.

        Leading whitespace is never inside a string, so stripping it only
        shifts ``open_idx``; trailing whitespace changes no field returned.
        """
        _scan_into(self._scan, self._buf)
        st = self._scan
        if st.open_idx >= 0:
            lead = len(self._buf) - len(self._buf.lstrip())
            idx = st.open_idx - lead
        else:
            idx = -1
        return (list(st.stack), st.in_string, idx, st.open_is_key,
                st.malformed)

    def _parse(self) -> Any:
        """Parse the buffer, honouring the optional reparse throttle.

        ``min_interval_ms`` defaults to 0 (parse on every feed, exact partial
        rendering). Callers that only need a UI refresh at a bounded rate can
        set it to skip redundant whole-buffer reparses; the scanner still
        advances so ``finalize`` is unaffected.
        """
        scanned = self._scanned()
        if self._min_interval_s > 0.0:
            now = time.monotonic()
            if (self._last_parse_at
                    and now - self._last_parse_at < self._min_interval_s):
                return self._last_value
            self._last_parse_at = now
        value = parse_partial(self._buf, scanned)[0]
        self._last_value = value
        return value

    def feed(self, fragment: str) -> Any:
        """Accumulate *fragment* and return the best-effort parsed value.

        Once the buffer reaches the cap, further fragments replace the
        tail of the buffer rather than appending — this preserves the
        most recent arg text (which is what a partial-JSON parser can
        still make sense of) while bounding memory.

        The cap is enforced in **characters** (``MAX_BUFFER_BYTES`` is a
        count bound, not a strict byte limit): multi-byte UTF-8 text must
        not cause the head-trim to over-drop characters, and a single huge
        fragment must not exceed the bound after account for its tail.
        """
        if fragment.startswith("\ufeff") and not self._buf.strip():
            fragment = fragment.lstrip("\ufeff")
        if not fragment:
            return self._last_value
        # Cheap check: if the fragment alone reaches the cap, only keep
        # its tail. Otherwise append and trim the head if needed.
        if len(fragment) >= MAX_BUFFER_BYTES:
            self._buf = fragment[-MAX_BUFFER_BYTES:]
            self._scan = _ScanState()
        else:
            self._buf += fragment
            overflow = len(self._buf) - MAX_BUFFER_BYTES
            if overflow > 0:
                # Drop the overflow from the head, keeping the most recent
                # MAX_BUFFER_BYTES characters intact.
                self._buf = self._buf[overflow:]
                self._scan = _ScanState()    # head moved: indices are stale
        return self._parse()

    def finalize(self) -> Any:
        """Repair and parse the accumulated buffer. Always returns a dict."""
        if not self._buf.strip():
            return {}
        repaired = _repair_truncated_json(self._buf.lstrip(), self._scanned())
        try:
            result = json.loads(repaired)
        except (json.JSONDecodeError, RecursionError):
            return {}
        if isinstance(result, dict):
            return result
        return {"value": result}

    @property
    def raw(self) -> str:
        """The accumulated raw string so far."""
        return self._buf

    def reset(self) -> None:
        self._buf = ""
        self._scan = _ScanState()
        self._last_value = {}
        self._last_parse_at = 0.0
