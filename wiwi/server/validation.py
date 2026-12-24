"""Shared validation helpers for server-side request and backup payloads.

Admin routes, backup import, and config persistence all accept numbers and
booleans from JSON. Python's ``bool`` is an ``int`` subclass, and non-finite
floats (``NaN`` / ``Infinity``) pass ordinary comparisons, so validation is
easy to get subtly wrong when each route re-derives it. These helpers keep the
rule in one place and raise ``ValueError`` with a caller-facing message.
"""

from __future__ import annotations

import math
from typing import Any


def finite_float(value: Any, field: str, *, minimum: float | None = None,
                 strict_minimum: bool = False, allow_string: bool = False) -> float:
    """Return *value* as a finite float, rejecting bools and non-numbers.

    ``strict_minimum`` uses ``>`` instead of ``>=`` for limits that must be
    positive (for example a timeout of zero is not useful).
    """
    if isinstance(value, bool):
        msg = f"{field} must be a number"
        raise ValueError(msg)  # noqa: TRY004 — callers catch ValueError uniformly
    if not isinstance(value, (int, float)) and not (
            allow_string and isinstance(value, str)):
        msg = f"{field} must be a number"
        raise ValueError(msg)
    try:
        out = float(value)
    except (TypeError, ValueError, OverflowError):
        msg = f"{field} must be a number"
        raise ValueError(msg) from None
    if not math.isfinite(out):
        msg = f"{field} must be a finite number"
        raise ValueError(msg)
    if minimum is not None:
        if strict_minimum and out <= minimum:
            msg = f"{field} must be greater than {minimum:g}"
            raise ValueError(msg)
        if not strict_minimum and out < minimum:
            msg = f"{field} must be at least {minimum:g}"
            raise ValueError(msg)
    return out


MAX_INT64 = 2 ** 63 - 1


def integer(value: Any, field: str, *, minimum: int | None = None,
            maximum: int | None = None, allow_string: bool = False) -> int:
    """Return *value* as an integer, rejecting bools and non-finite floats.

    Integral floats are accepted because JSON producers occasionally emit
    ``1.0`` for an integer field; fractional and non-finite floats are not.
    ``maximum`` bounds values that bind into SQLite INTEGER columns so an
    oversized int is a ``ValueError`` (400) rather than a driver ``OverflowError``.
    """
    if isinstance(value, bool):
        msg = f"{field} must be an integer"
        raise ValueError(msg)  # noqa: TRY004 — callers catch ValueError uniformly
    if isinstance(value, int):
        out = value
    elif isinstance(value, float):
        if not math.isfinite(value) or not value.is_integer():
            msg = f"{field} must be an integer"
            raise ValueError(msg)
        out = int(value)
    elif allow_string and isinstance(value, str):
        try:
            out = int(value)
        except ValueError:
            msg = f"{field} must be an integer"
            raise ValueError(msg) from None
    else:
        msg = f"{field} must be an integer"
        raise ValueError(msg)
    if minimum is not None and out < minimum:
        msg = f"{field} must be at least {minimum}"
        raise ValueError(msg)
    if maximum is not None and out > maximum:
        msg = f"{field} must be at most {maximum}"
        raise ValueError(msg)
    return out


def boolean(value: Any, field: str) -> bool:
    """Return *value* only when it is a real JSON boolean."""
    if not isinstance(value, bool):
        msg = f"{field} must be a boolean"
        raise ValueError(msg)  # noqa: TRY004 — callers catch ValueError uniformly
    return value
