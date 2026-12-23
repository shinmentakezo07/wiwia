"""DB persistence for request + audit log streams (batched writes).

Works with both SQLite (aiosqlite) and PostgreSQL (asyncpg).  DDL and
queries are written in a dialect-portable way: ``AUTOINCREMENT`` (SQLite)
vs ``SERIAL`` (Postgres) is resolved via a startup dialect check;
``PRAGMA`` is replaced with ``information_schema`` for column migration
detection on Postgres; bucket math uses ``FLOOR()`` instead of
``CAST(... AS INTEGER)`` for correct truncation on both engines.
"""
from __future__ import annotations

import time
from typing import Any

import orjson
import sqlalchemy as sa
import structlog

from wiwi.logging_core import hist as hist_mod
from wiwi.logging_core.events import LogEvent
from wiwi.providers.registry import speaks_messages
from wiwi.server.stats import VALID_METRICS, sample_ratio

log = structlog.get_logger("wiwi.db_sink")

# DDL is shared between SQLite and Postgres.  The only difference is the
# auto-increment syntax, which is resolved at startup time.
_REQUEST_DDL_SQLITE = """
CREATE TABLE IF NOT EXISTS request_logs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  ts REAL NOT NULL,
  request_id TEXT DEFAULT '',
  surface TEXT DEFAULT '',
  key_alias TEXT DEFAULT '',
  key_id TEXT DEFAULT '',
  model_group TEXT DEFAULT '',
  provider TEXT DEFAULT '',
  provider_key_label TEXT DEFAULT '',
  status INTEGER DEFAULT 200,
  error_code TEXT DEFAULT '',
  error_message TEXT DEFAULT '',
  tok_in INTEGER DEFAULT 0,
  tok_cached INTEGER DEFAULT 0,
  tok_cache_creation INTEGER DEFAULT 0,
  tok_reasoning INTEGER DEFAULT 0,
  tok_out INTEGER DEFAULT 0,
  usage_estimated INTEGER DEFAULT 0,
  tps REAL DEFAULT 0,
  ttft_ms REAL DEFAULT 0,
  latency_ms REAL DEFAULT 0,
  cost REAL DEFAULT 0,
  was_stream INTEGER DEFAULT 0,
  cache_hit INTEGER DEFAULT 0,
  cache_savings REAL DEFAULT 0,
  response_cache_hit INTEGER DEFAULT 0,
  attempts TEXT DEFAULT '[]',
  translation_warnings TEXT DEFAULT '[]',
  request_body TEXT,
  response_body TEXT
);
"""

_REQUEST_DDL_PG = """
CREATE TABLE IF NOT EXISTS request_logs (
  id SERIAL PRIMARY KEY,
  ts DOUBLE PRECISION NOT NULL,
  request_id TEXT DEFAULT '',
  surface TEXT DEFAULT '',
  key_alias TEXT DEFAULT '',
  key_id TEXT DEFAULT '',
  model_group TEXT DEFAULT '',
  provider TEXT DEFAULT '',
  provider_key_label TEXT DEFAULT '',
  status INTEGER DEFAULT 200,
  error_code TEXT DEFAULT '',
  error_message TEXT DEFAULT '',
  tok_in INTEGER DEFAULT 0,
  tok_cached INTEGER DEFAULT 0,
  tok_cache_creation INTEGER DEFAULT 0,
  tok_reasoning INTEGER DEFAULT 0,
  tok_out INTEGER DEFAULT 0,
  usage_estimated INTEGER DEFAULT 0,
  tps DOUBLE PRECISION DEFAULT 0,
  ttft_ms DOUBLE PRECISION DEFAULT 0,
  latency_ms DOUBLE PRECISION DEFAULT 0,
  cost DOUBLE PRECISION DEFAULT 0,
  was_stream INTEGER DEFAULT 0,
  cache_hit INTEGER DEFAULT 0,
  cache_savings DOUBLE PRECISION DEFAULT 0,
  response_cache_hit INTEGER DEFAULT 0,
  attempts TEXT DEFAULT '[]',
  translation_warnings TEXT DEFAULT '[]',
  request_body TEXT,
  response_body TEXT
);
"""

_AUDIT_DDL_SQLITE = """
CREATE TABLE IF NOT EXISTS audit_logs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  ts REAL NOT NULL,
  actor TEXT DEFAULT '',
  action TEXT DEFAULT '',
  target TEXT DEFAULT '',
  diff TEXT DEFAULT '{}'
);
"""

_AUDIT_DDL_PG = """
CREATE TABLE IF NOT EXISTS audit_logs (
  id SERIAL PRIMARY KEY,
  ts DOUBLE PRECISION NOT NULL,
  actor TEXT DEFAULT '',
  action TEXT DEFAULT '',
  target TEXT DEFAULT '',
  diff TEXT DEFAULT '{}'
);
"""

_SWEEP_LOCK_DDL_SQLITE = """
CREATE TABLE IF NOT EXISTS sweep_locks (
  name TEXT PRIMARY KEY,
  ts REAL NOT NULL
);
"""

_SWEEP_LOCK_DDL_PG = """
CREATE TABLE IF NOT EXISTS sweep_locks (
  name TEXT PRIMARY KEY,
  ts DOUBLE PRECISION NOT NULL
);
"""

#: A lock row older than this is treated as abandoned — its holder died
#: without releasing it — and is reclaimed. A sweep is short, so a live
#: holder never has a row this old.
_STALE_LOCK_S = 300.0

_ROLLUP_DDL_SQLITE = """
CREATE TABLE IF NOT EXISTS request_rollups (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  bucket_ts REAL NOT NULL,
  key_id TEXT DEFAULT '',
  model_group TEXT DEFAULT '',
  provider TEXT DEFAULT '',
  serving_model TEXT DEFAULT '',
  requests INTEGER DEFAULT 0,
  errors INTEGER DEFAULT 0,
  estimated_requests INTEGER DEFAULT 0,
  cache_hits INTEGER DEFAULT 0,
  tok_in INTEGER DEFAULT 0,
  tok_cached INTEGER DEFAULT 0,
  tok_cache_creation INTEGER DEFAULT 0,
  tok_reasoning INTEGER DEFAULT 0,
  tok_out INTEGER DEFAULT 0,
  cost REAL DEFAULT 0,
  cache_savings REAL DEFAULT 0,
  tps_sum REAL DEFAULT 0,
  tps_count INTEGER DEFAULT 0,
  tps_p95 REAL DEFAULT 0,
  ttft_p95_ms REAL DEFAULT 0,
  latency_p95_ms REAL DEFAULT 0,
  p95_hist TEXT DEFAULT '',
  unpriced_requests INTEGER DEFAULT 0,
  unpriced_tok_in INTEGER DEFAULT 0,
  unpriced_tok_cached INTEGER DEFAULT 0,
  unpriced_tok_cache_creation INTEGER DEFAULT 0,
  unpriced_tok_out INTEGER DEFAULT 0
);
"""

_ROLLUP_DDL_PG = """
CREATE TABLE IF NOT EXISTS request_rollups (
  id SERIAL PRIMARY KEY,
  bucket_ts DOUBLE PRECISION NOT NULL,
  key_id TEXT DEFAULT '',
  model_group TEXT DEFAULT '',
  provider TEXT DEFAULT '',
  serving_model TEXT DEFAULT '',
  requests INTEGER DEFAULT 0,
  errors INTEGER DEFAULT 0,
  estimated_requests INTEGER DEFAULT 0,
  cache_hits INTEGER DEFAULT 0,
  tok_in INTEGER DEFAULT 0,
  tok_cached INTEGER DEFAULT 0,
  tok_cache_creation INTEGER DEFAULT 0,
  tok_reasoning INTEGER DEFAULT 0,
  tok_out INTEGER DEFAULT 0,
  cost DOUBLE PRECISION DEFAULT 0,
  cache_savings DOUBLE PRECISION DEFAULT 0,
  tps_sum DOUBLE PRECISION DEFAULT 0,
  tps_count INTEGER DEFAULT 0,
  tps_p95 DOUBLE PRECISION DEFAULT 0,
  ttft_p95_ms DOUBLE PRECISION DEFAULT 0,
  latency_p95_ms DOUBLE PRECISION DEFAULT 0,
  p95_hist TEXT DEFAULT '',
  unpriced_requests INTEGER DEFAULT 0,
  unpriced_tok_in INTEGER DEFAULT 0,
  unpriced_tok_cached INTEGER DEFAULT 0,
  unpriced_tok_cache_creation INTEGER DEFAULT 0,
  unpriced_tok_out INTEGER DEFAULT 0
);
"""

# Columns written per rollup row. The unique index over the five leading
# columns makes the upsert idempotent. ``serving_model`` is the deployment's
# model id (the tail of "<group>/<model_id>"), kept so retroactive pricing can
# still find and correct these rows after the raw ones are gone.
_ROLLUP_KEY_COLS = ("bucket_ts", "key_id", "model_group", "provider",
                    "serving_model")
_ROLLUP_ADDITIVE = ("requests", "errors", "estimated_requests", "cache_hits",
                    "tok_in", "tok_cached", "tok_cache_creation",
                    "tok_reasoning", "tok_out", "cost", "cache_savings",
                    "tps_sum", "tps_count",
                    "unpriced_requests", "unpriced_tok_in",
                    "unpriced_tok_cached", "unpriced_tok_cache_creation",
                    "unpriced_tok_out")
# The distributions a rollup bucket carries, keyed by the histogram's series
# name (each MUST be a real column on ``request_logs`` — that is where the
# samples come from). ``p95_hist`` stores all of them as one JSON object, so
# the schema grows by a single column rather than one per metric, and the
# legacy scalar columns below are still written (cheaply) so a reader on an
# un-migrated database — or one pinned to the old shape by a test — keeps
# working.
#
# TO ADD A PERCENTILE METRIC: append its name here. That alone threads it
# through the writer, the histogram merge and the overview reader, which all
# iterate this tuple. Then add the matching legacy scalar column to
# ``_LEGACY_P95_COLS`` and both rollup DDLs (SQLite + Postgres) and the
# migration list, so an existing database is widened. The consistency test
# ``test_rollup_metric_lists_stay_in_sync`` fails if you miss a step.
_HIST_SERIES = ("tps", "ttft_ms", "latency_ms")
# Legacy scalar column per series, in the same order. Kept in lockstep with
# ``_HIST_SERIES`` by the consistency test.
_LEGACY_P95_COLS = ("tps_p95", "ttft_p95_ms", "latency_p95_ms")

_ROLLUP_COLS = _ROLLUP_KEY_COLS + _ROLLUP_ADDITIVE + _LEGACY_P95_COLS + (
    "p95_hist",)


# Columns added to request_rollups after its first release. An existing table
# (CREATE TABLE IF NOT EXISTS is a no-op on it) must be widened in place by
# _migrate BEFORE idx_rollup_unique is recreated — the unique index covers
# serving_model, so a database created by the earlier four-dimension version
# would otherwise die at startup with UndefinedColumnError. Declarations are
# portable: TEXT/INTEGER mean the same on SQLite and Postgres. Migrated rows
# read as serving_model = '' / unpriced counts 0 — retroactive pricing still
# rescans the raw request_logs rows, so only already-rolled-up history keeps
# its old zero cost.
_ROLLUP_MIGRATE_COLUMNS = (
    ("serving_model", "TEXT DEFAULT ''"),
    ("unpriced_requests", "INTEGER DEFAULT 0"),
    ("unpriced_tok_in", "INTEGER DEFAULT 0"),
    ("unpriced_tok_cached", "INTEGER DEFAULT 0"),
    ("unpriced_tok_cache_creation", "INTEGER DEFAULT 0"),
    ("unpriced_tok_out", "INTEGER DEFAULT 0"),
    ("p95_hist", "TEXT DEFAULT ''"),
)


