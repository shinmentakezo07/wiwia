"""Tool-call argument validation on close.

Validates accumulated tool-call arguments against the tool's JSON schema when
a ``ToolCallClose`` delta arrives. Violations are logged via structlog and
attached to request metadata rather than failing the stream — the client
still receives the tool call, but with a warning flag.
"""

from __future__ import annotations

import hashlib
import json
from typing import Any

import structlog

from wiwi.streaming.partial_json import _repair_truncated_json

log = structlog.get_logger(__name__)

# Cap raw tool-arg payloads at 1 MiB to bound memory and JSON-parse time.
# A model can otherwise emit an unbounded stream that grows the buffer
# without limit, eventually OOM-ing the gateway process.
MAX_TOOL_ARGS_BYTES = 1024 * 1024


def _fingerprint(raw_args: str) -> str:
    """Stable short hash of *raw_args* for log correlation without leaking PII."""
    return hashlib.sha256(raw_args.encode("utf-8", "replace")).hexdigest()[:16]


def validate_tool_args(
    tool_name: str,
    raw_args: str,
    schema: dict[str, Any] | None,
) -> tuple[bool, str]:
    """Validate *raw_args* against *schema*.

    Returns ``(valid, message)``. When *schema* is None or missing, validation
    is skipped and ``(True, "")`` is returned. Violations are logged but never
    raise — the caller decides whether to attach a warning.
    """
    # A truthy non-dict schema (a bare string, a list) used to reach
    # ``schema.get`` and raise ``AttributeError``. This is a public seam — the
    # stream pump calls it at every ``ToolCallClose`` — so a caller-supplied
    # malformed tool schema cooled a healthy deployment and incremented the
    # key's error streak for a shape that carries no validation semantics
    # (AUDIT_REPORT H4). The codecs coerce at decode; skipping here is the
    # defence in depth for every other caller.
    if not isinstance(schema, dict) or not schema:
        return True, ""
    # ``raw_args`` is typed ``str`` but this is a public seam, and three
    # later reads assume it: ``raw_args.encode`` (here, and in the oversize
    # and invalid-JSON log paths, both via ``_fingerprint``). A non-string
    # — a dict from an adapter that skipped ``coerce_args_fragment``, an
    # int from a hand-written caller — raised ``AttributeError`` out of the
    # pump's mid-stream handler, which is exactly the failure this module's
    # docstring promises it never produces. Coerce once, here, so every
    # later use sees the documented type. (A dict still fingerprint/logs as
    # its JSON text rather than being silently dropped.)
    if not isinstance(raw_args, str):
        raw_args = json.dumps(raw_args) if isinstance(raw_args, dict) else ""
    # Reject oversize payloads up front so a hostile/malformed model cannot
    # push megabytes of args into a JSON parse. We never log the payload
    # itself — just length and a short fingerprint.
    raw_bytes = len(raw_args.encode("utf-8", "replace"))
    if raw_bytes > MAX_TOOL_ARGS_BYTES:
        msg = f"tool '{tool_name}': arguments exceed {MAX_TOOL_ARGS_BYTES} byte cap"
        log.warning("tool_args_oversize", tool=tool_name,
                    bytes=raw_bytes, fingerprint=_fingerprint(raw_args))
        return False, msg
    try:
        args = json.loads(raw_args)
    except (json.JSONDecodeError, RecursionError):
        # A stream truncated mid-args (token limit, client disconnect, a
        # provider that drops the tail) is the COMMON case, not the
        # exceptional one — the non-streaming path already repairs it before
        # parsing (gateway ``_apply_event``). Validating the unrepaired text
        # here flagged those calls as "not valid JSON" while the very same
        # payload produced a clean tool call on a non-streaming request, so
        # the advisory signal was wrong roughly half the time it fired and
        # operators learned to ignore it. Repair first, exactly like the sync
        # path; only genuinely unrepairable input is a violation.
        #
        # ``RecursionError`` is not a ``JSONDecodeError``: a model emitting
        # ~10k nested arrays (~20 KB, well under the byte cap) makes
        # ``json.loads`` blow the interpreter recursion limit. This helper's
        # contract is "violations are logged but never raise", and the pump
        # calls it mid-stream — an escaping ``RecursionError`` became a
        # stream error instead of an advisory flag (AUDIT #634).
        repaired = _repair_truncated_json(raw_args)
        try:
            args = json.loads(repaired)
        except (json.JSONDecodeError, RecursionError):
            msg = f"tool '{tool_name}': arguments are not valid JSON"
            # Never log raw_args: tool arguments often contain user secrets.
            log.warning("tool_args_invalid_json", tool=tool_name,
                        bytes=raw_bytes, fingerprint=_fingerprint(raw_args))
            return False, msg

    # Basic type checking against the schema.
    expected_type = schema.get("type")
    if expected_type and not _check_type(args, expected_type):
        msg = f"tool '{tool_name}': expected {expected_type}, got {type(args).__name__}"
        log.warning("tool_args_type_mismatch", tool=tool_name,
                     expected=expected_type, actual=type(args).__name__)
        return False, msg

    # Check required properties for object type.
    if expected_type == "object" and isinstance(args, dict):
        # The nested keyword reads are caller-controlled shapes too: a
        # ``required`` that is not a list (null, an int, a string) is not
        # iterable and ``properties`` that is not a dict has no ``.get``, so
        # both raised out of the pump's mid-stream handler — the caller's own
        # stream died with no ``finish_reason`` and the deployment's key was
        # cooled for every other user. Same seam, same rule as the top-level
        # guard above: a shape that carries no validation semantics is
        # skipped, not raised on (AUDIT #192).
        required = schema.get("required")
        if not isinstance(required, list):
            required = []
        # A member is matched against the args keys with ``in``, which hashes
        # it: an unhashable one (a nested dict/list, a plausible hand-written
        # mistake) raised ``TypeError`` on the lookup — the same crash by
        # another door. It names no property, so it is skipped rather than
        # raised on; every other member keeps its historical semantics.
        missing = []
        for r in required:
            try:
                if r not in args:
                    missing.append(r)
            except TypeError:
                continue
        if missing:
            msg = f"tool '{tool_name}': missing required properties: {missing}"
            log.warning("tool_args_missing_required", tool=tool_name, missing=missing)
            return False, msg

        # Per-property types. Without this the declared types were never
        # enforced at all — `_check_type` only ran on the whole args object, so
        # a boolean in a "number" field passed validation untouched.
        properties = schema.get("properties")
        if not isinstance(properties, dict):
            properties = {}
        for prop, value in args.items():
            spec = properties.get(prop)
            if not isinstance(spec, dict):
                continue
            want = spec.get("type")
            # A property with no `type` is unconstrained, not "must be null":
            # JSON Schema treats an absent keyword as always-satisfied, and
            # `description`/`enum`/`anyOf`/`$ref`/`const`-only properties are
            # common in real tool definitions. `_check_type(value, None)`
            # already returns True for an unknown type, so the old `not want`
            # short-circuit only served to reject them first (AUDIT #141).
            if not _check_type(value, want):
                msg = (f"tool '{tool_name}': property '{prop}' expected "
                       f"{want}, got {_type_name(value)}")
                log.warning("tool_args_property_type_mismatch", tool=tool_name,
                            prop=prop, expected=want, actual=_type_name(value))
                return False, msg

    return True, ""


