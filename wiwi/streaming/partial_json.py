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
from typing import Any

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


class _ScanState:
    """Scanner state at ``pos`` — lets ``PartialJSONParser`` resume the scan
    where the previous ``feed`` stopped instead of rescanning the whole buffer
    (quadratic in the argument size; AUDIT #620)."""

    __slots__ = (
        "escaped",
        "in_string",
        "malformed",
        "open_idx",
        "open_is_key",
        "pos",
        "prev_sig",
        "root_done",
        "stack",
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
        # comma before a closer, a mismatched/extra closer, or trailing
        # garbage after a completed top-level value. ``root_done`` is the
        # incremental half of the trailing-garbage check.
        self.malformed = False
        self.root_done = False


def _scan_into(st: _ScanState, text: str) -> None:
    """Advance ``st`` over ``text[st.pos:]``.

    The one scanner both :class:`PartialJSONParser` (incremental) and
    ``_scan_json`` (whole-text) use, so the two cannot drift.
    """
    stack = st.stack
    in_string, escaped, prev_sig = st.in_string, st.escaped, st.prev_sig
    open_idx, open_is_key = st.open_idx, st.open_is_key
    malformed, root_done = st.malformed, st.root_done
    for idx in range(st.pos, len(text)):
        ch = text[idx]
        if in_string:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == _QUOTE:
                in_string = False
                prev_sig = ch
                if not stack:
                    root_done = True
            if ch < " ":
                malformed = True
            continue
        if root_done:
            if not ch.isspace():
                malformed = True
            continue
        if ch == _QUOTE:
            in_string = True
            open_idx = idx
            open_is_key = (prev_sig in ("{", ",") and bool(stack)
                           and stack[-1] == "}")
        elif ch in _OPEN_CLOSE:
            if len(stack) < MAX_REPAIR_DEPTH:
                stack.append(_OPEN_CLOSE[ch])
            # else: drop the opener on the floor; the repair will close
            # what we have but not balloon the suffix.
            prev_sig = ch
        elif ch in _CLOSE_CHARS and stack and stack[-1] == ch:
            if prev_sig == ",":
                malformed = True
            stack.pop()
            prev_sig = ch
            if not stack:
                root_done = True
        elif ch in _CLOSE_CHARS:
            malformed = True
            prev_sig = ch
        elif ch == ",":
            if prev_sig in "{[,:":
                malformed = True  # duplicate / leading / post-colon comma
            prev_sig = ch
        elif ch < " " and ch not in " \t\n\r":
            malformed = True
        elif not ch.isspace():
            prev_sig = ch
        elif ch not in " \t\n\r":
            malformed = True
    st.in_string, st.escaped, st.prev_sig = in_string, escaped, prev_sig
    st.open_idx, st.open_is_key = open_idx, open_is_key
    st.malformed, st.root_done = malformed, root_done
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


def _has_invalid_escape(text: str) -> bool:
    """True when *text* contains a backslash escape JSON cannot parse.

    Walks only the backslash positions with ``str.find`` (C speed), so a tool
    call with no backslashes pays one substring scan. Escaped backslashes are
    skipped in pairs, which keeps ``"\\\\u1234"`` (a literal backslash followed
    by ``u1234``) valid while still flagging a real ``"\\uZZZZ"``.
    """
    i = text.find("\\")
    while i != -1:
        if i + 1 >= len(text):
            return True
        nxt = text[i + 1]
        if nxt == "\\":
            i = text.find("\\", i + 2)
            continue
        if nxt == "u":
            hexpart = text[i + 2:i + 6]
            if len(hexpart) == 4 and all(c in _HEX_SET for c in hexpart):
                i = text.find("\\", i + 6)
                continue
            return True
        if nxt not in _VALID_SIMPLE_ESCAPES:
            return True
        i = text.find("\\", i + 2)
    return False


def _last_significant(out: list[str]) -> str:
    for piece in reversed(out):
        for ch in reversed(piece):
            if not ch.isspace():
                return ch
    return ""


def _heal_json_text(text: str) -> str:
    """Best-effort repair of the malformed shapes real model output produces.

    Runs only on text the scanner already flagged as malformed (or that carries
    an invalid escape), so valid/truncated JSON never pays for the extra pass.
    Heals, in one left-to-right string-aware walk:

    * raw control characters inside strings (literal newlines/tabs) → escaped
      ``\\n`` / ``\\t`` / ``\\u00XX``;
    * invalid backslash escapes: ``\\'`` drops the backslash, any other
      unknown escape keeps the backslash literally (``\\d`` → ``\\\\d``),
      and an invalid ``\\uXXXX`` becomes literal ``\\\\u``;
    * trailing commas before ``}``/``]`` (and duplicate/leading commas);
    * mismatched closers: the missing inner closers are inserted before the
      closer (``{"a": [1, 2}`` → ``{"a": [1, 2]}``), and unmatched extra
      closers are dropped;
    * trailing garbage after the root value is truncated away;
    * non-JSON control whitespace outside strings becomes a plain space.

    Every transformation only turns unparseable text into parseable JSON; the
    function never raises and returns *text* unchanged when there is nothing to
    heal.
    """
    out: list[str] = []
    stack: list[str] = []
    in_string = False
    root_done = False
    i = 0
    n = len(text)
    while i < n and not root_done:
        ch = text[i]
        if in_string:
            if ch == '"':
                in_string = False
                out.append(ch)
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
                    if len(hexpart) == 4 and all(c in _HEX_SET for c in hexpart):
                        out.append(text[i:i + 6])
                        i += 6
                    else:
                        out.append("\\\\u")  # literal backslash + "u..."
                        i += 2
                    continue
                if nxt in _VALID_SIMPLE_ESCAPES:
                    out.append(ch)
                    out.append(nxt)
                    i += 2
                    continue
                if nxt == "'":
                    out.append("'")  # \' inside a double-quoted string
                    i += 2
                    continue
                out.append("\\\\")  # keep the backslash literally (\d -> \\d)
                out.append(nxt)
                i += 2
            elif ch < " ":
                out.append(_CONTROL_ESCAPES.get(ch) or f"\\u{ord(ch):04x}")
                i += 1
            else:
                out.append(ch)
                i += 1
            continue
        if ch == '"':
            in_string = True
            out.append(ch)
            i += 1
        elif ch in "{[":
            stack.append("}" if ch == "{" else "]")
            out.append(ch)
            i += 1
        elif ch in "}]":
            if stack and stack[-1] == ch:
                stack.pop()
                out.append(ch)
            elif ch in stack:
                while stack and stack[-1] != ch:
                    out.append(stack.pop())
                if stack:
                    stack.pop()
                    out.append(ch)
            # else: unmatched extra closer — drop it
            if not stack:
                root_done = True
            i += 1
        elif ch == ",":
            j = i + 1
            while j < n and text[j].isspace():
                j += 1
            prev = _last_significant(out)
            if (j >= n or text[j] in "}]") or prev in "{[,:":
                i += 1  # trailing / duplicate / leading comma
                continue
            out.append(ch)
            i += 1
        elif ch == "\\":
            i += 1  # stray backslash outside a string has no JSON meaning
        elif ch not in " \t\n\r" and (ch < " " or ch.isspace()):
            out.append(" ")
            i += 1
        else:
            out.append(ch)
            i += 1
    if in_string:
        out.append('"')
    return "".join(out)


def _repair_truncated_json(
        text: str,
        scanned: tuple[list[str], bool, int, bool, bool] | None = None) -> str:
    """Append missing closing characters for truncated JSON, then heal.

    Tracks nesting depth and string state, then appends whatever closers
    are needed to produce valid JSON.  The container stack is bounded by
    :data:`MAX_REPAIR_DEPTH` so deeply-nested pathological input does not
    blow memory or spend unbounded time producing an arbitrarily long suffix.

    Closers alone are only sufficient when the cut landed between tokens, so
    the tail is also trimmed of a half-written token first (AUDIT #482), and a
    cut inside a *key* drops the pair rather than closing a key that can never
    be given a value.

    When the scanner flagged a malformed shape (or the repaired text still
    carries an invalid escape), :func:`_heal_json_text` fixes it — trailing
    commas, raw control characters, bad escapes, mismatched closers and
    trailing garbage are healed so the caller's strict ``json.loads`` /
    ``orjson.loads`` succeeds (AUDIT #638).
    """
    if scanned is None:
        if text.startswith("\ufeff"):
            text = text[1:].lstrip()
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
    if malformed or ("\\" in result and _has_invalid_escape(result)):
        result = _heal_json_text(result)
    return result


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
    text = text.strip()
    if scanned is None:
        if text.startswith("\ufeff"):
            text = text[1:].lstrip()
            if not text:
                return {}, False
        scanned = _scan_json(text)
    stack, in_string, _open_idx, _open_is_key, _malformed = scanned
    # An unbalanced container or an open string cannot be complete JSON, so
    # skip the doomed whole-buffer parse on the streaming hot path — the
    # incremental scanner already walked the text.
    if not stack and not in_string:
        try:
            return json.loads(text), True
        except (json.JSONDecodeError, RecursionError):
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

    def __init__(self) -> None:
        self._buf = ""
        self._scan = _ScanState()

    def _scanned(self) -> tuple[list[str], bool, int, bool, bool]:
        """The scan of ``self._buf.strip()``, resumed from the last feed.

        Leading whitespace is never inside a string, so stripping it only
        shifts ``open_idx``; trailing whitespace changes no field returned.
        """
        _scan_into(self._scan, self._buf)
        st = self._scan
        lead = len(self._buf) - len(self._buf.lstrip())
        idx = st.open_idx - lead if st.open_idx >= 0 else -1
        return (list(st.stack), st.in_string, idx, st.open_is_key,
                st.malformed)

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
            return parse_partial(self._buf, self._scanned())[0]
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
        return parse_partial(self._buf, self._scanned())[0]

    def finalize(self) -> Any:
        """Repair and parse the accumulated buffer. Always returns a dict."""
        if not self._buf.strip():
            return {}
        repaired = _repair_truncated_json(self._buf.strip(), self._scanned())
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
