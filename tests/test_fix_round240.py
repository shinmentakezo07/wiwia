"""Round 240: admin writes persist before mutating live routing, and weights are bounded."""

from __future__ import annotations

from unittest.mock import patch

import httpx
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
from wiwi.server.app import create_app
from wiwi.server.validation import MAX_INT64

MASTER = "sk-wiwi-master-test"
AUTH = {"Authorization": f"Bearer {MASTER}"}


def _config(tmp_path) -> WiwiConfig:
    db_url = f"sqlite+aiosqlite:///{tmp_path / 'round240.db'}"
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


def _boom(*_a, **_k):
    raise RuntimeError("simulated ConfigStore failure")


async def test_failed_add_deployment_leaves_router_unchanged(tmp_path):
    app = create_app(_config(tmp_path))
    async with LifespanManager(app), _client(app) as c:
        state = app.state.wiwi
        with patch.object(state.config_store, "add_deployment", side_effect=_boom):
            r = await c.post("/admin/model-groups/new-group/deployments",
                             headers=AUTH,
                             json={"provider": "p1", "model_id": "mm", "weight": 5})
        assert r.status_code >= 500, r.text
        assert "new-group" not in state.router.groups
        ok = await c.post("/admin/model-groups/new-group/deployments",
                          headers=AUTH,
                          json={"provider": "p1", "model_id": "mm", "weight": 5})
        assert ok.status_code == 201, ok.text
        assert state.router.groups["new-group"][0].weight == 5


async def test_failed_delete_deployment_leaves_router_unchanged(tmp_path):
    app = create_app(_config(tmp_path))
    async with LifespanManager(app), _client(app) as c:
        state = app.state.wiwi
        assert len(state.router.groups["m"]) == 1
        with patch.object(state.config_store, "delete_deployment", side_effect=_boom):
            r = await c.delete(
                "/admin/model-groups/m/deployments?provider=p1&model_id=mm",
                headers=AUTH)
        assert r.status_code >= 500, r.text
        assert len(state.router.groups["m"]) == 1
        ok = await c.delete(
            "/admin/model-groups/m/deployments?provider=p1&model_id=mm",
            headers=AUTH)
        assert ok.status_code == 200, ok.text
        assert "m" not in state.router.groups


async def test_failed_alias_setting_leaves_alias_map_unchanged(tmp_path):
    app = create_app(_config(tmp_path))
    async with LifespanManager(app), _client(app) as c:
        state = app.state.wiwi
        before = dict(state.router.settings.model_group_alias)
        with patch.object(state.config_store, "set_setting", side_effect=_boom):
            r = await c.post("/admin/aliases", headers=AUTH,
                             json={"set": {"new-alias": "m"}})
        assert r.status_code >= 500, r.text
        assert state.router.settings.model_group_alias == before
        ok = await c.post("/admin/aliases", headers=AUTH,
                          json={"set": {"new-alias": "m"}})
        assert ok.status_code == 200, ok.text
        assert "new-alias" in state.router.settings.model_group_alias


async def test_failed_key_update_leaves_pool_unchanged(tmp_path):
    app = create_app(_config(tmp_path))
    async with LifespanManager(app), _client(app) as c:
        state = app.state.wiwi
        key = state.router.providers["p1"].get_key("a")
        assert key is not None
        with patch.object(state.config_store, "update_key", side_effect=_boom):
            r = await c.patch("/admin/providers/p1/keys/a", headers=AUTH,
                              json={"enabled": False, "weight": 9,
                                    "secret": "sk-replacement-123456",
                                    "reset_status": True})
        assert r.status_code >= 500, r.text
        assert key.enabled is True
        assert key.weight == 3
        assert key.secret == "sk-upstream-123456"
        assert key.status != "invalid"
        ok = await c.patch("/admin/providers/p1/keys/a", headers=AUTH,
                           json={"enabled": False, "weight": 9})
        assert ok.status_code == 200, ok.text
        assert key.enabled is False and key.weight == 9


async def test_failed_key_add_leaves_pool_unchanged(tmp_path):
    app = create_app(_config(tmp_path))
    async with LifespanManager(app), _client(app) as c:
        state = app.state.wiwi
        acct = state.router.providers["p1"]
        with patch.object(state.config_store, "add_key", side_effect=_boom):
            r = await c.post("/admin/providers/p1/keys", headers=AUTH,
                             json={"label": "b", "key": "sk-new-123456",
                                   "weight": 4})
        assert r.status_code >= 500, r.text
        assert acct.get_key("b") is None
        assert [k.label for k in acct.keys] == ["a"]
        ok = await c.post("/admin/providers/p1/keys", headers=AUTH,
                          json={"label": "b", "key": "sk-new-123456",
                                "weight": 4})
        assert ok.status_code == 200, ok.text
        assert acct.get_key("b") is not None


async def test_failed_key_delete_leaves_pool_unchanged(tmp_path):
    app = create_app(_config(tmp_path))
    async with LifespanManager(app), _client(app) as c:
        state = app.state.wiwi
        acct = state.router.providers["p1"]
        with patch.object(state.config_store, "delete_key", side_effect=_boom):
            r = await c.delete("/admin/providers/p1/keys/a", headers=AUTH)
        assert r.status_code >= 500, r.text
        assert acct.get_key("a") is not None
        assert [k.label for k in acct.keys] == ["a"]
        ok = await c.delete("/admin/providers/p1/keys/a", headers=AUTH)
        assert ok.status_code == 200, ok.text
        assert acct.get_key("a") is None


async def test_add_endpoints_reject_oversized_weights(tmp_path):
    app = create_app(_config(tmp_path))
    async with LifespanManager(app), _client(app) as c:
        state = app.state.wiwi
        for bad in (10 ** 30, "1" + "0" * 30, MAX_INT64 + 1, True, 1.5):
            r = await c.post("/admin/model-groups/huge-group/deployments",
                             headers=AUTH,
                             json={"provider": "p1", "model_id": "mm",
                                   "weight": bad})
            assert r.status_code == 400, (bad, r.status_code, r.text)
            assert "huge-group" not in state.router.groups
            k = await c.post("/admin/providers/p1/keys", headers=AUTH,
                             json={"label": "huge", "key": "sk-huge-123456",
                                   "weight": bad})
            assert k.status_code == 400, (bad, k.status_code, k.text)
            assert state.router.providers["p1"].get_key("huge") is None
        ok = await c.post("/admin/model-groups/huge-group/deployments",
                          headers=AUTH,
                          json={"provider": "p1", "model_id": "mm",
                                "weight": MAX_INT64})
        assert ok.status_code == 201, ok.text
        assert state.router.groups["huge-group"][0].weight == MAX_INT64


async def test_patch_weights_bound_to_int64(tmp_path):
    app = create_app(_config(tmp_path))
    async with LifespanManager(app), _client(app) as c:
        state = app.state.wiwi
        dep = state.router.groups["m"][0]
        key = state.router.providers["p1"].get_key("a")
        r = await c.patch("/admin/model-groups/m", headers=AUTH,
                          json={"weights": {"p1/mm": 10 ** 30}})
        assert r.status_code == 400, r.text
        assert dep.weight == 1
        k = await c.patch("/admin/providers/p1/keys/a", headers=AUTH,
                          json={"weight": 10 ** 30})
        assert k.status_code == 400, k.text
        assert key is not None and key.weight == 3
