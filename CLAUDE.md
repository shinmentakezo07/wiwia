# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

**wiwi** is a self-hosted unified LLM gateway proxy (LiteLLM-shaped): three inbound API dialects — OpenAI Chat, OpenAI Responses (Codex CLI), Anthropic Messages — plus the legacy OpenAI Completions shape and a browser-session twin of Chat, all route through one canonical internal representation (IR) to any of twelve outbound provider types; responses are always re-encoded in the caller's inbound dialect (e.g. Claude Code backed by GPT). Adds virtual keys, budgets, rate limits, key pools with smooth weighted round-robin, retries/cooldowns/fallbacks, a health healer, cost tracking, request logs, and an admin web UI. The gateway ships as two interchangeable backends — the Python `wiwi/` package (default, the reference for these docs) and a Rust port in `wiwi-rust/` — selected by `WIWI_BACKEND` (see "Dual backend" below).

**Use the ambient `python3` on PATH (3.12.11 on the mount where this was last measured, 3.13.5 on an earlier one — the pinned version moves between mounts, so trust `python3 --version`) / `pytest` (9.1.1) / `ruff` on PATH** — they have the project installed (`import wiwi` resolves to this checkout). Never invoke `.venv/bin/python`: on some mounts the directory does not exist or is an empty uv-venv symlink, and where a populated one exists it is not the interpreter the suite is verified on.

`AGENTS.md` is the OpenCode-facing guide and claims canonical status for OpenCode work; it is accurate and slightly more current than this file in places. Where the two disagree with the code, trust the code.

## Commands

```bash
# setup — only needed on a fresh machine; this checkout is already installed
uv pip install -e ".[dev]"               # + ".[redis]" for the Redis response cache and rate limiter
                                         # (asyncpg is a core dep — Postgres needs no extra)

# run server (default 0.0.0.0:4000; needs wiwi.yaml — cp wiwi.yaml.example wiwi.yaml)
wiwi --config wiwi.yaml [--host H] [--port P]
wiwi --reload --reload-dir wiwi          # dev: uvicorn reload, re-imports the app in a subprocess
DATABASE_URL=postgresql+asyncpg://... wiwi --config wiwi.yaml   # Postgres (default SQLite at wiwi.db)
# or directly: uvicorn wiwi.server.app:create_app_from_config_path --factory

# tests
python3 -m pytest tests/ -q                                 # full suite — verify green; don't trust a pinned pass-count
python3 -m pytest tests/test_codecs.py -q                   # single file
python3 -m pytest tests/test_router.py -k cooling           # -k matches test-name substrings
python3 -m pytest tests/test_integration.py::test_chat_completion_happy_path -q   # single test

# lint (ruff, line-length 100, target py311)
ruff check wiwi/ tests/ scripts/

# admin UI
cd web && npm install && npm run dev     # dev server (proxies /admin /auth /public /v1 /health → :4000)
cd web && npm run build                  # tsc -b && vite build → wiwi/server/static/
cd web && npm run lint                   # eslint src (web/ is NOT covered by ruff)
cd web && npm test                       # vitest over src/**/*.test.ts
./start.sh                               # backend (:4000) + Vite (:5173) together, prefixed logs
WIWI_BACKEND=rust ./start.sh               # same pair, but the Rust backend (wiwi-rust/) answers :4000

# docker (Postgres is a plain service with a healthcheck-gated depends_on — there is no --profile pg)
docker compose up --build

# load test
python3 scripts/bench.py                         # async httpx; TTFT, p50/p95, output TPS, concurrency sweep
python3 scripts/bench.py -n 10 -c 1,4,16 --max-tokens 100
```

**npm is authoritative for `web/`.** `web/package-lock.json` and `start.sh` use npm; do not mix package managers in one session.

