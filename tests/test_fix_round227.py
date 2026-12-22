"""Round 227: server validation, middleware trust, realtime slot accounting, and store hardening."""

from __future__ import annotations

import asyncio
import contextlib
import time
from unittest.mock import patch

import httpx
import orjson
import pytest
import respx
import sqlalchemy as sa
import sqlalchemy.ext.asyncio as saa
import structlog
from asgi_lifespan import LifespanManager

from wiwi.auth.users import SESSION_TTL, sign_session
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
from wiwi.server import backup
from wiwi.server.app import (
    _parse_models_response,
    _warning_header_value,
    create_app,
)
from wiwi.server.dependencies import SYNTHETIC_MASTER_ID
from wiwi.server.response_store import ResponseStore
from wiwi.server.validation import boolean, finite_float, integer

MASTER = "sk-wiwi-master-round227"
AUTH = {"Authorization": f"Bearer {MASTER}"}
UPSTREAM_URL = "https://api.example.com/v1/chat/completions"


def _config(*, db_url: str = "sqlite+aiosqlite:///:memory:",
            trusted_proxies: list[str] | None = None,
            rpm: int | None = None, tpm: int | None = None,
            realtime_enabled: bool = False) -> WiwiConfig:
    return WiwiConfig(
        providers=[ProviderDef(
            name="p1", provider="openai",
            base_url="https://api.example.com/v1",
            keys=[KeyDef(label="a", key="sk-upstream-123456")])],
        model_list=[ModelEntry(
            model_name="m",
            wiwi_params=DeploymentParams(
                provider="p1", model="mm", rpm=rpm, tpm=tpm))],
        general_settings=GeneralSettings(
            master_key=MASTER, database_url=db_url,
            trusted_proxies=trusted_proxies or []),
        router_settings=RouterSettings(num_retries=0),
        realtime=RealtimeSettings(enabled=realtime_enabled),
    )


def _client(app) -> httpx.AsyncClient:
    return httpx.AsyncClient(
        transport=httpx.ASGITransport(app=app, raise_app_exceptions=False),
        base_url="http://test")


# ---------------------------------------------------------------------------
# shared validation helpers
# ---------------------------------------------------------------------------


def test_validation_helpers_reject_bool_nonfinite_and_noninteger_values():
    for bad in (True, False, float("nan"), float("inf"), float("-inf")):
        with pytest.raises(ValueError):
            finite_float(bad, "x")
        with pytest.raises(ValueError):
            integer(bad, "x")
    with pytest.raises(ValueError):
        finite_float("1.5", "x")
    assert finite_float("1.5", "x", allow_string=True) == 1.5
    with pytest.raises(ValueError, match="finite"):
        finite_float("nan", "x", allow_string=True)
    with pytest.raises(ValueError, match="greater"):
        finite_float(1, "x", minimum=1.0, strict_minimum=True)
    with pytest.raises(ValueError):
        integer(1.5, "x")
    with pytest.raises(ValueError):
        integer(float("inf"), "x")
    assert integer(2.0, "x") == 2
    assert integer("3", "x", allow_string=True) == 3
    assert boolean(True, "x") is True
    with pytest.raises(ValueError):
        boolean(1, "x")


# ---------------------------------------------------------------------------
# warning header safety
# ---------------------------------------------------------------------------


def test_warning_header_value_strips_control_characters():
    value = _warning_header_value(
        ["bad\r\nX-Injected: 1\x00 model 'café' dropped"])
    assert "\r" not in value and "\n" not in value and "\x00" not in value
    value.encode("latin-1")
    assert "X-Injected: 1" in value
    assert "café" in value


# ---------------------------------------------------------------------------
# middleware renewal cookie respects trusted_proxies
# ---------------------------------------------------------------------------


