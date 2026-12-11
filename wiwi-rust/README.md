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

`crates/wiwi-server/src/route_inventory.rs` is the binding route truth: 9 `/v1`,
55 `/admin`, 5 `/auth`, `/public/models`, `/health` = 71 routes. The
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

CI runs the same three gates on every push (`rust` job in `.github/workflows/ci.yml`).

## Known gaps versus the Python

* **Cline OAuth** — the Rust side has no `cline_oauth` module yet, so
  `/admin/cline/oauth/connect` accepts the access/refresh tokens the operator
  obtained from Cline's hosted sign-in instead of running the browser
  code-exchange. `/admin/cline/oauth/login-url` returns the configured
  (`WIWI_CLINE_LOGIN_URL`) or default sign-in URL. Hermes OAuth is complete
  (device code → poll → refresh → disconnect) on top of
  `wiwi_providers::hermes_oauth`.
* **`/v1/realtime`** WebSocket is not registered (it is not part of the
  dashboard's route inventory).
* **Backup** exports/imports providers, keys, deployments, aliases, settings,
  prices, users, vkeys, logs and audit. `rollups` and `responses` sections are
  not yet carried.
* **Redis** rate limiting degrades to the in-memory windows (the configured
  Redis is not dialled yet); the Python behaviour on an unreachable Redis is
  the same fallback.
* The stub crate `wiwi/` at the repo root is unused: the workspace manifest is
  fixed and does not include it. The real binary lives in `wiwi-server`
  (`src/main.rs`).
