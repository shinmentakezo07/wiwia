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
| `wiwi-providers` | `wiwi/providers/` — 12 provider types + registry |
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
(9 HTTP + the realtime WebSocket endpoint), 57 `/admin`, 5 `/auth`,
`/public/models`, `/health` and `/cline/oauth/callback` = 75 routes. The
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

The `rust` CI job is not on `main` yet; run these three gates locally before shipping.

## Port status and known gaps versus the Python

* **Cline OAuth** — complete: paste-code `connect` runs the offline code
  exchange, `auto-connect` mints a single-use redirect session and returns
  Cline's `auth_url`, the browser returns to `/cline/oauth/callback`, and
  `refresh`/`disconnect` share the auto-refresh worker. Hermes OAuth is
  complete (device code → poll → refresh → disconnect) on top of
  `wiwi_providers::hermes_oauth`.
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
  logging, and lifetime counters in `/admin/cache/stats`. The **semantic cache**
  (`cache_settings.semantic_enabled`) is parsed but not ported: startup logs a
  warning and it stays off.
* **Prompt-prefix affinity** (`router_settings.prefix_affinity`) pins the
  cumulative longest-prefix chain (base system+tools, then each message) via
  `PrefixAffinityIndex`, looked up longest-prefix first after health/cap/lane
  filters and pinned only on successful attempts.
* **Observational state machines** (`wiwi-core/src/state_machines.rs`)
  mirror `wiwi/state_machines.py`: all nine declarations, `explain`/`snapshot_all`
  and the derived state helpers. `ResponseStore` fires `RESPONSE` on put,
  read-expiry and delete, honours `store_responses` / `response_store_ttl_s`,
  and lets the master key read/delete any key's stored response.
* **Backup** exports/imports providers, keys, deployments, aliases, settings,
  prices, users, vkeys, logs and audit. `rollups` and `responses` sections are
  not yet carried.
* **Redis** rate limiting uses the configured `redis_url` / `REDIS_URL`
  (caps shared across workers) and degrades to the in-memory windows
  with a bounded connect timeout and short failure cooldown when Redis is
  unreachable — the Python fallback behaviour.
* The stub crate `wiwi/` at the repo root is unused: the workspace manifest is
  fixed and does not include it. The real binary lives in `wiwi-server`
  (`src/main.rs`).