class _BucketSum:
    """Merged view over a raw bucket row plus its rolled-up counterpart.

    Duck-types the column attributes the timeseries reader touches
    (``tok_*``, ``tps_sum``, ``tps_count``, ``tps_max``, ``req_count``), so
    merging two sources needs no change at the read site.

    Every member is a sum except ``tps_max``, which is a maximum on both
    sides and so is maxed rather than added (AUDIT #150).
    """

    __slots__ = ("req_count", "tok_cache_creation", "tok_cached", "tok_in",
                 "tok_out", "tok_reasoning", "tps_count", "tps_max",
                 "tps_sum")

    def __init__(self, a, b) -> None:
        for f in self.__slots__:
            if f == "tps_max":
                continue
            setattr(self, f, (getattr(a, f, 0) or 0) + (getattr(b, f, 0) or 0))
        # tps_max is the one non-additive member: both sides already reduced
        # their rows to a peak (MAX(CASE WHEN tps > 0 ...) over the raw rows,
        # MAX(tps_p95) over the rolled-up hour) and the timeseries reader
        # publishes it as the bucket's tps_p95. Summing two maxima reports a
        # throughput that never occurred — take the larger, since a maximum is
        # the one order statistic that merges by MAX.
        self.tps_max = max(getattr(a, "tps_max", 0) or 0,
                           getattr(b, "tps_max", 0) or 0)


def _merge_bucket(by_t: dict, target_t: int, source_t: int) -> None:
    """Fold the bucket at *source_t* into *target_t*, dropping the source key.

    Used by the timeseries reader to clamp a populated bucket onto the fixed
    grid (AUDIT #397). Both sides are either a raw row, a rollup row, or an
    existing ``_BucketSum``, so one merge helper covers every combination.
    """
    source = by_t.pop(source_t)
    existing = by_t.get(target_t)
    by_t[target_t] = source if existing is None else _BucketSum(existing, source)


def _slash_tails(value: str) -> set[str]:
    """Every suffix of *value* that starts at a "/" boundary, plus the whole.

    For ``"openrouter/anthropic/claude-sonnet-4"`` this is the whole string,
    ``"anthropic/claude-sonnet-4"`` and ``"claude-sonnet-4"``. Segments are
    never split mid-path, which is what keeps ``"vendor/ox-alpha"`` from
    matching ``"stealth/ox-alpha"`` — a bare-string suffix test would.
    """
    parts = value.split("/")
    return {"/".join(parts[i:]) for i in range(len(parts))}


def _shares_model_tail(a: str, b: str) -> bool:
    """True when *a* and *b* name the same model under a shared slash-tail.

    Used to reconcile a registered pricing key with the model id a row
    recorded. Direction matters and both are needed: the key may be *shorter*
    than the id (a bare ``"claude-sonnet-4"`` price for a row served by
    ``"anthropic/claude-sonnet-4"``) or *longer* than it (the gateway's own
    ``"openrouter/anthropic/claude-sonnet-4"`` key, which
    ``CostEngine._lookup`` honours for live traffic). An exact-equality test
    would silently no-op on the second shape (round 65 review, M1).
    """
    return a in _slash_tails(b) or b in _slash_tails(a)


def _hist_payload(series: dict[str, dict[int, int]]) -> str:
    """Encode the three per-series histograms into one ``p95_hist`` value."""
    return orjson.dumps(
        {name: hist_mod.encode(h) for name, h in series.items() if h}
    ).decode()


def encode_hists(series: dict[str, dict[int, int]],
                 existing: dict[str, dict[int, int]] | None) -> str:
    """Merge *series* with a previously stored *existing* set, then encode.

    The merge is the whole point: an upsert that overwrote ``p95_hist`` would
    drop every sample an earlier sweep had already rolled into the same bucket.
    """
    merged: dict[str, dict[int, int]] = {}
    for name in _HIST_SERIES:
        parts = [series.get(name) or {}]
        if existing and existing.get(name):
            parts.append(existing[name])
        merged[name] = hist_mod.merge(*parts)
    return _hist_payload(merged)


def _decode_hists(text: str | None) -> dict[str, dict[int, int]]:
    """Decode a stored ``p95_hist`` into ``{series: {bin: count}}``.

    Tolerant by design: a blank column (a row written before the histogram
    existed) or a garbled value yields empty series, and the reader falls back
    to the legacy scalar columns rather than erroring.
    """
    if not text:
        return {}
    try:
        raw = orjson.loads(text)
    except (ValueError, TypeError):
        return {}
    if not isinstance(raw, dict):
        return {}
    out: dict[str, dict[int, int]] = {}
    for name in _HIST_SERIES:
        enc = raw.get(name)
        if isinstance(enc, str) and enc:
            h = hist_mod.decode(enc)
            if h:
                out[name] = h
    return out


def hist_percentile(values: list[float]) -> float:
    """True p95 of a raw sample list.

    Feeds the legacy scalar ``*_p95`` columns, which a reader on an
    un-migrated database (or a test pinned to the old shape) still consumes.
    Kept exact — not binned — so those columns hold the same value this code
    reported before the histogram existed.
    """
    return hist_mod.percentile_with_samples(list(values), None)


def merge_percentile(samples: list[float],
                     series_hist: dict[int, int] | None) -> float:
    """p95 over raw *samples* plus a rolled-up bucket's histogram.

    The raw samples are kept EXACT (only the rolled-up counts are approximated
    by their bin midpoints), so a window that is entirely raw — the usual case
    for a recent range — reports the true percentile. This replaces the old
    weighted-mean-of-two-p95s, which was measured reporting 547 where the true
    value was 1000 (a 45% under-report): a mean of quantiles is not the
    quantile of the union.
    """
    return hist_mod.percentile_with_samples(samples, series_hist)

_COLS = ("ts", "request_id", "surface", "key_alias", "key_id", "model_group",
         "provider", "provider_key_label", "status", "error_code",
         "error_message", "tok_in",
         "tok_cached", "tok_cache_creation", "tok_reasoning", "tok_out",
         "usage_estimated", "tps",
         "ttft_ms", "latency_ms", "cost", "was_stream", "cache_hit",
         "cache_savings", "response_cache_hit", "attempts",
         "translation_warnings", "request_body", "response_body")


