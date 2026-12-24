# wiwi — Config Reference

Full reference for `wiwi.yaml` and environment variable interpolation. Config is parsed by Pydantic v2 models in `wiwi/config.py`. All fields have defaults; only `general_settings.master_key` is required to start.

## Config precedence

```
--config flag  >  WIWI_CONFIG env  >  wiwi.yaml
```

Config is loaded in this order:
1. `load_env()` — python-dotenv loads `.env` into `os.environ` (override=False, fills gaps only)
2. Pydantic reads the chosen config file (YAML → typed models)
3. `os.environ/NAME` interpolation resolves inside string values at parse time

## File format

```yaml
# wiwi.yaml — top-level keys (all optional except noted)
general_settings:    {...}
router_settings:     {...}
cache_settings:      {...}
healer:              {...}
model_list:          [...]     # required to serve models
providers:           [...]     # providers referenced by model_list
```

## `general_settings`

```yaml
general_settings:
  master_key: sk-wiwi-master-test        # required: admin auth key (WIWI_MASTER_KEY)
  database_url: os.environ/DATABASE_URL  # default: SQLite in repo root
  redis_url:                             # optional; response cache + rate limiter
  # db_pool_size: 10                     # Postgres only; SQLite ignores these
  # db_max_overflow: 20
  # db_pool_recycle_s: 300
  # shared_database: false               # true when several replicas share this DB
  # reservation_stale_s: 600             # shared-DB budget-reservation reclaim horizon
  max_keys_per_user: 50                  # live virtual keys per owner (admins included)
  trusted_proxies: os.environ/WIWI_TRUSTED_PROXIES  # CSV of proxy CIDRs
```

| Field | Default | Notes |
|---|---|---|
| `master_key` | — | Admin auth key. **No code reads a `WIWI_MASTER_KEY` environment variable directly** — it takes effect only if your config interpolates it, as `wiwi.yaml.example` does with `master_key: os.environ/WIWI_MASTER_KEY`. A literal `master_key:` ignores the env var. Startup fails closed unless this is set or `WIWI_SESSION_SECRET` is. |
| `database_url` | `sqlite+aiosqlite:///wiwi.db` | SQLAlchemy URL. Postgres: `postgresql+asyncpg://...`. `DATABASE_URL` env overrides. SQLite gets `journal_mode=WAL`, `synchronous=NORMAL`, `busy_timeout=5000`, and `foreign_keys=ON` on every connection. |
| `db_pool_size` | `10` | Postgres pool size. Ignored for SQLite. Raise it when the log pump, spend settlement, stats reads, and admission all share the pool under load. |
| `db_max_overflow` | `20` | Postgres overflow connections above `db_pool_size`. Ignored for SQLite. |
| `db_pool_recycle_s` | `300.0` | Postgres connection recycle age. Ignored for SQLite. |
| `shared_database` | `false` | Set `true` when more than one gateway process or replica uses the same database. Startup then reclaims only reservations older than `reservation_stale_s` instead of zeroing every live sibling's in-flight `budget_reserved`. |
| `reservation_stale_s` | `600.0` | Shared-database horizon for reclaiming a crashed process's budget reservation. A live sibling refreshes `reserved_at` on every reserve/release/settle, so its rows survive another replica's startup. Ignored when `shared_database: false`. |
| `redis_url` | `""` | Redis for the shared response cache **and** the rate limiter; requires the `[redis]` extra. `REDIS_URL` env overrides. When set, `RedisRateLimiter` replaces the in-process limiter, so per-key and global rpm/tpm caps are shared across workers. If Redis is unreachable, both backends degrade rather than failing requests. |
| `max_keys_per_user` | `50` | Ceiling on live virtual keys per owner. Applies to real accounts, admins included; only the synthetic master (no `users` row) mints un-owned keys. |
| `trusted_proxies` | `[]` | CIDRs of reverse-proxy peers whose `X-Forwarded-For` may key the abuse throttles **and** whose `X-Forwarded-Proto: https` may set the session cookie's `Secure` flag and the Cline OAuth callback scheme. Empty means those headers are never trusted. Put your proxy here when TLS terminates in front of wiwi. `WIWI_TRUSTED_PROXIES` env overrides, comma- or whitespace-separated. |
| `unpriced_model_policy` | `"warn"` | What a virtual key's `max_budget` means when the resolved model has no pricing row. `warn` (default) serves and tags the request `unpriced_model` in the request log; `admit` serves silently (pre-#323 behaviour); `reject` refuses budget-capped keys with **503** `unpriced_model_error` until an admin prices the model. Uncapped keys and the master key are never affected. |

> **TLS-terminating proxies need `trusted_proxies`.** Uvicorn only maps
> `X-Forwarded-Proto` into the request scheme for `forwarded_allow_ips`
> (loopback by default), so behind an *external* terminator the scheme is
> `http` and wiwi would otherwise set the session cookie without `Secure` and
> build `http://` OAuth callback URLs. Listing the proxy here is what makes
> those decisions correct (rounds 105/106).

> **`host` / `port` / `max_request_body_mb` are not `general_settings`
> fields.** They live under `wiwi_settings` (see below). `log_level` is not a
> config field at all — uvicorn is started with `log_level="info"` and only the
> `--reload` developer path passes it.

> **No `admin_ui_dir` field.** Earlier revisions of this doc listed one. The
> built SPA is located from the `WIWI_STATIC_DIR` environment variable, falling
> back to `Path(__file__).parent / "static"` (`wiwi/server/app.py`); there is no
> config key. The SPA is also mounted at **`/`** with history fallback, not at
> `/admin/ui`.

## `wiwi_settings`