def _type_name(value: Any) -> str:
    """JSON-schema-ish name for a decoded value (for messages/logs only)."""
    if isinstance(value, bool):
        return "boolean"
    if isinstance(value, int):
        return "integer"
    if isinstance(value, float):
        return "number"
    if isinstance(value, str):
        return "string"
    if isinstance(value, list):
        return "array"
    if isinstance(value, dict):
        return "object"
    if value is None:
        return "null"
    return type(value).__name__


_JSON_TYPE_MAP: dict[str, Any] = {
    "string": str,
    "integer": int,
    "number": (int, float),
    "boolean": bool,
    "array": list,
    "object": dict,
    "null": type(None),
}


def _check_type(value: Any, expected: Any) -> bool:
    """Check that *value* matches the JSON schema *expected* type.

    *expected* is normally a type string, but may also be the **array** form
    ``["string", "null"]`` — the canonical nullable encoding emitted by OpenAI
    structured outputs, Pydantic v2, and Claude Code's own tool definitions.
    A list is a union: the value is valid when it matches any member. The old
    code passed the list straight to ``type_map.get()``, and hashing an
    unhashable list raised ``TypeError`` out of the stream pump, killing the
    response mid-flight (AUDIT #138).
    """
    if isinstance(expected, list):
        return any(_check_type(value, member) for member in expected)
    if not isinstance(expected, str):
        return True  # no type / unsupported type form: unconstrained
    python_type = _JSON_TYPE_MAP.get(expected)
    if python_type is None:
        return True  # unknown type: skip
    # bool is a subclass of int, so check it separately.
    if expected == "integer" and isinstance(value, bool):
        return False
    # bool is a subclass of int (and thus int|float), so reject it for
    # "number" too — a JSON boolean is not a JSON number.
    if expected == "number" and isinstance(value, bool):
        return False
    return isinstance(value, python_type)
