"""Tests for per-key usage series (GET /admin/stats/keys-usage)."""

from __future__ import annotations

import time

import pytest
import sqlalchemy as sa
import sqlalchemy.ext.asyncio as saa

from wiwi.logging_core.db_sink import DBSink
from wiwi.logging_core.events import LogEvent


def _evt(ts: float, **kw) -> LogEvent:
    d = {"stream": "request", "ts": ts}
    d.update(kw)
    return LogEvent(**d)


@pytest.fixture
async def db():
    engine = saa.create_async_engine("sqlite+aiosqlite:///:memory:")
    sink = DBSink(engine)
    await sink.startup()
    yield sink
    await engine.dispose()


async def test_buckets_per_key(db):
    now = time.time()
    await db.write_requests([
        _evt(now - 10, key_id="k1", cost=0.5),
        _evt(now - 20, key_id="k1", cost=0.25),
        _evt(now - 3 * 3600, key_id="k2", cost=1.0),
        _evt(now - 30 * 3600, key_id="k1", cost=9.0),
        _evt(now - 5, key_id="", cost=7.0),
    ])
    out = await db.read_key_usage(24)
    assert out["bucket_seconds"] == 3600 and out["buckets"] == 24
    assert set(out["keys"]) == {"k1", "k2"}
    k1 = out["keys"]["k1"]
    assert len(k1["cost"]) == 24 and len(k1["requests"]) == 24
    assert sum(k1["requests"]) == 2
    assert abs(sum(k1["cost"]) - 0.75) < 1e-9
    assert sum(out["keys"]["k2"]["requests"]) == 1


async def test_filter_and_empty(db):
    now = time.time()
    await db.write_requests([_evt(now - 10, key_id="k1"), _evt(now - 10, key_id="k2")])
    assert set((await db.read_key_usage(24, key_ids=["k2"]))["keys"]) == {"k2"}
    assert (await db.read_key_usage(24, key_ids=[]))["keys"] == {}


async def test_includes_rollups(db):
    start = (int(time.time() // 3600) - 2) * 3600
    async with db.engine.begin() as conn:
        await conn.execute(sa.text(
            "INSERT INTO request_rollups (bucket_ts, key_id, requests, cost) "
            "VALUES (:t, 'k9', 5, 2.5)"), {"t": float(start)})
    s = (await db.read_key_usage(24))["keys"]["k9"]
    assert s["requests"][-3] == 5
    assert abs(sum(s["cost"]) - 2.5) < 1e-9
