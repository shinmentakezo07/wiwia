"""Registry of provider-hosted builtin tools (docs/CORE.md §4).

A builtin tool is executed by the provider itself (Anthropic ``web_search_*``,
OpenAI Responses ``web_search``, Gemini ``google_search``); the model never
sees a function schema. The canonical name is what rides the IR — per-surface
wire types are rendered at the codec/adapter boundaries via this registry.

Layering: this module holds canonical facts only (name ↔ wire-type maps,
config-subset keys). Per-dialect parsing/rendering stays in ``wire/`` and
``providers/``.
"""

from __future__ import annotations

from typing import Any

# canonical name -> per-surface wire tool "type" string. None means the
# surface has no representation for that builtin (decoders never produce it,
# encoders drop it with a warning).
BUILTIN_TOOL_TYPES: dict[str, dict[str, str | None]] = {
    "web_search": {
        "anthropic": "web_search_20250305",
        "openai_responses": "web_search",
        "openai_chat": None,
        "openrouter": "openrouter:web_search",
        "gemini": "google_search",
    },
    # Anthropic tool search: a server-side tool that searches the caller's own
    # tool catalog and returns the matches as ``tool_reference`` blocks. Two
    # variants with different query grammars — regex patterns vs natural
    # language — so they are separate canonicals: re-encoding a bm25 search as
    # regex would tell the model to write patterns against a natural-language
    # index. Both map onto the Responses surface's generic ``tool_search``,
    # whose query grammar the model picks for itself.
    #
    # Declaration order matters for that shared wire type: ``_build_reverse``
    # lets the FIRST canonical claim an ambiguous spelling, so bm25 (natural
    # language, the closer analogue) owns Responses' ``tool_search``.
    "tool_search_bm25": {
        "anthropic": "tool_search_tool_bm25_20251119",
        "openai_responses": "tool_search",
        "openai_chat": None,
        "openrouter": None,
        "gemini": None,
    },
    "tool_search_regex": {
        "anthropic": "tool_search_tool_regex_20251119",
        "openai_responses": "tool_search",
        "openai_chat": None,
        "openrouter": None,
        "gemini": None,
    },
}

# Provider-common config subset carried in Tool.builtin_config. Surfaces
# render the keys they understand and drop the rest (with a warning when a
# meaningful setting is lost, e.g. max_uses on surfaces without a count knob).
BUILTIN_CONFIG_KEYS = (
    "max_uses",
    "allowed_domains",
    "blocked_domains",
    "user_location",
    "search_context_size",
)

# Raw wire type kept on decode for builtins this registry cannot map (e.g.
# Anthropic code_execution_20250522): they stay builtin-shaped in the IR so
# no surface mangles them into function tools, and providers that cannot
# host them drop them with a warning.
WIRE_TYPE_KEY = "_wire_type"

# The surface that DECLARED that raw wire type, recorded beside it. A wire
# spelling is only meaningful to the surface that owns it: Anthropic's
# ``code_execution_20250522`` sent to Gemini is a 400, while the same spelling
# sent back to Anthropic is exactly right. Without this, an unknown builtin was
# dropped even on an Anthropic -> Anthropic round trip, so a client that asked
# for code execution got a silently tool-less request (round 178). Read only by
# ``passthrough_wire_type``; every encoder keeps dropping a builtin whose
# source surface is not its own.
WIRE_SURFACE_KEY = "_wire_surface"

# Surfaces that can carry a builtin tool definition. openai_chat has no
# hosted-tool representation today (kept in the set so helpers stay uniform).
SURFACES = ("anthropic", "openai_responses", "openai_chat", "openrouter", "gemini")


def _build_reverse(surface: str) -> dict[str, str]:
    out: dict[str, str] = {}
    for canonical, row in BUILTIN_TOOL_TYPES.items():
        wt = row.get(surface)
        # First canonical to claim a wire type keeps it: two canonicals may
        # legitimately share one spelling (Anthropic's regex/bm25 search
        # variants both ride the Responses surface's single ``tool_search``),
        # and declaration order in BUILTIN_TOOL_TYPES is what picks the
        # preferred decode target. Last-wins would make that order meaningless.
        if isinstance(wt, str) and wt not in out:
            out[wt] = canonical
    return out


