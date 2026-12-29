# REMINDERS — manual follow-ups

**Nothing here has been committed or pushed.** The working tree holds every fix from
this round plus your pre-existing uncommitted work (`AGENTS.md`, `UPDATE.md`,
`wiwi/providers/legacy_adapter.py`, `tests/test_fix_round53.py`), which was left
untouched throughout.

Update this file as items are done. Delete a line when it is finished; the list is the
source of truth for what is still outstanding.

---

## 1. Commit (yours to do)

```bash
cd /teamspace/studios/this_studio/wiwia
git status                      # review everything first
git diff                        # read the whole diff before staging
```

Suggested split — one logical change per commit, imperative present tense, capitalized,
no prefix tags (per `AGENTS.md`):

| # | Message | Scope |
|---|---|---|
| 1 | `Enforce budget caps on both response paths` | `wiwi/server/app.py`, `wiwi/auth/service.py` |
| 2 | `Scope the response cache to the full request` | `wiwi/cache/keygen.py` |
| 3 | `Accept admin sessions on every admin route` | `wiwi/server/app.py` |
| 4 | `Repair provider aliases on rename` | `wiwi/server/app.py` |
| 5 | `Harden the streaming and forced-stream decode paths` | `wiwi/core/gateway.py`, `wiwi/wire/`, `wiwi/providers/` |
| 6 | `Evict expired keys from the auth cache` | `wiwi/auth/service.py` |
| 7 | `Fix the admin console defects found in audit` | `web/src/` |
| 8 | `Remove dead code found in audit` | mixed |
| 9 | `Record the deep audit findings` | `AUDIT_REPORT.md`, `AUDIT.md` |

Your four pre-existing files belong in their own commit(s) — do not fold them into the
fix commits.

## 2. Do NOT commit these

Per `AGENTS.md`: `wiwi.yaml`, `wiwi.db`, `.env`, `key.md`, `opencode.json(c)`, `*.har`,
anything under `.wiwi/` or `.verify/`. `AUDIT_REPORT.md` is intentionally tracked; the
throwaway harnesses the fixers wrote are not.

## 3. Documentation the agents could not edit

Each fixer was scoped to code only, so these doc lines still describe the old behaviour:

- [x] `docs/API_REFERENCE.md:79` — **done this round.** `wiwi_provider_cooldowns` (rendered
      nowhere) is gone; the line now lists the series actually exported and states that the
      three quantile families are `summary`, not `histogram`.
