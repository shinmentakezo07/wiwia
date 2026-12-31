# wiwi-rust

Rust port of the `wiwi/` Python gateway: same routes, same dialect request and
response shapes, same SSE streaming contract, same admin/auth API. The React
admin SPA in `web/` is **not** ported — the Rust server serves the built assets
from `wiwi/server/static` with SPA history fallback, exactly as the Python does.

## Layout

| Crate | Python counterpart |
|---|---|
| `wiwi-ir` | `wiwi/ir/` — canonical IR |
| `wiwi-context` | `wiwi/core/context.py` |
| `wiwi-recovery` | `wiwi/core/recovery.py` |
| `wiwi-streaming` | `wiwi/streaming/` — deltas, SSE, journals, resume |
| `wiwi-wire` | `wiwi/wire/` — inbound codecs + encoders |
| `wiwi-providers` | `wiwi/providers/` — 11 provider types + registry |
| `wiwi-router` | `wiwi/router/` — WRR, cooldowns, retries, deployment lanes |
| `wiwi-core` | `wiwi/core/gateway.py` — execution engine, pricing, log events |
| `wiwi-auth` | `wiwi/auth/` — virtual keys, users, sessions, spend buffer |
| `wiwi-cost` | `wiwi/cost/pricing.py` |
| `wiwi-cache` | `wiwi/cache/` |
| `wiwi-ratelimit` | `wiwi/ratelimit/` |
| `wiwi-logging` | `wiwi/logging_core/` |
| `wiwi-config` | `wiwi/config.py` |
| `wiwi-server` | `wiwi/server/` + `wiwi/main.py` (binary `wiwi`) |

`crates/wiwi-server/src/route_inventory.rs` is the binding route truth: 10 `/v1`
(9 HTTP + the realtime WebSocket endpoint), 47 `/admin`, 5 `/auth`,
`/public/models` and `/health` = 64 routes. The
`tests/route_parity.rs` integration test drives every one of them through the
real axum app.

## Run

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo run -p wiwi-server --bin wiwi -- --config wiwi.yaml        # 0.0.0.0:4000
DATABASE_URL=postgres://... cargo run -p wiwi-server --bin wiwi -- --config wiwi.yaml
```

Config precedence matches the Python: `--config` > `WIWI_CONFIG` (inline YAML) >
`wiwi.yaml`; `.env` is loaded first and never overrides a real environment
variable. `WIWI_MASTER_KEY` is required (the server refuses to start without a
session secret).

`DATABASE_URL` takes the string a managed provider prints, verbatim — Neon's
`postgresql://…?sslmode=require&channel_binding=require`, including its
`-pooler` host (sqlx's statement cache is disabled there, because PgBouncer
cannot honour it). SQLite stays the default. The Postgres arm needs a server, so
its coverage is opt-in:

```bash
WIWI_TEST_PG_URL=postgres://user:pass@host/db \
  cargo test -p wiwi-auth -p wiwi-logging --test pg_int_widths
```

