"""Round 241: adding a provider always writes the database immediately.

A created provider account must be durable before it becomes routable — never
runtime-only. The console used to promise "Runtime-only until restart" and the
Hermes device-code bootstrap used to insert the placeholder account into the
live router first while swallowing any DB failure, so a failed write left an
account that vanished on the next restart.
"""

from __future__ import annotations

import sqlite3
from pathlib import Path
from unittest.mock import patch

import httpx
import respx
from asgi_lifespan import LifespanManager

from wiwi.config import (
    DeploymentParams,
    GeneralSettings,
    KeyDef,
    ModelEntry,
    ProviderDef,
    RouterSettings,
    WiwiConfig,
)
from wiwi.providers import hermes_oauth
from wiwi.server.app import create_app

MASTER = "sk-wiwi-master-test"
AUTH = {"Authorization": f"Bearer {MASTER}"}

DEVICE_CODE = {
    "device_code": "dev-xyz",
    "user_code": "WXYZ-1234",
    "verification_uri": f"{hermes_oauth.PORTAL_BASE}/device",
    "verification_uri_complete": f"{hermes_oauth.PORTAL_BASE}/device?user_code=WXYZ-1234",
    "expires_in": 600,
    "interval": 5,
}


def _config(tmp_path) -> WiwiConfig:
    db_url = f"sqlite+aiosqlite:///{tmp_path / 'round241.db'}"
    return WiwiConfig(
        providers=[ProviderDef(
            name="p1", provider="openai",
            base_url="https://api.example.com/v1",
            keys=[KeyDef(label="a", key="sk-upstream-123456", weight=3)],
        )],
        model_list=[ModelEntry(
            model_name="m",
            wiwi_params=DeploymentParams(provider="p1", model="mm"),
        )],
        general_settings=GeneralSettings(master_key=MASTER, database_url=db_url),
        router_settings=RouterSettings(num_retries=0),
    )


def _client(app) -> httpx.AsyncClient:
    return httpx.AsyncClient(
        transport=httpx.ASGITransport(app=app, raise_app_exceptions=False),
        base_url="http://test",
    )


def _rows(db_path: Path, sql: str, params: tuple = ()) -> list[tuple]:
    with sqlite3.connect(db_path) as conn:
        return conn.execute(sql, params).fetchall()


def _boom(*_a, **_k):
    raise RuntimeError("simulated ConfigStore failure")


# -- POST /admin/providers is durable before the response ---------------------


async def test_added_provider_is_in_the_database_immediately(tmp_path):
    db_path = tmp_path / "round241.db"
    app = create_app(_config(tmp_path))
    async with LifespanManager(app), _client(app) as c:
        r = await c.post("/admin/providers", headers=AUTH, json={
            "name": "newp", "provider_type": "openai-compatible",
            "base_url": "https://newp.example.com/v1",
            "label": "primary", "key": "sk-newp-secret",
        })
        assert r.status_code == 200, r.text
        # Read the DB directly while the app is still running: no restart, no
        # second request, no cache — the rows are already there.
        assert _rows(db_path,
                     "SELECT name, provider_type FROM providers WHERE name = ?",
                     ("newp",)) == [("newp", "openai-compatible")]
        assert _rows(db_path,
                     "SELECT label, secret FROM provider_keys"
                     " WHERE provider_name = ?", ("newp",)) == [
            ("primary", "sk-newp-secret")]

    # ...and a fresh process reading the same DB restores the account.
    restarted = create_app(_config(tmp_path))
    async with LifespanManager(restarted), _client(restarted) as c:
        listing = (await c.get("/admin/providers", headers=AUTH)).json()
        names = {p["name"] for p in listing["providers"]}
        assert "newp" in names
        acct = restarted.state.wiwi.router.providers["newp"]
        assert acct.get_key("primary").secret == "sk-newp-secret"


