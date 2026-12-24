"""Admin surface for the response cache: /admin/cache/stats and /admin/cache/invalidate.

Both routes authorize through the module-level ``AdminUser`` dependency
(master bearer key or admin session cookie). Cache stats come from the
backend's lifetime counters, never the request-log ring buffer.
"""

from __future__ import annotations

from fastapi import APIRouter, Request

from wiwi.server.dependencies import AdminUser
from wiwi.server.observability import audit_admin


def make_router(state, *, _err):
    api = APIRouter(tags=["admin-cache"])

    def _backend_kind() -> str:
        cache = getattr(state, "response_cache", None)
        if cache is None:
            return "none"
        return "redis" if type(cache).__name__ == "RedisResponseCache" else "memory"

    def _clear_semantic_index() -> None:
        sc = getattr(state, "semantic_cache", None)
        if sc is not None and hasattr(sc, "clear_index"):
            sc.clear_index()

    @api.get("/admin/cache/stats")
    async def admin_cache_stats(actor: AdminUser):
        cache = getattr(state, "response_cache", None)
        sc = getattr(state, "semantic_cache", None)
        sf = getattr(state, "singleflight", None)
        backend_stats = (
            cache.stats_snapshot()
            if cache is not None and hasattr(cache, "stats_snapshot")
            else None
        )
        return {
            "enabled": cache is not None,
            "backend": _backend_kind(),
            "stats": backend_stats,
            "semantic": (sc.stats_snapshot() if sc is not None else {"enabled": False}),
            "singleflight": ({
                "enabled": True,
                "leaders": sf.leaders,
                "joined": sf.joined,
                "bypassed": sf.bypassed,
                "active_flights": len(sf._flights),
            } if sf is not None else {"enabled": False}),
        }

    @api.post("/admin/cache/invalidate")
    async def admin_cache_invalidate(request: Request, actor: AdminUser,
                                     tag: str | None = None,
                                     model: str | None = None,
                                     all: bool = False):
        cache = getattr(state, "response_cache", None)
        if not all and not tag and not model:
            return _err(400, "invalid_request_error",
                        "specify tag=<label>, model=<model_name>, or all=true",
                        request)
        if cache is None:
            return {"enabled": False, "invalidated": 0, "backend": "none"}

        if all or tag == "*":
            removed = await cache.clear()
            scope = "all"
            _clear_semantic_index()
        else:
            effective_tag = tag if tag else f"model:{model}"
            removed = await cache.delete_by_tag(effective_tag)
            scope = effective_tag
            # Semantic vectors reference exact cache keys; without a reverse
            # key->tag map here, dropping the whole in-memory index on a tag
            # purge is cheap (at most max_entries re-embeds) and guarantees no
            # dangling semantic pointer.
            _clear_semantic_index()

        await audit_admin(
            state, actor=actor.username, action="cache.invalidate",
            target=str(scope), diff={"removed": int(removed)})
        return {
            "enabled": True,
            "backend": _backend_kind(),
            "scope": str(scope),
            "invalidated": int(removed),
        }

    return api
