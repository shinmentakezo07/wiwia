"""Shared canonical translation helpers.

These live in ``wiwi/ir/`` — not in ``wiwi/wire/`` — because **both** the
inbound codecs (``wiwi/wire/``) and the outbound adapters (``wiwi/providers/``)
need the same mappings, and the layering rule forbids ``wiwi/providers/`` from
importing anything in ``wiwi/wire/``. ``wiwi/ir/`` is the one package both
layers may import from, so the shared vocabulary lives here and the two sides
cannot drift apart.

Two families of helper:

* **finish / stop reason** — OpenAI spells the terminal reason one way, the IR
  another, and Anthropic a third. Providers in the wild also emit non-standard
  OpenAI spellings (``tool_use``, ``max_tokens``, ``end_turn``), so the
  normalizer is total: an unknown value degrades to ``"stop"`` rather than
  raising inside a stream decoder.
* **extras** — the request-body keys nobody modelled. The two codecs disagree
  on how to collect them (the Anthropic codec uses an allowlist, the OpenAI
  codec a denylist), and both used bare ``{**a, **b}`` merges that raise when a
  layer is ``None``. These helpers make both operations total.
"""
import math
from collections.abc import Callable, Mapping
from typing import Any

import structlog

from wiwi.ir import types as ir

log = structlog.get_logger("wiwi.ir.translation")

# The single OpenAI ``finish_reason`` → IR map. Covers the documented OpenAI
# values plus the non-standard spellings seen from OpenAI-compatible servers
# (vLLM, llama.cpp, some Gemini/Anthropic shims) which otherwise silently
# landed on "stop" and cut a tool turn short.
OPENAI_FINISH_TO_IR: dict[str, ir.StopReason] = {
    "stop": "stop",
    "length": "length",
    "tool_calls": "tool_call",
    "function_call": "tool_call",
    "content_filter": "content_filter",
    # Non-standard, seen in the wild:
    "tool_use": "tool_call",
    "max_tokens": "length",
    "end_turn": "stop",
    "stop_sequence": "stop_sequence",
    "error": "stop",
}

# IR → OpenAI ``finish_reason``. Deliberately narrower than the IR vocabulary:
# Anthropic-only reasons (pause_turn, compaction) have no OpenAI spelling and
# are handled by ``ir_to_openai_finish``'s fallback, not listed here.
_IR_TO_OPENAI_FINISH: dict[str, str] = {
    "stop": "stop",
    "length": "length",
    "tool_call": "tool_calls",
    "content_filter": "content_filter",
    # ``context_window_exceeded`` is OpenAI's own ``length`` (truncated for
    # budget), not a plain stop. The fallback turned it into "stop", which is
    # the one value an OpenAI-shaped client does NOT read as "the context is
    # full" — so Claude-Code-via-Chat lost its auto-compact trigger while the
    # Responses surface (which reports ``incomplete``) kept it (AUDIT #358's
    # Chat/Completions twin).
    "context_window_exceeded": "length",
}

# Terminal reason an OpenAI client is guaranteed to understand.
_OPENAI_FALLBACK_FINISH = "stop"

# Distinct unmapped values already logged, so a hot stream loop cannot flood
# the log with one line per chunk. Bounded: these strings come from upstream
# responses, so an unbounded set is a slow memory leak on a long-lived process
# fed junk. Past the cap the dedup stops (a few extra log lines) rather than
# the set growing without limit.
_UNMAPPED_LOGGED: set[str] = set()
_UNMAPPED_LOGGED_CAP = 1000


def normalize_finish_reason(raw: Any) -> ir.StopReason:
    """Map an upstream OpenAI ``finish_reason`` onto an IR ``StopReason``.

    Total by construction: non-``str`` input and unknown spellings both yield
    ``"stop"`` and emit ``finish_reason_unmapped`` once per distinct value per
    process. Never raises — this runs inside stream decoders, where an
    exception would abort a response mid-flight.
    """
    if not isinstance(raw, str):
        _log_unmapped(repr(raw))
        return "stop"
    mapped = OPENAI_FINISH_TO_IR.get(raw)
    if mapped is None:
        _log_unmapped(raw)
        return "stop"
    return mapped