class DBSink:
    # TTL cache coalesces concurrent log/stat queries so a burst of dashboard
    # refreshes hits the DB once instead of running N copies of the same heavy
    # SQL. Matches the AuthService caching pattern: dict of (value, ts) tuples
    # with a short monotonic-clock TTL.
    #
    # Every write clears the cache (see ``invalidate_cache`` callers below):
    # the 5 s TTL alone meant a request logged a moment ago stayed invisible
    # to /admin/stats/* and /admin/logs/* until it expired. The batch pump
    # writes at most once per drain, so the clear costs a handful of extra
    # queries under load — the price of a dashboard that shows the request you
    # just made. Only non-empty results are cached, so a clear cannot be
    # followed by a re-cache of a stale empty page.
    _CACHE_TTL = 5.0
    # Bound on cached query results. Every distinct (limit, key_ids) tuple a
    # caller presents is its own entry, so without a cap the dict grew with
    # the number of distinct queries ever served. Matches the ceiling
    # AuthService puts on its own auth-info cache.
    _CACHE_MAX_ENTRIES = 4096

    def __init__(self, engine) -> None:
        self.engine = engine
        self._is_pg = engine.dialect.name == "postgresql"
        self._query_cache: dict[tuple, tuple] = {}
        # Re-armed by every write to the log tables, cleared by a successful
        # retention pass. An idle sink lets LogRetention skip the whole sweep
        # (lock included): on a scale-to-zero Postgres (Neon) an unconditional
        # hourly query kept the endpoint from ever suspending (AUDIT #604).
        # True at startup: a restart may inherit prunable rows.
        self.dirty = True

    def _cache_get(self, key: tuple):
        hit = self._query_cache.get(key)
        if hit is None:
            return None
        if time.monotonic() - hit[1] < self._CACHE_TTL:
            return hit[0]
        # Expired — evict so the dict can't grow without bound (the key
        # space includes per-user key_ids tuples, so stale entries would
        # otherwise linger forever as a slow memory leak).
        self._query_cache.pop(key, None)
        return None

    def _cache_put(self, key: tuple, value) -> None:
        self._sweep_cache()
        self._query_cache[key] = (value, time.monotonic())

    def _sweep_cache(self) -> None:
        """Drop expired entries once the cache grows past a bound.

        ``_cache_get`` evicts only the key being read, so a key that is
        written once and never re-read would otherwise live forever — the
        cache grew with the number of *distinct* queries ever served, not
        with the live data, and the key space is multiplied by each caller's
        key_ids tuple. Same two-phase shape as AuthService._sweep_cache:
        expired entries first, then the oldest half if everything is fresh,
        so the dict is bounded even under sustained distinct-key traffic.
        """
        if len(self._query_cache) < self._CACHE_MAX_ENTRIES:
            return
        now = time.monotonic()
        for k, (_value, ts) in list(self._query_cache.items()):
            if now - ts >= self._CACHE_TTL:
                del self._query_cache[k]
        if len(self._query_cache) < self._CACHE_MAX_ENTRIES:
            return
        # Still full and everything is fresh: evict by insertion age. dicts
        # preserve insertion order, so the front is the least recently written.
        for k in list(self._query_cache)[:len(self._query_cache) // 2]:
            del self._query_cache[k]

    def invalidate_cache(self) -> None:
        """Drop all cached query results.

        Called by both write paths (``write_requests``/``write_audit``) so a
        row is never hidden from the next read by the ``_CACHE_TTL`` window.
        Also safe to call manually after out-of-band data changes.
        """
        self._query_cache.clear()

    async def startup(self) -> None:
        async with self.engine.begin() as conn:
            request_ddl = _REQUEST_DDL_PG if self._is_pg else _REQUEST_DDL_SQLITE
            audit_ddl = _AUDIT_DDL_PG if self._is_pg else _AUDIT_DDL_SQLITE
            rollup_ddl = _ROLLUP_DDL_PG if self._is_pg else _ROLLUP_DDL_SQLITE
            await conn.execute(sa.text(request_ddl))
            await conn.execute(sa.text(audit_ddl))
            await conn.execute(sa.text(rollup_ddl))
            await conn.execute(sa.text(
                _SWEEP_LOCK_DDL_PG if self._is_pg else _SWEEP_LOCK_DDL_SQLITE))
            await self._migrate(conn)

    async def acquire_sweep_lock(self, name: str = "log_retention",
                                 ttl_s: float = _STALE_LOCK_S) -> bool:
        """Take the cross-process retention lock. True when it was taken.

        Two gateway processes pointed at the same database both ran the
        retention sweep, and each rolled the same rows up — so the rollup
        counted every request twice and the dashboard's totals were
        inflated (AUDIT #354). An in-process ``asyncio.Lock`` cannot help:
        the two sweeps are in different processes.

        The lock is a ROW, not a Postgres advisory lock, because the
        gateway also runs on SQLite (where there is no advisory lock) and
        because a row can carry an age — a process that died holding the
        lock leaves a stale row, which the TTL below reclaims.

        The insert is conditional, so exactly one process wins: the row is
        only inserted when no live row exists for *name*.
        """
        now = time.time()
        async with self.engine.begin() as conn:
            # Reclaim a stale lock first: the holder died without releasing.
            await conn.execute(
                sa.text("DELETE FROM sweep_locks WHERE name = :n AND ts < :cutoff"),
                {"n": name, "cutoff": now - ttl_s})
            if self._is_pg:
                res = await conn.execute(sa.text(
                    "INSERT INTO sweep_locks (name, ts) VALUES (:n, :ts)"
                    " ON CONFLICT (name) DO NOTHING"), {"n": name, "ts": now})
            else:
                res = await conn.execute(sa.text(
                    "INSERT INTO sweep_locks (name, ts) VALUES (:n, :ts)"
                    " ON CONFLICT (name) DO NOTHING"), {"n": name, "ts": now})
            return (res.rowcount or 0) > 0

    async def release_sweep_lock(self, name: str = "log_retention") -> None:
        """Release the retention lock (delete the row)."""
        async with self.engine.begin() as conn:
            await conn.execute(
                sa.text("DELETE FROM sweep_locks WHERE name = :n"), {"n": name})

    async def prune_old_requests(self, retention_days: int) -> int:
        """Roll old rows into ``request_rollups``, then delete them.

        Returns the number of raw rows deleted. Aggregates for every deleted
        row survive permanently in ``request_rollups``, so the dashboard's
        totals, token counts, cost and percentiles stay complete no matter how
        far back the window reaches — only the per-request detail is dropped.

        ``retention_days <= 0`` means "keep everything" and is a no-op.
        """
        if retention_days <= 0:
            return 0
        cutoff = time.time() - retention_days * 86400
        return await self.rollup_and_prune(cutoff)

    async def _existing_histograms(self, conn,
                                   keys: list[tuple]) -> dict[tuple, dict]:
        """Read the stored ``p95_hist`` for each rollup key about to be upserted.

        One query over the five-column key tuples (OR-ed equality, which both
        SQLite and Postgres plan acceptably for the handful of groups a sweep
        produces). A key with no existing row — the common case on a first
        rollup — simply does not appear in the result, and the caller encodes
        the new histogram alone.
        """
        if not keys:
            return {}
        out: dict[tuple, dict] = {}
        # Chunk the OR-ed equality: one enormous query tree overflows SQLite's
        # expression depth (error "Expression tree is too large") when a sweep
        # rolls up more than a few hundred groups.
        _CHUNK = 100
        for start in range(0, len(keys), _CHUNK):
            chunk = keys[start:start + _CHUNK]
            clauses = []
            params: dict = {}
            for i, k in enumerate(chunk):
                clauses.append(
                    f"(bucket_ts = :b{i} AND key_id = :k{i} AND model_group = :g{i}"
                    f" AND provider = :p{i} AND serving_model = :s{i})")
                params[f"b{i}"], params[f"k{i}"], params[f"g{i}"] = k[0], k[1], k[2]
                params[f"p{i}"], params[f"s{i}"] = k[3], k[4]
            rows = (await conn.execute(sa.text(
                "SELECT bucket_ts, key_id, model_group, provider, serving_model,"
                " p95_hist FROM request_rollups WHERE " + " OR ".join(clauses)),
                params)).all()
            for r in rows:
                decoded = _decode_hists(r[5])
                if decoded:
                    out[(r[0], r[1], r[2], r[3], r[4])] = decoded
        return out

    async def rollup_and_prune(self, cutoff_ts: float,
                               cutoff_id: int | None = None) -> int:
        """Aggregate ``request_logs`` rows at/below the cutoff, then delete them.

        The boundary is the half-open range implied by the caller's key:

        * ``cutoff_id is None`` — the age path: everything with
          ``ts < cutoff_ts`` is doomed (all rows older than the cutoff).
        * ``cutoff_id`` set — the row-count cap path: the caller selected the
          boundary row ``(cutoff_ts, cutoff_id)`` as the OLDEST row to KEEP, so
          the doomed set is ``ts < cutoff_ts OR (ts = cutoff_ts AND id <
          cutoff_id)``. Ordering by ``(ts DESC, id DESC)`` and deleting by
          ``ts`` alone silently dropped the id tiebreak: when many rows shared
          the boundary ``ts`` (a saturated batch drain, a coarse clock, or a
          bulk insert), nothing below the boundary matched ``ts < cutoff`` and
          the cap deleted almost nothing — leaving the raw table permanently
          over its bound. The id break makes the delete exactly the rows the
          cutoff selection chose — no more, no fewer.

        Rows are grouped by ``(hour, key_id, model_group, provider,
        serving_model)`` — the dimensions the console slices by, plus the model
        id so retroactive pricing can still find these rows after the raw ones
        are gone. One row per distinct group per hour, instead of one per
        request.

        The aggregate and the delete share ONE transaction: a crash between
        them would otherwise either lose the rows or double-count them on the
        next run.

        Percentiles cannot be summed. Each bucket keeps a compact log-scale
        HISTOGRAM of its ``tps``/``ttft_ms``/``latency_ms`` distributions in
        ``p95_hist`` (see ``wiwi.logging_core.hist``), plus the legacy scalar
        ``*_p95`` columns for compatibility. A reader merges raw samples with
        the stored histogram by adding bin counts, then takes the percentile
        of the union — exact up to the bin width (~3% measured, versus the
        ~45% error a weighted mean of two p95 scalars produced). The histogram
        is a bounded map, so this does not reintroduce the per-sample growth
        the rollup exists to stop.

        Returns the number of raw rows deleted.
        """
        bucket_s = 3600
        # Per-group accumulators. Keyed by the full five-tuple.
        groups: dict[tuple, dict] = {}
        # Per-group histograms, one per series. Bounded by construction (bin
        # count, not sample count) — unlike the raw sample lists this replaced,
        # which needed a max-samples cap to stay bounded.
        hists: dict[tuple, dict[str, dict[int, int]]] = {}
        batch = 2000
        last_id = -1
        # The doomed-set predicate, built once so the rollup SELECT and the
        # DELETE below match EXACTLY the same rows. With an id break, a row is
        # doomed iff it sorts strictly before the boundary row under
        # (ts DESC, id DESC): earlier ts, or the same ts with a smaller id.
        if cutoff_id is None:
            doomed_where = "ts < :cutoff"
            doomed_params: dict = {"cutoff": cutoff_ts}
        else:
            doomed_where = "ts < :cutoff OR (ts = :cutoff AND id < :cut_id)"
            doomed_params = {"cutoff": cutoff_ts, "cut_id": cutoff_id}

        async with self.engine.begin() as conn:
            # Keyset pagination: immune to offset drift, and bounded memory
            # because only the accumulators grow, not the row list.
            while True:
                rows = (await conn.execute(sa.text(f"""
                    SELECT id, ts, key_id, model_group, provider, status,
                           error_code, attempts, tok_in, tok_cached,
                           tok_cache_creation, tok_reasoning, tok_out, cost,
                           cache_savings, cache_hit, usage_estimated, tps,
                           ttft_ms, latency_ms
                    FROM request_logs
                    WHERE ({doomed_where}) AND id > :last
                    ORDER BY id LIMIT :b
                """), {**doomed_params, "last": last_id, "b": batch})).all()
                if not rows:
                    break
                last_id = rows[-1][0]
                for r in rows:
                    serving = self._serving_attempt(r.attempts, None) or {}
                    model_id = self._model_id_from_attempt(serving, r.model_group)
                    k = (int(r.ts // bucket_s) * bucket_s, r.key_id,
                         r.model_group, r.provider, model_id)
                    acc = groups.get(k)
                    if acc is None:
                        acc = groups[k] = {
                            "requests": 0, "errors": 0, "estimated_requests": 0,
                            "cache_hits": 0, "tok_in": 0, "tok_cached": 0,
                            "tok_cache_creation": 0, "tok_reasoning": 0,
                            "tok_out": 0, "cost": 0.0, "cache_savings": 0.0,
                            "tps_sum": 0.0, "tps_count": 0,
                            "unpriced_requests": 0, "unpriced_tok_in": 0,
                            "unpriced_tok_cached": 0,
                            "unpriced_tok_cache_creation": 0,
                            "unpriced_tok_out": 0,
                        }
                        hists[k] = {name: {} for name in _HIST_SERIES}
                    acc["requests"] += 1
                    if (r.status or 0) >= 400 or r.error_code:
                        acc["errors"] += 1
                    if r.usage_estimated:
                        acc["estimated_requests"] += 1
                    if r.cache_hit or r.tok_cached:
                        acc["cache_hits"] += 1
                    acc["tok_in"] += r.tok_in or 0
                    acc["tok_cached"] += r.tok_cached or 0
                    acc["tok_cache_creation"] += r.tok_cache_creation or 0
                    acc["tok_reasoning"] += r.tok_reasoning or 0
                    acc["tok_out"] += r.tok_out or 0
                    acc["cost"] += r.cost or 0.0
                    acc["cache_savings"] += r.cache_savings or 0.0
                    if r.tps:
                        acc["tps_sum"] += r.tps
                        acc["tps_count"] += 1
                    # Unpriced rows (cost 0) keep their token split so a price
                    # added later can still be applied to this group.
                    if not r.cost:
                        acc["unpriced_requests"] += 1
                        acc["unpriced_tok_in"] += r.tok_in or 0
                        acc["unpriced_tok_cached"] += r.tok_cached or 0
                        acc["unpriced_tok_cache_creation"] += r.tok_cache_creation or 0
                        acc["unpriced_tok_out"] += r.tok_out or 0
                    hk = hists[k]
                    for name in _HIST_SERIES:
                        v = getattr(r, name)
                        if v:
                            hist_mod.add_value(hk[name], v)

            if not groups:
                return 0

            set_add = ", ".join(f"{c} = request_rollups.{c} + excluded.{c}"
                                for c in _ROLLUP_ADDITIVE)
            # Counts add; the scalar percentiles take the new bucket's value
            # (legacy/compat only — the histogram below is authoritative).
            set_pct = ", ".join(f"{c} = excluded.{c}" for c in _LEGACY_P95_COLS)
            placeholders = ", ".join(f":{c}" for c in _ROLLUP_COLS)
            cols = ", ".join(_ROLLUP_COLS)
            # ``p95_hist`` is JSON, so it cannot be summed in SQL. Merge in
            # Python against whatever the conflicting row already holds, so a
            # bucket written by an earlier sweep and one written now combine
            # instead of the later overwriting the earlier (that is what makes
            # repeated sweeps idempotent). The existing rows are read with one
            # query over the keys about to be written.
            existing = await self._existing_histograms(conn, list(groups))
            upsert = sa.text(
                f"INSERT INTO request_rollups ({cols}) VALUES ({placeholders}) "
                "ON CONFLICT(bucket_ts, key_id, model_group, provider, "
                "serving_model) DO UPDATE SET "
                f"{set_add}, {set_pct}, p95_hist = excluded.p95_hist"
            )
            payload = []
            for k, acc in groups.items():
                hk = hists[k]
                payload.append({
                    "bucket_ts": k[0], "key_id": k[1], "model_group": k[2],
                    "provider": k[3], "serving_model": k[4],
                    # Legacy scalars, built from the same series list as the
                    # histogram, so the two can never disagree about which
                    # metrics exist.
                    **{col: hist_percentile(hk[series])
                       for col, series in zip(_LEGACY_P95_COLS, _HIST_SERIES,
                                              strict=True)},
                    "p95_hist": encode_hists(hk, existing.get(k)),
                    **acc,
                })
            for i in range(0, len(payload), 500):
                await conn.execute(upsert, payload[i:i + 500])

            result = await conn.execute(
                sa.text(f"DELETE FROM request_logs WHERE {doomed_where}"),
                doomed_params)
            deleted = result.rowcount or 0
        self.invalidate_cache()
        self.dirty = False
        return deleted


    async def enforce_log_cap(self, max_rows: int) -> int:
        """Keep at most *max_rows* raw rows, rolling the rest up first.

        Caps storage by row count rather than age, which is what an operator
        actually wants: a busy gateway stops growing while a quiet one keeps
        its full history. Returns the number of rows deleted.
        """
        if max_rows <= 0:
            return 0
        async with self.engine.connect() as conn:
            total = (await conn.execute(
                sa.text("SELECT COUNT(*) FROM request_logs"))).scalar() or 0
            if total <= max_rows:
                return 0
            # The boundary is the oldest row we intend to KEEP — index
            # max_rows-1 in (ts DESC, id DESC) order. Passing BOTH its ts and
            # its id to rollup_and_prune keeps the selection and the delete on
            # one key: the id tiebreak is what makes the cap exact when a
            # group of rows shares a timestamp. Selecting by id and deleting
            # by ts alone (the old shape) left every same-ts row at the
            # boundary undeleted — the cap silently stopped trimming and the
            # table grew past its bound.
            row = (await conn.execute(sa.text(
                "SELECT ts, id FROM request_logs ORDER BY ts DESC, id DESC "
                "LIMIT 1 OFFSET :off"), {"off": max_rows - 1})).first()
            if row is None:
                return 0
            cutoff_ts, cutoff_id = row[0], row[1]
        return await self.rollup_and_prune(cutoff_ts, cutoff_id)

    async def _migrate(self, conn) -> None:
        """Add columns and indexes introduced after the initial schema (idempotent)."""
        if self._is_pg:
            cols = {r[0] for r in (await conn.execute(sa.text(
                "SELECT column_name FROM information_schema.columns"
                " WHERE table_schema = current_schema()"
                " AND table_name = 'request_logs'"))).all()}
        else:
            cols = {r[1] for r in (await conn.execute(
                sa.text("PRAGMA table_info(request_logs)"))).all()}
        for col, decl in [("request_body", "TEXT"), ("response_body", "TEXT"),
                          ("key_id", "TEXT DEFAULT ''"),
                          ("tok_cache_creation", "INTEGER DEFAULT 0"),
                          ("response_cache_hit", "INTEGER DEFAULT 0"),
                          ("translation_warnings", "TEXT DEFAULT '[]'"),
                          ("usage_estimated", "INTEGER DEFAULT 0"),
                          ("error_message", "TEXT DEFAULT ''")]:
            if col not in cols:
                await conn.execute(
                    sa.text(f"ALTER TABLE request_logs ADD COLUMN {col} {decl}"))

        # Same treatment for request_rollups: it too gained columns after its
        # first release (serving_model for retroactive pricing, the unpriced
        # token split), and the recreated unique index below covers
        # serving_model — so the widening MUST happen before the index
        # statements or a pre-existing database crashes at startup.
        if self._is_pg:
            rcols = {r[0] for r in (await conn.execute(sa.text(
                "SELECT column_name FROM information_schema.columns"
                " WHERE table_schema = current_schema()"
                " AND table_name = 'request_rollups'"))).all()}
        else:
            rcols = {r[1] for r in (await conn.execute(
                sa.text("PRAGMA table_info(request_rollups)"))).all()}
        for col, decl in _ROLLUP_MIGRATE_COLUMNS:
            if col not in rcols:
                await conn.execute(
                    sa.text(f"ALTER TABLE request_rollups ADD COLUMN {col} {decl}"))

        # Indexes for query hot paths:
        # - ts: time-range filters in overview, timeseries, and log reads
        # - key_id: per-user filtering (scoping request logs by the key ids a
        #   user owns — key_alias is not unique in vkeys, so scope by key_id)
        # - audit_logs.ts: time-range queries on audit log
        # The rollup unique index gained `serving_model` as a dimension so
        # retroactive pricing can target a model. CREATE UNIQUE INDEX IF NOT
        # EXISTS is additive, so a database created by the earlier 4-column
        # version would keep the narrower index and every ON CONFLICT target
        # would fail to match. Drop and recreate unconditionally — both
        # statements are idempotent and the recreate is cheap.
        await conn.execute(sa.text("DROP INDEX IF EXISTS idx_rollup_unique"))

        for idx in [
            "CREATE INDEX IF NOT EXISTS idx_request_logs_ts ON request_logs(ts)",
            "CREATE INDEX IF NOT EXISTS idx_request_logs_key_id ON request_logs(key_id)",
            "CREATE INDEX IF NOT EXISTS idx_request_logs_request_id ON request_logs(request_id)",
            "CREATE INDEX IF NOT EXISTS idx_audit_logs_ts ON audit_logs(ts)",
            "CREATE INDEX IF NOT EXISTS idx_rollup_bucket ON request_rollups(bucket_ts)",
            ("CREATE UNIQUE INDEX IF NOT EXISTS idx_rollup_unique ON "
             "request_rollups(bucket_ts, key_id, model_group, provider, "
             "serving_model)"),
        ]:
            await conn.execute(sa.text(idx))

        # Drop indexes an earlier version created for queries that were never
        # written (no SQL filters key_alias or model_group — the only
        # predicates are on ts, key_id, request_id, cost and id). CREATE INDEX
        # IF NOT EXISTS is additive, so an existing database keeps them forever
        # without this. Idempotent, and a no-op on databases that never had
        # them.
        for idx in [
            "DROP INDEX IF EXISTS idx_request_logs_key_alias",
            "DROP INDEX IF EXISTS idx_request_logs_model_group",
        ]:
            await conn.execute(sa.text(idx))

    @staticmethod
    def _row(evt: LogEvent) -> dict:
        return {
            "ts": evt.ts, "request_id": evt.request_id, "surface": evt.surface,
            "key_alias": evt.key_alias, "key_id": evt.key_id,
            "model_group": evt.model_group,
            "provider": evt.provider, "provider_key_label": evt.provider_key_label,
            "status": evt.status, "error_code": evt.error_code,
            "error_message": evt.error_message,
            "tok_in": evt.tok_in, "tok_cached": evt.tok_cached,
            "tok_cache_creation": evt.tok_cache_creation,
            "tok_reasoning": evt.tok_reasoning, "tok_out": evt.tok_out,
            "usage_estimated": int(evt.usage_estimated),
            "tps": evt.tps, "ttft_ms": evt.ttft_ms, "latency_ms": evt.latency_ms,
            "cost": evt.cost, "was_stream": int(evt.was_stream),
            "cache_hit": int(evt.cache_hit), "cache_savings": evt.cache_savings,
            "response_cache_hit": int(evt.response_cache_hit),
            "attempts": orjson.dumps(evt.attempts).decode(),
            "translation_warnings": orjson.dumps(evt.translation_warnings).decode(),
            "request_body": (orjson.dumps(evt.request_body).decode()
                              if evt.request_body is not None else None),
            "response_body": (orjson.dumps(evt.response_body).decode()
                               if evt.response_body is not None else None),
        }

    async def write_requests(self, batch: list[LogEvent]) -> None:
        if not batch:
            return
        cols = ", ".join(_COLS)
        vals = ", ".join(f":{c}" for c in _COLS)
        rows = [self._row(e) for e in batch]
        stmt = sa.text(f"INSERT INTO request_logs ({cols}) VALUES ({vals})")
        try:
            async with self.engine.begin() as conn:
                await conn.execute(stmt, rows)
        except Exception:
            # The batch is one multi-row INSERT in one transaction, so a single
            # bad row (a value a strict backend rejects — Postgres enforces
            # typed columns where SQLite coerces) would discard every sibling
            # in the drain, up to 200 good rows. Fall back to row-at-a-time so
            # only the offending row is lost; good rows still reach the DB.
            # Re-raises only if the cause is not the rows themselves (e.g. the
            # database is unreachable), preserving the caller's failure path
            # and its ``failed_request_log_writes`` accounting.
            written = await self._write_requests_rowwise(stmt, rows)
            if written == 0 and rows:
                raise
        # The rows just written must be visible to the very next read; the
        # 5 s TTL would otherwise hide a fresh request from the dashboard.
        self.invalidate_cache()
        self.dirty = True

    async def _write_requests_rowwise(self, stmt, rows: list[dict]) -> int:
        """Insert *rows* one at a time, skipping any the DB rejects.

        Each row gets its own transaction so a bad row rolls back only itself.
        Returns the number of rows successfully written. Never raises on a
        row-level failure — a genuinely unavailable database makes every row
        fail, and the caller decides whether to propagate that (it does when
        nothing was written).
        """
        written = 0
        for row in rows:
            try:
                async with self.engine.begin() as conn:
                    await conn.execute(stmt, [row])
                written += 1
            except Exception as e:  # noqa: BLE001 — one bad row must not sink the rest
                # Terse on purpose: a full traceback per dropped row (each up
                # to a screen of SQLAlchemy frames) turns one malformed drain
                # into megabytes of log. The error type and message name the
                # cause; the request id lets an operator find the row.
                log.warning("request_log_row_dropped",
                            request_id=row.get("request_id", ""),
                            error=f"{type(e).__name__}: {e}")
        return written

    async def reprice_unpriced_history(self, match_tail: str,
                                       rate_for) -> dict[str, float]:
        """Retroactive pricing true-up.

        When a model is priced only AFTER it served traffic, its logged rows
        carry cost ≈ 0 (the cost engine prices unpriced models at $0). This
        recomputes the cost of rows that were logged unpriced and returns the
        per-key spend delta so the caller can true up virtual-key budgets.

        Row matching uses the recorded attempts JSON: an attempt deployment is
        ``"<group>/<model_id>"`` and the cost engine's lookup key is
        ``"<provider_type>/<model_id>"``. *match_tail* (the bare model id) is
        matched against the SERVING attempt's "/"-boundary suffix — the same
        tail rule ``CostEngine._lookup`` applies, so "openai/retro-gpt" matches
        "retro-gpt" but "gpt-4o-mini" never matches "gpt-4o". The serving
        attempt is the last one with a 2xx status (the deployment whose
        response produced the row's usage); earlier failed attempts on other
        models are ignored, and rows with no successful attempt fall back to
        their last attempt.

        *rate_for* is called with the serving attempt's provider name (the
        account, e.g. ``"openai-main"``) and returns that provider's effective
        rate dict, or None to skip the row. Passing a callable rather than one
        fixed entry is what lets a row be priced at ITS OWN provider's scoped
        rate: two rows on the same model served by two accounts get two prices.
        This module stays free of any cost/router import that way.

        Only unpriced rows are repriced — rows with cost > 0 were logged at an
        already-known rate and keep their historical value (a later rate EDIT
        must not rewrite history or double-charge).

        Returns ``{key_id: spend_delta}`` summed across the updated rows.
        """
        key_deltas: dict[str, float] = {}
        batch = 500
        last_id = -1  # keyset pagination — immune to offset drift/loops
        while True:
            async with self.engine.connect() as conn:
                rows = (await conn.execute(sa.text(
                    "SELECT id, key_id, tok_in, tok_cached, tok_cache_creation,"
                    " tok_out, cost, attempts FROM request_logs"
                    " WHERE cost = 0 AND id > :last ORDER BY id LIMIT :b"),
                    {"last": last_id, "b": batch})).all()
            if not rows:
                break
            last_id = rows[-1][0]
            updates: list[dict] = []
            for rid, key_id, tok_in, tok_cached, tok_cc, tok_out, cost, attempts_json in rows:
                serving = self._serving_attempt(attempts_json, match_tail)
                if serving is None:
                    continue
                # Price the row at the rate of the provider that actually
                # served it, so a scoped price applies to its own rows only.
                entry = rate_for(serving.get("provider") or "")
                if not entry:
                    continue
                per_token_in = entry["input_cost_per_token"]
                per_token_out = entry["output_cost_per_token"]
                per_token_cached = entry.get("cache_read_input_cost_per_token",
                                             per_token_in)
                per_token_cache_creation = entry.get(
                    "cache_creation_input_cost_per_token", per_token_in)
                # Mirror gateway.prompt_includes_cached: the flag follows the
                # *wire shape of the usage*, not the provider type. An
                # ``opencode`` row served by a Messages-route model reports
                # ``input_tokens`` EXCLUDING cache reads, so subtracting
                # ``cached`` from ``tok_in`` billed the fresh input at $0 on
                # long Claude Code sessions (AUDIT #227). Delegated to the
                # adapter contract (AUDIT #630) so logging_core imports no
                # concrete adapter; the registry predicate is total, so a row
                # naming no provider or an unknown one keeps the pre-fix
                # default (cache reads included in the prompt term).
                provider_type = serving.get("provider") or ""
                model_id = serving.get("model_id") or ""
                includes_cached = not speaks_messages(provider_type, model_id)
                uncached_prompt = (max(0, tok_in - tok_cached)
                                   if includes_cached else tok_in)
                new_cost = round(
                    uncached_prompt * per_token_in
                    + tok_cached * per_token_cached
                    + tok_cc * per_token_cache_creation
                    + tok_out * per_token_out, 8)
                if new_cost <= 0:
                    continue
                updates.append({"id": rid, "c": new_cost})
                if key_id:
                    key_deltas[key_id] = (key_deltas.get(key_id, 0.0)
                                          + new_cost - cost)
            if updates:
                async with self.engine.begin() as conn:
                    await conn.execute(sa.text(
                        "UPDATE request_logs SET cost = :c WHERE id = :id"
                        " AND cost = 0"), updates)
                # Same reason as the rollup pass below: cached reads must not
                # keep serving the pre-reprice cost.
                self.invalidate_cache()

        # Rolled-up rows carry the same unpriced traffic in aggregate form.
        # Without this pass a price added later would only correct the rows
        # still in request_logs, so a key whose history had been rolled up
        # silently under-charged — the raw rows are gone by then.
        rollup_deltas = await self._reprice_rolled_up(match_tail, rate_for)
        for key_id, delta in rollup_deltas.items():
            key_deltas[key_id] = key_deltas.get(key_id, 0.0) + delta
        return key_deltas

    async def _reprice_rolled_up(self, match_tail: str,
                                 rate_for) -> dict[str, float]:
        """Reprice ``request_rollups`` rows whose model now has a price.

        A rollup row is unpriced when it still holds ``unpriced_requests`` with
        token counts — those columns are populated at rollup time from rows
        whose cost was 0, and are zeroed once priced. The model is identified by
        ``serving_model``, so the match is exact rather than a suffix guess.

        Returns ``{key_id: spend_delta}``. Idempotent: the token columns are
        zeroed as the cost is written, so a second call finds nothing to do.
        """
        key_deltas: dict[str, float] = {}
        # A rollup row is repriced when the priced key and the served model id
        # share a slash-tail, in either direction (see _shares_model_tail):
        # a bare "claude-sonnet-4" price matches "anthropic/claude-sonnet-4",
        # and the gateway's own provider-prefixed key matches the bare id.
        # Comparison is on WHOLE remaining path segments — the previous exact
        # match required the caller to pre-truncate the key to its last
        # segment, which made two models sharing that segment indistinguishable
        # and billed one at the other's rate (round 65).
        #
        # The SQL narrows candidates; the Python rule decides. LIKE cannot
        # express the segment boundary, so it is a prefilter only — and it must
        # consider the key's tails too, since the key may be the LONGER side.
        # Two ways a row can qualify, matching the two directions of the rule:
        #   * the served id ENDS WITH one of the key's tails
        #     ("anthropic/claude-sonnet-4" vs key "claude-sonnet-4"), or
        #   * the served id IS one of the key's tails exactly — the case where
        #     the key is the longer side (the gateway's provider-prefixed key),
        #     which the LIKE alone cannot see because there is no leading "/".
        tails = _slash_tails(match_tail)
        like_suffixes = ["%/" + t.replace("\\", "\\\\")
                         .replace("%", "\\%").replace("_", "\\_")
                         for t in tails]
        clauses = ["serving_model = :tail"]
        params: dict[str, Any] = {"tail": match_tail}
        for i, v in enumerate(like_suffixes):
            clauses.append(f"serving_model LIKE :like{i} ESCAPE '\\'")
            params[f"like{i}"] = v
        for i, t in enumerate(sorted(tails)):
            clauses.append(f"serving_model = :tail{i}")
            params[f"tail{i}"] = t
        async with self.engine.connect() as conn:
            rows = (await conn.execute(sa.text(f"""
                SELECT id, key_id, provider, serving_model, unpriced_requests,
                       unpriced_tok_in, unpriced_tok_cached,
                       unpriced_tok_cache_creation, unpriced_tok_out
                FROM request_rollups
                WHERE unpriced_requests > 0
                  AND ({" OR ".join(clauses)})
            """), params)).all()
            rows = [r for r in rows
                    if _shares_model_tail(match_tail, r.serving_model or "")]
        if not rows:
            return key_deltas

        updates: list[dict] = []
        for r in rows:
            entry = rate_for(r.provider or "")
            if not entry:
                continue
            per_token_in = entry["input_cost_per_token"]
            per_token_out = entry["output_cost_per_token"]
            per_token_cached = entry.get("cache_read_input_cost_per_token",
                                         per_token_in)
            per_token_cc = entry.get("cache_creation_input_cost_per_token",
                                     per_token_in)
            uncached_prompt = max(0, r.unpriced_tok_in - r.unpriced_tok_cached)
            new_cost = round(
                uncached_prompt * per_token_in
                + r.unpriced_tok_cached * per_token_cached
                + r.unpriced_tok_cache_creation * per_token_cc
                + r.unpriced_tok_out * per_token_out, 8)
            if new_cost <= 0:
                continue
            updates.append({"id": r.id, "c": new_cost, "n": r.unpriced_requests})
            if r.key_id:
                key_deltas[r.key_id] = key_deltas.get(r.key_id, 0.0) + new_cost

        if updates:
            async with self.engine.begin() as conn:
                # Add the cost and clear the unpriced counters in one statement
                # per row, so a concurrent reader never sees the cost applied
                # twice.
                for u in updates:
                    await conn.execute(sa.text(
                        "UPDATE request_rollups SET cost = cost + :c,"
                        " unpriced_requests = 0, unpriced_tok_in = 0,"
                        " unpriced_tok_cached = 0,"
                        " unpriced_tok_cache_creation = 0,"
                        " unpriced_tok_out = 0"
                        " WHERE id = :id AND unpriced_requests > 0"), u)
            # The cost just changed under any cached overview/timeseries read;
            # without this the dashboard keeps serving the pre-reprice numbers
            # for the TTL and the true-up looks like it did nothing.
            self.invalidate_cache()
        return key_deltas

    @staticmethod
    def _is_2xx(status) -> bool:
        """True when an attempt's recorded status means the upstream answered.

        The gateway records ``AttemptRecord.status`` as a *string* — "ok",
        "ok_after_refresh", "http_429", "TimeoutException", "encode_error" —
        and serializes it verbatim. Only the integer form (used by hand-built
        fixtures) was recognised before, so the 2xx rule never fired on real
        data. ``bool`` is an ``int`` subclass, so it is excluded explicitly.
        """
        if isinstance(status, bool):
            return False
        if isinstance(status, int):
            return 200 <= status < 300
        return status in ("ok", "ok_after_refresh")

    @staticmethod
    def _model_id_from_attempt(serving: dict[str, Any],
                               group: str | None) -> str:
        """The provider-native model id an attempt was sent to.

        Prefers the ``model_id`` the attempt recorded. For rows written before
        that field existed, recovers it from the ``"<serving_group>/<model_id>"``
        deployment string.

        Stripping a fixed *first* segment is only correct when the serving
        group contains no "/" — and a slash-bearing group is the normal shape
        here: the shipped ``wiwi.yaml`` uses ``model_name: stealth/ox-alpha``
        and ``model_name: minimax/minimax-m3``. For those, the first-segment
        strip leaves the rest of the group glued to the front of the id
        (``minimax/minimax-m3`` + ``MiniMax-M3`` → ``minimax-m3/MiniMax-M3``),
        a value that names no real model.

        So the row's ``model_group`` is the exact prefix whenever the request
        was *not* failed over — it is the serving group then, slashes and all,
        and stripping it is exact even when the model id also contains "/".
        Only a fallback-served row differs (``ctx.group`` is the
        client-requested group and is never reassigned, so the row reads
        ``model_group="A"`` with ``deployment="B/real-model"``); there the
        serving group is not recorded at all and the split point is genuinely
        ambiguous, so we fall back to stripping the first segment — correct
        whenever the serving group has no slash, which is the case the
        fallback path was added for (round 65 review).

        Returns ``""`` when nothing can be recovered — the caller treats an
        empty id as unknown rather than guessing a tail that may belong to a
        different model.
        """
        recorded = serving.get("model_id")
        if isinstance(recorded, str) and recorded:
            return recorded
        dep = serving.get("deployment") or ""
        if not isinstance(dep, str) or not dep:
            return ""
        # Exact strip: the row's group IS the serving group (the common,
        # non-failed-over case). Handles a slash-bearing group correctly.
        if group and dep.startswith(f"{group}/"):
            return dep[len(group) + 1:]
        if "/" not in dep:
            # No group prefix at all: the whole string is the model id.
            return dep
        # Failed over: the serving group is unknown. First-segment strip is
        # the best available guess, and is exact when that group has no slash.
        return dep.split("/", 1)[1]

    @staticmethod
    def _serving_attempt(attempts_json: str | None,
                         match_tail: str | None) -> dict | None:
        """The attempt whose response produced the row's usage, or None.

        Attempts store ``"<group>/<model_id>"`` plus the status; the serving
        attempt is the LAST 2xx entry (the deployment whose response produced
        the row's usage and cost). Last, not first: a 200 whose body fails to
        decode is recorded "ok" and then retried, so a later attempt is the one
        that actually delivered. The model match must be a full path segment
        (boundary "/"), never a bare string suffix. Rows with no successful
        attempt (pure failures) fall back to the last attempt.

        ``match_tail=None`` skips the model test and returns the serving
        attempt whatever model it names — the rollup uses that to learn which
        model a row was served by.
        """
        if not attempts_json:
            return None
        try:
            attempts = orjson.loads(attempts_json)
        except Exception:  # noqa: BLE001 — malformed rows just don't match
            return None
        if not isinstance(attempts, list) or not attempts:
            return None
        entries = [a if isinstance(a, dict) else {}
                   for a in attempts]
        serving = next((a for a in reversed(entries)
                        if DBSink._is_2xx(a.get("status"))), entries[-1])
        if match_tail is None:
            return serving
        # Match on the model id the attempt recorded. The deployment string is
        # "<group>/<model_id>" and both halves may contain "/", so
        # `endswith("/" + tail)` cannot tell `stealth/ox-alpha` from
        # `vendor/ox-alpha` when the tail is the truncated last segment — the
        # collision that mispriced one model's history at another's rate
        # (round 65). The suffix rule survives only as a fallback for rows
        # logged before the field existed.
        recorded = serving.get("model_id")
        if isinstance(recorded, str) and recorded:
            # Mirror CostEngine._lookup in BOTH directions. A price registered
            # under any slash-tail of the served id applies to it (pricing
            # "claude-sonnet-4" matches a row served by
            # "anthropic/claude-sonnet-4"), AND a price registered under a
            # provider-prefixed key applies too — the gateway prices live
            # traffic with f"{provider_type}/{model_id}", so
            # "openrouter/anthropic/claude-sonnet-4" is a key the cost engine
            # honours and the repricer must not silently no-op on it (round 65
            # review, M1). Comparing whole remaining paths in both directions
            # keeps the collision closed: "vendor/ox-alpha" is not a tail of
            # "stealth/ox-alpha", nor the reverse.
            return serving if _shares_model_tail(match_tail, recorded) else None
        dep = serving.get("deployment", "")
        if not (isinstance(dep, str) and dep.endswith(f"/{match_tail}")):
            return None
        return serving

    async def prune_old_audit(self, retention_days: int) -> int:
        """Delete ``audit_logs`` rows older than *retention_days*.

        The audit trail was written on every admin mutation and NEVER
        pruned: ``grep "DELETE" db_sink.py`` returned exactly one statement,
        against ``request_logs``. The table therefore grew without bound on
        a busy console, and the sweeper that bounds ``request_logs`` never
        touched it (AUDIT #353).

        Unlike the request log there is nothing to roll up — an audit row
        is a point event with no aggregate to preserve — so the rows are
        simply deleted. The trail's value is in the recent window; an
        unbounded table is a disk leak, not a longer audit.

        ``retention_days <= 0`` means "keep everything" and is a no-op.
        """
        if retention_days <= 0:
            return 0
        cutoff = time.time() - retention_days * 86400
        async with self.engine.begin() as conn:
            res = await conn.execute(
                sa.text("DELETE FROM audit_logs WHERE ts < :cutoff"),
                {"cutoff": cutoff})
            deleted = res.rowcount or 0
        self.invalidate_cache()
        return int(deleted)

    async def enforce_audit_cap(self, max_rows: int) -> int:
        """Keep at most *max_rows* audit rows, dropping the oldest.

        The count-based counterpart of :meth:`prune_old_audit`: a busy
        console writes audit rows far faster than a day passes, so the age
        prune alone would not bound the table (AUDIT #353).

        ``max_rows <= 0`` means "no cap" and is a no-op.
        """
        if max_rows <= 0:
            return 0
        async with self.engine.begin() as conn:
            total = (await conn.execute(
                sa.text("SELECT COUNT(*) FROM audit_logs"))).scalar() or 0
            if total <= max_rows:
                return 0
            # The boundary is the oldest row we intend to KEEP — index
            # max_rows-1 in (ts DESC, id DESC) order, with the id
            # tiebreak so a group of rows sharing a timestamp is trimmed
            # exactly (the same shape as enforce_log_cap).
            row = (await conn.execute(sa.text(
                "SELECT ts, id FROM audit_logs ORDER BY ts DESC, id DESC "
                "LIMIT 1 OFFSET :off"), {"off": max_rows - 1})).first()
            if row is None:
                return 0
            cutoff_ts, cutoff_id = row[0], row[1]
            res = await conn.execute(
                sa.text("DELETE FROM audit_logs WHERE ts < :ts"
                        " OR (ts = :ts AND id <= :id)"),
                {"ts": cutoff_ts, "id": cutoff_id})
            deleted = res.rowcount or 0
        self.invalidate_cache()
        return int(deleted)

    async def audit_log_count(self) -> int:
        """The number of rows in ``audit_logs``.

        The sweep's own bookkeeping, and the assertion the retention test
        reads.
        """
        async with self.engine.connect() as conn:
            return int((await conn.execute(
                sa.text("SELECT COUNT(*) FROM audit_logs"))).scalar() or 0)

    async def write_audit(self, evt: LogEvent) -> None:
        async with self.engine.begin() as conn:
            await conn.execute(
                sa.text("INSERT INTO audit_logs (ts, actor, action, target, diff)"
                        " VALUES (:ts, :actor, :action, :target, :diff)"),
                {"ts": evt.ts, "actor": evt.actor, "action": evt.action,
                 "target": evt.target, "diff": orjson.dumps(evt.diff).decode()},
            )
        self.invalidate_cache()
        self.dirty = True

    async def read_audit(self, limit: int = 200) -> list[dict]:
        """Newest-first ``audit_logs`` rows shaped like ``public_dict(LogEvent)``.

        The audit trail's only reader. ``log_audit`` writes each admin mutation
        to this table AND to the audit SSE ring; without this accessor both
        copies accumulated unread (the ring is capped, the table grew forever).

        Same row shape and ordering contract as :meth:`read_requests` —
        ``ts DESC`` with an ``id DESC`` tiebreak, so several mutations in one
        second still come back deterministically. Keys match
        ``public_dict(LogEvent)`` (request-only fields at their empty defaults)
        plus ``diff``, which ``public_dict`` strips because it is noise on the
        request/proxy streams but is the entire payload of an audit row.

        ``Cache-Control: no-store`` on the response is the caller's job.
        """
        ckey = ("read_audit", int(limit))
        cached = self._cache_get(ckey)
        if cached is not None:
            return cached
        rows = await self._read_audit_uncached(limit)
        if rows:
            self._cache_put(ckey, rows)
        return rows

    async def _read_audit_uncached(self, limit: int) -> list[dict]:
        # `id` orders the result (a tiebreak for same-second mutations) but is
        # not part of the row contract: read_requests/public_dict expose no id,
        # so neither does this.
        cols = ("ts", "actor", "action", "target", "diff")
        async with self.engine.connect() as conn:
            result = (await conn.execute(sa.text(
                f"SELECT {', '.join(cols)} FROM audit_logs"
                " ORDER BY ts DESC, id DESC LIMIT :l"), {"l": int(limit)})).all()
        out: list[dict] = []
        for r in result:
            d = dict(zip(cols, r, strict=True))
            raw = d.pop("diff", None)
            try:
                diff = orjson.loads(raw) if raw else {}
            except orjson.JSONDecodeError:
                # A malformed diff must not hide the audit row itself.
                diff = {}
            d["stream"] = "audit"
            # Same key set as public_dict(LogEvent) so the admin UI can render
            # DB-backed and ring-backed entries with one code path.
            d.update({"request_id": "", "surface": "", "key_alias": "",
                      "key_id": "", "model_group": "", "provider": "",
                      "provider_key_label": "", "status": 200, "error_code": "",
                      "error_message": "",
                      "tok_in": 0, "tok_cached": 0, "tok_cache_creation": 0,
                      "tok_reasoning": 0, "tok_out": 0, "usage_estimated": False,
                      "tps": 0.0, "ttft_ms": 0.0, "latency_ms": 0.0, "cost": 0.0,
                      "was_stream": False, "cache_hit": False,
                      "cache_savings": 0.0, "response_cache_hit": False,
                      "attempts": [], "translation_warnings": [],
                      "request_body": None, "response_body": None,
                      "level": "info", "message": "", "diff": diff})
            out.append(d)
        return out

    async def read_requests(self, limit: int = 200,
                            key_ids: list[str] | None = None,
                            minutes: int = 0,
                            offset: int = 0) -> list[dict]:
        """Newest-first rows shaped like public_dict(LogEvent) so the admin UI
        can treat ring-backed and DB-backed entries identically.

        Ordered by ts DESC (id DESC tiebreak) so the result is deterministic by
        event time regardless of insertion order — the frontend renders this
        array directly without re-sorting.

        *minutes* is a lookback window ending at ``time.time()``.
        ``minutes == 0`` means all-time (no ts cutoff), matching
        :meth:`read_overview`. *offset* skips the first N rows of that same
        ordered set (paging).

        *key_ids* scoping semantics:
        - ``None`` → admin / unfiltered (all rows).
        - non-empty list → rows whose ``key_id`` is in the list (per-user).
        - empty list ``[]`` → this caller owns no keys → return [] with no
          DB query. (An empty list is NOT "no filter": it is the normal
          first-visit state for a user who signed up but generated no key,
          and treating it as unfiltered leaks every other user's rows.)
        """
        if key_ids is not None and not key_ids:
            return []
        # The window and offset are part of the cache identity: without them
        # a bounded read and an all-time read of the same (limit, key_ids)
        # collide and serve each other's rows (the classic bug in this file).
        ckey = ("read_requests", int(limit), tuple(key_ids) if key_ids else None,
                int(minutes), int(offset))
        cached = self._cache_get(ckey)
        if cached is not None:
            return cached
        result = await self._read_requests_uncached(limit, key_ids, minutes, offset)
        if result:
            self._cache_put(ckey, result)
        return result

    async def _read_requests_uncached(self, limit: int,
                                      key_ids: list[str] | None,
                                      minutes: int = 0,
                                      offset: int = 0) -> list[dict]:
        if key_ids is not None and not key_ids:
            return []
        cols = ", ".join(_COLS)
        params: dict = {"l": int(limit), "o": int(offset)}
        # Same cutoff convention as read_overview: minutes == 0 → no ts
        # predicate at all (all-time), otherwise ts >= time.time() - minutes*60.
        clauses: list[str] = []
        if minutes > 0:
            params["cutoff"] = time.time() - minutes * 60
            clauses.append("ts >= :cutoff")
        if key_ids:
            clauses.append("key_id IN :kids")
            params["kids"] = key_ids
        where = f"WHERE {' AND '.join(clauses)}" if clauses else ""
        stmt = sa.text(f"SELECT {cols} FROM request_logs {where}"
                       " ORDER BY ts DESC, id DESC LIMIT :l OFFSET :o")
        if key_ids:
            stmt = stmt.bindparams(sa.bindparam("kids", expanding=True))
        async with self.engine.connect() as conn:
            rows = (await conn.execute(stmt, params)).all()
        return [self._request_row(dict(zip(_COLS, r, strict=True)))
                for r in rows]

    async def read_request_by_id(
        self,
        request_id: str,
        key_ids: list[str] | None = None,
    ) -> dict | None:
        """Return the newest exact request-log row, optionally owner-scoped.

        ``key_ids is None`` is the administrator/unfiltered contract. An empty
        list means the caller owns no keys and must see no row, matching
        :meth:`read_requests`; a non-empty list restricts the lookup to those
        virtual-key ids.
        """
        if key_ids is not None and not key_ids:
            return None
        cols = ", ".join(_COLS)
        clauses = ["request_id = :request_id"]
        params: dict = {"request_id": request_id}
        if key_ids is not None:
            clauses.append("key_id IN :kids")
            params["kids"] = key_ids
        stmt = sa.text(
            f"SELECT {cols} FROM request_logs WHERE {' AND '.join(clauses)}"
            " ORDER BY ts DESC, id DESC LIMIT 1"
        )
        if key_ids is not None:
            stmt = stmt.bindparams(sa.bindparam("kids", expanding=True))
        async with self.engine.connect() as conn:
            row = (await conn.execute(stmt, params)).first()
        if row is None:
            return None
        result = self._request_row(dict(zip(_COLS, row, strict=True)))
        result["usage_estimated"] = bool(result["usage_estimated"])
        return result

    def _request_row(self, d: dict) -> dict:
        """Add public-log fields to one stored request row."""
        d["stream"] = "request"
        d["level"] = ""
        d["message"] = ""
        d["actor"] = ""
        d["action"] = ""
        d["target"] = ""
        d["diff"] = {}
        d["was_stream"] = bool(d["was_stream"])
        d["cache_hit"] = bool(d["cache_hit"])
        d["response_cache_hit"] = bool(d.get("response_cache_hit"))
        d["attempts"] = orjson.loads(d.get("attempts") or "[]")
        tw = d.get("translation_warnings")
        try:
            d["translation_warnings"] = orjson.loads(tw) if tw else []
        except (ValueError, TypeError):
            d["translation_warnings"] = []
        rb = d.get("request_body")
        d["request_body"] = orjson.loads(rb) if rb else None
        rsb = d.get("response_body")
        d["response_body"] = orjson.loads(rsb) if rsb else None
        return d

    async def read_overview(self, minutes: int,
                            key_ids: list[str] | None = None) -> dict:
        """DB-backed overview with the same dict shape as stats.overview().

        minutes == 0 means all-time (no ts cutoff).

        *key_ids* scoping semantics (see ``read_requests``):
        - ``None`` → admin / unfiltered.
        - non-empty list → aggregates restricted to those ``key_id``s.
        - empty list ``[]`` → caller owns no keys → return the zero-aggregate
          overview shape (the same dict this method returns when the matching
          row set is empty) with no DB query. Not "no filter": an empty list
          is the normal first-visit state for a user without a key, and
          treating it as unfiltered leaks every other user's aggregates.
        """
        now = time.time()
        if key_ids is not None and not key_ids:
            # Zero-row overview: same shape the aggregate below returns when
            # no rows match, so the frontend's empty state works unchanged.
            return {
                "window_minutes": minutes,
                "generated_at": now,
                "requests": 0,
                "errors": 0,
                "error_rate": 0.0,
                "requests_per_minute": 0.0,
                "tok_in": 0,
                "tok_cached": 0,
                "tok_cache_creation": 0,
                "tok_reasoning": 0,
                "tok_out": 0,
                "estimated_requests": 0,
                "cache_hits": 0,
                "cache_hit_rate": 0.0,
                "tps_avg": 0.0,
                "tps_p95": 0.0,
                "tps_sample_ratio": 0.0,
                "ttft_p95_ms": 0.0,
                "ttft_sample_ratio": 0.0,
                "latency_p95_ms": 0.0,
                "cost": 0.0,
                "cache_savings": 0.0,
            }
        ckey = ("read_overview", int(minutes), tuple(key_ids) if key_ids else None)
        cached = self._cache_get(ckey)
        if cached is not None:
            return cached
        result = await self._read_overview_uncached(minutes, key_ids)
        if result.get("requests"):
            self._cache_put(ckey, result)
        return result

    async def _read_overview_uncached(self, minutes: int,
                                      key_ids: list[str] | None) -> dict:
        now = time.time()
        cutoff = now - minutes * 60 if minutes > 0 else 0.0
        params: dict = {}
        if minutes > 0:
            params["cutoff"] = cutoff

        # key_id IN :kids clause — applied to the aggregate WHERE and to every
        # p95 sample subquery.  When key_ids is None/empty, no filtering.
        key_filter = bool(key_ids)
        if key_filter:
            params["kids"] = key_ids
        # For the aggregate, which may have no ts WHERE at all (all-time):
        if minutes > 0:
            where_clause = "WHERE ts >= :cutoff" + (" AND key_id IN :kids" if key_filter else "")
        else:
            where_clause = "WHERE key_id IN :kids" if key_filter else ""
        # For sample subqueries, which always begin "WHERE <col> > 0":
        key_and = " AND key_id IN :kids" if key_filter else ""

        async with self.engine.connect() as conn:
            agg_stmt = (sa.text(f"""
                SELECT COUNT(*) AS requests,
                       SUM(CASE WHEN status >= 400 OR error_code != '' THEN 1 ELSE 0 END) AS errors,
                       COALESCE(SUM(tok_in), 0) AS tok_in,
                       COALESCE(SUM(tok_cached), 0) AS tok_cached,
                       COALESCE(SUM(tok_cache_creation), 0) AS tok_cache_creation,
                       COALESCE(SUM(tok_reasoning), 0) AS tok_reasoning,
                       COALESCE(SUM(tok_out), 0) AS tok_out,
                       SUM(CASE WHEN usage_estimated = 1 THEN 1 ELSE 0 END) AS estimated_requests,
                       SUM(CASE WHEN cache_hit = 1 OR tok_cached > 0 THEN 1 ELSE 0 END) AS cache_hits,
                       SUM(CASE WHEN tps > 0 THEN 1 ELSE 0 END) AS tps_samples,
                       SUM(CASE WHEN ttft_ms > 0 THEN 1 ELSE 0 END) AS ttft_samples,
                       COALESCE(SUM(cost), 0) AS cost,
                       COALESCE(SUM(cache_savings), 0) AS cache_savings
                FROM request_logs
                {where_clause}
            """))
            if key_filter:
                agg_stmt = agg_stmt.bindparams(sa.bindparam("kids", expanding=True))
            row = (await conn.execute(agg_stmt, params)).one()

            requests = row.requests or 0
            errors = row.errors or 0
            cache_hits = row.cache_hits or 0
            # Exact count of rows carrying a TPS sample, over the same window
            # as `requests`. Deliberately NOT len(tps_values): that list is
            # capped at 5000 rows, so using it as the ratio's numerator would
            # saturate the ratio at 5000/requests and under-report coverage
            # precisely on the high-traffic gateways the field exists to
            # describe honestly.
            tps_samples_raw = row.tps_samples or 0
            ttft_samples_raw = row.ttft_samples or 0

            # Rows already rolled up and deleted must still count: without this
            # the dashboard would silently shrink every time the cap pruned.
            roll = await self._rollup_overview(conn, minutes, key_ids)
            requests += roll["requests"]
            errors += roll["errors"]
            cache_hits += roll["cache_hits"]

            # p95 from bounded sample (max 5000 rows) to avoid full-table scan.
            # Each sample subquery always has a WHERE (<col> > 0), so the
            # key_id filter is appended as another AND term.
            def _sample_stmt(col: str) -> str:
                where = f"WHERE {col} > 0"
                if minutes > 0:
                    where += " AND ts >= :cutoff"
                where += key_and
                return f"SELECT {col} FROM request_logs {where} ORDER BY id DESC LIMIT 5000"

            tps_stmt = sa.text(_sample_stmt("tps"))
            ttft_stmt = sa.text(_sample_stmt("ttft_ms"))
            lat_stmt = sa.text(_sample_stmt("latency_ms"))
            if key_filter:
                tps_stmt = tps_stmt.bindparams(sa.bindparam("kids", expanding=True))
                ttft_stmt = ttft_stmt.bindparams(sa.bindparam("kids", expanding=True))
                lat_stmt = lat_stmt.bindparams(sa.bindparam("kids", expanding=True))
            tps_rows = (await conn.execute(tps_stmt, params)).all()
            tps_values = [r[0] for r in tps_rows]
            ttft_rows = (await conn.execute(ttft_stmt, params)).all()
            ttft_values = [r[0] for r in ttft_rows]
            lat_rows = (await conn.execute(lat_stmt, params)).all()
            lat_values = [r[0] for r in lat_rows]

        minutes_norm = max(minutes, 1e-9)
        # Rolled-up buckets contribute their exact sample sum/count for the
        # mean, and their HISTOGRAM for the percentiles. Binning the raw
        # samples and adding the stored counts makes the union exact up to the
        # bin width; the previous weighted mean of two p95 scalars was not a
        # quantile at all (measured 45% under-report on a mixed window).
        roll_hist = roll.get("hist") or {}
        legacy = roll.get("legacy_p95") or {}

        def _pct(samples: list[float], series: str) -> float:
            """Percentile over raw *samples* unioned with a bucket's histogram.

            When the window has no histogram at all (a database whose rollups
            predate the column) fall back to the legacy scalar so the panel
            keeps a number; combine it with raw samples by taking the larger,
            the old behaviour.
            """
            h = roll_hist.get(series)
            if h:
                return merge_percentile(samples, h)
            if samples:
                return merge_percentile(samples, None)
            return legacy.get(series, 0.0)

        tps_sum = sum(tps_values) + roll["tps_sum"]
        tps_n = len(tps_values) + roll["tps_count"]
        # Rolled-up buckets keep the ttft distribution in the histogram; its
        # total count is the exact rolled-up sample count, so the ratio stays
        # honest after retention pruning without a new rollup column.
        ttft_samples_roll = sum((roll_hist.get("ttft_ms") or {}).values())
        return {
            "window_minutes": minutes,
            "generated_at": now,
            "requests": requests,
            "errors": errors,
            "error_rate": round(errors / requests, 4) if requests else 0.0,
            "requests_per_minute": round(requests / minutes_norm, 2) if minutes > 0 else 0.0,
            "tok_in": (row.tok_in or 0) + roll["tok_in"],
            "tok_cached": (row.tok_cached or 0) + roll["tok_cached"],
            "tok_cache_creation": (row.tok_cache_creation or 0) + roll["tok_cache_creation"],
            "tok_reasoning": (row.tok_reasoning or 0) + roll["tok_reasoning"],
            "tok_out": (row.tok_out or 0) + roll["tok_out"],
            "estimated_requests": (row.estimated_requests or 0) + roll["estimated_requests"],
            "cache_hits": cache_hits,
            "cache_hit_rate": round(cache_hits / requests, 4) if requests else 0.0,
            "tps_avg": round(tps_sum / tps_n, 2) if tps_n else 0.0,
            "tps_p95": round(_pct(tps_values, "tps"), 2),
            # Coverage of the tps_avg above: only streaming requests with a
            # measurable generation window carry a sample. The numerator is
            # the exact per-window count, not the size of the capped sample.
            "tps_sample_ratio": sample_ratio(
                tps_samples_raw + roll["tps_count"], requests),
            "ttft_p95_ms": round(_pct(ttft_values, "ttft_ms"), 1),
            "ttft_sample_ratio": sample_ratio(
                ttft_samples_raw + ttft_samples_roll, requests),
            "latency_p95_ms": round(_pct(lat_values, "latency_ms"), 1),
            "cost": round((row.cost or 0) + roll["cost"], 6),
            "cache_savings": round((row.cache_savings or 0) + roll["cache_savings"], 6),
        }

    async def _rollup_overview(self, conn, minutes: int,
                               key_ids: list[str] | None) -> dict:
        """Aggregate ``request_rollups`` over the same window as the raw read.

        Returns the additive totals plus ``hist``: the merged histogram per
        series, so the caller can bin its raw samples, add these counts and read
        the percentile off the union. A row written before the histogram
        existed contributes nothing here; the caller then falls back to the
        legacy scalar columns (see :meth:`_read_overview_uncached`).
        """
        params: dict = {}
        where = ""
        if minutes > 0:
            params["cutoff"] = time.time() - minutes * 60
            where = "WHERE bucket_ts >= :cutoff"
        if key_ids:
            params["kids"] = key_ids
            where += (" AND key_id IN :kids" if where else "WHERE key_id IN :kids")
        stmt = sa.text(f"""
            SELECT COALESCE(SUM(requests), 0) AS requests,
                   COALESCE(SUM(errors), 0) AS errors,
                   COALESCE(SUM(estimated_requests), 0) AS estimated_requests,
                   COALESCE(SUM(cache_hits), 0) AS cache_hits,
                   COALESCE(SUM(tok_in), 0) AS tok_in,
                   COALESCE(SUM(tok_cached), 0) AS tok_cached,
                   COALESCE(SUM(tok_cache_creation), 0) AS tok_cache_creation,
                   COALESCE(SUM(tok_reasoning), 0) AS tok_reasoning,
                   COALESCE(SUM(tok_out), 0) AS tok_out,
                   COALESCE(SUM(cost), 0) AS cost,
                   COALESCE(SUM(cache_savings), 0) AS cache_savings,
                   COALESCE(SUM(tps_sum), 0) AS tps_sum,
                   COALESCE(SUM(tps_count), 0) AS tps_count,
                   COALESCE(MAX(tps_p95), 0) AS legacy_tps_p95,
                   COALESCE(MAX(ttft_p95_ms), 0) AS legacy_ttft_p95,
                   COALESCE(MAX(latency_p95_ms), 0) AS legacy_latency_p95
            FROM request_rollups
            {where}
        """)
        if key_ids:
            stmt = stmt.bindparams(sa.bindparam("kids", expanding=True))
        agg = (await conn.execute(stmt, params)).one()

        # Merge every bucket's histogram by series. FILTER/WHERE keeps blank
        # rows out; SQLite has no aggregate for JSON, so the merge is in Python
        # over the (few) rows in the window.
        hstmt = sa.text(f"""
            SELECT p95_hist FROM request_rollups
            {where} AND p95_hist != ''
        """ if where else """
            SELECT p95_hist FROM request_rollups WHERE p95_hist != ''
        """)
        if key_ids:
            hstmt = hstmt.bindparams(sa.bindparam("kids", expanding=True))
        hist: dict[str, dict[int, int]] = {}
        for r in (await conn.execute(hstmt, params)).all():
            for name, h in _decode_hists(r[0]).items():
                hist[name] = hist_mod.merge(hist.get(name, {}), h)

        return {
            "requests": agg.requests or 0, "errors": agg.errors or 0,
            "estimated_requests": agg.estimated_requests or 0,
            "cache_hits": agg.cache_hits or 0,
            "tok_in": agg.tok_in or 0, "tok_cached": agg.tok_cached or 0,
            "tok_cache_creation": agg.tok_cache_creation or 0,
            "tok_reasoning": agg.tok_reasoning or 0, "tok_out": agg.tok_out or 0,
            "cost": agg.cost or 0, "cache_savings": agg.cache_savings or 0,
            "tps_sum": agg.tps_sum or 0, "tps_count": agg.tps_count or 0,
            "hist": hist,
            # Fallbacks for rows written before ``p95_hist`` existed: a window
            # whose buckets are all legacy still reports a percentile (the max
            # of the bucket p95s, the old behaviour) instead of snapping to 0.
            "legacy_p95": {
                "tps": agg.legacy_tps_p95 or 0.0,
                "ttft_ms": agg.legacy_ttft_p95 or 0.0,
                "latency_ms": agg.legacy_latency_p95 or 0.0,
            },
        }

    async def read_key_usage(self, hours: int,
                             key_ids: list[str] | None = None) -> dict:
        """Hourly per-key spend and request counts over the last *hours*.

        Returns ``{"bucket_seconds": 3600, "start": t0, "buckets": n,
        "keys": {key_id: {"cost": [...], "requests": [...]}}}`` with every
        series exactly ``n`` long (oldest first). Raw rows and hourly rollups
        are both read so history survives pruning. ``key_ids`` restricts the
        result (non-admin callers); an empty list yields no keys.
        """
        bs = 3600
        hours = max(1, min(int(hours), 24 * 30))
        now = time.time()
        start = (int(now // bs) - (hours - 1)) * bs
        out: dict = {"bucket_seconds": bs, "start": start, "buckets": hours, "keys": {}}
        if key_ids is not None and not key_ids:
            return out
        params: dict = {"cutoff": float(start), "bs": bs}
        kf = ""
        if key_ids is not None:
            params["kids"] = key_ids
            kf = " AND key_id IN :kids"
        raw_sql = ("SELECT key_id, FLOOR(ts / :bs) * :bs AS b, SUM(cost) AS c, COUNT(*) AS r "
                   "FROM request_logs WHERE ts >= :cutoff AND key_id != ''" + kf +
                   " GROUP BY key_id, b")
        roll_sql = ("SELECT key_id, FLOOR(bucket_ts / :bs) * :bs AS b, SUM(cost) AS c, SUM(requests) AS r "
                    "FROM request_rollups WHERE bucket_ts >= :cutoff AND key_id != ''" + kf +
                    " GROUP BY key_id, b")
        keys: dict = out["keys"]
        async with self.engine.connect() as conn:
            for sql in (raw_sql, roll_sql):
                stmt = sa.text(sql)
                if key_ids is not None:
                    stmt = stmt.bindparams(sa.bindparam("kids", expanding=True))
                for kid, b, c, r in (await conn.execute(stmt, params)).all():
                    i = int((float(b) - start) // bs)
                    if not 0 <= i < hours:
                        continue
                    s = keys.setdefault(kid, {"cost": [0.0] * hours, "requests": [0] * hours})
                    s["cost"][i] += float(c or 0)
                    s["requests"][i] += int(r or 0)
        return out

    async def read_timeseries(self, bucket_seconds: int, metric: str,
                              minutes: int, key_ids: list[str] | None = None) -> dict:
        """DB-backed timeseries with the same dict shape as stats.timeseries().

        minutes == 0 means all-time (no ts cutoff).
        For metric="tps", tps_p95 is approximated as max(tps) in the bucket,
        and sample_ratio is exact per bucket.

        Note on the rollup half of the window: raw rows are filtered by
        ``ts >= cutoff`` exactly, but a rollup row is included or excluded
        wholesale by its hour-start ``bucket_ts``, so on a cutoff that falls
        mid-hour the coverage figure can describe a slightly different span
        than the raw rows beside it. It never breaks the ``<= 1.0`` bound —
        numerator and denominator come from the same row — and the same
        imprecision already applies to the token sums.

        *key_ids* scoping semantics (see ``read_requests``):
        - ``None`` → admin / unfiltered.
        - non-empty list → buckets restricted to those ``key_id``s.
        - empty list ``[]`` → caller owns no keys → return the empty-buckets
          shape (the same dict this method returns when no rows match) with
          no DB query. Not "no filter": an empty list is the normal first-visit
          state for a user without a key, and treating it as unfiltered leaks
          every other user's timeseries buckets.
        """
        if metric not in VALID_METRICS:
            msg = f"unsupported metric {metric!r}"
            raise ValueError(msg)
        if key_ids is not None and not key_ids:
            # Zero-row timeseries: match the bucket loop below exactly. A
            # bounded window (minutes > 0) always zero-fills the fixed grid,
            # so it must do so here too — returning [] while the no-rows path
            # returns n_buckets broke the shape contract for the first-visit
            # state (AUDIT #86).
            return self._read_timeseries_empty(bucket_seconds, metric, minutes)
        ckey = ("read_timeseries", int(bucket_seconds), metric, int(minutes),
                tuple(key_ids) if key_ids else None)
        cached = self._cache_get(ckey)
        if cached is not None:
            return cached
        result = await self._read_timeseries_uncached(bucket_seconds, metric,
                                                       minutes, key_ids)
        if result.get("buckets"):
            self._cache_put(ckey, result)
        return result

    @staticmethod
    def _read_timeseries_empty(bucket_seconds: int, metric: str,
                               minutes: int) -> dict:
        """Zero-row timeseries with the same bucket grid as the DB path.

        Mirrors the zero-fill logic in :meth:`_read_timeseries_uncached` so a
        caller with no key scope (``key_ids=[]``) sees the same bucket count as
        the all-admin path with no matching rows (AUDIT #86).
        """
        n_fill = max(1, minutes * 60 // bucket_seconds) if minutes > 0 else 0
        bucket_start = int(time.time() // bucket_seconds) * bucket_seconds
        if minutes > 0:
            bucket_start = bucket_start - (n_fill - 1) * bucket_seconds
        if metric == "tokens":
            buckets = [
                {"t": bucket_start + i * bucket_seconds, "tok_in": 0,
                 "tok_cached": 0, "tok_cache_creation": 0,
                 "tok_reasoning": 0, "tok_out": 0}
                for i in range(n_fill)
            ]
        else:
            buckets = [
                {"t": bucket_start + i * bucket_seconds,
                 "tps_avg": 0.0, "tps_p95": 0.0, "tps_sample_ratio": 0.0}
                for i in range(n_fill)
            ]
        return {"bucket_seconds": bucket_seconds, "metric": metric, "buckets": buckets}

    async def _read_timeseries_uncached(self, bucket_seconds: int, metric: str,
                                        minutes: int,
                                        key_ids: list[str] | None) -> dict:
        now = time.time()
        params: dict = {}
        where_ts = ""
        if minutes > 0:
            cutoff = now - minutes * 60
            params["cutoff"] = cutoff
            where_ts = "WHERE ts >= :cutoff"

        # key_id IN :kids clause appended to the bucket aggregate.  When
        # key_ids is None/empty, no filtering.
        key_filter = bool(key_ids)
        if key_filter:
            params["kids"] = key_ids
            if where_ts:
                where_ts += " AND key_id IN :kids"
            else:
                where_ts = "WHERE key_id IN :kids"

        # bucket_start aligns the in-memory n_buckets grid; the SQL bucket
        # boundary is computed from each event's own ts using FLOOR() which
        # truncates toward negative infinity (correct for all ts values).
        bucket_start = int(now // bucket_seconds) * bucket_seconds
        if minutes > 0:
            n_buckets = max(1, minutes * 60 // bucket_seconds)
            bucket_start = bucket_start - (n_buckets - 1) * bucket_seconds

        async with self.engine.connect() as conn:
            ts_stmt = (sa.text(f"""
                SELECT FLOOR(ts / :bs) * :bs AS bucket_t,
                       SUM(tok_in) AS tok_in,
                       SUM(tok_cached) AS tok_cached,
                       SUM(tok_cache_creation) AS tok_cache_creation,
                       SUM(tok_reasoning) AS tok_reasoning,
                       SUM(tok_out) AS tok_out,
                       SUM(CASE WHEN tps > 0 THEN tps ELSE 0 END) AS tps_sum,
                       COUNT(CASE WHEN tps > 0 THEN 1 END) AS tps_count,
                       MAX(CASE WHEN tps > 0 THEN tps ELSE 0 END) AS tps_max,
                       COUNT(*) AS req_count
                FROM request_logs
                {where_ts}
                GROUP BY bucket_t
                ORDER BY bucket_t
            """))
            if key_filter:
                ts_stmt = ts_stmt.bindparams(sa.bindparam("kids", expanding=True))
            rows = (await conn.execute(ts_stmt, {**params, "bs": bucket_seconds})).all()

            # Rolled-up buckets cover rows the cap already deleted. Re-bucket
            # them onto the same grid so a chart over a long window keeps its
            # history instead of collapsing to whatever raw rows survived.
            # Rollup rows are hourly; on a finer grid (bucket_seconds < 3600)
            # an hour lands in the bucket its start falls in, so the series
            # total stays exact while the sub-hour placement is approximate.
            roll_where = ""
            if minutes > 0:
                roll_where = "WHERE bucket_ts >= :cutoff"
            if key_filter:
                roll_where += (" AND key_id IN :kids" if roll_where
                               else "WHERE key_id IN :kids")
            roll_stmt = sa.text(f"""
                SELECT FLOOR(bucket_ts / :bs) * :bs AS bucket_t,
                       SUM(tok_in) AS tok_in,
                       SUM(tok_cached) AS tok_cached,
                       SUM(tok_cache_creation) AS tok_cache_creation,
                       SUM(tok_reasoning) AS tok_reasoning,
                       SUM(tok_out) AS tok_out,
                       SUM(tps_sum) AS tps_sum,
                       SUM(tps_count) AS tps_count,
                       MAX(tps_p95) AS tps_max,
                       SUM(requests) AS req_count
                FROM request_rollups
                {roll_where}
                GROUP BY bucket_t
                ORDER BY bucket_t
            """)
            if key_filter:
                roll_stmt = roll_stmt.bindparams(sa.bindparam("kids", expanding=True))
            roll_rows = (await conn.execute(
                roll_stmt, {**params, "bs": bucket_seconds})).all()

        # GROUP BY skips empty buckets; zero-fill to a dense array so the
        # chart has no gaps (matching the in-memory stats.timeseries() shape).
        # Bounded windows (minutes > 0) always zero-fill the fixed grid — even
        # with zero rows — so the shape contract (exactly n_buckets buckets)
        # holds right after a restart when the DB path serves small windows.
        #
        # Rolled-up rows are summed into the same buckets as the raw ones, so
        # a chart spanning both regions (recent raw + older rolled up) shows
        # the true total rather than only the surviving raw rows.
        by_t: dict[int, object] = {int(r.bucket_t): r for r in rows}
        for rr in roll_rows:
            t = int(rr.bucket_t)
            raw = by_t.get(t)
            if raw is None:
                by_t[t] = rr
                continue
            by_t[t] = _BucketSum(raw, rr)
        if minutes > 0:
            first_t = bucket_start
            n_fill = n_buckets
        elif by_t:
            # All-time: span the oldest..newest populated buckets.
            first_t = min(by_t)
            n_fill = (max(by_t) - first_t) // bucket_seconds + 1
        else:
            n_fill = 0
        if n_fill > 0:
            # A populated bucket can sit BELOW the grid's first slot: the raw
            # and rollup selects admit every row past ``ts >= cutoff``, which on
            # a cutoff falling mid-bucket starts before the bucket-aligned grid.
            # Emitting those verbatim answered with ``n_buckets + 1`` entries —
            # one more than the fixed grid the shape contract promises and one
            # more than the ring backend returns for the same request (AUDIT
            # #397). Fold them into the first grid slot rather than dropping
            # them: they are real traffic that ``overview`` counts, so
            # discarding them would trade a shape bug for an accounting one.
            last_t = first_t + (n_fill - 1) * bucket_seconds
            for t in [t for t in by_t if t < first_t]:
                _merge_bucket(by_t, first_t, t)
            for t in [t for t in by_t if t > last_t]:
                _merge_bucket(by_t, last_t, t)
        for i in range(n_fill):
            t = first_t + i * bucket_seconds
            if t not in by_t:
                by_t[t] = None  # placeholder for a zero-valued bucket

        if metric == "tokens":
            buckets = [
                {"t": t, "tok_in": getattr(r, "tok_in", 0) or 0,
                 "tok_cached": getattr(r, "tok_cached", 0) or 0,
                 "tok_cache_creation": getattr(r, "tok_cache_creation", 0) or 0,
                 "tok_reasoning": getattr(r, "tok_reasoning", 0) or 0,
                 "tok_out": getattr(r, "tok_out", 0) or 0}
                for t, r in sorted(by_t.items())
            ]
        else:
            buckets = [
                {"t": t,
                 "tps_avg": round(r.tps_sum / r.tps_count, 2) if r and r.tps_count else 0.0,
                 "tps_p95": round(r.tps_max or 0.0, 2) if r else 0.0,
                 "tps_sample_ratio": sample_ratio(
                     r.tps_count or 0, r.req_count or 0) if r else 0.0}
                for t, r in sorted(by_t.items())
            ]
        return {"bucket_seconds": bucket_seconds, "metric": metric, "buckets": buckets}