async def test_failed_provider_write_answers_500_without_a_live_account(tmp_path):
    app = create_app(_config(tmp_path))
    async with LifespanManager(app), _client(app) as c:
        state = app.state.wiwi
        with patch.object(state.config_store, "add_provider", side_effect=_boom):
            r = await c.post("/admin/providers", headers=AUTH, json={
                "name": "ghost", "provider_type": "openai",
                "key": "sk-ghost-secret",
            })
        assert r.status_code >= 500, r.text
        assert "ghost" not in state.router.providers


# -- Hermes device-code bootstrap is persist-first too ------------------------


@respx.mock
async def test_hermes_bootstrap_persists_provider_before_going_live(tmp_path):
    db_path = tmp_path / "round241.db"
    respx.post(hermes_oauth.DEVICE_CODE_URL).mock(
        return_value=httpx.Response(200, json=DEVICE_CODE))
    app = create_app(_config(tmp_path))
    async with LifespanManager(app), _client(app) as c:
        r = await c.post("/admin/hermes/oauth/device-code?provider=hermes-new",
                         headers=AUTH)
        assert r.status_code == 200, r.text
        state = app.state.wiwi
        # Live with its placeholder key...
        acct = state.router.providers["hermes-new"]
        assert acct.provider_type == "hermes"
        assert [k.secret for k in acct.keys] == [
            hermes_oauth.HERMES_PLACEHOLDER_SECRET]
        # ...and already durable, read straight from the DB file.
        assert _rows(db_path,
                     "SELECT name FROM providers WHERE name = ?",
                     ("hermes-new",)) == [("hermes-new",)]
        assert _rows(db_path,
                     "SELECT label, secret FROM provider_keys"
                     " WHERE provider_name = ?", ("hermes-new",)) == [
            ("default", hermes_oauth.HERMES_PLACEHOLDER_SECRET)]

    restarted = create_app(_config(tmp_path))
    async with LifespanManager(restarted), _client(restarted) as c:
        listing = (await c.get("/admin/providers", headers=AUTH)).json()
        assert "hermes-new" in {p["name"] for p in listing["providers"]}


@respx.mock
async def test_hermes_bootstrap_db_failure_leaves_no_ghost_provider(tmp_path):
    db_path = tmp_path / "round241.db"
    respx.post(hermes_oauth.DEVICE_CODE_URL).mock(
        return_value=httpx.Response(200, json=DEVICE_CODE))
    app = create_app(_config(tmp_path))
    async with LifespanManager(app), _client(app) as c:
        state = app.state.wiwi
        with patch.object(state.config_store, "add_provider", side_effect=_boom):
            r = await c.post(
                "/admin/hermes/oauth/device-code?provider=hermes-ghost",
                headers=AUTH)
        assert r.status_code >= 500, r.text
        assert "hermes-ghost" not in state.router.providers
        assert _rows(db_path,
                     "SELECT name FROM providers WHERE name = ?",
                     ("hermes-ghost",)) == []


@respx.mock
async def test_hermes_bootstrap_key_failure_rolls_the_provider_row_back(tmp_path):
    db_path = tmp_path / "round241.db"
    respx.post(hermes_oauth.DEVICE_CODE_URL).mock(
        return_value=httpx.Response(200, json=DEVICE_CODE))
    app = create_app(_config(tmp_path))
    async with LifespanManager(app), _client(app) as c:
        state = app.state.wiwi
        with patch.object(state.config_store, "add_key", side_effect=_boom):
            r = await c.post(
                "/admin/hermes/oauth/device-code?provider=hermes-keyless",
                headers=AUTH)
        assert r.status_code >= 500, r.text
        assert "hermes-keyless" not in state.router.providers
        # The provider row inserted just before the failing key write is gone,
        # so no keyless account can come back on the next restart.
        assert _rows(db_path,
                     "SELECT name FROM providers WHERE name = ?",
                     ("hermes-keyless",)) == []


# -- the console no longer promises runtime-only -------------------------------


def test_console_add_provider_copy_no_longer_claims_runtime_only():
    src = (Path(__file__).resolve().parents[1]
           / "web" / "src" / "pages" / "Providers.tsx").read_text(encoding="utf-8")
    assert "Runtime-only" not in src
    assert "database immediately" in src