def ir_to_openai_finish(stop_reason: str) -> str:
    """Map an IR ``StopReason`` onto the OpenAI ``finish_reason`` vocabulary.

    Total: an Anthropic-only or otherwise unknown reason falls back to
    ``"stop"`` so an OpenAI client always receives a value it accepts.
    """
    if not isinstance(stop_reason, str):
        return _OPENAI_FALLBACK_FINISH
    return _IR_TO_OPENAI_FINISH.get(stop_reason, _OPENAI_FALLBACK_FINISH)

# ---------------------------------------------------------------------------
# Tool-turn validity
# ---------------------------------------------------------------------------
# Every surface encodes an IR ``tool_call`` stop reason into its own spelling
# (OpenAI ``tool_calls``, Anthropic ``tool_use``), and every one of them is
# invalid if the turn carries no tool call the CLIENT can act on. Clients --
# OpenAI SDK, Codex CLI, Claude Code -- branch on that reason to decide whether
# to dispatch tools, so emitting it with an empty tool set either stalls the
# agent (a ``tool_calls`` array that never arrives) or ends a tool turn early.
#
# The rule was re-derived, slightly differently and incompletely, in each
# encoder: ``openai_chat`` guarded only when a builtin had been suppressed
# (AUDIT #271), the Responses surface never guarded at all (AUDIT #272), and
# the Anthropic encoder keyed on a flag that the provider-hosted path never
# set. One predicate, consulted by all three, is the fix for the class rather
# than for each instance.


def tool_call_finish_is_valid(
    stop_reason: str,
    *,
    emitted_calls: int = 0,
    emitted_server_calls: int = 0,
) -> bool:
    """Is ``stop_reason`` a legal stop for a turn that emitted these calls?

    A ``tool_call`` reason is valid only when at least one tool call reached
    the client. Count both flavours:

    - ``emitted_calls`` -- client-dispatched ``tool_use`` / ``function_call``
      items the client will run and answer.
    - ``emitted_server_calls`` -- provider-hosted items (Anthropic
      ``server_tool_use`` / ``mcp_tool_use``, Responses ``web_search_call``).
      Anthropic's own upstream reports ``tool_use`` for a turn made of these,
      so a surface that emits them must keep the reason.

    Every non-``tool_call`` reason is vacuously valid: this predicate answers
    only the one question, and callers downgrade on ``False`` alone.
    """
    if stop_reason != "tool_call":
        return True
    return (emitted_calls + emitted_server_calls) > 0


def carry_extras(source: Any, known: frozenset[str]) -> dict[str, Any]:
    """Return the sub-dict of ``source`` whose keys are *not* in ``known``.

    The denylist shape ``wiwi/wire/openai_chat.py`` already uses: every key the
    codec did not model is carried through to the provider untouched. Total —
    a non-mapping ``source`` yields ``{}`` instead of raising.

    Keys are not assumed to be strings. JSON object keys always are, but this
    helper is exported and accepts ``Any``: ``sorted(extras)`` on a mapping
    with mixed key types (a hand-built ``Request.extras``, an internal caller)
    raised ``TypeError`` before the log call even ran, violating the totality
    contract above (AUDIT #564). The sort key makes the debug line safe without
    changing the returned mapping. ``known`` is guarded the same way (#593).
    """
    if not isinstance(source, dict):
        return {}
    # ``known`` is typed ``frozenset[str]`` but this helper is exported and
    # accepts what a caller has: a non-container (None, an int) raised
    # ``TypeError`` from ``k not in known``, breaking the totality contract
    # above exactly as the unsorted keys did (AUDIT #593). Both live callers
    # pass a module-level literal set, so this closes the class for the next
    # one. An unusable denylist drops nothing — carrying every key is the
    # conservative reading, since losing an unmodelled body key is the defect
    # this helper exists to prevent.
    usable = known if isinstance(known, (frozenset, set, dict, list, tuple)) else ()
    extras = {k: v for k, v in source.items() if k not in usable}
    if extras:
        log.debug(
            "extras_carried",
            carried=sorted(extras, key=str),
            known_count=len(usable),
        )
    return extras


