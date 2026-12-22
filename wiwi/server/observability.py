"""Server observability helpers: request-scoped fields and admin audit logging.

Admin routes already write durable audit rows through ``LoggingSubsystem``.
This module adds the operational counterpart: a structured ``admin_action``
log line with the same actor/action/target identity, plus small helpers for
request-scoped fields and durations so server logs stay consistent without
logging query strings or credential material.
"""

from __future__ import annotations

import time
from typing import Any

import structlog
from fastapi import Request

_admin_log = structlog.get_logger("wiwi.admin")


def get_logger(component: str):
    """Return a component-scoped structlog logger."""
    return structlog.get_logger(component)


def request_fields(request: Request, *, path_limit: int = 200) -> dict[str, str]:
    """Safe request identity fields for structured logs.

    Query strings are deliberately excluded because provider URLs and some
    client links carry credentials in the query string; the path alone is
    enough to correlate a log line with a request id.
    """
    return {
        "request_id": getattr(request.state, "request_id", "") or "",
        "method": getattr(request, "method", "") or "",
        "path": (request.url.path or "")[:path_limit],
    }


def elapsed_ms(started: float) -> float:
    """Milliseconds elapsed since a ``time.monotonic()`` mark."""
    return round((time.monotonic() - started) * 1000, 2)


async def audit_admin(state, *, actor: str, action: str, target: str = "",
                      diff: dict[str, Any] | None = None,
                      **fields: Any) -> None:
    """Write the durable audit row and emit a structured operational log.

    The audit row keeps the full diff for the admin console. The stdout log
    carries only the diff's key names (never values, which can include account
    emails or other operator data) plus any explicit safe ``fields`` supplied
    by the caller.
    """
    payload = diff or {}
    await state.logs.log_audit(actor=actor, action=action, target=target,
                               diff=payload)
    keys = sorted(str(k) for k in payload) if isinstance(payload, dict) else []
    _admin_log.info(
        "admin_action",
        actor=actor,
        action=action,
        target=target,
        diff_keys=keys,
        **fields,
    )
