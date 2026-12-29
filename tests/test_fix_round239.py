"""Round 239 — the Python↔Rust route tripwire.

```wiwi-rust/crates/wiwi-server/src/route_inventory.rs``` is the Rust
port's binding route table (its own parity test probes every entry against
the axum app). This file turns that table into a *cross-backend* tripwire
from the Python side: the live FastAPI app built by ```create_app```
must serve every inventory route, and nothing beyond it except the three
documented FastAPI/Prometheus infrastructure routes. A route added to one
backend without the other now fails pytest instead of waiting for the next
parity survey.

Measured 2026-12-29 at commit 39a914a: the inventory holds 64 routes; the
live Python app serves exactly those plus ```GET /metrics``` (the
always-registered Prometheus endpoint at the default ```prometheus_path```,
AUDIT #349) and FastAPI's own ```GET /openapi.json``` / ```GET /redoc```,
with ```/v1/realtime``` registered as a WebSocket route where the Rust
inventory lists it as GET.

This is a pinning test, not a bugfix — no production code changes. If it
goes red: either the backends drifted (update ```route_inventory.rs``` and
the Python router together), or FastAPI's internals moved (the recursive
walk below handles the same lazy ```_IncludedRouter``` wrapping round 83
documented — re-derive it).
"""

import re
from pathlib import Path

import starlette.routing as srt

from wiwi.config import (
    DeploymentParams,
    GeneralSettings,
    KeyDef,
    ModelEntry,
    ProviderDef,
    WiwiConfig,
)
from wiwi.server.app import create_app

_VERBS = {"GET", "POST", "PUT", "PATCH", "DELETE"}

# Routes FastAPI/Prometheus register beside the app's own API. The Prometheus
# path is configurable (router_settings.prometheus_path) and the OpenAPI pair
# is FastAPI's doc surface, so neither belongs to the Rust inventory.
_INFRA = {
    ("GET", "/metrics"),
    ("GET", "/openapi.json"),
    ("GET", "/redoc"),
}


def _config() -> WiwiConfig:
    """The minimal integration-test shape — routes register at create_app
    factory time, so no lifespan is needed to inspect the table."""
    return WiwiConfig(
        providers=[ProviderDef(name="p1", provider="openai",
                              keys=[KeyDef(label="a", key="test-key")])],
        model_list=[ModelEntry(model_name="gpt-4o",
                               wiwi_params=DeploymentParams(provider="p1",
                                                            model="gpt-4o"))],
        general_settings=GeneralSettings(master_key="sk-wiwi-master-test",
                                         database_url="sqlite+aiosqlite:///:memory:"),
    )


def _route_pairs(routes, prefix=""):
    """(method, path) pairs for HTTP routes, ("WS", path) for websockets.

    FastAPI wraps each included router in a lazy _IncludedRouter whose
    children never show up in a flat app.routes scan (the round-83 problem),
    so the walk recurses through original_router and the include prefix. An
    object no arm recognizes raises instead of being skipped: a silent skip
    would let a route vanish from the tripwire unnoticed.
    """
    out = []
    for r in routes:
        if isinstance(r, srt.WebSocketRoute):
            out.append(("WS", prefix + r.path))
        elif isinstance(r, srt.Mount):
            continue  # the SPA static-files mount, not an API route
        elif isinstance(r, srt.Route):
            for method in sorted(getattr(r, "methods", None) or ()):
                if method in _VERBS:
                    out.append((method, prefix + r.path))
        elif hasattr(r, "original_router"):
            ctx = getattr(r, "include_context", None)
            sub = (getattr(ctx, "prefix", "") or "") if ctx else ""
            out.extend(_route_pairs(r.original_router.routes, prefix + sub))
        else:
            raise AssertionError(
                f"unrecognized route object {type(r).__name__!r}: the "
                "route-table walk needs re-deriving"
            )
    return out


def _rust_inventory():
    """(method, path) pairs parsed from route_inventory.rs.

    Parsing the file (rather than hand-copying the list) keeps the tripwire
    honest in both directions: a Rust-side edit changes this test's
    expectations without anyone remembering to sync a duplicate table.
    """
    path = (Path(__file__).resolve().parents[1] / "wiwi-rust" / "crates" /
            "wiwi-server" / "src" / "route_inventory.rs")
    pairs = set(re.findall(r'^\s*route\("([A-Z]+)", "([^"]+)"\)',
                           path.read_text(), re.MULTILINE))
    # Anti-vacuity anchors: if the parse stops finding entries (the
    # inventory's formatting changes), these fail instead of a silent pass.
    assert ("POST", "/v1/chat/completions") in pairs
    assert ("GET", "/admin/users") in pairs
    assert len(pairs) >= 50, f"inventory parse found only {len(pairs)} routes"
    return pairs


def test_every_rust_inventory_route_is_served_by_the_python_app():
    inventory = _rust_inventory()
    app = create_app(_config())
    pairs = set(_route_pairs(app.routes))
    http = {p for p in pairs if p[0] != "WS"}
    ws_paths = {p for m, p in pairs if m == "WS"}
    missing = sorted(
        f"{m} {p}" for m, p in inventory
        if (m, p) not in http and not (m == "GET" and p in ws_paths)
    )
    assert not missing, (
        "routes the Rust inventory serves but the Python app does not "
        "(the backends have drifted):\n" + "\n".join(missing)
    )


def test_python_route_extras_are_exactly_the_documented_infrastructure():
    inventory = _rust_inventory()
    app = create_app(_config())
    pairs = set(_route_pairs(app.routes))
    http = {p for p in pairs if p[0] != "WS"}
    ws_paths = {p for m, p in pairs if m == "WS"}
    normalized = http | {("GET", p) for p in ws_paths}
    extras = sorted(normalized - inventory)
    assert extras == sorted(_INFRA), (
        "Python-only routes outside the documented FastAPI/Prometheus set — "
        "mirror them in route_inventory.rs or extend _INFRA consciously: "
        f"{extras}"
    )
