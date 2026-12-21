"""Round 221 — the admission budget reserve ignored the model's price.

- #633: admission reserved ``est/4 * 1e-6 + 0.0001`` for every budget-capped
  key regardless of the model. On an expensive model that is ~2% of what the
  request can cost (probed: $0.0011 reserved against $0.06 of prompt), so N
  concurrent admissions could each pass headroom that covers a fraction of one
  request. The reserve now uses the routed model's own input rate and the
  caller's ``max_tokens`` (or a bounded default allowance).

The ``#634`` section below is a set of CONTROLS: while investigating the
pricing lookup I suspected a short key like ``zai`` could shadow
``glm-5.2``. It cannot — ``CostEngine._lookup`` walks the full wire key and
then its suffixes longest-first, so a prefix segment is never a candidate and
the most specific entry already wins. No bug, no code change; the tests pin
that ordering so a future refactor cannot quietly invert it.
"""

from __future__ import annotations

import httpx
import respx
from asgi_lifespan import LifespanManager

from wiwi.config import (
    DeploymentParams,
    GeneralSettings,
    KeyDef,
    ModelEntry,
    ProviderDef,
    WiwiConfig,
)
from wiwi.cost.pricing import CostEngine
from wiwi.server.app import _admission_reserve, create_app

OPENAI_BODY = {
    "id": "chatcmpl-c", "object": "chat.completion", "model": "gpt-4o",
    "choices": [{"index": 0, "message": {"role": "assistant",
                                         "content": "hello"},
                 "finish_reason": "stop"}],
    "usage": {"prompt_tokens": 5, "completion_tokens": 2},
}


def _config(model: str = "gpt-4o") -> WiwiConfig:
    return WiwiConfig(
        providers=[ProviderDef(name="p1", provider="openai",
                               keys=[KeyDef(label="a", key="test-key")])],
        model_list=[ModelEntry(model_name=model,
                               wiwi_params=DeploymentParams(provider="p1",
                                                            model=model))],
        general_settings=GeneralSettings(
            master_key="sk-wiwi-master-test",
            database_url="sqlite+aiosqlite:///:memory:"),
    )


def _body(model: str = "gpt-4o", **extra) -> dict:
    return {"model": model, "messages": [{"role": "user", "content": "hi"}],
            **extra}


# === #633: the reserve must price the model it routes to =====================


def test_admission_reserve_uses_model_rates():
    """Prompt tokens at the input rate + the output allowance at the output
    rate. A flat per-request guess cannot express a 30x rate spread."""
    cheap = _admission_reserve(1000, 100, input_rate=1e-6, output_rate=2e-6)
    dear = _admission_reserve(1000, 100, input_rate=15e-6, output_rate=75e-6)
    # The 15x/37.5x rate spread must survive into the reserve.
    assert dear > cheap * 18
    assert abs(dear - (1000 * 15e-6 + 100 * 75e-6)) < 1e-12


def test_admission_reserve_defaults_the_output_side():
    """No ``max_tokens``: a bounded default allowance, not zero — otherwise the
    reserve covers the prompt only and one long answer blows the cap."""
    with_default = _admission_reserve(0, None, input_rate=15e-6, output_rate=75e-6)
    assert with_default > 0
    # The caller's own ceiling wins over the default.
    explicit = _admission_reserve(0, 8, input_rate=15e-6, output_rate=75e-6)
    assert 0 < explicit < with_default


@respx.mock
async def test_expensive_model_is_refused_when_reserve_exceeds_headroom():
    """A budget-capped key whose headroom cannot cover the model's own price is
    refused at admission. The old flat estimate (§ caveat #633) was ~50x too
    small here and let the request through to spend far past the cap."""
    app = create_app(_config("gpt-4o"))
    async with LifespanManager(app):
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport,
                                     base_url="http://test") as c:
            # Price gpt-4o like a frontier model.
            pr = await c.put(
                "/admin/pricing/gpt-4o",
                json={"input_per_1m": 15.0, "output_per_1m": 75.0},
                headers={"Authorization": "Bearer sk-wiwi-master-test"})
            assert pr.status_code == 200, pr.text
            plain, _kid = await app.state.wiwi.auth.create_key(
                alias="thin", max_budget=0.005)
            vk = {"Authorization": f"Bearer {plain}"}
            upstream = respx.post(
                "https://api.openai.com/v1/chat/completions").respond(
                json=OPENAI_BODY)
            r = await c.post("/v1/chat/completions", json=_body(), headers=vk)
            assert r.status_code == 402, r.text
            assert r.json()["error"]["type"] == "budget_exceeded"
            assert not upstream.called


@respx.mock
async def test_cheap_model_still_admits_inside_a_small_cap():
    """Control: the reserve must not refuse a key that genuinely can afford
    the request — a cheap model under the same small cap is served."""
    app = create_app(_config("gpt-4o"))
    async with LifespanManager(app):
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport,
                                     base_url="http://test") as c:
            pr = await c.put(
                "/admin/pricing/gpt-4o",
                json={"input_per_1m": 0.1, "output_per_1m": 0.1},
                headers={"Authorization": "Bearer sk-wiwi-master-test"})
            assert pr.status_code == 200, pr.text
            plain, _kid = await app.state.wiwi.auth.create_key(
                alias="cheap", max_budget=0.5)
            vk = {"Authorization": f"Bearer {plain}"}
            respx.post("https://api.openai.com/v1/chat/completions").respond(
                json=OPENAI_BODY)
            r = await c.post("/v1/chat/completions", json=_body(), headers=vk)
            assert r.status_code == 200, r.text


# === #634: the longest matching pricing key must win ========================


def test_longest_slash_tail_wins_over_a_shorter_prefix_key():
    """Both ``zai`` and ``glm-5.2`` are registered. Only ``glm-5.2`` is that
    model's id; ``zai`` merely happens to be a slash segment of the wire key.
    The old code took whichever candidate it saw first (``zai``) and billed at
    the wrong rate."""
    ce = CostEngine()
    ce.prices["zai"] = {"input_cost_per_token": 1e-6,
                        "output_cost_per_token": 2e-6}
    ce.register("glm-5.2", input_per_token=9e-6, output_per_token=30e-6)
    st = ce.cost_with_status("openai-compatible/zai/glm-5.2", 1000, 500)
    assert st.unpriced is False
    assert abs(st.cost - (1000 * 9e-6 + 500 * 30e-6)) < 1e-12


def test_bare_tail_still_resolves_when_it_is_the_only_match():
    """Control for the historical behaviour: a price registered under the bare
    model id keeps applying to ``<provider>/<model>`` wire keys."""
    ce = CostEngine()
    ce.register("claude-sonnet-4-20250514",
                input_per_token=3e-6, output_per_token=15e-6)
    st = ce.cost_with_status(
        "openrouter/anthropic/claude-sonnet-4-20250514", 1000, 500)
    assert st.unpriced is False
    assert abs(st.cost - (1000 * 3e-6 + 500 * 15e-6)) < 1e-12


def test_full_model_id_beats_an_account_scoped_shorter_key():
    """A model whose id itself carries a slash (``stealth/ox-alpha``) must win
    its full entry over the ``stealth`` segment registered for another model."""
    ce = CostEngine()
    ce.prices["stealth"] = {"input_cost_per_token": 1e-6,
                            "output_cost_per_token": 1e-6}
    ce.register("stealth/ox-alpha", input_per_token=4e-6,
                output_per_token=8e-6)
    st = ce.cost_with_status("openrouter/stealth/ox-alpha", 1000, 1000)
    assert abs(st.cost - (1000 * 4e-6 + 1000 * 8e-6)) < 1e-12