def merge_extras(*layers: Any) -> dict[str, Any]:
    """Merge extras layers left-to-right; later layers win.

    Skips non-dict layers so a ``None`` (the common case: an optional upstream
    field that was absent) cannot poison the outgoing body the way a bare
    ``{**layer}`` would.
    """
    merged: dict[str, Any] = {}
    for layer in layers:
        if isinstance(layer, dict):
            merged.update(layer)
    return merged


def coerce_float(value: Any) -> float | None:
    """Coerce a JSON number to ``float``, or return None when it is not one.

    The sampling-param sibling of ``ir.coerce_int`` (AUDIT #83): wire decoders
    must not forward a malformed ``temperature``/``top_p`` (object, list, bool,
    numeric string) upstream verbatim — the provider 400s with an error naming
    nothing the caller misused, or silently ignores it. A genuine ``bool`` is
    rejected even though ``isinstance(True, int)`` is True: ``temperature:
    true`` is a client bug, not ``1.0``. An int is widened (the wire type is
    float and every provider accepts ``1`` for ``1.0``); an int too large for
    a finite float returns None rather than raising ``OverflowError``.
    """
    if isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        try:
            result = float(value)
        except OverflowError:
            return None
        return result if math.isfinite(result) else None
    return None


def wire_bool(value: Any) -> bool:
    """True only for the two spellings the wire protocols define: a real
    boolean, or the integer ``1``.

    The streaming flags are booleans on every dialect, but ``bool(...)``
    accepted any truthy junk a client sent (``"false"``, ``"true"``, ``[1]``)
    and turned it into a live SSE stream the caller did not ask for — or,
    worse, turned a ``"false"`` into a stream. A string or container is a
    client bug, not a request to stream (round 213).
    """
    if value is True:
        return True
    return isinstance(value, int) and value == 1


def wire_bool_opt(value: Any) -> bool | None:
    """``wire_bool`` for optional wire fields: ``None`` when absent or
    malformed, else the strict boolean.

    ``Tool.strict`` and ``ResponseFormat.strict`` are optional booleans;
    forwarding a malformed value (``"yes"``) verbatim put it on the upstream
    body, which 400s naming nothing the caller can find in their request.
    ``None`` means "not set" — the adapters omit the key — while ``False``
    is a real, forwarded ``false`` (round 213).
    """
    if value is None:
        return None
    if not (isinstance(value, bool)
            or (isinstance(value, int) and value in (0, 1))):
        return None
    return wire_bool(value)


# ---------------------------------------------------------------------------
# Typed passthrough
# ---------------------------------------------------------------------------
# Predicates for wire fields a surface knows and forwards without modelling.
# Every one is total: any value yields a boolean, never an exception. Each
# states the OUTER type its wire defines and nothing more — a stricter inner
# shape is a guess about a provider's schema, and a wrong guess drops a
# legitimate value silently (AUDIT #629).

def wire_str(value: Any) -> bool:
    """A wire string (``user``, ``service_tier``, ``truncation``, ...)."""
    return isinstance(value, str)


def wire_int(value: Any) -> bool:
    """A wire integer by the house rule (``ir.coerce_int``): ``5.0`` is one and
    ``5.5`` is not. A ``bool`` never is — ``isinstance(True, int)`` is True,
    and ``top_logprobs: true`` is a client bug, not ``1``."""
    return ir.coerce_int(value) is not None


def wire_number(value: Any) -> bool:
    """A finite wire number (the penalties). Python ints are always finite."""
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return False
    if isinstance(value, int):
        return True
    return math.isfinite(value)


def wire_bool_ok(value: Any) -> bool:
    """A wire boolean: a real ``bool``, or the integer ``0``/``1``."""
    return wire_bool_opt(value) is not None