## Gate

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --no-fail-fast
```

These three gates run in CI (the `rust` job in `.github/workflows/ci.yml`); run them
locally too before shipping — CI is a backstop, not a substitute.

## Benchmarks

```bash
cargo bench -p wiwi-streaming -p wiwi-wire
```

Criterion twin of the Python hot-path suite (`tests/bench/test_hot_paths.py`):
`parse_partial`, `sse_frame`, `split_sse_lines` in `wiwi-streaming`, plus the
Chat `decode_request` in `wiwi-wire`. Not part of the gate — run it when
touching the hot paths.

## Port status and known gaps versus the Python

* **Wire-codec drop logging (UPDATE.md Round 238 twin, AUDIT #807)** —
  complete: every silent decode drop in the Chat, Anthropic and Responses
  codecs emits a `tracing::debug!`/`warn!` carrying the same snake_case event
  name and fields as the Python structlog arms (`block_type`/`reason`/
  `format_type`/`item_type`); sites Python leaves silent stay silent, and the
  Completions codec remains loud on both sides. Pinned by per-codec capture
  tests — `src/test_capture.rs` is the `structlog.testing.capture_logs`
  twin.
* **Property-based round-trip tests (hypothesis twin)** — complete: the
  Python `tests/test_property_roundtrip.py` invariants are ported to
  proptest — `wiwi-wire/tests/prop_stream.rs` (property 6: stream-encoder
  SSE legality) and `wiwi-providers/tests/prop_roundtrip.rs` (properties
  1-5 and 7: text survives OpenAI/Anthropic encode→decode round-trips, no
  `content: null` without `tool_calls`, OpenRouter's reasoning dialect and
  `max_completion_tokens`, and a builtin tool never degrades to a
  `function` entry on any provider surface).
* **Hermes OAuth** — complete (device code → poll → refresh → disconnect) on
  top of `wiwi_providers::hermes_oauth`.
* **`/v1/realtime`** WebSocket relay is complete: full admission before the
  101 upgrade, bidirectional byte-faithful relay via the adapter's
  `realtime_url()`, peak-usage session billing, and `realtime_usage_missing`
  surfaced on `/health` and `/metrics`.
* **Response cache and singleflight** are wired for non-streaming requests
  (`cache_settings.enabled`, `wiwi_settings.singleflight_enabled`): exact-match
  lookup with key/surface/group scoping and the bypass header, id rebasing,
  `response_cache_hit` accounting, reservation refund on hits, storage only
  after the budget decision, SWR stale-while-revalidate with single background
  refresh, XFetch early revalidation, tag/model/all invalidation with audit
  logging, and lifetime counters in `/admin/cache/stats`. The opt-in **semantic
  cache** (`cache_settings.semantic_enabled`, requiring an OpenAI-compatible
  `/embeddings` endpoint's `base_url`/`api_key`/`model` plus `enabled: true`) is
  ported: key/namespace-scoped paraphrase lookup serves `x-wiwi-cache: SEMANTIC`,
  stores new fill vectors under the exact cache key, clears its vector index on
  invalidate, reports in `/admin/cache/stats` and `/metrics`, and is skipped by
  the bypass header.
* **Cross-language conformance fixtures** (`scripts/gen_ir_conformance.py`,
  `scripts/gen_wire_conformance.py` → `tests/fixtures/*_conformance.json`): the
  Python implementation is the source of truth; both suites assert against the
  same golden vectors. The IR fixture pins `wiwi-ir` vs `wiwi/ir/`; the wire
  fixture pins `wiwi-wire` vs `wiwi/wire/` (decode, encode_response, error_body,
  SSE stream encoding across all four dialects) and `wiwi-providers` vs
  `wiwi/providers/` (`encode_request` for every provider type). Regenerate and
  run `--check` after changing either implementation.
* **Prompt-prefix affinity** (`router_settings.prefix_affinity`) pins the
  cumulative longest-prefix chain (base system+tools, then each message) via
  `PrefixAffinityIndex`, looked up longest-prefix first after health/cap/lane
  filters and pinned only on successful attempts.
* **Observational state machines** (`wiwi-core/src/state_machines.rs`)
  mirror `wiwi/state_machines.py`: all nine declarations, `explain`/`snapshot_all`
  and the derived state helpers. `ResponseStore` fires `RESPONSE` on put,
  read-expiry and delete, honours `store_responses` / `response_store_ttl_s`,
  and lets the master key read/delete any key's stored response.
* **Backup** exports/imports all 12 Python sections: providers, keys,
  deployments, aliases, settings, prices, users, vkeys, logs, rollups, audit and
  responses. Bulk sections (`logs`, `rollups`, `audit`, `responses`) are
  excluded from the default export (opt in with `?sections=...`), matching
  Python. `ResponseStore` TTL expiry is enforced on read and by the background
  sweeper (`response_store_sweep_interval_s`, 0 disables); `/health` and
  `/metrics` expose the cache backend and semantic cache status.
* **Redis** rate limiting uses the configured `redis_url` / `REDIS_URL`
  (caps shared across workers) and degrades to the in-memory windows
  with a bounded connect timeout and short failure cooldown when Redis is
  unreachable — the Python fallback behaviour.
* `ResponseStore` TTL expiry is enforced on read and by the background
  sweeper (`response_store_sweep_interval_s`, 0 disables). Sweeps skip SQL
  until either the oldest pending write's TTL or the per-TTL maintenance
  threshold is due, keeping an idle scale-to-zero Postgres asleep.
* **OTLP tracing** (`wiwi-core/src/telemetry.rs`, `telemetry:` settings) exports
  natively over OTLP/HTTP protobuf (`application/x-protobuf`) on a bounded
  background thread — no `[otel]` extra needed. Implements Python's
  `Tracer` (`configure`, `open`/`close`/`span`, `extract`,
  `propagation_headers`, `trace_id_of`, `force_flush`, `shutdown`) with
  `ParentBased(TraceIdRatioBased)` sampling, strict W3C `traceparent`/`tracestate`
  extract/inject, root span `wiwi.request` (server) + per-attempt `wiwi.upstream`
  (client) + `wiwi.retrieve`/`wiwi.persist` spans, `traceparent` injection on
  outbound provider requests, and `x-wiwi-trace-id` on responses when tracing
  is enabled.
* **Stream journal replay** on live `/v1/*` routes honours `x-wiwi-stream-id`
  plus `Last-Event-ID` with key-owner checks, durable owner records before
  first data frame, and monotonic per-frame `id:` tagging.
* **CLI precedence** (`wiwi-server/src/main.rs`) matches `wiwi/main.py`:
  `--config`/`-c` > `WIWI_CONFIG` > `wiwi.yaml`; `--host` > `wiwi_settings.host`;
  `--port` > `PORT` env (`_platform_port` range-checked) > `wiwi_settings.port`;
  `--reload` runs a supervised child restarted on `*.py` changes under
  `--reload-dir` (repeatable, default `wiwi`). Startup fails closed with
  `RuntimeError`-equivalent exit 1 when neither `WIWI_SESSION_SECRET` nor
  `master_key` is set (`create_app`/startup session-secret guard).
* **Background lifespan workers** started by `src/main.rs` and stopped on
  graceful shutdown mirror Python's `lifespan`/`init_db`:
  - `HermesAutoRefresh` (started via `start_oauth_refreshers` and wired to the
    gateway's on-demand 401 refresh hook, sharing locks and circuits so
    single-use grants aren't reused).
  - `OpencodeVersionRefresh` npm fingerprint worker.
  - `LogRetention` periodic `request_logs`/`audit_logs` rollup+prune into
    `request_rollups` under the cross-process sweep lock (`log_retention_days`,
    `log_max_rows`, `log_prune_interval_s`).
  - `SpendBuffer` batched spend settlement under
    `wiwi_settings.spend_batching_enabled` with live `spend_flush_failures`.
  - Stream journal startup sweep + writability probe + TTL loop.
  - `HealthHealer` (`src/healer.rs`) under `healer.enabled` (off by default):
    probes cooling/invalid keys and cooled deployments with 1-token requests
    and restores them into probation.
* Prometheus metrics are served on `router_settings.prometheus_path` (admin
  auth required; plain-text 404 when `prometheus_enabled` is false).
* The unused stub crate directory `wiwi-rust/wiwi/` is not in the workspace
  manifest. The real binary is `wiwi-server` (`src/main.rs`).