```yaml
wiwi_settings:
  host: 0.0.0.0                   # bind address
  port: 4000                      # bind port
  public_url: ""                  # absolute base URL; when set it wins over the request Host
  drop_params: true               # silently drop params the target provider does not support
  max_request_body_mb: 50         # request body ceiling (Content-Length and chunked/HTTP2)
  store_prompts_in_spend_logs: false
  # Responses API state (spec B). A completed /v1/responses call is stored and
  # may be continued with previous_response_id. ttl_s <= 0 keeps rows forever.
  store_responses: true
  response_store_ttl_s: 86400
  response_store_sweep_interval_s: 300  # TTL sweep cadence; 0 = no background sweeper
  log_retention_days: 30          # prune raw request_logs older than this; 0 = keep forever
  log_max_rows: 10000             # keep at most N raw rows; 0 = unlimited
  log_prune_interval_s: 3600      # seconds between prune sweeps; 0 = startup only
  # -- performance and accounting (defaults preserve strict semantics) --
  spend_batching_enabled: false   # aggregate reservation release + charge
  spend_flush_interval_ms: 250
  spend_flush_max_pending: 1000
  spend_flush_max_dollars_per_key: 1.0
  singleflight_enabled: false     # identical concurrent non-streaming calls share one upstream call
  singleflight_max_flights: 2048
  singleflight_max_waiters: 64
  tool_schema_cache_entries: 256  # NIM schema memo; 0 disables
  http_max_connections: 200       # outbound httpx pool
  http_max_keepalive_connections: 40
  http_keepalive_expiry_s: 30.0
  perf_timings: false             # emit x-wiwi-timings for bench.py
```

| Field | Default | Notes |
|---|---|---|
| `host` | `0.0.0.0` | Bind address. |
| `port` | `4000` | Bind port. |
| `public_url` | `""` | Absolute base URL used when building OAuth callback URLs. Trusted operator config; when set it takes precedence over the request's `Host`, so a TLS-terminating proxy can pin the external scheme/host without `trusted_proxies`. |
| `drop_params` | `true` | Drop request params the target provider does not support instead of erroring. |
| `max_request_body_mb` | `50` | Max request body size in MB. |
| `store_prompts_in_spend_logs` | `false` | Persist full prompt/response content in spend logs. |
| `store_responses` | `true` | Persist `/v1/responses` state so `previous_response_id` and `GET/DELETE /v1/responses/{id}` work. `false` = stateless like before. |
| `response_store_ttl_s` | `86400` | TTL for stored responses; enforced on read and by a background sweeper. `0` keeps them forever. |
| `response_store_sweep_interval_s` | `300` | Seconds between stored-responses TTL sweeps. `0` disables the background sweeper (expiry stays enforced on read). An idle store issues no SQL between puts, so a scale-to-zero Postgres (Neon) can suspend; the cadence only costs compute while rows are actually expiring. |
| `log_retention_days` | `30` | Drop raw `request_logs` rows older than this; 0 keeps forever. Rows are rolled into `request_rollups` first. |
| `log_max_rows` | `10000` | Cap on raw log rows; 0 = unlimited. |
| `log_prune_interval_s` | `3600` | Seconds between prune sweeps; 0 = startup only. Sweeps are skipped entirely (lock included) when nothing was written since the last pass; every 24th tick sweeps anyway for out-of-band writers on a shared database. |
| `spend_batching_enabled` | `false` | Aggregate the admission reservation release and the real charge into one `UPDATE` per key per flush. Off by default: it changes the failure model (an unflushed charge is lost on a process crash, bounded by the interval and caps) and makes spend visible to admission up to one flush interval late. The reservation stays in the DB until the flush, so a crash fails closed. |
| `spend_flush_interval_ms` | `250` | Flush cadence for the spend buffer. Lower values reduce the cross-replica freshness window at the cost of more writes. |
| `spend_flush_max_pending` | `1000` | Flush early when this many charges are buffered, bounding memory and the loss window. |
| `spend_flush_max_dollars_per_key` | `1.0` | Flush early when one key's buffered charges reach this amount. `0` disables the dollar trigger. |
| `singleflight_enabled` | `false` | Identical concurrent non-streaming requests share one upstream call. Off by default because it changes billing: the leader is charged once and joiners are logged with the shared usage and `cost=0`. Excludes streaming requests and requests with builtin tools. |
| `singleflight_max_flights` | `2048` | Maximum concurrent in-flight keys before new callers bypass dedupe and run independently. |
| `singleflight_max_waiters` | `64` | Maximum waiters per key before additional callers bypass and run independently, so a hot key cannot become a head-of-line queue. |
| `tool_schema_cache_entries` | `256` | Bounded memo for NIM's sanitized tool schemas, keyed by a canonical hash of the rendered tools. `0` disables the memo. |
| `http_max_connections` | `200` | Outbound `httpx` connection pool ceiling for provider calls. The old httpx default (100) queues streams behind the pool under high fan-out. |
| `http_max_keepalive_connections` | `40` | Keep-alive connections retained in the outbound pool. |
| `http_keepalive_expiry_s` | `30.0` | Idle keep-alive expiry for the outbound pool. |
| `perf_timings` | `false` | Emit `x-wiwi-timings` (per-stage milliseconds: `decode`, `auth`, `admit`, `dispatch`, `upstream`, `encode`) so `scripts/bench.py` can attribute latency. Streaming responses carry only the first four. Off by default; the marks cost a few `monotonic()` calls per request. |

**Spend batching and crash safety.** The batched path keeps the admission reservation in the database until the flush. If the process dies before a flush, the reservation remains (headroom shrinks, fail closed) and the buffered charge is lost; the flush interval and the two caps bound that exposure, and a key near its budget is flushed synchronously. With `shared_database: true`, startup reclaims only reservations older than `reservation_stale_s`, so a sibling replica's live reservation is not erased. With `spend_batching_enabled: false`, the original two-write path is used.

**Singleflight billing.** The leader pays for the upstream call and logs the real usage. Joiners are served from the leader's encoded payload, rebased onto their own request id, logged with the shared usage and `cost=0`, and carry `x-wiwi-singleflight: JOINED`. Different virtual keys never share a flight because the key includes `key_id`.

## `router_settings`