async def _renewed_session_cookie(trusted_proxies: list[str]) -> str:
    app = create_app(_config(trusted_proxies=trusted_proxies))
    async with LifespanManager(app):
        secret = app.state.wiwi.users._secret
        old = sign_session(
            secret, SYNTHETIC_MASTER_ID, "admin",
            expires=time.time() + SESSION_TTL // 2 - 10)
        async with _client(app) as c:
            r = await c.get(
                "/health",
                headers={"Cookie": f"wiwi_session={old}",
                         "X-Forwarded-Proto": "https"})
            assert r.status_code == 200, r.text
            cookies = [v for v in r.headers.get_list("set-cookie")
                       if v.startswith("wiwi_session=")]
            assert cookies, r.headers
            return cookies[0]


async def test_middleware_renewal_cookie_ignores_untrusted_forwarded_proto():
    cookie = await _renewed_session_cookie([])
    assert "; secure" not in cookie.lower(), cookie
    cookie = await _renewed_session_cookie(["127.0.0.1/32"])
    assert "; secure" in cookie.lower(), cookie


# ---------------------------------------------------------------------------
# admin input validation
# ---------------------------------------------------------------------------


async def test_admin_validation_rejects_bad_pricing_key_model_and_stats_inputs():
    app = create_app(_config())
    async with LifespanManager(app), _client(app) as c:
        for payload in (
                {"input_per_1m": -1.0, "output_per_1m": 1.0},
                {"input_per_1m": True, "output_per_1m": 1.0},
                {"input_per_1m": 1.0, "output_per_1m": 1.0,
                 "cache_read_per_1m": -0.5},
                {"input_per_1m": 1.0, "output_per_1m": 1.0,
                 "max_input_tokens": 0}):
            r = await c.put("/admin/pricing/bad-model", headers=AUTH,
                            json=payload)
            assert r.status_code == 400, (payload, r.text)
        assert "bad-model" not in app.state.wiwi.cost.prices

        r = await c.put("/admin/pricing/ok-model", headers=AUTH,
                        json={"input_per_1m": 0.0, "output_per_1m": 0.0})
        assert r.status_code == 200, r.text

        key = app.state.wiwi.router.providers["p1"].get_key("a")
        assert key is not None
        r = await c.patch("/admin/providers/p1/keys/a", headers=AUTH,
                          json={"enabled": False, "weight": "not-an-int"})
        assert r.status_code == 400, r.text
        assert key.enabled is True and key.weight == 1, (
            "a rejected key patch left a partial mutation behind")
        r = await c.patch("/admin/providers/p1/keys/a", headers=AUTH,
                          json={"reset_status": "false"})
        assert r.status_code == 400, r.text

        r = await c.patch("/admin/model-groups/m", headers=AUTH,
                          json={"weights": ["not-an-object"]})
        assert r.status_code == 400, r.text

        r = await c.get("/admin/stats/timeseries?bucket=hour&metric=tokens",
                        headers=AUTH)
        assert r.status_code == 400, r.text

        # A failed DB write must not advance live pricing or routing state.
        state = app.state.wiwi
        real_upsert = state.config_store.upsert_price

        async def _upsert_boom(*_a, **_k):
            raise RuntimeError("db down")

        state.config_store.upsert_price = _upsert_boom  # type: ignore[assignment]
        try:
            r = await c.put("/admin/pricing/db-fail", headers=AUTH,
                            json={"input_per_1m": 1.0,
                                  "output_per_1m": 2.0})
            assert r.status_code >= 500, r.text
            assert "db-fail" not in state.cost.prices
        finally:
            state.config_store.upsert_price = real_upsert  # type: ignore[assignment]

        dep = state.router.groups["m"][0]
        real_weight = state.config_store.update_deployment_weight

        async def _weight_boom(*_a, **_k):
            raise RuntimeError("db down")

        state.config_store.update_deployment_weight = _weight_boom  # type: ignore[assignment]
        try:
            r = await c.patch("/admin/model-groups/m", headers=AUTH,
                              json={"weights": {"p1/mm": 7}})
            assert r.status_code >= 500, r.text
            assert dep.weight == 1, "a failed weight write mutated live routing"
        finally:
            state.config_store.update_deployment_weight = real_weight  # type: ignore[assignment]


async def test_admin_provider_import_rejects_bad_timeout_values():
    app = create_app(_config())
    async with LifespanManager(app), _client(app) as c:
        for bad in ("nan", True, 0, -5):
            payload = {"providers": [{
                "name": "pnew", "provider_type": "openai",
                "base_url": "https://api.example.com/v1",
                "timeout_s": bad,
                "keys": [{"label": "a", "secret": "sk-new-123456"}]}]}
            r = await c.post("/admin/providers/import", headers=AUTH,
                             json=payload)
            assert r.status_code == 400, (bad, r.text)
        assert "pnew" not in app.state.wiwi.router.providers


# ---------------------------------------------------------------------------
# malformed upstream model lists
# ---------------------------------------------------------------------------


def test_parse_models_response_handles_malformed_bodies_and_entries():
    assert _parse_models_response("openai", b"{not json") == []
    assert _parse_models_response("openai", orjson.dumps({"data": "nope"})) == []
    gemini = orjson.dumps({"models": [
        {"name": "models/gemini-2"}, {"name": 123}, "bad", {"name": ""}]})
    assert _parse_models_response("gemini", gemini) == [
        {"id": "gemini-2"}]


# ---------------------------------------------------------------------------
# backup numeric validation
# ---------------------------------------------------------------------------


def test_backup_numeric_helpers_reject_nonfinite_and_overflow():
    for bad in (float("nan"), float("inf"), float("-inf"), "nan", "inf"):
        with pytest.raises(backup.BackupError):
            backup._as_float(bad, "x")
    for bad in (float("inf"), float("nan"), float("inf"), True):
        with pytest.raises(backup.BackupError):
            backup._as_int(bad, "x")
    assert backup._as_float("1.5", "x") == 1.5
    assert backup._as_int("3", "x") == 3
    assert backup._as_int(2.0, "x") == 2


# ---------------------------------------------------------------------------
# failed budget-reservation release on an upstream error
# ---------------------------------------------------------------------------


@respx.mock
async def test_failed_release_on_error_path_is_counted_logged_and_retained():
    respx.post(UPSTREAM_URL).respond(500, json={"error": {"message": "boom"}})
    app = create_app(_config())
    async with LifespanManager(app), _client(app) as c:
        state = app.state.wiwi
        r = await c.post("/admin/keys/generate", headers=AUTH,
                         json={"name": "capped", "max_budget": 10.0})
        assert r.status_code in (200, 201), r.text
        sk = r.json()["key"]
        info = await state.auth.authenticate(sk)
        assert info is not None

        real_release = state.auth.release_budget_reservation

        async def _release_boom(_key_id, _amount):
            raise RuntimeError("database is locked")

        state.auth.release_budget_reservation = _release_boom  # type: ignore[assignment]
        try:
            with structlog.testing.capture_logs() as logs:
                resp = await c.post(
                    "/v1/chat/completions",
                    headers={"Authorization": f"Bearer {sk}"},
                    json={"model": "m",
                          "messages": [{"role": "user", "content": "hi"}]})
            health = (await c.get("/health")).json()
            after = await state.auth.authenticate(sk)
        finally:
            state.auth.release_budget_reservation = real_release  # type: ignore[assignment]

    assert resp.status_code >= 500, resp.text
    assert health["spend_charge_failures"] == 1, health
    events = [e for e in logs if e.get("event") == "spend_reservation_release_failed"]
    assert len(events) == 1, logs
    assert events[0]["reserved"] > 0, events[0]
    assert after is not None and after.budget_reserved > 0, (
        "the failed release was zeroed out instead of retained for retry")


# ---------------------------------------------------------------------------
# response store corruption and non-string delete
# ---------------------------------------------------------------------------


async def test_response_store_corrupt_row_is_a_miss_and_non_string_delete_is_false():
    engine = saa.create_async_engine("sqlite+aiosqlite:///:memory:")
    store = ResponseStore(engine, 3600.0)
    await store.startup()
    try:
        async with engine.begin() as conn:
            await conn.execute(sa.text(
                "INSERT INTO stored_responses"
                " (id, created_at, key_id, surface, model_group, input_json,"
                "  output_json) VALUES (:id, :ts, :key, 'responses', 'g',"
                " '{bad', '{also-bad')"),
                {"id": "resp_bad", "ts": time.time(), "key": "keyA"})
        assert await store.get("resp_bad", "keyA") is None
        assert await store.delete(["not", "a", "string"], "keyA") is False
    finally:
        await engine.dispose()


# ---------------------------------------------------------------------------
# realtime slot accounting
# ---------------------------------------------------------------------------


def test_realtime_session_settles_deployment_rpm_slot_before_refund():
    from types import SimpleNamespace

    app = create_app(_config(rpm=10, tpm=1000, realtime_enabled=True))
    state = app.state.wiwi
    dep = state.router.groups["m"][0]
    usage_frame = ('{"type":"response.done","usage":'
                   '{"input_tokens":10,"output_tokens":5}}')
    info = SimpleNamespace(
        key_id="k1", key_type="virtual", disabled=False, expires_at=None,
        over_budget=False, models=[], max_budget=None, spend_to_date=0.0,
        rpm=None, tpm=None)

    class FakeAuth:
        async def authenticate(self, token):
            return info

        async def apply_spend_trueup(self, key_id, cost):
            return None

    class FakeLimiter:
        async def check(self, *args, **kwargs):
            return True, 0

        async def release(self, *args, **kwargs):
            return None

        async def record_tokens(self, *args, **kwargs):
            return None

    class FakeLogs:
        def log_request(self, event):
            return None

        def log_proxy(self, *args, **kwargs):
            return None

    state.auth = FakeAuth()
    state.limiter = FakeLimiter()
    state.logs = FakeLogs()

    class FakeClientWS:
        def __init__(self):
            self.headers = {"authorization": f"Bearer {MASTER}"}
            self.query_params = {"model": "m"}

        async def accept(self):
            return None

        async def iter_text(self):
            await asyncio.Event().wait()
            yield ""  # pragma: no cover

        async def send_text(self, frame):
            return None

        async def send_bytes(self, frame):
            return None

        async def close(self, *args, **kwargs):
            return None

    @contextlib.asynccontextmanager
    async def fake_connect(url, **kwargs):
        async def frames():
            yield usage_frame

        class FakeUpstream:
            async def send(self, frame):
                return None

            async def close(self):
                return None

            def __aiter__(self):
                return frames()

        yield FakeUpstream()

    def _find_endpoint(routes):
        for route in routes:
            if (getattr(route, "path", None) == "/v1/realtime"
                    and hasattr(route, "endpoint")):
                return route.endpoint
            nested = getattr(route, "original_router", None)
            if nested is not None:
                found = _find_endpoint(nested.routes)
                if found is not None:
                    return found
        return None

    endpoint = _find_endpoint(app.routes)
    assert endpoint is not None

    async def _run():
        with patch("wiwi.server.routers.realtime.websockets.connect", fake_connect):
            await endpoint(FakeClientWS())

    asyncio.run(_run())
    assert dep.inflight == 0
    assert dep._rpm_window is not None and dep._rpm_window.total == 1, (
        "a successful realtime session escaped the deployment's rpm cap")
    assert dep._rpm_window.events[-1].estimated is False
    assert dep._tpm_window is not None and dep._tpm_window.total == 15
