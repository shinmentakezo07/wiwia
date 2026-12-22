"""Round 228: server observability helpers and structured operational logs."""

from __future__ import annotations

import time
from types import SimpleNamespace

import httpx
import respx
import structlog
from asgi_lifespan import LifespanManager
from starlette.requests import Request

from wiwi.config import (
    DeploymentParams,
    GeneralSettings,
    KeyDef,
    ModelEntry,
    ProviderDef,
    RealtimeSettings,
    RouterSettings,
    WiwiConfig,
)
from wiwi.server.app import RequestIdMiddleware, create_app
from wiwi.server.observability import (
    audit_admin,
    elapsed_ms,
    get_logger,
    request_fields,
)

MASTER = "sk-wiwi-master-round228"
AUTH = {"Authorization": f"Bearer {MASTER}"}


def _config(*, db_url: str = "sqlite+aiosqlite:///:memory:",
            realtime_enabled: bool = False) -> WiwiConfig:
    return WiwiConfig(
        providers=[ProviderDef(
            name="p1", provider="openai",
            base_url="https://api.example.com/v1",
            keys=[KeyDef(label="a", key="sk-upstream-123456")])],
        model_list=[ModelEntry(
            model_name="m",
            wiwi_params=DeploymentParams(provider="p1", model="mm"))],
        general_settings=GeneralSettings(
            master_key=MASTER, database_url=db_url),
        router_settings=RouterSettings(num_retries=0),
        realtime=RealtimeSettings(enabled=realtime_enabled),
    )


def _client(app) -> httpx.AsyncClient:
    return httpx.AsyncClient(
        transport=httpx.ASGITransport(app=app, raise_app_exceptions=False),
        base_url="http://test")


# ---------------------------------------------------------------------------
# observability helpers
# ---------------------------------------------------------------------------


async def test_observability_helpers_and_audit_admin_redact_diff_values():
    scope = {
        "type": "http", "method": "POST", "path": "/admin/providers",
        "query_string": b"token=sk-query-secret",
        "headers": [], "scheme": "http", "server": ("test", 80),
        "state": {"request_id": "rid-obs-1"},
    }
    fields = request_fields(Request(scope))
    assert fields == {
        "request_id": "rid-obs-1", "method": "POST",
        "path": "/admin/providers",
    }
    assert "token" not in repr(fields)
    assert elapsed_ms(time.monotonic()) >= 0.0

    calls = []

    class _Logs:
        async def log_audit(self, **kwargs):
            calls.append(kwargs)

    state = SimpleNamespace(logs=_Logs())
    with structlog.testing.capture_logs() as logs:
        get_logger("wiwi.obs.test").info("obs_ping", value=1)
        await audit_admin(
            state, actor="alice", action="provider.update", target="p1",
            diff={"secret": "sk-secret-value", "weight": 2}, provider="p1")

    assert calls == [{
        "actor": "alice", "action": "provider.update", "target": "p1",
        "diff": {"secret": "sk-secret-value", "weight": 2},
    }]
    ping = next(e for e in logs if e.get("event") == "obs_ping")
    assert ping["value"] == 1
    action = next(e for e in logs if e.get("event") == "admin_action")
    assert action["actor"] == "alice"
    assert action["action"] == "provider.update"
    assert action["diff_keys"] == ["secret", "weight"]
    assert action["provider"] == "p1"
    assert "sk-secret-value" not in repr(action)


# ---------------------------------------------------------------------------
# request-body guard logging
# ---------------------------------------------------------------------------


async def test_request_body_guard_logs_early_and_streamed_overages():
    async def _app(scope, receive, send):
        while True:
            msg = await receive()
            if msg["type"] != "http.request" or not msg.get("more_body"):
                break
        await send({"type": "http.response.start", "status": 200,
                    "headers": []})
        await send({"type": "http.response.body", "body": b"ok"})

    mw = RequestIdMiddleware(_app, max_body_mb=0.001)

    sent: list[dict] = []

    async def _send(message):
        sent.append(message)

    async def _unused_receive():
        raise AssertionError("early 413 must not read the body")

    early_scope = {
        "type": "http", "method": "POST", "path": "/v1/chat/completions",
        "headers": [(b"content-length", b"2000")], "state": {},
    }
    with structlog.testing.capture_logs() as logs:
        await mw(early_scope, _unused_receive, _send)
    assert sent[0]["status"] == 413
    early = [e for e in logs if e.get("event") == "request_body_too_large"]
    assert len(early) == 1, logs
    assert early[0]["request_id"] and early[0]["limit_bytes"] == 1048

    sent.clear()
    chunks = iter([
        {"type": "http.request", "body": b"x" * 700, "more_body": True},
        {"type": "http.request", "body": b"x" * 700, "more_body": False},
    ])

    async def _stream_receive():
        return next(chunks)

    stream_scope = {
        "type": "http", "method": "POST", "path": "/v1/chat/completions",
        "headers": [], "state": {},
    }
    with structlog.testing.capture_logs() as logs:
        await mw(stream_scope, _stream_receive, _send)
    assert sent[0]["status"] == 200
    streamed = [
        e for e in logs
        if e.get("event") == "request_body_too_large_streamed"]
    assert len(streamed) == 1, logs
    assert streamed[0]["seen_bytes"] == 1400