```yaml
router_settings:
  routing_strategy: simple-shuffle       # simple-shuffle | least-busy | latency-based
  num_retries: 2                         # attempts per deployment before fallback
  timeout: 120.0                         # gateway-wide per-request timeout (seconds)
  allowed_fails: 3                       # consecutive fails before a key cools
  cooldown_time: 30.0                    # key cooldown seconds
  fallbacks: {}                          # model_name → [model_name, …]
  context_window_fallbacks: {}           # model_name → [larger-context model, …]
  model_group_alias: {}                  # alias name → model_name (or {model, weight})
  global_rpm: null                       # gateway-wide rpm ceiling; null = unset
  global_tpm: null                       # gateway-wide tpm ceiling; null = unset
  cycle_every_n: 3                       # advance the WRR cursor every N requests; 0 disables
  failover_mode: any_error               # any_error | standard
  key_max_consecutive_fails: 5           # permanent retirement threshold (any_error mode)
  prometheus_enabled: false
  prometheus_path: /metrics              # must be a literal path starting with "/"
  # -- affinity --
  session_affinity: false
  session_affinity_ttl_s: 600.0
  prefix_affinity: false                 # pin a stable system+tools prefix
  prefix_affinity_ttl_s: 600.0
```

Streaming resilience and journal knobs live here too — see the tables below.

| Field | Default | Notes |
|---|---|---|
| `routing_strategy` | `simple-shuffle` | `simple-shuffle`, `least-busy`, or `latency-based`. |
| `num_retries` | `2` | Attempts per deployment before moving on. `0` still allows one failover *within* a deployment's key pool when a `429` names its own `Retry-After` (that cools the key, not the deployment — AUDIT #597); it never enters a fallback group. |
| `timeout` | `120.0` | Gateway-wide per-request timeout, used for any provider that does not set its own `timeout_s`. A deployment's `wiwi_params.timeout` overrides both. |
| `allowed_fails` | `3` | Consecutive failures before a key enters cooldown. |
| `cooldown_time` | `30.0` | Key cooldown, in seconds. |
| `fallbacks` | `{}` | `model_name` → ordered list of fallback model names. |
| `context_window_fallbacks` | `{}` | `model_name` → list of larger-context models to overflow into. |
| `model_group_alias` | `{}` | Client-facing alias → `model_name`, or a `{model, weight}` entry. Aliases live here, **not** on the model entry. |
| `global_rpm` / `global_tpm` | `None` | Gateway-wide ceilings. `null` = unset. |
| `cycle_every_n` | `3` | Force the WRR cursor forward every N requests served by the same provider or key, so traffic actually rotates. `0` keeps weight-driven WRR only. |
| `failover_mode` | `any_error` | `any_error` rotates to the next key on any non-200 while still counting consecutive fails; `standard` keeps 429/5xx-only cooldown behaviour. With no other live key to rotate to, a deployment fault (408/5xx/529) is charged to the deployment, not the key: the request takes its `num_retries` on that key, and the account's other models stay up (AUDIT #627). |
| `key_max_consecutive_fails` | `5` | Consecutive failures before a key is permanently retired. Only relevant in `any_error`; 401/403 count twice. |
| `prometheus_enabled` | `false` | Enables the `/metrics` endpoint. |
| `prometheus_path` | `/metrics` | Must be a literal path starting with `/` and contain no `{}` — `create_app` registers it with `@app.get(...)`, so a non-literal path fails the whole gateway at boot. |

### Streaming resilience

| Field | Default | Notes |
|---|---|---|
| `stream_idle_timeout_s` | `30.0` | Max seconds **between upstream content chunks** before the stream is aborted. Once content has flowed, a gap this long really is a dead connection. |
| `stream_first_chunk_timeout_s` | `300.0` | Max seconds the upstream may stay silent **before its first content chunk**. Separate from, and larger than, `stream_idle_timeout_s` because silence there is normal, not diagnostic: a reasoning model can queue and think for minutes before its first token, and charging that against the inter-chunk watchdog cut healthy long generations. A stall inside this budget is retryable — the client has received nothing yet, so the request fails over to another deployment. `<= 0` falls back to `stream_idle_timeout_s`. |
| `stream_ping_interval_s` | `15.0` | SSE keep-alive ping cadence — a long thinking phase emits no upstream bytes and an idle proxy reaps the connection. `0` disables. Keep below whichever timeout governs the current phase. |
| `stream_loop_detection` | `true` | Abort on a non-terminating upstream loop. |
| `stream_loop_limit` | `100` | Identical consecutive chunks before aborting. |
| `stream_coalesce` | `false` | Coalesce `TextDelta`s under backpressure. |
| `stream_coalesce_max_bytes` | `8192` | Byte ceiling per coalesced flush. |
| `stream_coalesce_max_ms` | `50.0` | Time ceiling per coalesced flush. |
| `stream_resume` | `"off"` | `off`, `content_only`, or `enabled`. Mid-stream failover retries on a fallback deployment with partial output prepended. A resume never goes back to a credential that already failed this stream while another is available, so with one key and no other deployment the drop is reported at once. |
| `stream_resume_max_retries` | `1` | Mid-stream resume attempts. |
| `stream_event_ids` | `true` | Assign monotonic SSE event ids for `Last-Event-ID` resumption. On by default: the stream journal is on by default too, and a reconnecting client can only name the frame it stopped at if the frames carry an id. |
| `stream_grace_drain_s` | `0.0` | On client disconnect, keep pumping upstream for accurate billing. `0` cancels immediately. |

### Load shedding, priority lanes and session affinity

Three admission controls for a gateway fronting a shared upstream pool. All are
**off by default**: with no configuration the router behaves exactly as before.