# Reverse maps per surface, built once at import.
_REVERSE: dict[str, dict[str, str]] = {
    surface: _build_reverse(surface) for surface in SURFACES
}
# Decode-only aliases: legacy/versioned wire types that map onto a canonical
# builtin. Encode always emits the current wire_type_for() spelling.
_ALIASES: dict[str, dict[str, str]] = {
    "openai_responses": {
        "web_search_preview": "web_search",       # legacy Responses spelling
        "web_search_2025_08_26": "web_search",    # versioned spelling
    },
}


def canonical_for(surface: str, wire_type: str) -> str | None:
    """Map a surface's wire tool type to the canonical builtin name.

    Accepts the Anthropic family stem and versioned members (``web_search``
    and ``web_search_*``, likewise the tool-search variants) so unversioned
    spellings and future tool versions decode without a registry change.
    Returns None for wire types that are not a known builtin on that surface.

    Total by construction, like ``is_builtin_name`` below: a truthy non-``str``
    wire type used to reach the reverse-map lookup (an unhashable ``list``/
    ``dict`` raised ``TypeError``) and then the Anthropic family-prefix loop
    (an ``int``/``float``/``bool`` raised ``AttributeError`` on
    ``.startswith``). Both wire callers pre-guard today, so the crash is
    latent rather than live (AUDIT #126), but this helper is exported and its
    contract is "map or None", so the guard belongs here (AUDIT #562).
    """
    if not isinstance(surface, str) or not isinstance(wire_type, str) or not wire_type:
        return None
    hit = _REVERSE.get(surface, {}).get(wire_type)
    if hit is None:
        hit = _ALIASES.get(surface, {}).get(wire_type)
    if hit is not None:
        return hit
    if surface == "anthropic":
        for canonical, row in BUILTIN_TOOL_TYPES.items():
            family = row.get("anthropic")
            if isinstance(family, str):
                stem = family.rsplit("_", 1)[0]
                if wire_type == stem or wire_type.startswith(stem + "_"):
                    return canonical
    return None


def wire_type_for(surface: str, canonical: str) -> str | None:
    """Map a canonical builtin name to the surface's wire tool type (or None).

    Total, mirroring ``canonical_for``: an unhashable ``canonical`` (a
    ``list``/``dict`` off a hostile IR ``Tool.builtin``) raised ``TypeError``
    from the dict lookup. Every live caller reads a ``str``-typed field, so the
    crash is latent, but the helper's contract is "map or None" (AUDIT #563).
    """
    if not isinstance(surface, str) or not isinstance(canonical, str):
        return None
    row = BUILTIN_TOOL_TYPES.get(canonical)
    if row is None:
        return None
    wt = row.get(surface)
    return wt if isinstance(wt, str) else None


def is_builtin_name(name: str) -> bool:
    """True when a tool-call name (ToolUsePart.name) names a canonical builtin.

    Total by construction, mirroring the guard ``canonical_for`` carries above
    (AUDIT #126/#387): a ``list``/``dict`` name is unhashable, so a bare
    ``name in BUILTIN_TOOL_TYPES`` raises ``TypeError``. That read sits inside
    ``anthropic_adapter.encode_request``, so the raise became a 500 with a
    healthy upstream blamed for it. ``ToolUsePart.name`` is typed ``str`` but is
    a plain dataclass with no runtime enforcement, and ``__post_init__`` coerces
    the *id* only — so the guard belongs here, where it closes the class for
    every present and future caller.
    """
    return isinstance(name, str) and name in BUILTIN_TOOL_TYPES


def passthrough_wire_type(surface: str, tool: Any) -> str | None:
    """Raw wire type to re-emit for *tool* on *surface*, or None.

    A builtin the registry does not know is kept on the IR with its original
    spelling in ``builtin_config`` (``WIRE_TYPE_KEY``) plus the surface that
    declared it (``WIRE_SURFACE_KEY``). Dropping it is right when the target
    surface never declared it — Anthropic's ``code_execution`` sent to Gemini
    must not be emitted as a Gemini tool — but wrong when the target IS the
    surface that produced it: an Anthropic client that asked for
    ``code_execution_20250522`` was getting a silently tool-less request,
    because the encoder only consulted the canonical registry (round 178).

    Total: a missing/non-mapping ``builtin_config``, a missing key, or a
    non-``str`` value all return None, so a caller never raises on junk.
    """
    cfg = getattr(tool, "builtin_config", None)
    if not isinstance(cfg, dict):
        return None
    if cfg.get(WIRE_SURFACE_KEY) != surface:
        return None
    raw = cfg.get(WIRE_TYPE_KEY)
    return raw if isinstance(raw, str) and raw else None