# ---------------------------------------------------------------------------
# auth lifecycle logging
# ---------------------------------------------------------------------------


async def test_auth_lifecycle_emits_structured_events(tmp_path):
    app = create_app(_config(
        db_url=f"sqlite+aiosqlite:///{tmp_path / 'auth.db'}"))
    async with LifespanManager(app), _client(app) as c:
        with structlog.testing.capture_logs() as logs:
            r = await c.post("/auth/signup", json={
                "username": "alice", "password": "password1"})
            assert r.status_code == 201, r.text
            assert (await c.post("/auth/logout")).status_code == 200
            r = await c.post("/auth/login", json={
                "username": "alice", "password": "wrong"})
            assert r.status_code == 401, r.text
            r = await c.post("/auth/login", json={
                "username": "alice", "password": "password1"})
            assert r.status_code == 200, r.text
            assert (await c.post("/auth/logout")).status_code == 200
            r = await c.post("/auth/login", json={"master_key": MASTER})
            assert r.status_code == 200, r.text

    def _events(name: str) -> list[dict]:
        return [e for e in logs if e.get("event") == name]

    signup = _events("auth_signup_succeeded")
    assert len(signup) == 1, logs
    assert signup[0]["session_created"] is True
    assert signup[0]["request_id"]

    failed = _events("auth_login_failed")
    assert any(e["reason"] == "invalid_credentials" for e in failed), logs

    succeeded = _events("auth_login_succeeded")
    assert {e["method"] for e in succeeded} == {"password", "master_key"}
    assert all(e["request_id"] for e in succeeded)

    assert len(_events("auth_logout")) == 2, logs


# ---------------------------------------------------------------------------
# admin audit + provider model-fetch logging
# ---------------------------------------------------------------------------


async def test_admin_mutation_emits_structured_audit_log_without_secret():
    app = create_app(_config())
    async with LifespanManager(app), _client(app) as c:
        with structlog.testing.capture_logs() as logs:
            r = await c.patch(
                "/admin/providers/p1/keys/a", headers=AUTH,
                json={"secret": "sk-rotated-secret-123456"})
            assert r.status_code == 200, r.text
            r = await c.get("/admin/backup?sections=providers",
                            headers=AUTH)
            assert r.status_code == 200, r.text

    actions = [e for e in logs if e.get("event") == "admin_action"]
    update = next(e for e in actions if e["action"] == "provider_key.update")
    assert update["provider"] == "p1"
    assert update["label"] == "a"
    assert update["diff_keys"] == ["reset_status", "secret_updated"]
    assert "sk-rotated-secret-123456" not in repr(update)

    export = next(e for e in actions if e["action"] == "backup.export")
    assert export["include_secrets"] is False
    assert export["include_bodies"] is False
    assert isinstance(export["duration_ms"], (int, float))


@respx.mock
async def test_admin_provider_models_logs_upstream_failure():
    respx.get("https://api.example.com/v1/models").respond(
        401, json={"error": {"message": "bad key"}})
    app = create_app(_config())
    async with LifespanManager(app), _client(app) as c:
        with structlog.testing.capture_logs() as logs:
            r = await c.get("/admin/providers/p1/models", headers=AUTH)
            assert r.status_code == 401, r.text
    events = [
        e for e in logs if e.get("event") == "provider_models_fetch_rejected"]
    assert len(events) == 1, logs
    assert events[0]["provider"] == "p1"
    assert events[0]["provider_type"] == "openai"
    assert events[0]["status"] == 401


# ---------------------------------------------------------------------------
# startup / shutdown / realtime refusal logging
# ---------------------------------------------------------------------------


async def test_lifespan_logs_database_ready_gateway_ready_and_shutdown():
    app = create_app(_config())
    with structlog.testing.capture_logs() as logs:
        async with LifespanManager(app):
            pass
    events = {e.get("event"): e for e in logs}
    assert "database_ready" in events, logs
    ready = events["gateway_ready"]
    assert ready["providers"] == 1
    assert ready["groups"] == 1
    assert ready["deployments"] == 1
    assert isinstance(ready["startup_ms"], (int, float))
    assert "gateway_shutdown_complete" in events, logs


def _find_ws_endpoint(routes):
    for route in routes:
        if (getattr(route, "path", None) == "/v1/realtime"
                and hasattr(route, "endpoint")):
            return route.endpoint
        nested = getattr(route, "original_router", None)
        if nested is not None:
            found = _find_ws_endpoint(nested.routes)
            if found is not None:
                return found
    return None


async def test_realtime_refusal_emits_structured_log():
    app = create_app(_config(realtime_enabled=False))
    endpoint = _find_ws_endpoint(app.routes)
    assert endpoint is not None

    class FakeWS:
        def __init__(self):
            self.headers: dict = {}
            self.query_params: dict = {}
            self.sent: list[dict] = []

        async def send(self, message):
            self.sent.append(message)

    ws = FakeWS()
    async with LifespanManager(app):
        with structlog.testing.capture_logs() as logs:
            await endpoint(ws)
    assert len(ws.sent) == 2
    refused = [e for e in logs if e.get("event") == "realtime_refused"]
    assert len(refused) == 1, logs
    assert refused[0]["status"] == 404
    assert refused[0]["error_type"] == "invalid_request_error"