def wire_str_map(value: Any) -> bool:
    """An object whose values are all strings (``metadata``)."""
    return (isinstance(value, dict)
            and all(isinstance(k, str) and isinstance(v, str)
                    for k, v in value.items()))


def wire_number_map(value: Any) -> bool:
    """An object whose values are all finite numbers (``logit_bias``)."""
    return (isinstance(value, dict)
            and all(isinstance(k, str) and wire_number(v) for k, v in value.items()))


def wire_str_list(value: Any) -> bool:
    """An array of strings (``modalities``)."""
    return isinstance(value, list) and all(isinstance(v, str) for v in value)


def wire_object(value: Any) -> bool:
    """An object whose inner shape this gateway does not model (``prediction``,
    ``cache_control``, ...)."""
    return isinstance(value, dict)


def wire_array(value: Any) -> bool:
    """An array whose element shape this gateway does not model
    (``mcp_servers``)."""
    return isinstance(value, list)


def wire_str_or_object(value: Any) -> bool:
    """An id, or an object of parameters (Anthropic's ``container``)."""
    return isinstance(value, (str, dict))


def wire_array_or_str(value: Any) -> bool:
    """An array, or the one string the wire also defines for the field:
    Anthropic's ``fallbacks`` takes a list of request objects *or* the literal
    ``"default"``."""
    return isinstance(value, (list, str))


def drop_malformed(extras: dict[str, Any],
                   typed: Mapping[str, Callable[[Any], bool]]) -> dict[str, Any]:
    """Drop the entries of ``extras`` whose value fails its type predicate.

    ``typed`` names the fields a surface knows but does not model — OpenAI's
    ``user``, ``frequency_penalty``, ``logit_bias``, ... — and carries
    verbatim. Forwarded as sent, a typed-wrong value either 400s upstream
    naming nothing the caller can find, or a lenient server ignores it
    silently: the defect AUDIT #83 closed for the modelled sampling params. It
    gets the same treatment — None-drop: treated as unset, never forwarded
    (AUDIT #629). A well-typed value is carried exactly as before; a key with
    no predicate is not touched.

    A table may hold only fields for which *absent* is the wire's documented
    default, so that is what a malformed value falls back to. A cap or an
    output selector (``max_tool_calls``, ``include``) does not belong here:
    dropping it silently changes what the caller gets, which is why the
    output-token cap below is refused instead.

    The helper is total (AUDIT #683): a non-dict ``extras`` carries nothing,
    an unusable ``typed`` table keeps every key, and a non-callable table
    entry is no predicate for the key it names.
    """
    if not isinstance(extras, dict):
        return {}
    table = typed if isinstance(typed, Mapping) else None
    kept: dict[str, Any] = {}
    dropped: list[str] = []
    for k, v in extras.items():
        check = table.get(k) if (table is not None and isinstance(k, str)) else None
        if callable(check) and not check(v):
            dropped.append(k)
            continue
        kept[k] = v
    if dropped:
        log.debug("passthrough_dropped", keys=sorted(dropped))
    return kept


# ---------------------------------------------------------------------------
# Output-token cap
# ---------------------------------------------------------------------------

#: The largest output-token cap any wire can carry. The JSON type is only
#: "integer", but the lowest common denominator across providers is a 32-bit
#: one (protobuf ``int32`` on Gemini, an ``int`` on several OpenAI-compatible
#: servers), and no model's context comes within three orders of magnitude.
MAX_OUTPUT_TOKENS = 2 ** 31 - 1