`.github/workflows/ci.yml` runs the gate on every push to `main` and every pull request: `ruff check wiwi/ tests/ scripts/`, `scripts/audit_lint.py`, `deptry wiwi`, `pip-audit --skip-editable` (orjson's eight currently-unfixable advisories are ignored there — AUDIT #805), `pytest tests/ -q -n auto` plus a hot-path benchmark step, `cd web && npm ci && npm run lint && npm test && npm run build` (the build is `tsc -b && vite build`, so it type-checks; `npm test` is vitest over `web/src/**/*.test.ts`), and a `rust` job over `wiwi-rust/` (`cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --no-fail-fast`). There is still **no pre-commit config**, and CI is a backstop, not permission to skip the gate locally: run `pytest` + `ruff` green before claiming work done or committing.

Config precedence: `--config`/`-c` flag > `WIWI_CONFIG` env (inline YAML) > `wiwi.yaml`. `load_env()` (python-dotenv, `override=False`) runs before config parse, so real environment variables win.

## Architecture

### Hub-and-spoke translation (the core idea)

No pairwise converters. Every direction goes dialect → IR → provider:

```
wire codec (inbound) ──decode──► IR ──adapter.encode_request──► provider
wire encoder (inbound) ◄──IRStreamDelta/IRResponse◄──adapter.decode─── provider
```

Adding an inbound surface = one new module in `wiwi/wire/`; adding a provider = one new adapter in `wiwi/providers/` + a branch in `registry.get_adapter()` (or a documented entry in `_OPENAI_WIRE_TYPES`). Core code (`core/gateway.py`) never branches on dialect or provider name. Request flow end-to-end is best traced through `server/app.py:run_chat_like` (decode → auth → rate limit → journal replay check → router retries/fallbacks → gateway complete/stream) and back out through the wire encoders; `core/context.py:RequestContext` (127 lines) is the single mutable holder threaded through all of it.

Inbound surfaces: `POST /v1/chat/completions`, `POST /v1/responses`, `POST /v1/messages`, `POST /v1/messages/count_tokens`, the legacy `POST /v1/completions` (`wire/openai_completions.py`, `choices[].text` not a chat transcript), and `POST /v1/playground/completions` — the Chat pipeline gated by the `wiwi_session` cookie instead of a bearer key; the opt-in bidirectional realtime relay `WS /v1/realtime` (`routers/realtime.py`, spec E — off by default via `realtime.enabled`; the upstream target comes from the adapter contract's `realtime_url(base_url)` method, so a provider whose adapter returns no URL cannot serve a session); plus `GET`/`DELETE /v1/responses/{response_id}` (wiwi-owned stored Responses state, `server/response_store.py` — ids are key-scoped, not capability tokens), `GET /v1/models`, `GET /public/models`, `GET /health`, a configurable Prometheus metrics path (`server/metrics.py`), `/admin/*` (master key), `/auth/*` (user sessions), `/cline/oauth/callback`.

`PROVIDER_TYPES` (`wiwi/config.py`) is the outbound-type source of truth — twelve: `openai`, `anthropic`, `gemini`, `openai-compatible`, `openrouter`, `gmicloud`, `bai`, `nvidia-nim`, `cline`, `opencode`, `hermes`, `ifm`.

### `wiwi/` layout

| Path | Role |
|---|---|
| `wire/` | Inbound codecs: `openai_chat.py`, `openai_responses.py`, `anthropic_messages.py`, `openai_completions.py` (legacy `/v1/completions`) — each owns `decode_request`, `encode_response`, a `StreamEncoder`, and `error_body` |
| `providers/` | Outbound adapters: `openai`, `anthropic`, `gemini`, `openrouter`, `nim`, `cline`, `bai`, `opencode`, `hermes` (+ `hermes_oauth.py`/`hermes_auto_refresh.py`, `cline_oauth.py`/`cline_auto_refresh.py`/`cline_version.py`, `opencode_version.py`, `nim_tool_schema.py`/`nim_native_tools.py`, `token_expiry.py`), plus `base.py` + `registry.py`. `openai-compatible` and `gmicloud` have no adapter file — both resolve to the `openai` adapter via `_OPENAI_WIRE_TYPES` |
| `core/` | Engine: `gateway.py` (~3.0k lines), `context.py` (RequestContext, 127 lines), `recovery.py` (Backoff, CircuitBreaker, ProbeVerdict, HealthHealer), `telemetry.py` |
| `ir/` | Internal representation (`types.py`, `builtin_tools.py`, `translation.py`) |
| `streaming/` | `IRStreamDelta` taxonomy (244 lines, `deltas.py`) + `sse.py` / `coalesce.py` / `resume.py` / `tape_store.py` (durable journals) / `partial_json.py` / `loopdetect.py` / `validation.py` — the contract between adapters and encoders |
| `router/` | Key pools, weighted round-robin, retries, cooldowns, fallbacks, probation |
| `auth/` | Virtual keys, budgets, users (`keys.py`, `service.py`, `users.py`), batched spend settlement (`spend_buffer.py`) |
| `ratelimit/` | Sliding-window rpm/tpm (memory default + redis) |
| `cache/` | Opt-in response-cache subsystem (`CacheSettings`, off by default): exact-match keygen + memory/Redis stores (`keygen.py`, `response_cache.py`, `redis_cache.py` — Redis payloads ≥ `compress_min_bytes` are zlib-compressed), semantic paraphrase cache (`semantic.py` — embeds the last user turn against an OpenAI-compatible `/embeddings` endpoint, cosine ≥ `semantic_threshold`, scoped to the same vkey+surface+group), stale-while-revalidate + XFetch policy (`policy.py`), hit rebase (`hit_rebase.py`), stats, the router's longest-prefix affinity index (`prefix_index.py`), and opt-in singleflight dedupe (`singleflight.py`) |
| `cost/` | Token/cost calculation (`pricing.py`) |
| `state_machines.py` | Explicit observational state machines for implicit lifecycles (key status, cooldowns, budget reservations, OAuth pending sessions, stored responses) — `fire` records transitions and logs illegal events without raising or mutating authoritative fields; inventory in `docs/STATE_MACHINES.md` |
| `logging_core/` | Three-stream logger: request (DB+SSE), proxy (stdout+SSE), audit (sync DB) — `events.py`, `subsystem.py`, `db_sink.py`, `hist.py`, `retention.py` |
| `server/` | FastAPI app (`app.py`, ~3.9k lines), admin API, `stats.py` rollups, `metrics.py` (Prometheus), `config_store.py`, `response_store.py` (Responses-API state), `backup.py`, static SPA serving |
| `server/routers/` | HTTP routers, one module per admin surface. A router owns the HTTP shape (path, method, request/response models) and delegates the rules to `server/services/`. The auth guard is a **module-level** dependency — a per-app closure is invisible to FastAPI's annotation resolver, which silently demotes the parameter to a body field (AUDIT #508) |
| `server/schemas/` | Pydantic v2 request/response models per surface. `extra="ignore"`; a validator raises `ValueError` (a `TypeError` escapes as an unhandled 500) |
| `server/services/` | The business rules behind the routes (authorization, invariants), raising `APIError`. No FastAPI imports — the rules are testable without an HTTP client |
| `server/dependencies.py` | The auth guards as importable FastAPI dependencies (`require_user`, `require_admin`), reading the app state via `request.app.state.wiwi` |
| `server/errors.py` | `APIError` (status + error type + dialect) and the per-dialect renderer. A raised `APIError` becomes the caller's dialect body; a request-validation failure becomes a **400**, never FastAPI's 422 |
| `web/` | Admin UI + public site (React 19 + TypeScript + Vite 6 + Tailwind 4), 53 page components in `src/pages/` |
| `tests/` | Pytest suite — 271 files (measured 2026-12-24): thematic regressions plus numbered `test_fix_roundN.py` |
| `docs/` | Design specs (intentionally run ahead of implementation) + `docs/superpowers/{plans,specs}` |

Two adapters carry provider-specific quirks that live in `providers/` (never in `core/`):

- **NVIDIA NIM** (`nim_adapter.py` + `nim_tool_schema.py` + `nim_native_tools.py`) — NIM is vLLM-backed and rejects JSON Schema boolean subschemas (`"additionalProperties": true`) and parameters named `type`, which collide with the schema keyword inside vLLM's tool parser. `nim_tool_schema.py` strips the former and aliases the latter to `_nim_arg_<name>`, keeping a mapping so agent-facing names are restored on the way back.
- **Cline** (`cline_adapter.py` + `cline_oauth.py` + `cline_auto_refresh.py`) and **Hermes / Nous Portal** (`hermes_adapter.py` + `hermes_oauth.py` + `hermes_auto_refresh.py`, device-code flow, multi-account rotation) — OAuth-based; tokens refresh on demand, which is what makes their requests survive a 401.

`registry.get_adapter()` dispatches on provider type, and an import-time `assert` at the bottom of `registry.py` fails loudly if a type is added to `PROVIDER_TYPES` without a matching branch or `_OPENAI_WIRE_TYPES` entry — so adding a provider is safe-by-construction. Note the assert catches *missing* branches, not *misplaced* branching.

**Adapter ownership matters.** Adapters accumulate per-stream decode state across awaits (open tool indices, name fragments, deferred tool opens, NIM aliases), so `fresh_adapter(type)` returns a *private* instance and is what the request hot path must use; `get_adapter(type)` returns a shared singleton that is `reset()` on every hand-out and is only safe for synchronous, non-await-held use. Using the shared one on the hot path lets a concurrent request wipe an in-flight stream's state.

**`core/recovery.py`** holds the resilience primitives: `Backoff` (shared by the router's retry sleep — see the note at `router.py` about keeping the math in sync with `tests/test_recovery.py`), `CircuitBreaker` (shared by the Cline/Hermes token refreshers), `ProbeVerdict`/`parse_retry_after` (shared upstream-error classification), and `HealthHealer` — a background sweeper that probes cooling/invalid keys and cooled deployments with a 1-token completion and restores them early into a *probation* state (reduced WRR weight until it graduates). The healer is **off by default** (`healer.enabled`) because probes spend real provider money — same opt-in ethos as the response cache. It is wired into the app lifespan in `server/app.py`.

### Dual backend: `wiwi/` (Python, default) and `wiwi-rust/` (Rust)

The gateway ships as two interchangeable backends. `wiwi-rust/` is a Rust port (axum/tokio/sqlx/reqwest; 16 crates — 15 mirroring the Python packages plus the `wiwi` bin crate) serving the same routes, dialect request/response shapes, SSE streaming contract, and admin/auth API, and serving the same built SPA from `wiwi/server/static`. Both read the same `wiwi.yaml` and env contract. Crate ↔ package mapping (`wiwi-rust/README.md`): `wiwi-ir` ↔ `ir/`, `wiwi-context` ↔ `core/context.py`, `wiwi-recovery` ↔ `core/recovery.py`, `wiwi-streaming` ↔ `streaming/`, `wiwi-wire` ↔ `wire/`, `wiwi-providers` ↔ `providers/`, `wiwi-router` ↔ `router/`, `wiwi-core` ↔ `core/gateway.py`, `wiwi-cost` ↔ `cost/`, `wiwi-ratelimit` ↔ `ratelimit/`, `wiwi-cache` ↔ `cache/`, `wiwi-auth` ↔ `auth/`, `wiwi-logging` ↔ `logging_core/`, `wiwi-config` ↔ `config.py`, `wiwi-server` ↔ `server/`.

- **Selection:** `WIWI_BACKEND=python|rust` (default `python`), consumed by `start.sh`, docker-compose (also a build arg), and the Dockerfile; switching needs a rebuild because the Rust binary is only compiled when that value selects it. The Python backend always runs this checkout's code — `start.sh` pins `PYTHONPATH` to the repo first.
- **`serde_json`'s `preserve_order` feature is load-bearing**: Python dicts are insertion-ordered, and request-body construction (shape-matching providers like opencode) and backup JSON depend on key order — serde's default map would silently sort keys.
- Same semantics, two implementations: a behavioural change to translation, streaming, pricing, or auth in `wiwi/` may need the twin change in `wiwi-rust/` — check the mirrored crate before declaring cross-cutting work done. `wiwi-rust/README.md` and `wiwi-rust/RUST_REVIEW.md` are the entry points.

### Non-negotiable streaming contract

`streaming/deltas.py` defines the `IRStreamDelta` taxonomy — the contract between adapters and encoders:

```
StreamStart  (exactly one, first)
  TextDelta* | ThinkingDelta*
  ToolCallOpen → ToolCallArgsDelta* → ToolCallClose   (nested per index; parallel calls are siblings)
UsageFinal   (at least once, after content; may arrive more than once)
Finish       (exactly one)
StreamEnd xor StreamError
```

Note the one asymmetry in that contract: `StreamError` may terminate at **any** point, replacing everything after the last emitted delta. It is the abnormal-path terminal and needs no preceding `Finish`. Two real streams are looser than the diagram and `deltas.py` absorbs both: parallel tool calls are **siblings** (several indices open at once, closed in a batch), and `UsageFinal` may arrive **more than once** or before the last content delta (encoders buffer it last-write-wins). Adapters guarantee legality; encoders never defend against malformed sequences. Every delta variant is `@dataclass(frozen=True)` — adapters mutate per-stream state on the adapter instance, never on deltas.

## Admin web UI

- Source lives in `web/`; production build output lands in `wiwi/server/static/` and the SPA is mounted at **`/`** with history fallback (`SPAStaticFiles`), *after* all API routes so `/admin/*`, `/v1/*`, `/auth/*`, `/public/*`, `/health` still return JSON. Older references to `/admin/ui` are stale. The current admin console is **`/console`**; `/app/*` is a legacy redirect. Built bundles are gitignored.
- Dev: `cd web && npm install && npm run dev` (Vite dev server proxies to a running gateway); ship: `npm run build`.
- Backend rollups live in `wiwi/server/stats.py` (pure functions over LogEvent lists — unit-testable without DB).
- `web/src/pages/` mixes console pages (Dashboard, Providers, VirtualKeys, RequestLogs, …) with public marketing, user, and documentation pages (Landing, Pricing, Blog, Docs, `docs/*`, …) — **determine ownership from `web/src/App.tsx` route guards, not from the directory**. TypeScript is `strict` with `noUnusedLocals`, `noUnusedParameters`, `verbatimModuleSyntax`, `erasableSyntaxOnly`; the `@/*` path alias maps to `src/`.

## Config

Single `wiwi.yaml` (LiteLLM-shaped): `providers:` (named accounts, each with a pool of keyed entries), `model_list:` (`model_name` clients request → `wiwi_params` with provider account + native model id), `router_settings:` (strategy/retries/cooldowns/fallbacks/aliases/session and prefix affinity, stream journal), `general_settings:` (master_key, database_url, redis_url, max_keys_per_user, trusted_proxies, Postgres pool settings, `shared_database`, `reservation_stale_s`), `wiwi_settings:` (drop_params, host/port, `public_url`, request-body cap, Responses store + TTL, log retention/row caps, spend batching, singleflight, tool-schema memo, outbound HTTP pool, `perf_timings`), `cache_settings:` (exact-match + semantic response cache: TTL, entry/byte caps, `bypass_header`, stale-while-revalidate, XFetch, Redis compression), `healer:`, `telemetry:`, `realtime:` (the `WS /v1/realtime` relay, spec E). Any string value may be `os.environ/NAME`; missing vars interpolate to `""` and validation drops providers whose resolved keys are empty.

Startup **fails closed** unless `WIWI_SESSION_SECRET` or `general_settings.master_key` is set; the session secret otherwise derives from the master key. `DATABASE_URL` > configured database URL > `sqlite+aiosqlite:///wiwi.db`. YAML loads first; DB-stored providers/keys/deployments/aliases/settings layer over it, skipping same-named YAML entries.

Error bodies are dialect-correct per surface (OpenAI `{"error":{…}}` vs Anthropic `{"type":"error",…}`) — produced by the wire codecs' `error_body`.

## Testing

- `pytest` + `pytest-asyncio` with `asyncio_mode = "auto"` — write bare `async def test_…`, no `@pytest.mark.asyncio` decorator.
- **No `conftest.py` anywhere** — each test file builds its own `_config()` factory and its own `LifespanManager + httpx.ASGITransport` client fixture inline.
- Upstream mocking with `respx`; **use the decorator form** (`@respx.mock`) — the context-manager form is broken in respx 0.23 + httpx 0.28.
- Property-based round-trip tests use `hypothesis` (persistent cache in `.hypothesis/`) — the right tool for codec/adapter invariants.
- Default master key for admin-auth'd tests: `sk-wiwi-master-test` via `Authorization: Bearer …`.
- New bug fixes go into the next unused numbered regression file (`test_fix_roundN.py`) rather than topic files. **Never assume the number and never trust a plain `ls`** — it sorts lexicographically (`round9.py` after `round164.py`), and `test_fix_round124_e2e.py` trips a naive `sort -n`. It has drifted stale twice, so derive it from the filenames rather than re-measuring by hand:

  ```bash
  python3 - <<'EOF'
  import glob, re
  present = {int(m.group(1)) for p in glob.glob("tests/test_fix_round*.py")
             if (m := re.match(r"tests/test_fix_round(\d+)", p))}
  print("max:", max(present), "next:", max(present) + 1,
        "files:", len(present),
        "missing:", [n for n in range(1, max(present) + 1) if n not in present])
  EOF
  ```

  Measured 2026-12-24: highest is `round237`, next is `round238`, 221 numeric files exist, gaps at `1`, `5` (the legacy `test_bugfix_round5.py`), `21`, `22`, `44`, `46`, `53`, `84`, `102`, `144`, `147`, `159`, `160`, `188`, `220`, `224`.
- Run full pytest + ruff before claiming work done or committing — both green at commit time. Measured baseline 2026-12-24: `4935 passed, 12 skipped, 5 warnings in ~391s` (271 files). Some of those warnings are `aiosqlite` worker threads outliving their event loop (`AUDIT.md` #475): harmless here, and do **not** try to silence them by escalating that warning class to an error — pytest charges the failure to an unrelated test.

## Conventions & guardrails

- Ruff only (`line-length = 100`, target `py311`, ignore `EXE002` only). Pydantic v2 for config and admin schemas; plain `@dataclass(frozen=True)` for IR / streaming hot paths. No mypy/pyright on the Python side; `web/` is `strict` TypeScript checked by `tsc -b` during build.
- Async throughout (`httpx.AsyncClient`, SQLAlchemy async, `orjson` in hot paths). Never `print` from library code — use `structlog`.
- Naming: wire modules named after dialect (`openai_chat.py`); adapters `<provider>_adapter.py`; tests `test_<area>.py`. **npm** is authoritative for `web/`.
- Database: SQLite default, Postgres via `DATABASE_URL`. Schema is created with inline `CREATE TABLE IF NOT EXISTS` at startup — **no Alembic**; there are no migrations to write.
- Virtual keys are SHA-256-hashed at rest with constant-time compare; provider keys enter via `os.environ/NAME` interpolation in config.
- **Two different cache-hit flags — do not conflate.** `cache_hit` = provider prompt-cache hit (feeds `wiwi_prompt_cache_hits_total`); `response_cache_hit` = served from wiwi's own exact-match cache (`wiwi/cache/`, `LogEvent.response_cache_hit`). A response-cache hit must leave `cache_hit=False` or prompt-cache metrics inflate. The response cache never stores streaming requests or requests with builtin tools.
- **The response cache is layered, and every layer is opt-in.** `cache_settings.enabled` gates the exact-match cache; `semantic_enabled` layers a paraphrase cache on top and additionally requires `enabled` plus `semantic_base_url`/`semantic_api_key`/`semantic_embedding_model` (an OpenAI-compatible `/embeddings` endpoint) — a missing prerequisite logs a warning and disables the semantic layer, never blocking startup; `stale_grace_s` and `xfetch_enabled` are separate opt-ins; the `bypass_header` (`x-wiwi-no-cache` by default) bypasses cache, singleflight, and the semantic layer for one call. `/admin/cache/stats` + `/admin/cache/invalidate` (`routers/admin_cache.py`) expose it.
- **Redis backs both the response cache and the rate limiter.** `build_response_cache` and the limiter pick Redis when `general_settings.redis_url`/`REDIS_URL` is set and the `redis` extra imports; otherwise memory. The limiter's memory backend is the single-instance default, and its sharded locks are per process; Redis is what shares rpm/tpm caps across workers.
- **Stream journals are ON by default** (`stream_journal_enabled: true`, dir `.wiwi/journals`, 600s TTL, 1 MiB/journal cap): encoded SSE frames persist per-request so a client reconnecting with `x-wiwi-stream-id` + `Last-Event-ID` replays even after a wiwi restart. Appends are buffered (64 KiB / 50 ms; terminal record written directly) and every replay read flushes first. Journals are key-scoped — readable only by the virtual key that created them.
- **Performance knobs are opt-in when they change semantics.** `spend_batching_enabled` (batched `settle_spend`), `singleflight_enabled` (joiners log `cost=0`), and `prefix_affinity` (prompt-cache pin) default off; `perf_timings` only adds `x-wiwi-timings`. Always-on: buffered journals, sharded limiter locks, the NIM schema memo, configurable outbound HTTP pool, 1024-entry response cache, SQLite WAL / Postgres pool tuning. See `docs/ARCHITECTURE.md` §6.1.
- **Never commit `wiwi.yaml`, `wiwi.db`, `key.md`, `.env`, `opencode.json(c)`, anything under `.verify/` or `.wiwi/`, or `*.har`** — they hold live provider keys and runtime state (all gitignored). Master key comes from `WIWI_MASTER_KEY`.
- Never add dialect- or provider-specific branches in `core/`, `router/`, `auth/`, or `streaming/` — dialect logic belongs in `wire/`, provider logic in `providers/`.
- Admin API endpoints (`/admin/*`) require the master key.
- Commits: imperative present tense, capitalized, no prefix tags (e.g. `Add auth keys and service`). One logical change per commit.
- **Never create a branch.** Do all work directly on `main` and push to `origin/main`. No feature branches, no PR branches, no worktrees for isolation — this is a single-developer repo and branching adds coordination overhead with no reviewer to benefit from it.
- **Never commit or push unless explicitly told to.** Do the work, run the gate (`pytest` + `ruff`, both green), report, and stop. Staging, committing and pushing are separate actions that require a direct instruction in that turn; approval for one commit does not extend to the next, and "fix this" is not an instruction to commit. Leave the tree dirty and let the user decide when history is written.

## Import Rules (binding)

1. **No dialect or provider imports outside `wiwi/wire/` and `wiwi/providers/`** — with one carve-out for the *generic provider contracts*. `core/`, `router/`, `auth/`, `streaming/`, `cache/`, `cost/`, `logging_core/`, and `ir/` must never import:
   - anything from `wiwi.wire` (all of it is dialect-specific), or
   - any **concrete adapter** — `wiwi.providers.<name>_adapter` — since those carry per-provider branching.

   **Allowed:** `wiwi.providers.base` and `wiwi.providers.registry`. These hold only generic contracts — `WiwiError`, `ProviderKeyRef`, `error_from_provider_status`, `status_for_key_pool`, and `fresh_adapter`/`get_adapter` — with no provider-specific logic, and `core/gateway.py`, `core/recovery.py` and `router/router.py` depend on them. `docs/CORE.md` states the same narrower rule for `recovery.py` ("must never import router/gateway to avoid a cycle").

   The carve-out is not a licence for provider branching in `core/`: the one instance that existed (`core/gateway.py` importing `providers.opencode_adapter.route_for_model` function-locally, for the Messages-route check) was AUDIT #630 and is fixed: the predicate now lives on the adapter contract (`ProviderAdapter.speaks_messages`) behind `providers.registry.speaks_messages()`, and `tests/test_fix_round219.py` fails any ruled package that imports a wire module or concrete provider module at any nesting depth. The registry's import-time assert will not catch any of this — it catches missing branches, not out-of-place ones.
2. **Import from the module that owns the symbol, not from a re-export layer.** If `wiwi.foo` re-exports `Bar` from `wiwi.foo.internal`, import `Bar` from `wiwi.foo`, not from `wiwi.foo.internal`. Re-export layers exist for a reason; bypassing them couples callers to internal layout.
3. **Never add a new top-level import path without updating `registry.py`'s coverage assert.** Adding a provider type or an inbound wire dialect without the corresponding branch in `get_adapter()` or the matching wire module will be caught at import time — but only if the assert is kept honest. Any new entry in `PROVIDER_TYPES` or any new inbound route must have its branch.
4. **Prefer existing module APIs over inventing new ones.** If a helper already exists in the owning module, use it. Do not create a parallel utility with the same job under a different name. "Second convention beside existing is prohibited."
5. **Run `lsp references` on any exported symbol before editing or removing it.** An exported symbol (a public function, class, or constant reachable from outside its module) may have unknown callers. Editing it without checking references is how regressions ship.
6. **Imports in `web/` follow TypeScript module resolution.** Do not mix relative paths arbitrarily — prefer the `@/*` alias configured in `tsconfig.json` / Vite config, consistent with the existing pattern in `web/src/`. Do not add bare `../../../../` chains; if the depth feels wrong, the module boundary probably is.
7. **Never import `wiwi.server.app` at module level in a library module.** `app.py` is the FastAPI application factory and its import can trigger lifespan / startup side effects. Library code (`core/`, `router/`, `auth/`, etc.) must not import it; only the CLI (`wiwi/main.py`) and test fixtures do.

## UI/UX (binding)

**Read `.claude/skills/ui-design-standards` before any UI change** — `web/`, admin pages, marketing pages, playground, docs styling, error pages, any HTML/CSS/JSX/TSX. It holds the mobile+desktop compatibility rule (375 px floor, 44 px tap targets, keyboard/focus, relative units) and the design standards (anti-generic composition, library discipline, semantic HTML). A UI change is not done until verified at both a 375×812 and a desktop viewport.

## Where to start reading

`server/app.py` is ~3.9k lines and `core/gateway.py` ~3.0k — don't read either top to bottom. `AppState` and `lifespan` are module-level (not inside `create_app`); `create_app` holds the helpers, the error handlers, and most of the routes (the `/admin/keys` ones now live in `server/routers/admin_keys.py`). To navigate it, grep for the surface you care about (`@app.post("/v1`, `@app.get("/admin`, …) rather than scrolling. For a request's full path, start at `run_chat_like` in `server/app.py` — a thin telemetry wrapper over the `_chat_like` body — and follow the pipeline it names; `RequestContext` (`core/context.py`, 127 lines) is the single mutable object threaded through every stage, so reading its fields tells you what the pipeline carries. For streaming, read `streaming/deltas.py` (244 lines, the whole contract) before any adapter. `docs/QUICKSTART.md`, `docs/API_REFERENCE.md`, `docs/CONFIG.md`, `docs/PROVIDERS.md`, and `docs/STREAMING.md` are the practical companion docs; `detailed.md` is a code-derived technical reference.

## Docs vs. code

`docs/ARCHITECTURE.md` and `docs/CORE.md` describe the shipped design and are current. Earlier revisions described an aspirational handler pipeline (`core/handlers/`), `DeltaBus`, reasoning subsystems, a deeper DB schema, and package directories like `wire/openai_chat/`; **those were never built** and are disavowed in `docs/CORE.md` (see its opening note). The codecs are flat files, the streaming deltas are the contract, and `Gateway` + `execute_with_retries` is the request engine. When docs and code disagree, trust the code. `docs/MVP.md` tracks scope gaps; `docs/PLAN.md` tracks build phases; `docs/ADMIN.md` documents the admin UI/API design.

## UPDATE.md — changelog for translation work

`UPDATE.md` is the **binding changelog** for all OpenAI ↔ Anthropic cross-provider translation fixes, the OpenRouter adapter, and multi-turn conversation fixes. Any agent touching the translation layer — `wiwi/wire/{openai_chat,openai_responses,anthropic_messages,openai_completions}.py`, `wiwi/providers/{openai,anthropic,openrouter}_adapter.py`, or any code handling `reasoning_effort`/`reasoning` mapping, `tool_result` messages, `content: null`, `stream_options`, or upstream error extraction — **must read UPDATE.md first** and follow the invariants it records. It documents every fix with before/after code snippets, the files changed, and the tests that cover them. When extending one of those areas, check UPDATE.md for the existing fix before writing new code; when a new fix lands in one of those areas, add an entry to UPDATE.md so a later agent does not rediscover and re-fix the same thing.

## AUDIT.md — known-bug register

`AUDIT.md` enumerates bugs verified by source-reading, with severity, file:line citations, and a one-line fix sketch. Read it before starting any bugfix work so you don't redo an already-known fix or miss a related one.

## Error discovery & fix-reporting rule (binding)

When an agent discovers a bug, error, or suspicious behavior in this codebase:

1. **Report it in `AUDIT.md` before or alongside fixing it.** Do not silently fix a bug and leave no trace. Any agent that finds a real defect must add an entry to `AUDIT.md` using the existing format: a severity badge (`🔴`/`🟠`/`🟡`/`⚪`), a short title, the exact file:line citations, a trigger description, and a one-line fix sketch. If the bug is already in `AUDIT.md`, skip to step 2.

2. **When fixing a bug that is already in `AUDIT.md`, mark it as fixed in place.** Update the entry to record that it is resolved — add a `**Status: fixed**` line and the commit or description that fixed it. Never delete a finding without a trace. Closed rounds move to `docs/audit-archive/fixed.md`; there is no `## ✅ Fixed` section in `AUDIT.md` any more (the archive holds 73 closed sections verbatim). `scripts/audit_lint.py`, run in CI, fails any numbered entry that carries no `**Status:**` line and sits under no `**Section status:**`, so an unmarked finding can no longer accumulate silently. The goal is that a fresh agent opening `AUDIT.md` can tell at a glance which bugs are still live and which have already been resolved, so they do not waste time re-fixing or re-investigating something that is done.

3. **Link the fix to its AUDIT.md entry.** When a fix lands for a bug that has an `AUDIT.md` entry, the commit message or PR description must reference the entry number or title so the connection is recoverable. If the fix introduces a new regression test in a `test_fix_roundN.py` file, mention that test in the `AUDIT.md` entry as well.

4. **Do not re-report the same bug.** Before adding a new entry to `AUDIT.md`, search it for the same file:line or same symptom. Duplicate entries confuse future agents and inflate the "live bugs" count.

5. **Read `AUDIT.md` at the start of every bugfix session.** If a previous session already discovered and reported the issue you are about to investigate, you should see it there. Starting from `AUDIT.md` avoids duplicate work and makes it obvious which fixes are still pending.

## Deployment

The live deploy target is the HuggingFace Docker Space `shimen/yapapa` (`./deploy/hf_space.sh`). **Read `.claude/skills/hf-deploy` before touching the deploy path** — it covers the git-lfs prerequisite, the secret-free `git archive` export rule, and the Space's runtime configuration.

## Project rules & skills

- For bug fixes, follow the workflow in `.claude/rules/wiwi-bugfix-workflow.md` (TDD via `.claude/skills/test-driven-development`, root-cause via `.claude/skills/systematic-debugging`, review via `.claude/skills/requesting-code-review`). New bugfix tests go into the next `test_fix_roundN.py` file (see Testing above for how to find the next number).
- Superpowers skills (`/test-driven-development`, `/systematic-debugging`, `/brainstorming`, `/writing-plans`, `/executing-plans`, `/verification-before-completion`, `/using-git-worktrees`) are the methodology for plan → TDD → debug → review → verify.
- ECC skills are the domain library (Python/FastAPI/React/agent orchestration, security scan, etc.); invoke the matching skill for the task.