| Field | Default | Notes |
|---|---|---|
| `max_inflight` | `None` | Concurrency ceiling per deployment. `None` is uncapped. A model's own `wiwi_params.max_inflight` overrides this for that model. |
| `inflight_retry_after_s` | `1.0` | `Retry-After` sent with a shed `503`. Deliberately short — a slot frees as soon as any in-flight request returns. |
| `priority_lanes` | `{}` | Lane name → share of a deployment's concurrency that lane may hold. Shares must each be in `(0, 1]` and sum to at most `1.0`. |
| `default_lane` | `"bulk"` | Lane used by a key with no `priority` set, and the fallback for a lane name not in `priority_lanes`. |
| `session_affinity` | `false` | Pin a client session to the deployment that served it. |
| `session_affinity_ttl_s` | `600.0` | How long a session stays pinned before it may be re-pinned. |
| `prefix_affinity` | `false` | Pin a stable leading prefix (the leading system messages plus the tool definitions) to the deployment that served it, so the provider's own prompt cache keeps hitting. A preference, not a binding: the pin is ignored when the deployment is cooling, excluded, above this request's lane ceiling, or outside the TTL. |
| `prefix_affinity_ttl_s` | `600.0` | How long a prefix stays pinned. Pins are bounded at 4096 entries; the oldest is evicted when the map is full. |

**503, not 429.** A shed request is refused with `503` and the configured
`Retry-After`. This is deliberately distinct from an rpm/tpm cap, which is `429`
with a real horizon: 429 means "this quota is spent, come back in N seconds", 503
means "this server is full right now". Shed requests are **not** queued — a queue in
front of an already-saturated upstream only turns 503s into timeouts.

**Lanes partition capacity; they do not reserve it.** A lane's share is capacity
it may *use*, not capacity taken away from other lanes. With
`max_inflight: 4` and `{"interactive": 0.5, "bulk": 0.25}`:

| `inflight` | bulk (ceiling 1) | interactive (ceiling 2) |
|---|---|---|
| 0 | admitted | admitted |
| 1 | **refused** | admitted |
| 2 | refused | **refused** |
| 3 | refused | refused (at the deployment's own cap) |

Each ceiling is `max(1, ceil(max_inflight × share))`. The `max(1, …)` keeps a
tiny lane usable: without it a 1% lane on a small pool computes to 0 slots and
deadlocks itself out entirely. Master-key requests are always admitted at the full
cap — a lane boundary must never refuse an operator's request.

**Affinity is a preference among healthy candidates, never a retry policy.** A pin
is honoured only while its deployment is available, below this request's lane
ceiling, and inside the TTL; it is also ignored once the deployment has failed this
request. There is no "sticky anyway" path, because a stale pin to a cooling
deployment is the exact failure affinity exists to prevent.

```yaml
router_settings:
  max_inflight: 8
  inflight_retry_after_s: 2.0
  priority_lanes:
    interactive: 0.8
    bulk: 0.2
  default_lane: bulk
  session_affinity: true
  session_affinity_ttl_s: 900
  prefix_affinity: true
  prefix_affinity_ttl_s: 600
```

Clients opt into affinity with an `x-wiwi-session-id` header (or a `session_id`
query parameter, for clients that cannot set headers); the value is truncated to
128 characters. Affinity state is per process, like the in-memory rate limiter.
With Redis configured, cache entries and rate limits are shared, but affinity pins
are not — a multi-instance gateway pins per instance.

`prefix_affinity` needs no client header: it hashes the leading system messages plus
the tool definitions and pins that prefix to the deployment that served it, so the
provider's own prompt cache keeps hitting across turns. It is a preference among
healthy candidates — ignored when the pinned deployment is cooling, excluded, above
this request's lane ceiling, or past the TTL — and the pin map is bounded at 4096
entries, oldest evicted first.

### Stream journal

Encoded SSE frames are appended to a per-request JSONL file, so a client reconnecting with `x-wiwi-stream-id` + `Last-Event-ID` replays even after a wiwi restart. **On by default.** Journals are key-scoped — readable only by the virtual key that created them. Appends are buffered in memory (64 KiB or 50 ms, whichever comes first) and the terminal record is written directly; every replay read flushes the active journal first, so a reconnect never misses a frame still in the buffer.

| Field | Default | Notes |
|---|---|---|
| `stream_journal_enabled` | `true` | Master switch. |
| `stream_journal_dir` | `.wiwi/journals` | Journal directory. **Relative paths resolve against the process CWD** — in the Docker image that is `/app`, which is not writable by the `wiwi` user, so the image sets `WIWI_STREAM_JOURNAL_DIR=/data/journals`. Override the env var to point it at persistent storage; wiwi logs `stream_journal_dir_unwritable` with the resolved absolute path at startup if the directory cannot be created. |
| `stream_journal_ttl_s` | `600.0` | Journals older than this are swept at startup and opportunistically at finish. |
| `stream_journal_max_bytes` | `1048576` | Per-journal byte cap (1 MiB). |

## `cache_settings`

```yaml
cache_settings:
  enabled: false                         # default: off
  ttl_s: 3600.0                          # cache TTL in seconds
  max_entries: 1024                      # LRU cap
  bypass_header: x-wiwi-no-cache         # request header forcing a one-call bypass
  max_bytes: 0                           # optional byte budget for memory backend (0 = off)
  stale_grace_s: 0.0                     # stale-while-revalidate window (0 = off)
  xfetch_enabled: false                  # probabilistic early refresh before TTL expiry
  xfetch_beta: 1.0                       # XFetch aggressiveness multiplier
  compress_min_bytes: 1024               # zlib-compress Redis payloads >= this size (0 = off)
  semantic_enabled: false                # opt-in paraphrase cache (requires embeddings endpoint)
  semantic_threshold: 0.96               # min cosine similarity for a semantic hit
  semantic_max_entries: 256              # in-memory vector index size cap
  semantic_base_url: ""                  # OpenAI-compatible base URL, e.g. https://api.openai.com/v1
  semantic_api_key: ""                   # supports os.environ/EMBEDDINGS_API_KEY
  semantic_embedding_model: ""           # embedding model name for POST /embeddings
  semantic_timeout_s: 10.0               # embedding HTTP timeout
```

| Field | Default | Notes |
|---|---|---|
| `enabled` | `false` | Response cache is off by default. |
| `ttl_s` | `3600.0` | Time-to-live for cached responses. `<= 0` disables the cache (never serve, never store) and logs one `response_cache_disabled_by_ttl` warning at startup. |
| `max_entries` | `1024` | LRU eviction cap (memory backend only). |
| `bypass_header` | `x-wiwi-no-cache` | Send this header to skip exact cache, semantic cache, and singleflight for one call. |
| `max_bytes` | `0` | Total cached-payload byte budget for the memory backend (LRU eviction under budget; single oversized entries are skipped). |
| `stale_grace_s` | `0.0` | When > 0, an entry older than `ttl_s` but within `ttl_s + stale_grace_s` is served immediately as `x-wiwi-cache: STALE` and refreshed once in the background (billed/accounted like a normal upstream request). |
| `xfetch_enabled` / `xfetch_beta` | `false` / `1.0` | XFetch probabilistic early refresh using observed average fill latency; a recomputing caller refreshes upstream and overwrites the entry. |
| `compress_min_bytes` | `1024` | Redis backend compresses larger payload bodies with stdlib `zlib` (`"comp": "zlib"` marker). Uncompressed/legacy entries still decode. |
| `semantic_*` | off | Serves paraphrased prompts on semantic similarity >= `semantic_threshold` (cosine of last user message embeddings). Scoped to the same virtual key + surface + model group, admitted by `is_cacheable_request`, checked fresh-only against the exact backend, and rebased to the serving request's `id`. Requires `enabled: true` plus all three of `semantic_base_url`, `semantic_api_key`, `semantic_embedding_model` (otherwise logs a startup warning and stays off). |

The response cache is exact-match: same normalized IR + group + surface + key id → same cached response. Not used for streaming requests or requests with builtin tools.

A hit is replayed under the **serving** request's identity: the response `id` and `created`/`created_at` belong to the request being answered (so on `/v1/responses` the returned `resp_…` id resolves through `GET /v1/responses/{id}` and `previous_response_id`), while the rest of the body is byte-identical to the entry that produced it.

There is no `backend` field. The backend is chosen from `general_settings.redis_url` (or `REDIS_URL`): Redis when set **and** the `[redis]` extra imports, otherwise in-process memory. The same URL also selects `RedisRateLimiter` for rate limiting, so the response cache and the limiter share one Redis configuration.

## `healer`

```yaml
healer:
  enabled: false                         # default: off
  tick_s: 30.0                           # sweep cadence
  probe_timeout_s: 10.0                  # per-probe timeout
  max_probes_per_sweep: 8                # blast-radius cap per tick
  min_probe_interval_s: 30.0             # earliest re-probe of the same target
  probe_backoff_base_s: 60.0             # per-target circuit base on failed probes
  probe_backoff_cap_s: 3600.0            # …capped here
  probes_to_restore: 2                   # consecutive healthy probes before restore
  probation_weight: 0.5                  # WRR weight multiplier while on probation
```

| Field | Default | Notes |
|---|---|---|
| `enabled` | `false` | `HealthHealer` is off by default — probes spend real provider money, same opt-in ethos as `cache_settings`. |
| `tick_s` | `30.0` | Seconds between sweeps. |
| `probe_timeout_s` | `10.0` | Per-probe timeout. |
| `max_probes_per_sweep` | `8` | Parallel 1-token probe slots per tick. |
| `min_probe_interval_s` | `30.0` | Earliest re-probe of the same target. |
| `probe_backoff_base_s` | `60.0` | Per-target circuit-breaker base on failed probes. |
| `probe_backoff_cap_s` | `3600.0` | Ceiling for that backoff. |
| `probes_to_restore` | `2` | Consecutive healthy probes before a target is restored. |
| `probation_weight` | `0.5` | WRR weight multiplier while a restored key sits in probation. Clamped to `(0, 1]` — at `0` the key could never be picked again and so could never graduate. |

The healer probes cooling/invalid keys and cooled deployments with a 1-token completion and restores them early into a *probation* state (reduced WRR weight until it graduates).

## `telemetry`

OpenTelemetry OTLP/HTTP trace export. **Off by default**, and free when off: with
`enabled: false` the gateway never imports the SDK. Requires the `otel` extra
(`uv pip install -e '.[otel]'`); without it, enabling this logs
`telemetry_extra_missing` and stays a no-op — tracing is never a serving
dependency, so a missing extra or an unreachable collector cannot fail a request.

```yaml
telemetry:
  enabled: false
  endpoint: http://localhost:4318/v1/traces   # OTLP/HTTP (the /v1/traces path)
  service_name: wiwi
  sample_ratio: 1.0
  export_timeout_s: 10.0
  headers:
    authorization: Bearer <token>
```

| Field | Default | Notes |
|---|---|---|
| `enabled` | `false` | Master switch. |
| `endpoint` | `""` | Collector URL. Enabling without one warns and stays off. |
| `service_name` | `wiwi` | Becomes the `service.name` resource attribute. |
| `sample_ratio` | `1.0` | Applied to trace **roots** only (`ParentBased`): a sampling decision already made by the caller is kept, so a sampled inbound request is always recorded. |
| `export_timeout_s` | `10.0` | Bounds one export attempt. The exporter is synchronous and retries a dead collector; without a cap a single unreachable endpoint can stall process shutdown. |
| `headers` | `{}` | Extra HTTP headers for the collector (e.g. a vendor token). |

**What is emitted.** One `wiwi.request` span per request (`wiwi.surface`,
`wiwi.request_id`, `wiwi.model`, then `wiwi.status`, `wiwi.cost`,
`wiwi.errored`, and — for streams — `wiwi.streamed`, `wiwi.chunks`,
`wiwi.ttft_ms`), with children:

| Span | Meaning |
|---|---|
| `wiwi.upstream` | One per upstream attempt (so each retry is its own span): `wiwi.deployment`, `wiwi.provider`, `wiwi.attempt`, `wiwi.attempt_status`, `wiwi.latency_ms`. A failed attempt closes with status **ERROR** (`http_<status>`), a clean one UNSET, so collector error filters and APM error rates count it. |
| `wiwi.retrieve` | A `previous_response_id` transcript read (stateful Responses): `wiwi.found`. |
| `wiwi.persist` | A stored response write: `wiwi.store_id`. |

Responses carry `x-wiwi-trace-id: <32-hex>` alongside `x-wiwi-request-id` when
tracing is on — on **success and error** responses alike, so a caller reporting a
failed request can still quote the exact trace. A resumed stream (mid-stream
failover) continues the same trace: the resumed attempt's span is parented on the
request span, not started as a new root.

**Propagation.** A valid inbound W3C `traceparent` is continued — the request
span becomes its child and keeps the caller's trace id. Each outbound upstream
request carries the `traceparent` of **its own attempt span**, so retries appear
as distinct children rather than duplicates under one hop.

**Never emitted:** prompt or response text. `store_prompts_in_spend_logs`
governs content capture and writes to the database, not to a collector.

## `realtime`

The Realtime WebSocket surface, `WS /v1/realtime`. See
[API_REFERENCE.md](API_REFERENCE.md) § `WS /v1/realtime` for the wire contract.

| Field | Default | Notes |
|---|---|---|
| `enabled` | `false` | Master switch. With it off the route does not exist, so a client gets a 404 rather than a socket that refuses later. |
| `allow_key_in_query` | `false` | Accept `?key=` in addition to the `Authorization` / `x-api-key` headers. Off by default: a query string lands in proxy logs, browser history and access logs. Needed by browser `WebSocket`, which cannot set headers. |
| `idle_timeout_s` | `300.0` | Close a session with no traffic in either direction for this long. A realtime session is idle far more often than busy. |
| `max_session_s` | `3600.0` | Absolute session lifetime. A forgotten socket must not hold a deployment's concurrency slot forever; clients are expected to reconnect. |

Enabling the surface does not by itself enable realtime on any provider: an
adapter must also declare a `realtime_url`. Today that is `openai`,
`openai-compatible`, `gmicloud` and `bai` (the four sharing the OpenAI wire
shape). Everything else answers `501` at upgrade rather than dialling a URL that
does not exist — see [PROVIDERS.md](PROVIDERS.md) § Realtime.

```yaml
realtime:
  enabled: true
  allow_key_in_query: false   # only for browser clients, and understand the logs
  idle_timeout_s: 300
  max_session_s: 3600
```

## `model_list`

Array of model groups. Each entry names a group (`model_name`) and one or more deployments (`wiwi_params`), each pointing at a provider **account** and a provider-native model id.

```yaml
model_list:
  - model_name: gpt-4o                    # what clients request
    wiwi_params:
      provider: openai-main               # REQUIRED: a `name` from providers:, not a provider type
      model: gpt-4o                       # REQUIRED: provider-native model id
      weight: 1                           # WRR weight within the group
      max_tokens: 4096
      timeout: 120.0                      # overrides providers[].timeout_s and router_settings.timeout
      rpm: null                           # optional per-deployment rate cap
      tpm: null
```

| Field | Required | Notes |
|---|---|---|
| `model_name` | yes | Canonical group name clients request. |
| `wiwi_params.provider` | yes | The `name` of a `providers:` entry — an *account*, not a provider type. Startup fails if it does not resolve. |
| `wiwi_params.model` | yes | Provider-native model id, e.g. `gpt-4o` or `anthropic/claude-…`. |
| `wiwi_params.weight` | no | Default `1`. WRR weight within the group. Must be `>= 1`; a `0` starves the group's other deployments. |
| `wiwi_params.max_tokens` | no | Cap on `max_tokens` for this deployment. |
| `wiwi_params.rpm` / `tpm` | no | Per-deployment rate ceilings. |
| `wiwi_params.max_inflight` | no | Overrides `router_settings.max_inflight` for this model alone — cap an expensive model harder than its siblings on the same provider. |
| `wiwi_params.timeout` | no | Overrides both `providers[].timeout_s` and `router_settings.timeout`. |
| `wiwi_params.extra_headers` | no | Extra headers merged into the upstream request. |
| `wiwi_params.extra_body` | no | Extra JSON merged into the upstream body — e.g. OpenRouter's `provider: {only: [...]}` routing pin. |
| `wiwi_params.prompt_cache` | no | Opt-in Anthropic `cache_control` breakpoints on the stable prefix. |
| `wiwi_params.prompt_cache_min_tokens` | no | Minimum estimated prefix tokens before a breakpoint is added; `null` uses the adapter default (1024). |

To give a model a second name, use `router_settings.model_group_alias` — there is no `model_aliases` field on a model entry. Repeat a `model_name` with another `wiwi_params` block to add a deployment to a group.

## `providers`

**A list of provider *accounts*, not a map.** Each entry has a `name` (what `wiwi_params.provider` refers to) and a `provider` (one of the 12 `PROVIDER_TYPES`), plus a pool of `keys`.

```yaml
providers:
  - name: openai-main                     # account name; what model_list points at
    provider: openai                      # one of PROVIDER_TYPES
    base_url: https://api.openai.com/v1    # optional; this is the default
    timeout_s: 120                        # optional; falls back to router_settings.timeout
    round_robin: true                     # true = smooth weighted round-robin; false = label order
    enabled: true                         # false takes the account out of rotation (keys kept)
    extra_headers: {}                     # optional
    alias_id: null                        # optional caller-facing alias
    keys:                                 # at least one required
      - {label: main, key: os.environ/OPENAI_API_KEY, weight: 3}
      - {label: backup, key: os.environ/OPENAI_API_KEY_2, weight: 1}
```

There is no `api_key` field and no `budget_cap` field on a provider — keys live in the `keys` pool, and budgets belong to **virtual keys**, not providers.

| Field | Default | Notes |
|---|---|---|
| `name` | — | **Required.** Unique account name. |
| `provider` | — | **Required.** One of the 12 `PROVIDER_TYPES`. |
| `base_url` | per type | See the table below. |
| `timeout_s` | `None` | Falls back to `router_settings.timeout` when unset. |
| `round_robin` | `true` | `true` selects keys by smooth weighted round-robin; `false` takes the first available key in label order. |
| `enabled` | `true` | `false` removes the whole account from rotation: every deployment backed by it reports unavailable and no key is selected. Keys and deployments are kept; the admin console toggles and bulk-updates this flag. |
| `extra_headers` | `{}` | Extra headers on every upstream request for this account. |
| `alias_id` | `None` | When set, clients can request a model by this alias. Providers sharing an alias pool into one cross-provider weighted round-robin. |
| `keys` | — | **Required**, at least one. Each has `label`, `key`, `weight` (`>= 1`), `enabled`. |

### Provider types and default base URLs

`provider:` must be one of the 12 entries in `PROVIDER_TYPES`. Defaults come from `BUILTIN_PROVIDER_TYPES` in `wiwi/router/router.py`.

| `provider` | Default `base_url` | Auth |
|---|---|---|
| `openai` | `https://api.openai.com/v1` | `Authorization: Bearer` |
| `anthropic` | `https://api.anthropic.com/v1` | `x-api-key` + `anthropic-version` |
| `gemini` | `https://generativelanguage.googleapis.com/v1beta` | `?key=` querystring |
| `openai-compatible` | — (**required**) | `Authorization: Bearer` |
| `openrouter` | `https://openrouter.ai/api/v1` | `Authorization: Bearer` |
| `gmicloud` | `https://api.gmi-serving.com/v1` | `Authorization: Bearer` |
| `bai` | `https://api.b.ai/v1` | `Authorization: Bearer` |
| `nvidia-nim` | `https://integrate.api.nvidia.com/v1` | `Authorization: Bearer` |
| `cline` | `https://api.cline.bot/api/v1` | OAuth → `Bearer workos:<token>` |
| `opencode` | `https://opencode.ai/inference/openai/v1` | per-wire (Bearer / `x-api-key` / `x-goog-api-key`) |
| `hermes` | `https://inference-api.nousresearch.com/v1` | `Authorization: Bearer` (API key or OAuth device-code token) |
| `ifm` | `https://api.ifm.ai/v1` | `Authorization: Bearer` (+ `X-Session-ID` conversation affinity) |

The `anthropic` default ends in `/v1` because the adapter appends only `/messages` — setting `https://api.anthropic.com` produces the invalid endpoint `api.anthropic.com/messages`.

```yaml
# A self-hosted OpenAI-format endpoint
providers:
  - name: my-ollama
    provider: openai-compatible
    base_url: http://localhost:11434/v1     # required for this type
    keys:
      - {label: local, key: "not-needed"}
```

**`nvidia-nim`** has JSON Schema quirks: it rejects boolean subschemas (`"additionalProperties": true`) and parameters named `type`. wiwi adapts tool schemas automatically via `nim_tool_schema.py` / `nim_native_tools.py`. See [PROVIDERS.md](PROVIDERS.md).

**`cline`** is OAuth, and there is **no** `client_id` / `client_secret` in config — `cline_oauth.py` states "no client_id / no PKCE". Connect through the admin UI or the OAuth endpoints, then the access/refresh token lands in the key pool. Tokens refresh on demand, which is what makes requests survive a 401. **`hermes`** (Nous Portal) connects the same way, but via OAuth 2.0 device authorization (`/console/hermes-oauth`); the device-code call bootstraps the account, so no key is needed up front. Each Hermes account is stored as its own pool key, so connecting several gives them a shared round-robin pool (each account has its own refresh token and rate-limit bucket); a background sweeper rotates each token before it expires, and a mid-session `401` rotates it on demand and retries once. See [PROVIDERS.md](PROVIDERS.md).

**`opencode`** routes per-model across four upstream protocols and refreshes its `opencode/<version>` User-Agent live.

### Provider key pool

A provider account holds multiple real API keys with weights (each `>= 1`). The router picks a key from the pool on each request, using smooth weighted round-robin when `round_robin: true`. Key states are `active`, `cooling` (after repeated failures), `invalid` (failed auth), `disabled`, and `probation` (healer-restored, reduced WRR weight until it graduates).

Keys are also managed at runtime through the admin API (`/admin/providers/{name}/keys`), which layers over whatever the config file declared.

## `os.environ/NAME` interpolation

Any string value in config can use `os.environ/NAME` to read from environment. Missing env vars resolve to empty string (doesn't crash). Providers with empty keys after interpolation are filtered out at startup.

```yaml
keys:
  - {label: main, key: os.environ/OPENAI_API_KEY}   # reads OPENAI_API_KEY env
base_url: os.environ/BASE_URL                        # reads BASE_URL env
```

This is the recommended way to keep secrets out of config files.

## `DATABASE_URL` env override

`DATABASE_URL` overrides `general_settings.database_url` regardless of config file content:

```bash
DATABASE_URL=postgresql+asyncpg://user:pass@host/db wiwi --config wiwi.yaml
```

### Managed Postgres (Neon, Supabase, Railway)

Both backends accept the connection string a managed provider prints, verbatim:

- **Every scheme spelling** works: `postgres://`, `postgresql://`, and SQLAlchemy's
  `postgresql+asyncpg://` / `postgresql+psycopg://` / `postgresql+psycopg2://` (the driver suffix
  is stripped before the pool is created). Surrounding whitespace/newlines are trimmed, so a value
  pasted out of a dashboard is usable as-is.
- **TLS follows the URL.** Neon prints `?sslmode=require`, which both backends honour as "TLS, no
  certificate verification" — exactly libpq's `require`. With no `sslmode` the default still
  negotiates TLS first and falls back to plaintext, so a local/containerised server keeps working.
- **Pooled endpoints work.** A `-pooler` host (Neon's PgBouncer) or `?pgbouncer=true` disables the
  Rust backend's server-side prepared-statement cache; without that, the second query on a pooled
  connection fails with `prepared statement "sqlx_s_1" does not exist`. `channel_binding=require`
  and other libpq-only parameters are ignored rather than rejected.
- **Integer columns read at any width.** Postgres `SMALLINT`/`INTEGER`/`BIGSERIAL` columns decode
  into the same reader as `BIGINT` (`SERIAL` and `INTEGER` are INT4, not INT8), which is what the
  shipped DDL uses — see `rs.md` §10.

## `.env` loading

`load_env()` (python-dotenv) loads `.env` from the CWD if it exists. Existing environment variables are never overwritten — `.env` only fills gaps. Provider keys, `DATABASE_URL`, `WIWI_MASTER_KEY`, `WIWI_CONFIG` all work from `.env`.

## Environment variables (runtime knobs)

| Variable | Effect |
|---|---|
| `WIWI_CONFIG` | Inline YAML for the whole config (not a file path — a bare path is parsed as YAML and rejected). Overrides the `wiwi.yaml` default; use `--config` for a file. |
| `WIWI_MASTER_KEY` | **Not read by code.** Works only because `wiwi.yaml.example` interpolates it as `master_key: os.environ/WIWI_MASTER_KEY`. |
| `DATABASE_URL` | Overrides `general_settings.database_url`. |
| `REDIS_URL` | Overrides `general_settings.redis_url`. |
| `WIWI_TRUSTED_PROXIES` | Overrides `general_settings.trusted_proxies`. Comma- or whitespace-separated CIDRs, e.g. `10.0.0.0/8,127.0.0.1/32`. Unset/empty trusts no forwarded header (fail-closed, AUDIT #73). This is the knob to set when TLS terminates at a proxy in front of a container whose `wiwi.yaml` is baked into the image. |
| `WIWI_BACKEND` | Which implementation serves the gateway: `python` (default; alias `py`) or `rust` (alias `rs`). Read by `docker/entrypoint-backend.sh` and by `start.sh` for local dev, which reads it from the environment **or** the repo-root `.env` — the backends load `.env` themselves, but the selector is consumed by the shell before either process starts. The real environment wins over `.env`, and an unrecognized value is a hard error, not a silent fallback. In Docker the Rust binary is only compiled when the build arg `WIWI_BACKEND` selects `rust`/`rs` (`docker build --build-arg WIWI_BACKEND=rust`; compose passes it from the environment), so switching backends needs a rebuild. |
| `WIWI_SESSION_SECRET` | Session signing key (32-byte hex). Defaults to the master key (the process refuses to start with neither). |
| `WIWI_STATIC_DIR` | Directory holding the built SPA (default: `wiwi/server/static`). |
| `WIWI_PORT` | Backend port used by `start.sh` (default 4000). The CLI's own `--port` flag is authoritative when given. |
| `PORT` | The listen port a hosting platform injected. Railway (and the PaaS convention it follows) sets `PORT` and expects the process to answer on it — its edge proxy and its healthcheck both talk to that port, so a gateway on 4000 is reported unhealthy. Read by the CLI, below `--port` and above `wiwi_settings.port`; an empty or non-numeric value is ignored (platforms inject empty values for variables that are not set), so a HuggingFace Space — which injects no `PORT` and answers on the port its manifest names — is unaffected. The shipped image's `HEALTHCHECK` follows the same variable. |
| `WIWI_RELOAD` | `0` disables `--reload` in `start.sh` (reload is on by default there; the CLI flag is `--reload`). |
| `WIWI_RELOAD_DIRS` | Comma-separated dirs to watch in reload mode. |
| `WIWI_BIN` | Path to the wiwi binary (for `start.sh`). |
| `FORWARDED_ALLOW_IPS` | Uvicorn's own trusted-proxy list for `X-Forwarded-*` mapping into the request scheme/client. Independent of `general_settings.trusted_proxies`, which wiwi applies itself. |

## config.py models

All config is parsed through Pydantic v2 models in `wiwi/config.py`:

- `WiwiConfig` — top-level aggregate (`providers`, `model_list`, `router_settings`, `general_settings`, `wiwi_settings`, `cache_settings`, `healer`)
- `GeneralSettings` — `master_key`, `database_url`, `redis_url`, `max_keys_per_user`, `trusted_proxies`, `db_pool_size`, `db_max_overflow`, `db_pool_recycle_s`, `shared_database`, `reservation_stale_s`
- `WiwiSettings` — `host`, `port`, `public_url`, `drop_params`, `max_request_body_mb`, `store_prompts_in_spend_logs`, `store_responses`, `response_store_ttl_s`, `response_store_sweep_interval_s`, `log_retention_days`, `log_max_rows`, `log_prune_interval_s`, `spend_batching_enabled`, `spend_flush_interval_ms`, `spend_flush_max_pending`, `spend_flush_max_dollars_per_key`, `singleflight_enabled`, `singleflight_max_flights`, `singleflight_max_waiters`, `tool_schema_cache_entries`, `http_max_connections`, `http_max_keepalive_connections`, `http_keepalive_expiry_s`, `perf_timings`
- `RouterSettings` — routing strategy, retries, timeouts, cooldowns, fallbacks, streaming + journal knobs, Prometheus, cycle + failover policy, `session_affinity`/`session_affinity_ttl_s`, `prefix_affinity`/`prefix_affinity_ttl_s`
- `CacheSettings` — enabled, ttl_s, max_entries, bypass_header
- `HealerSettings` — enabled, tick_s, probe_timeout_s, max_probes_per_sweep, probation_weight, etc.
- `ProviderDef` — per-provider config (`base_url`, `timeout_s`, `extra_headers`, `round_robin`, `enabled`, `keys`, `alias_id`)
- `KeyDef` — provider key entry (`label`, `key`, `weight`, `enabled`)
- `DeploymentParams` — per-deployment overrides (`provider`, `model`, `weight`, `max_tokens`, `rpm`, `tpm`, `timeout`, `extra_headers`, `extra_body`, `prompt_cache`, …)
- `ModelEntry` — model_list entry (`model_name`, `wiwi_params`)

`PROVIDER_TYPES` is a module-level tuple in `config.py` listing all 13 provider types. It is the single source of truth — the router, admin API, and Pydantic schema all reference it.

## Validation at startup

Config fails fast at startup:
- Unknown provider types in `model_list` → error
- Provider referenced by `model_list` but not in `providers` → error
- `router_settings.prometheus_path` that is not a literal path starting with `/` → error
- Empty required fields → error

The import-time assert in `wiwi/providers/registry.py` checks that every `PROVIDER_TYPES` entry has a matching branch in `get_adapter()`. Adding a provider = new adapter + branch in registry.