def check_output_cap(cap: int | None, field: str) -> int | None:
    """Range-check an already-resolved output-token cap.

    ``None`` (unset) passes unchanged. An integer out of range raises
    ``ValueError`` — the surfaces turn it into a dialect-correct 400 — rather
    than being None-dropped: dropping a cap silently uncaps the completion, and
    forwarding one no backend can represent only moved the rejection upstream
    (AUDIT #629). ``0`` is in range on purpose: an explicit zero cap must
    survive provider encoding (UPDATE.md Round 198, AUDIT #584) — on Anthropic
    it is the documented cache pre-warm signal.

    Total in its failure mode: a cap that is not an integer at all (a
    hostile-body ``list``, a mis-wired caller's ``str``) raised
    ``TypeError`` from the comparison — an unhandled 500 — where every
    documented failure of this helper is a ``ValueError`` the surfaces
    render as a 400 naming the field. Non-integer junk is now that
    ``ValueError`` too, and an integral float widens by ``ir.coerce_int``'s
    house rule (AUDIT #681). The wire-facing ``wire_output_cap`` coerces
    first, so a malformed body value stays unset (Round 218); this guard
    closes the class for the callers that resolve the cap themselves.
    """
    if cap is None:
        return None
    value = ir.coerce_int(cap)
    if value is None:
        msg = f"'{field}' must be an integer (got {cap!r})"
        raise ValueError(msg)
    if value < 0:
        msg = f"'{field}' must not be negative (got {value})"
        raise ValueError(msg)
    if value > MAX_OUTPUT_TOKENS:
        msg = (
            f"'{field}' must be no greater than {MAX_OUTPUT_TOKENS} (got {value})")
        raise ValueError(msg)
    return value


def wire_output_cap(value: Any, field: str) -> int | None:
    """The output-token cap: ``ir.coerce_int`` (None-drop when malformed),
    then :func:`check_output_cap`."""
    return check_output_cap(ir.coerce_int(value), field)


def _wire_count(value: Any) -> int:
    """A usage counter as the ``int`` the re-base arithmetic needs.

    The adapters' ``_token_count`` rule (AUDIT #194): a typed-wrong counter
    (a JSON ``null``, a string off a lenient proxy) is 0, never a value the
    ``+``/``-`` of the re-base below raises on mid-encode.
    """
    n = ir.coerce_int(value)
    return n if n is not None else 0


def inclusive_prompt(prompt: int, cached: int,
                     cached_in_prompt: bool | None) -> int:
    """Prompt count in the OpenAI convention: cache reads INCLUDED in the
    total.

    ``cached_in_prompt=False`` (an Anthropic-shaped upstream) means
    *prompt* excludes them, so the cached count is added. ``None`` means the
    decoder recorded no convention and no deployment hint exists: emit
    verbatim rather than shift the total on a guess — an invented re-base
    billed the caller's cache reads into the prompt (round 213).

    Total by construction (AUDIT #682): the counters are typed ``int`` but
    ``Usage`` is a plain dataclass with no runtime enforcement and this
    helper is exported, so a caller that skips the adapters' coercion can
    hand it a typed-wrong value — which raised ``TypeError`` out of the
    arithmetic in the middle of a usage encode. Junk degrades to 0 the way
    the adapters' ``_token_count`` already degrades theirs (AUDIT #194), so
    the re-base keeps working instead of crashing the encode.
    """
    p = _wire_count(prompt)
    c = _wire_count(cached)
    if cached_in_prompt is None:
        return p
    return p + (0 if cached_in_prompt else c)


def exclusive_prompt(prompt: int, cached: int,
                     cached_in_prompt: bool | None) -> int:
    """Prompt count in the Anthropic convention: cache reads EXCLUDED.

    ``cached_in_prompt=True`` (an OpenAI-shaped upstream) means *prompt*
    includes them, so the cached count is subtracted. ``None`` — verbatim,
    for the same reason as ``inclusive_prompt``.

    Total by construction, mirroring ``inclusive_prompt`` (AUDIT #682): a
    typed-wrong counter degrades to 0 rather than raising mid-encode.
    """
    p = _wire_count(prompt)
    c = _wire_count(cached)
    if cached_in_prompt is None:
        return p
    return p - (c if cached_in_prompt else 0)


def _log_unmapped(raw: str) -> None:
    """Log an unmapped finish reason once per distinct value, up to the cap."""
    if raw in _UNMAPPED_LOGGED:
        return
    if len(_UNMAPPED_LOGGED) < _UNMAPPED_LOGGED_CAP:
        _UNMAPPED_LOGGED.add(raw)
    log.debug("finish_reason_unmapped", raw=raw)