- [x] `docs/API_REFERENCE.md:203` / `docs/ADMIN.md:98` / `docs/ARCHITECTURE.md:58` — **verified
      this round**: budget caps are still reported as `402` on the refusal path, and the
      post-response semantics ("applied post-response; exceeding a cap yields `402` on
      subsequent requests") match the shipped behaviour. No edit needed.
- [x] `wiwi.yaml.example` — done this round: the comment now states the real precedence
      (`wiwi_params.timeout` > provider `timeout_s` > `router_settings.timeout`).
- [x] `docs/CORE.md` / `docs/ARCHITECTURE.md` — **done this round.** `raw_body_bytes` and
      `log_buffer` are removed from the `RequestContext` field lists; `est_tokens` and
      `forward_headers` (both live) are named instead.
- [x] `UPDATE.md` — **done this round.** The round-75/76/78 entry records the codec, adapter
      and gateway fixes (AUDIT #159-#211) across `wiwi/wire/`, `wiwi/providers/` and
      `wiwi/core/gateway.py`.

## 4. Test files the agents were forbidden to touch

All four were deliberately **kept** this round, so these test files need no edit:

- [x] `StreamTape.replay_thinking` — kept (test-pinned). Still has no production caller.
- [x] `LegacyAdapter.set_header_context` — **KEPT, decision recorded (round 85).** The
      wiring was investigated and deliberately NOT added. `X-Task-ID` is *optional*
      client-identity context: `headers()` already emits it whenever `_context["task_id"]`
      is set, and the adapter's module docstring lists the headers Legacy actually
      *requires* (`HTTP-Referer`, `X-Title`, `X-CLIENT-*`, `X-PLATFORM*`) — `X-Task-ID` is
      not among them. Nothing in `docs/`, `AUDIT.md` or the Legacy upstream contract
      indicates it is needed for a request to succeed, and `AUDIT_REPORT.md` records the
      method as "tests only" without a demonstrated failure from its absence. Wiring it
      would also require a codec change (no inbound-header path into `RequestContext`
      exists — `forward_headers` is allowlisted to `anthropic-beta` only), so it is a
      feature, not a fix. Left as-is: test-pinned, no production caller, no user-visible
      defect. Revisit only if a real Legacy request is observed to fail without it.
- [x] `DBSink.invalidate_cache` — kept and now **called** from `write_requests`/`write_audit`,
      so a freshly logged request is immediately visible to `/admin/stats/*` and
      `/admin/logs/*` instead of for up to 5 s.
- [x] `LoggingSubsystem.dropped_request_logs` — kept and now surfaced on `/metrics`
      (`wiwi_request_logs_dropped_total`) and `/health`.

## 5. Product decisions left open

- [x] **`log_requests` / `header_allowlist`** — both config fields were **deleted** as dead
      (nothing read either). **Verified this round**: `grep -rn "log_requests\|header_allowlist"
      docs/ wiwi.yaml.example README.md` returns no hits, so no documentation describes them.
- [x] **`excluded_providers`** — the dead disjunct was removed this round (the set was
      declared and read but never populated, so `pname in excluded_providers` was always
      `False`); the surviving cadence still works through `provider_consec`.
- [x] **Audit log surface** — `DBSink.read_audit()` + `LoggingSubsystem.read_audit()` and the
      `/admin/logs/audit` route now exist and are verified live (200 with rows for a master
      bearer, 401 anonymously). The **UI page** question is resolved since:
      `web/src/pages/AuditLog.tsx` renders it (`AuditLogPage`, routed in
      `web/src/main.tsx`, backed by `getAuditLogs` at `web/src/api/client.ts:649`)
      — nothing remains undecided.
- [x] **`POST /admin/legacy/oauth/auto-connect`** — **KEPT as dormant (decision round 85).**
      It is implemented and tested (5 tests in `tests/test_admin_legacy_oauth.py`), and the
      route is correct; it simply cannot complete end-to-end today because Legacy's Google
      OAuth ignores the `callback_url` parameter, so the redirect never carries the `?code=`
      back. Kept rather than deleted because it needs no maintenance and becomes live the
      moment Legacy honours `callback_url` — at which point it is the better UX (no
      copy-paste). **Wired 2026-11-05:** both Legacy UIs now mint the login URL through it
      (`legacyAutoConnect` in `web/src/api/client.ts`; the provider-detail card and the
      connect dialog open its `auth_url` in a new tab), so the day Legacy honours
      `callback_url` the existing button goes one-click with no further UI change. The
      paste-code fallback remains the working path. `login-url` lost its last SPA caller;
      its TS binding was removed. If Legacy never fixes it, deleting the route is a
      one-commit change.
- [x] **31 unimported `web/src` modules** — **RESOLVED (verified round 85).** An import
      sweep over all 74 `web/src` `.ts`/`.tsx` files finds **0** modules whose basename is
      referenced by no other file: the abandoned `llmgateway.io` port has already been
      cleaned out. Nothing to delete; the item was stale. (`bun run build` compiles 2394
      modules and `bun run lint` reports 0 errors, so nothing is orphaned.)

## 6. Environment

- [x] **`import wiwi` outside the repo root resolves to a stale checkout** — **FIXED
      (round 85).** The editable install (`_editable_impl_wiwi.pth`) pointed at
      `/teamspace/studios/this_studio/Fionn`, whose last commit was 2026-09-03. Reinstalled
      from this checkout with `uv pip install -e . --no-deps` (plain `pip` fails here:
      `hatchling.build` is not installed in the env, so `--no-build-isolation` cannot work
      either). Verified from `/tmp` and from the repo root: both now resolve to
      `/teamspace/studios/this_studio/wiwia/wiwi/__init__.py`. The Fionn checkout is dormant
      (no writes in 7 days) and was left untouched, so this is reversible.

## 7. Verify before you commit

```bash
cd /teamspace/studios/this_studio/wiwia
python3 -m pytest tests/ -q          # the binding gate
ruff check wiwi/ tests/              # the binding gate
cd web && bun run build && bun run lint
```

The pre-existing baseline was **1672 passed, ruff clean**. After this round's fixes the
suite is **2264 passed, ruff clean** — the increase is the new `test_fix_round68/75-84`
regressions plus the round-69-74 files, not a relaxed gate. Anything below 2264 is a
regression; `AUDIT_REPORT.md`'s verification log records what each finding looked like
before the fix.

`bun run build` was verified green this round (tsc strict + vite, 2394 modules) and
`bun run lint` reports **0 errors** (20 pre-existing warnings, none on changed lines). The
six web findings (#205-#210) are verified in real Chromium by
`.verify/webconsole/redgreen.py` — **29/29 checks pass on the fixed bundle** and the
discriminating subset fails on a pre-fix build.

## 8. Console lag at 24h+ ranges (reported 2026-09-15, fixed)

**Symptom:** the console became sluggish after selecting a range wider than ~1 hour.

**Cause (measured, not inferred).** Two compounding problems:

1. `GET /admin/logs/requests?limit=10000` returns a fixed 10,000-row / 5.46 MB JSON
   body, and the frontend applies the time window **client-side**. The payload is
   the same for every range — but the number of rows that survive the filter is not:
   at "Last hour" ~350 rows remain, at "Last 24 hours" ~9,000 do.
2. Both `Usage.tsx` and `RequestLogs.tsx` rendered **every** surviving row with no
   pagination or virtualization (~15 DOM nodes per row).

Measured in headless Chrome against 10,000 seeded rows:

| Range | Rows rendered | DOM nodes |
|---|---|---|
| Last hour | 352 | 6,212 |
| Last 24 hours | 9,025 | **136,309** |

A 22x DOM jump at 24h. The `Usage` range is also persisted in `localStorage`
(`wiwi.usage.range`), so once 24h is picked the page stays slow on every visit.

**Fix:** render at most `ROWS_PER_PAGE = 250` rows on both pages, with a
"Show 250 more" button and a `showing X of Y` count. Aggregates (totals row,
summary chips, chart) still use the full filtered set, so no number changed.

**Verified:** 24h now renders 250 rows / 6,539 nodes instead of 9,025 / 136,309 —
a 21x reduction — and "Show 250 more" expands to 502 rows while the Totals row
still reports all 9,350 requests. `bun run build` and `bun run lint` clean
(0 errors); the 126-row 30m view is unaffected.

**Deeper fix — open when written, done in round 85 (see the DONE paragraph below):** the API contract itself is wrong for a
wide window — the client should ask for the rows it needs instead of pulling 10,000
and discarding 99%. Adding `minutes` / `offset` parameters to
`/admin/logs/requests` (the sink already takes `limit`) would cut the payload from
5.46 MB to a few KB and remove the client-side window filter entirely. That touches
the endpoint, `read_requests`, and six call sites; it is a separate change.

**DONE (round 85).** `GET /admin/logs/requests` now takes `minutes` (0 = all-time, the
same convention as `/admin/stats/*`) and `offset`, passed through `read_requests` /
`_read_requests_uncached` and applied to the ring fallback too, so both paths agree.
Both are clamped at the endpoint (`minutes = max(0, minutes)`, likewise `offset`), and
the query cache keys on them — without that, two windows would have served each other's
rows. The zero-argument call is byte-identical to before, so all six existing callers
keep today's behaviour.

`Usage.tsx` was migrated: every consumer of its rows already derived from the same
`l.ts >= now - range*60` predicate the server now applies, so the switch is provably
equivalent (the client-side filter is kept as a guard for the placeholder window while a
new range loads). **`RequestLogs.tsx` was deliberately NOT migrated** — its unfiltered
set feeds three non-time-filtered surfaces (the model/provider/surface dropdowns via
`distinctOptions`, the two distinct empty states, and the footer total), so windowing the
fetch would silently shrink all three. That page keeps the full fetch.

Verified live: all-time 10 rows, `minutes=10` → 5, `offset=2` → 3, negative values clamp
to the no-op, and `offset` returns a strict suffix of the unlimited query.
`tests/test_fix_round86.py` (10).

## 9. Request-log storage cap (implemented)

`request_logs` is now bounded by row count as well as age, with the removed rows
preserved as aggregates:

- `log_max_rows: 10000` (default) — keep at most N raw rows
- `log_retention_days: 30` — age limit, unchanged
- `log_prune_interval_s: 3600` — sweep interval (0 = startup only; it used to be
  startup-only always, so a long-running server never pruned at all)

Both paths aggregate into the new `request_rollups` table (hourly, grouped by
`key_id`/`model_group`/`provider`) inside the SAME transaction as the delete, so
a crash cannot lose rows or double-count them. Every read that consumes
`request_logs` — overview, timeseries, per-key scoping — unions the rollups back
in, so totals, token counts, cost, cache stats and percentiles are unchanged by
pruning. Verified live: 120 requests, cap 50 → 50 raw rows, `requests=120` and
`tok_in=1320` still reported.

**Percentiles (fixed).** The old scheme stored one p95 float per bucket and
combined it with raw samples by a sample-count-weighted mean. A mean of
quantiles is not the quantile of the union: a window half fast and half slow
was measured reporting 547 where the true p95 was 1000 (a 45% under-report).
Each bucket now stores a compact log-scale HISTOGRAM per metric
(`tps`/`ttft_ms`/`latency_ms`) in a new `p95_hist` TEXT column — one JSON
object, so the schema grew by a single column rather than one per metric.
Merging is "add bin counts, take the percentile":

- a window entirely raw is exact (raw samples keep their exact values);
- a window entirely rolled up is within the bin resolution (~3% measured);
- a mixed window is within ~3% (was 45%).

Counts merge across sweeps, so a bucket written by an earlier sweep and one
written now combine instead of the later overwriting the earlier. Rows written
before the column existed (blank `p95_hist`) fall back to the legacy scalar
columns, and a garbled value degrades to the same fallback — never a crash.
`_HIST_SERIES` is the single source of truth for which metrics exist;
`tests/test_hist_percentiles.py` pins the accuracy, the merge, the fallback and
the schema consistency (`test_rollup_metric_lists_stay_in_sync`,
`test_both_ddls_and_migration_carry_every_rollup_column`).

**Adding a percentile metric:** append its name to `_HIST_SERIES` and the
matching legacy column to `_LEGACY_P95_COLS`; the writer, merge and reader all
iterate those tuples. Then add the column to the migration list — the two
consistency tests fail if any step is missed. (This replaces the old "Not
done: a new metric needs a column here too" gap, which was easy to miss.)

**Fixed: cap was a no-op under a `ts` tie.** `enforce_log_cap` selected its
cutoff row by `(ts DESC, id DESC)` but deleted by `ts < cutoff` alone — the id
tiebreak was dropped. When many rows shared the boundary `ts` (a saturated
batch drain, a coarse clock, a bulk insert), nothing sorted below the boundary
matched `ts <`, so the cap deleted almost nothing and `request_logs` sat over
its bound while every sweep logged success. Reproduced: 100 rows with 90
sharing one `ts`, cap 50 → deleted 10, left 90 (all-same-`ts`: deleted 0).
Now `rollup_and_prune` takes an optional `cutoff_id` and the doomed set is
`ts < cutoff OR (ts = cutoff AND id < cutoff_id)` — the rollup SELECT and the
DELETE match exactly the rows the cutoff selection chose. The age path passes
no id and is unchanged. `tests/test_fix_db_cap_and_batch.py` +
`..._e2e.py` pin it, including the exact-boundary case (the boundary row is
KEPT, the newest N survive).

**Also hardened: one bad row no longer discards its batch.** `write_requests`
was a single multi-row INSERT in one transaction, so a row a strict backend
rejects (Postgres enforces typed columns where SQLite coerces) discarded up to
200 good rows. On failure it now retries row-at-a-time, dropping only the
offending row; an all-bad batch still re-raises so `failed_request_log_writes`
reflects the loss. The per-row fallback logs a terse `request_log_row_dropped`
(error type + request id, no traceback) per skipped row.

## 8. New regressions added this round

`tests/test_fix_round55.py` — 46 tests, one per fixed finding, all behavioral (they assert
the contract a consumer observes, not the implementation). They were RED against the
pre-fix tree and are GREEN now. Also corrected in this round, because they pinned
pre-fix behaviour rather than the contract:

- `tests/test_fix_round45.py::test_cache_never_serves_over_budget_payload` asserted
  `route.call_count == 2`; the C1 fix makes it **1**, because the second request is now
  refused at admission instead of being re-dispatched upstream. Updated with a comment.
- `tests/test_stats_db.py::test_cache_invalidated_by_invalidate_cache` seeded its second
  row *through* `write_requests` and asserted the stale cache still showed one row — i.e.
  it pinned the bug the `invalidate_cache` wiring fixes. The setup now inserts through raw
  SQL instead.
