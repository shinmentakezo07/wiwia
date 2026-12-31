# Rust port — migration record

One document for the `wiwi/` → `wiwi-rust/` port: what was migrated, how much,
what is missing, what it cost, and the order I would finish it in. Numbers here
are measured from the tree (production code = blank lines, `#`/`//` comments and
docstrings stripped), not estimates.

Status: **shipped.** Of the five gaps §5 listed when the port landed, items 2–5
(backup `rollups`/`responses`, Redis rate limiting, `/v1/realtime`)
were closed by the 2026-12-25→27 parity batches (AUDIT #728–#799); item 1 — Rust
test depth versus the Python regression corpus — remains open, with cross-language
conformance gates now covering the IR, the wire codecs and the provider request
encoders (`scripts/gen_ir_conformance.py`, `scripts/gen_wire_conformance.py`).
At port time: `cargo check --workspace --all-targets` clean, `cargo test
--workspace --no-fail-fast` → **734 passed, 0 failed**.

---

## 1. Headline

| | Python `wiwi/` | Rust `wiwi-rust/crates/` |
|---|---:|---:|
| Source files | 108 `.py` | 96 `.rs` across 15 crates |
| Raw lines | 44,110 | 57,747 |
| **Production code lines** | **24,045** | **33,462** |
| Test code lines | 51,602 (`tests/`) | 13,311 (inline `#[cfg(test)]` + `tests/route_parity.rs`) |
| Test functions | 3,316 (4,303 collected) | 734 (all green) |

Production code is **1.39×** the Python. That is the cost of a statically typed
target: explicit enums/structs where Python passes `Any`, `Result` on every
fallible call, owned clones where Python shares references. Module boundaries are
1:1 — no logic was duplicated or invented.

Feature parity for anything a client can call is measured, not estimated:
**64/64 routes**, **11/11 provider types**, **6/6 inbound surfaces**, verified
live against a SQLite DB and a mock upstream. The remaining ~5% is §6.

---

## 2. Crate map

| Python package | Code lines | Rust crate | Prod lines | Notes |
|---|---:|---|---:|---|
| `providers/` | 5,279 | `wiwi-providers` | 7,742 | 11 types, `registry`, OAuth (Hermes), version probes |
| `wire/` | 2,244 | `wiwi-wire` | 4,198 | chat, responses, messages, legacy completions, count_tokens |
| `server/` | 7,552 | `wiwi-server` | 6,440 | app factory, 64 routes, stores, metrics, SPA, CLI |
| `core/` | 2,224 | `wiwi-core` + `wiwi-context` + `wiwi-recovery` | 2,175 + 195 + 192 | gateway, execution engine, pricing, log events |
| `logging_core/` | 1,436 | `wiwi-logging` | 3,134 | rings, DDL, histograms, rollups, retention, audit |
| `streaming/` | 1,388 | `wiwi-streaming` | 2,309 | deltas, SSE, tape, journal, resume, coalesce |
| `router/` | 1,093 | `wiwi-router` | 2,140 | WRR, cooldowns, lanes, retries, failover |
| `auth/` | 842 | `wiwi-auth` | 1,942 | virtual keys, users, sessions, spend buffer |
| `config.py` | 802 | `wiwi-config` | 1,079 | YAML loader, interpolation, validators |
| `ir/` | 408 | `wiwi-ir` | 773 | canonical IR, translation helpers |
| `ratelimit/` | 319 | `wiwi-ratelimit` | 317 | memory + Redis backends complete |
| `cache/` | 307 | `wiwi-cache` | 576 | response cache, Redis variant, singleflight |
| `cost/` | 151 | `wiwi-cost` | 250 | pricing table + token estimators |

Supporting artifacts: `wiwi-rust/README.md` (layout + gaps), `wiwi-rust/.gitignore`,
`crates/wiwi-server/src/route_inventory.rs` (binding 64-route truth),
`crates/wiwi-server/tests/route_parity.rs` (drives every route through the app),
`tests/fixtures/{ir,wire}_conformance.json` (cross-language golden vectors, written
by `scripts/gen_{ir,wire}_conformance.py`).

---

## 3. Design decisions that carried over

The Python architecture is a hub-and-spoke translation pipeline; every seam was
kept, so a reader can move between the two trees by file name.

* **One IR, no pairwise converters.** `wire/*` decodes the caller's dialect into
  `wiwi_ir::Request`; an adapter encodes it for the provider; the inbound encoder
  re-encodes the result. Adding a surface is one module; adding a provider is one
  adapter + one `registry` branch.
* **Adapters are per-request in the hot path.** `fresh_adapter(type)` mirrors
  `fresh_adapter` — adapters hold decode state across awaits.
* **The router's admission point stays synchronous**, like Python's
  check-and-reserve: mutable state behind `std::sync::Mutex`, and a deployment
  identity that is a stable `u64` instead of Python's `id()`.
* **Streaming fan-out.** Python runs one pump per attempt with its own context
  and folds usage back on resume. Rust does the same with `ctx.fork()` per pump
  and `merge_resume_context` / `accumulated_stream_usage` on the consumer side —
  the consumer must never poll a completed `JoinHandle` twice.
* **Streaming contract is binding and identical.** `StreamStart` → nested
  `ToolCallOpen/ArgsDelta*/Close` → `UsageFinal*` → `Finish` → `StreamEnd` xor
  `StreamError`; adapters guarantee legality, encoders never defend.
* **Python quirks are reproduced, not improved.** Unpriced-model policy, 402 vs
  429 choices, `round()` via `format!`, SQL token glue, and every `AUDIT #NNN`
  comment that explains a deliberate oddity.

Stack substitutions: FastAPI → **axum 0.8**; SQLAlchemy async → **sqlx**
(SQLite + Postgres, `:name` params translated per dialect); httpx → **reqwest**;
structlog → **tracing**; pydantic → serde + hand-written validators.

---

## 4. What was actually done (journey)

### Wave 1 — foundation crates
`wiwi-ir`, `wiwi-context`, `wiwi-recovery`, `wiwi-streaming`, `wiwi-auth`,
`wiwi-cache`, `wiwi-cost`, `wiwi-ratelimit`, `wiwi-logging`, `wiwi-config`,
`wiwi-wire`, then `wiwi-server` scaffold (`errors`, `route_inventory`,
`spa_static`).

Notable work and fixes found while porting:

* **`wiwi-streaming`** — the delta taxonomy, SSE framing, partial JSON, the
  journal (`JournalStore`/`StreamJournal`) with owner-line durability, resume
  tape, stream validation and loop detection.
* **`wiwi-wire`** — four codecs plus the *missing* legacy
  `openai_completions.rs` (the Python file was 244 lines and had no Rust
  counterpart at all). Its refusals (`logprobs`, `echo`, `best_of > 1`,
  `suffix`, token-id prompt, multi-prompt) are ported verbatim; `encode_response`
  drops tool calls and forces `finish_reason: "stop"`.
* **`wiwi-auth`** — SHA-256 keys at rest, PBKDF2 users, signed session cookies,
  the reserve/settle/true-up budget protocol, batched spend buffer.
* **`wiwi-ratelimit`** — the memory limiter (sliding windows, rpm/tpm scopes,
  identity-matched refunds, zero-limit fails closed). The Python file was 390
  lines of code and the Rust crate did not exist before this pass.
* **`wiwi-logging`** — request/proxy/audit rings, SQLite+Postgres DDL, rollups,
  histogram percentile, retention sweep, SSE broadcast, loss counters.

### Wave 2 — providers, router, gateway
* **`wiwi-providers` (143 tests)** — all 11 types. The four OpenAI-wire types
  (`openai`, `openai-compatible`, `gmicloud`, `bai`) delegate to `OpenAIAdapter`
  (stream state `pub(crate)`), plus anthropic, gemini, openrouter, nvidia-nim,
  opencode (with version probe), hermes (device-code OAuth), ifm
  (`reasoning_content` replay, `chat_template_kwargs`, session affinity).
  `registry.rs` keeps `OPENAI_WIRE_TYPES` and a coverage test against
  `PROVIDER_TYPES`.
* **`wiwi-router` (32 tests)** — smooth weighted round-robin for keys and
  deployments, sequential mode, per-deployment rpm/tpm windows, p95 latency,
  cooldowns, probation, cross-provider pools, alias chains, session and
  prefix affinity, priority lanes, and `execute_with_retries` with backoff and
  scope predicates. Admin mutators (`upsert_provider`, `remove_provider`,
  `add_deployment`, `set_group`) exist because the dashboard needs them.
* **`wiwi-core` (10 tests)** — `Gateway::complete`/`stream`, the pump, resume,
  pricing, usage fallback and `build_log_event`. Verified against local TCP mock
  servers for: non-streaming decode/pricing, 429 → cooldown, 500 → 200 failover,
  SSE happy path, error envelope.

### Wave 3 — server + CLI
* **`state.rs`** — `AppState`, plus condensed `ConfigStore` (providers, keys,
  deployments, settings, prices, stored responses; DB-over-YAML merge on
  startup), `ResponseStore` (key-scoped, TTL on read), `AttemptThrottle`.
* **`app.rs`** — `create_app`, the auth guards (`require_user`/`require_admin`,
  master bearer → session cookie → anonymous), `authenticate` (disabled/expired,
  402 budget, model allowlist), `json_body` (413/400/dialect errors),
  `run_chat_like` (decode → auth → group resolve → rate limit → budget reserve →
  gateway → spend → store → log), and the streaming path (first-delta pull so a
  connect failure is still JSON, then encoder pump with `id:` tagging and
  terminal frames per dialect).
* **`routers/`** — all 47 admin routes (providers incl. key CRUD/reveal/test,
  virtual keys, models/deployments/aliases, logs + live `/admin/stream` SSE,
  stats, pricing, alert rules, users, backup, Hermes OAuth), the 9 `/v1`
  routes, `/auth/*`, `/public/models`, `/health`, and the
  configurable Prometheus path (404 with an explanation when the exporter is off).
* **`metrics.rs` / `stats.rs`** — Prometheus exposition and the ring-buffer
  rollups, including the `counter` vs `gauge` split that keeps `rate()` honest
  (AUDIT #180/#531 semantics).
* **`playground.rs`** — one hidden virtual key per user, minted capped, cached in
  `pg_bearers`, revalidated on use, injected as the bearer server-side.
* **CLI** — `crates/wiwi-server/src/main.rs` (binary `wiwi`): `--config` >
  `WIWI_CONFIG` > `wiwi.yaml`, `.env` loaded first with `override=false`,
  refuses to start without a master key, `init_db`, graceful shutdown. The
  workspace root manifest is frozen, so the binary lives in `wiwi-server`; the
  empty `wiwi-rust/wiwi/` stub is unused and documented as such.

### Verification
* **Route parity test** — axum 0.8 exposes no route introspection, so the test
  issues a real request per inventory entry and fails on 404/405. This caught a
  real defect: the OAuth routes were registered twice (admin router *and* oauth
  router) and axum panicked on the clash.
* **Live smoke** (SQLite + mock upstream on :18081): `/health`, unauth 401 vs
  master-key `/v1/models`, chat non-stream + SSE, `/v1/messages`,
  `/v1/messages/count_tokens`, `/v1/completions`, `/v1/responses` incl. stored
  `GET` and `previous_response_id` continuation, `/auth/login|me|logout`, virtual
  key mint → completion → logs, `/admin/providers|models|keys|users|alert-rules|
  pricing|logs|stats|backup`, and **persistence**: add provider + deployment via
  the admin API, restart, both reload from SQLite over YAML; delete, restart,
  stays gone.

### Bugs found and fixed during the port
1. **Monotonic clock origin** (`wiwi-router/src/clock.rs`) — an origin-relative
   `f64` made a genuinely expired key cooldown look *terminal* while uptime was
   under a second, because `available()` uses `cooldown_until > 0.0` as the
   "timed, not terminal" marker. The clock now carries a fixed epoch offset,
   matching Python's always-large `time.monotonic()`.
2. **`provider_key_label` always empty in logs** — `build_log_event` downcast
   `ctx.provider_key` to `ProviderKey`, but `_call_once` stores a
   `ProviderKeyRef`, so the downcast always failed. Now reads either shape;
   confirmed live (`key_label=main`).

---

## 5. Gaps — what was missing when the port landed

> **Update 2026-12-30:** items 2–5 below are closed (the 2026-12-25→27 parity
> batches, AUDIT #728–#799; re-verified against the tree on 2026-12-30 —
> `wiwi-ratelimit` ships a real `RedisRateLimiter`, `routers/realtime.rs`
> registers `/v1/realtime`, and `backup.rs` carries `rollups`/`responses` in
> `BULK_SECTIONS`). Item 1 — test depth — remains open, but its highest-risk
> slice is now covered: `wiwi-ir` has a **cross-language conformance gate**
> (`tests/fixtures/ir_conformance.json`, 947 golden vectors generated from the
> Python implementation by `scripts/gen_ir_conformance.py` and asserted by both
> `tests/test_ir_conformance.py` and `crates/wiwi-ir/tests/conformance.rs`),
> plus a proptest totality suite (`crates/wiwi-ir/tests/prop_totality.rs`).
> That gate immediately found one latent panic (AUDIT #814). The same pattern is
> extended to the wire codecs and provider request encoders:
> `tests/fixtures/wire_conformance.json`, generated by
> `scripts/gen_wire_conformance.py`, is asserted by
> `tests/test_wire_conformance.py`, `wiwi-wire/tests/conformance.rs`
> (decode/encode/error/stream across all four dialects) and
> `wiwi-providers/tests/conformance.rs` (encode_request across all provider
> types). The remaining depth gap is the per-round behaviour of the wire codecs
> and adapters beyond these golden vectors, not the IR vocabulary.

| # | Gap | Impact | Size |
|---|---|---|---|
| 1 | **Test depth.** 13.3k Rust test lines vs 51.6k Python. ~2.6k Python regression tests (`test_fix_round1..205`) not re-expressed. | Maintenance risk: AUDIT #1–#600 fixes are encoded in those tests; only a fraction have Rust equivalents. Runtime behaviour is not obviously broken. | **Large** — the single biggest item |
| 2 | **Backup: `rollups` and `responses` sections** are not exported/imported (`providers`, `keys`, `deployments`, `aliases`, `settings`, `prices`, `users`, `vkeys`, `logs`, `audit` are). | A restore into a fresh gateway loses stored Responses and aggregate rollups. | Small–medium (~1–2k lines) |
| 3 | **Redis rate-limit backend** is a fallback stub: with `redis_url` set, caps stay per-process. | Multi-worker deployments multiply rpm/tpm caps, exactly the failure Python's Redis backend prevents. | Small (dep already declared) |
| 4 | **`/v1/realtime` WebSocket** not registered. | Only affects a client that uses the OpenAI Realtime surface; outside the dashboard inventory. | Small–medium |

Also worth knowing (not gaps in the port, but of the environment): the Studio's
git is older than 2.46, so pushes print a credentials warning and fall back;
they still succeed today.

---

## 6. How much is "done"

* **Measured, client-facing:** 64/64 routes, 11/11 providers, 6/6 inbound
  surfaces, 734/734 tests green, live smoke on every major surface, persistence
  across restart. That is **100%** of the contract the SPA, Claude Code and Codex
  CLI exercise.
* **Judgement, including the five gaps above weighted by blast radius:
  ~95%.**
* The missing 5% is dominated by item 1 (test parity). Items 2–5 are small,
  independent, and none of them break the dashboard or the three clients.

---

## 7. Order to finish it

1. Port `backup.py`'s `rollups` + `responses` sections (self-contained, testable
   with a fixture document).
2. Implement `RedisRateLimiter` against the declared `redis` dependency; keep the
   memory path as the fallback.
3. Register `/v1/realtime` with `WebSocketUpgrade` and the existing
   `realtime_url` hook on the adapter trait.
4. Sweep `tests/test_fix_round*.py`, keep the regressions that still describe
   current behaviour, and re-encode them as Rust tests in the same round-numbered
   file convention. Expect this to roughly double the Rust test suite.

Run gate for every change:

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd wiwi-rust
cargo check --workspace --all-targets
cargo test --workspace --no-fail-fast
```

---

## 8. Commits

| Commit | Contents |
|---|---|
| `1c9c109` | last Python-side commit before the port |
| `b65d66e` | **the port**: 117 files, ~61.7k lines — all 15 crates, the 70 routes, CLI, tests, README |
| `53bcfb5` | web: reset the console scroll container on route and page changes |
| `aa4633e` | web: align the provider enabled toggle with the settings field grid |

`wiwi-rust/README.md` is the short version of this document (layout, run, gate,
gaps) and is the one to read before touching the tree.

---

## 9. Running the two backends side by side

Both implementations answer the same HTTP contract from the same `wiwi.yaml` and
the same environment, so the deployment shape is one image with two binaries and
one selector.

- **Selector:** `WIWI_BACKEND` — `python` (default) or `rust`; aliases `py`/`rs`.
  An unrecognized value is a hard error, never a silent fallback: an operator who
  typo'd `rsut` must not be handed the Python gateway believing it is Rust.
- **Image:** the root `Dockerfile` builds both (`py-builder`, `web-builder`,
  `rust-builder`) into one runtime image. The Rust binary is installed as
  `wiwi-rs` because `cargo build -p wiwi-server --bin wiwi` names its artifact
  `wiwi` — the same name as the Python console script, which would shadow it on
  `PATH`.
- **Port:** `wiwi.main` resolves the listen port itself (flag > `PORT` >
  `wiwi.yaml`). The Rust CLI has no `PORT` awareness (only `--port`), so
  `docker/entrypoint-backend.sh` resolves `PORT` for the Rust branch and passes
  it explicitly; otherwise a platform that injects `PORT` (Railway, Render, Fly)
  would get the gateway on a port its edge proxy never talks to.
- **Local dev:** `./start.sh` honours the same variable (`python` runs
  `python3 -m wiwi.main` from the checkout, `rust` builds and runs
  `wiwi-rust/target/debug/wiwi`). It reads `WIWI_BACKEND` from the environment or
  — when that is unset — from the repo-root `.env`, because the selector is
  consumed by the shell before either backend (each of which loads `.env` for its
  own config) is started; the first line of output names the backend and where
  the choice came from. Reload flags are Python-only — the Rust CLI has no file
  watcher and takes a single `--reload-dir`, so a comma list would be rejected by
  clap.
- **Cost:** the Rust stage compiles the workspace in release mode, so the first
  `docker build` (and the first HuggingFace Space build) is noticeably longer;
  later builds reuse the layer.

---

## 10. Postgres: the arm nobody ran

Both suites (Python's and this port's) run on SQLite, and SQLite stores every
integer in 8 bytes. The Rust DDL therefore read `SERIAL`/`INTEGER` columns as
`i64` and the gap was invisible — until it met a real Postgres:

```
error occurred while decoding column 8: mismatched types;
Rust type core::option::Option<i64> (as SQL type INT8)
is not compatible with SQL type INT4
```

Postgres has three integer widths and the shipped DDL uses the two narrow ones
(`SERIAL` is INT4, `SMALLINT` is INT2); sqlx refuses the INT8 request outright
rather than converting, so **one** narrow column failed the whole query.

The fix is at the two row-reader seams, not at the call sites:

- `DbRow::opt_int`/`opt_num` (`crates/wiwi-auth/src/lib.rs`) and
  `LogRow::opt_num` (`crates/wiwi-logging/src/db_sink.rs`) walk the widths —
  INT8 → INT4 → INT2 — and widen, then fall through to FLOAT8/FLOAT4 for the
  numeric columns SQLite's dynamic typing can produce. `opt_int`'s failure path
  now names the column's actual SQL type instead of the one that was requested.
- `DbRow::opt_real` accepts FLOAT4 as well, so a `REAL` column that predates
  `widen_pg_floats` still reads.

Connections were the second half. `open_db` (`crates/wiwi-server/src/state.rs`)
now normalizes every URL spelling (SQLAlchemy's `+asyncpg`/`+psycopg` suffixes,
`postgresql://`, `postgres://`, stray whitespace), sets `application_name`, and
disables sqlx's statement cache for PgBouncer endpoints (`-pooler` hosts,
`pgbouncer=true`) — the shape Neon/Supabase/Railway hand out. TLS follows the
URL's `sslmode`, so Neon's `?sslmode=require` works while a local container
still connects in plaintext.

Verification is opt-in rather than baked into the suite, because it needs a
server:

```bash
docker run -d --name wiwi-pg -e POSTGRES_PASSWORD=wiwi -e POSTGRES_USER=wiwi \
  -e POSTGRES_DB=wiwi -p 55432:5432 postgres:16-alpine
WIWI_TEST_PG_URL=postgres://wiwi:wiwi@127.0.0.1:55432/wiwi \
  cargo test -p wiwi-auth -p wiwi-logging --test pg_int_widths
```

Those tests assert both directions: the values read correctly, **and** a strict
INT8 decode of the same column still fails with `INT4` — so the regression stays
pinned instead of quietly passing because a future sqlx release starts
converting.
