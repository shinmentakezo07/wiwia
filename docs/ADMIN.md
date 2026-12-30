# wiwi — Admin Console & Management

How wiwi is administered: the React SPA (admin console + public front), the admin API (master key or admin session), user accounts, and the realtime/eventing plumbing. For endpoint semantics see [API_REFERENCE.md](API_REFERENCE.md); for the key-pool/routing model see [ARCHITECTURE.md](ARCHITECTURE.md) §5.

> Historical note: earlier revisions described a Next.js/shadcn design that was never built. The shipped stack is React 19 + Vite 6 + Tailwind 4.

---

## 1. One process, one port

```
Browser ──► :4000/                  (SPA — admin console at /console + public front)
        ──► :4000/admin/*           (admin JSON API, master key or admin session)
        ──► :4000/auth/*            (user signup/login/logout, cookie session)
        ──► :4000/public/*          (secret-free catalog, no auth)
        ──► :4000/admin/stream      (SSE realtime events)
        ──► :4000/v1/*              (client traffic — virtual keys)
```

- FastAPI mounts the built SPA from `wiwi/server/static/` at **`/`** with history fallback (`SPAStaticFiles` — unknown paths get `index.html`, assets under `/assets`) after all API routes. The console is **`/console`**; `/app/*` is a legacy redirect.
- SPA source lives in `web/`. Build: `cd web && npm install && npm run build` → `wiwi/server/static/` (gitignored; CI/local builds produce it). Dev: `npm run dev` proxies `/admin /v1 /auth /public /health` → `:4000`.
- Stack: React 19, TypeScript (strict + `verbatimModuleSyntax` + `noUnusedLocals/Parameters`), Vite 6, Tailwind CSS 4, TanStack Query v5, Recharts, react-router-dom v7, lucide-react. Hand-rolled component set (buttons, cards, tables, dialogs, badges) — no heavyweight UI kit.
- No CORS work needed — same origin.

## 2. Auth models

| Actor | Credential | Guard | Sees |
|---|---|---|---|
| Admin (console) | Master key (`WIWI_MASTER_KEY`) or admin session cookie | `Authorization: Bearer` / `wiwi_session` on `/admin/*` | Everything |
| User (console) | Username + password | Signed HttpOnly session cookie via `/auth/*` | Own keys, own usage, `/app/*` subset |
| Client app | Virtual key `sk-wiwi-…` | `Authorization: Bearer` / `x-api-key` on `/v1/*` | Allowed models only |

- Console login validates the master key once (probe call), stores it in `localStorage`, and sends `Authorization: Bearer <key>` on every admin call. Accepted trade-off (user decision): localStorage is XSS-readable; fine for single-admin self-hosting.
- User accounts (`/auth/signup|login|logout|me`) use stdlib PBKDF2 password hashing and HMAC-signed HttpOnly cookies. Roles: `user` / `admin`; admins manage accounts at `/admin/users`.
- The playground (`/auth/playground-key`) resolves one scoped temporary virtual key per user, minted on first use and reused (24h TTL, at most one live key), so public-front users can try models without a real key.

## 3. Admin console pages

Admin-facing pages (under the guarded area; the sidebar is role-aware):

| Page | What it shows / does |
|---|---|
| **Dashboard** | Stat cards (requests/min, tok_in/out/cached/reasoning, cache-hit %, avg TPS, p95 TTFT, error rate, spend); stacked area tokens/min; requests & errors lines; live sparklines off SSE `log.created` events; zero-traffic empty states; refetch holds previous render at reduced opacity |
| **Providers** | Card per provider; search box filtering accounts by name, provider type, base URL, alias, or key label (whitespace-separated terms AND together); key table (label, masked secret, weight, status badge `active/cooling/invalid/disabled`, req/err counters, last used); add provider/key dialogs; enable/disable keys; per-key delete; provider edit (name/type/base_url) and delete; export/import provider config |
| **Built-in Providers** | Catalog of the provider types that ship with wiwi; search box filtering by type, label, description, endpoint, or configured account/key name |
| **Provider Detail** | Per-provider account settings, key pool management, live model list (`/admin/providers/{name}/models`) |
| **Hermes / Hermes OAuth** | Manage Hermes (Nous Portal) accounts; connect via OAuth 2.0 device-code (`/console/hermes-oauth`) — no API key needed — with status, refresh, and disconnect |
| **Models** | Model groups + deployments; add/remove deployments; group patching; aliases (`/admin/aliases`) |
| **Virtual Keys** | Mint (name, models, budget, rpm/tpm, expiry — plaintext shown once), patch, disable, delete |
| **Usage** | Token analytics with 1h/24h/7d/30d/all-time ranges (short ranges from the in-memory ring, long ranges from DB aggregates; bucket size scales 1 min → 1 day); CSV import/export |
| **Analytics** | Deep-dive charts + CSV import/export; per-key/per-model/per-deployment latency and token breakdowns |
| **Request Logs** | Paginated request log with key/model/status/time filters — time range defaults to the **last 30 minutes**, switchable to 5m/15m/30m/1h/6h/24h/7d/All time; per-request detail (attempts, TPS, TTFT, cost, stop reason) |
| **Proxy Logs** | Upstream request/response metadata stream |
| **Pricing** | DB-backed `model_prices`: per-model token prices, overrides, delete-to-fallback |
| **Alert Rules** | Spend/alert thresholds (`/admin/alert-rules`) |
| **Users** | Account list, role changes, disable (admin only) |

Public front pages (unauthenticated, `PublicLayout`): Landing, Models catalog (`/public/models`), Docs, Playground, Pricing, Integrations, Enterprise, OpenSource, Apps, Agents, Partners, Referrals, Ship, Migration, Timeline, About, Legal, SSO, and similar — ~30 public pages mixed with the console pages across 52 components in `web/src/pages/`. **Never assume a page is admin-facing from the directory alone.**

## 4. Realtime

- `GET /admin/stream` (SSE) is the single realtime channel: request `log.created` events and upstream `proxy.log` events.
- The Dashboard aggregates client-side; SSE carries live data, and TanStack Query refetch intervals are a 30 s fallback for the slower pages, not the primary update path.
- Refetch behavior: previous render held at reduced opacity — no skeleton flash.

## 5. Provider & key-pool management flow

1. **Add provider**: Providers → Add (type from `/admin/provider-catalog`, name, base_url, credentials) → `POST /admin/providers`. The account row and its first key are written to the `providers`/`provider_keys` tables **before** the account becomes routable, so a created provider is durable immediately and survives a restart — a failed DB write answers 500 and leaves no in-memory account behind. For Hermes use the OAuth connect flow instead of raw keys (its device-code bootstrap persists the placeholder account the same way).
2. **Key pool**: add multiple keys per provider with labels + weights; toggle/patch/delete individually; reveal secret (audit-logged).
3. **Health states**: `active | cooling | invalid | disabled`, updated live from request outcomes; Dashboard/Providers pages reflect cooldowns via SSE.
4. **Model deployments**: Models → group → add deployment (provider + model_id + weight); WRR and failover pick these up on the next request. Edits are durable: weight changes and detaches are written to the `deployments` table (`detached=1` tombstones a detach), and a DB row overrides the YAML `model_list` entry for the same group/provider/model on restart.
5. **Export/import**: `/admin/providers/export` / `import` for moving provider+key config between installs (secrets masked or included per flag).

## 5a. Whole-gateway backup and restore

`/admin/providers/export` covers only provider accounts, their key pools, and
deployments. **Settings → Import / Export** covers everything the console can
mutate — users, virtual keys, budgets, prices, alert rules, routing settings,
aliases, and the usage log — as one JSON file.

**Export** picks sections (bulk log sections off by default) and decides
whether the file carries credentials or user prompts. Those are two
independent toggles, both off by default: turning on secrets does not also pull
request/response bodies.

**Import** is merge-only. Pick a file, read the preview, then merge. The
preview is a real server-side dry run — the whole document is validated before
anything is written, and the Merge button stays disabled until it passes. Every
section upserts on its natural key and nothing is deleted, so it is safe to run
twice and safe against an instance that has moved on.

Four things worth knowing before you rely on it:

- **Virtual keys and user passwords restore by hash, and only by hash.** wiwi
  stores a SHA-256 digest of each virtual key, never the key itself. Importing
  that digest restores a key that still works — but no virtual key can be
  re-displayed from a backup, and a password cannot be recovered. Re-issue
  anything you need to read back.
- **The audit log is exported but never merged.** Replaying another instance's
  mutation trail would forge this one's operator history, so the console
  reports those rows as `audit_skipped` instead of applying them.
- **The master key is not in the file.** Set `WIWI_MASTER_KEY` on the target
  separately, or it will refuse to start.
- **OAuth accounts ride in the keys section.** Connected Hermes accounts are
  stored as provider keys, so they only appear when plaintext secrets are
  included.

Implementation is `wiwi/server/backup.py`; the endpoint reference (including
the per-section merge keys) is in `docs/API_REFERENCE.md` §3.

## 5b. Log CSV import/export

**Usage** and **Analytics** both export the request log to CSV, and both accept
a CSV back. This is a *view* operation, not a restore: imported rows are merged
into what the page is rendering and live in that browser tab only. Nothing is
written to the gateway, so an import can never corrupt the log — and it is not a
way to move history between installs (that is Settings → Import / Export,
§5a).

- **The reader is the writer.** `web/src/lib/csv.ts` owns both directions;
  columns are matched by header name, so a file that has been through a
  spreadsheet still imports. Quoted cells, CRLF and a BOM are handled.
- **The round trip is lossy in the file's favour.** A log entry carries ~30
  fields and the CSV carries 13. An imported row has blanks for request id,
  error text, attempts and cache flags — good for counts, tokens, spend,
  latency and status, which is what these pages chart. `cache_hit` stays false
  rather than being guessed.
- **A row is identified by** second + key + model + provider + status + token
  and cost figures. Re-importing a file is idempotent, and two different
  requests that share a second are not collapsed into one.
- **Export includes what is on screen.** After an import, exporting folds the
  imported rows into the file, so Import → Export is not silently lossy.
- **Filters still apply, and say so.** Imported history is usually older than the
  selected range (Usage) or model filter (Analytics); the import notice reports
  how many rows the current filter hides, so an empty table after a successful
  import reads as a filter, not a failure.
- **Files over 32 MB are refused** rather than parsed — parsing them would lock
  the browser. Export a narrower range instead.

## 6. Stats & data sources

| Range | Source | Bucketing |
|---|---|---|
| ≤ 24 h | In-memory LogEvent ring buffer (500 events) | 60 s |
| 7 d | DB aggregates (`logging_core` DB sink) | 1 h |
| 30 d | DB aggregates | 6 h |
| All-time | DB aggregates | 1 day |

`percentile()` in `server/stats.py` is the single source of truth for p50/p95 so admin rollups and the Prometheus exporter cannot drift. Events with `tps == 0` / `ttft_ms == 0` are excluded from those aggregates only (non-streaming, or a streaming window too short to measure). A tool-call-only stream is measured, not excluded: its generation window is bounded by its tool-call deltas — the open *and* the argument fragments, which is what the numerator counts.

## 7. UI/UX compatibility rule (binding)

Every admin-UI change must be verified on desktop **and** mobile before it counts as done:

- No layout breakage below ~375 px (test 375×812 + wide desktop); reflow/stack/collapse, never clip/overflow.
- Tap targets ≥ 44×44 px; nothing hover-only (hover reveals also respond to focus/touch).
- Keyboard navigation: sensible Tab order, visible focus styles, modal focus trap + Escape-to-close.
- Relative units for type/spacing; no silent truncation hiding information.
- Admin pages may be opened on a phone (quick key rotation, budget check) — responsiveness is not optional.

## 8. Ops notes

- Master-key rotation: set a new `WIWI_MASTER_KEY` and a fixed `WIWI_SESSION_SECRET` to keep existing session cookies valid; otherwise the signing secret is derived from the master key and rotation invalidates them.
- `GET /admin/providers/{name}/keys/{label}/secret` is the only secret-reveal path and is audit-logged.
- Budget enforcement: per-key budgets are reserved at admission and settled post-response; exceeding a cap yields `402` on subsequent requests. With `spend_batching_enabled`, settlement is aggregated per key (250 ms default) and flushed early near a cap; spend visible to admission can lag by up to one flush interval, and `/health` reports `spend_flush_failures` when a flush cycle fails and will be retried.
- Per-stage latency: set `wiwi_settings.perf_timings: true` to get `x-wiwi-timings` (`decode`, `auth`, `admit`, `dispatch`, `upstream`, `encode`) on non-streaming responses and the first four stages on streaming responses. It is a debugging/benchmark aid, off by default.
- Prometheus scrape: `GET /metrics` (path configurable) — see [API_REFERENCE.md](API_REFERENCE.md) §2.

## 9. Design system

Dark-only SPA (React 19 + TypeScript + Vite 6 + Tailwind 4): near-black surfaces, hairline white borders, a blue primary with violet/fuchsia secondary, tiny uppercase mono labels, tabular numeric values.

| Token | Value | Use |
|---|---|---|
| `--admin-bg` | `#050505` | App background |
| `--admin-surface` | `#0a0a0a` | Cards, sidebar, tables |
| `--admin-surface-elevated` | `#0e0e0e` | Dialogs, dropdowns |
| `--admin-border` | `rgba(255,255,255,0.04)` | Hairline borders |
| `--admin-accent` | `#3b82f6` | Primary blue (links, active nav, focus rings) |
| `--admin-accent-purple` / `-violet` | `#a855f7` / `#7c3aed` | Secondary accents |
| `--admin-success` / `warning` / `danger` | `#34d399` / `#fbbf24` / `#f87171` | Status semantics |

Brand accent is an indigo→violet "iris" ramp from `#f3f1ff` (50) to `#291560` (950), with `#8757f7` (500) as primary.

**Layout shell** (`components/Layout.tsx`)

- **Sidebar**: 272px column grouped Overview / Traffic / Configuration / Admin; collapses to a 72px icon rail (⌘/Ctrl+B). Below `lg` it becomes an overlay drawer with focus return. Active item gets a blue left-edge bar + tint. Bottom: identity card (shield avatar, SSE live dot, masked key, role badge).
- **Fixed 64px topbar**: `backdrop-filter: blur(12px) saturate(1.2)` over `rgba(5,5,5,0.75)` — section eyebrow + page title, centered live/offline SSE pulse badge, mono tabular live clock, Sign out; blue→violet gradient hairline underneath.
- **Ambient backdrop**: fixed 64px grid at 2% opacity plus three radial glows (blue top-left, violet bottom-right, purple center).

**Component kit** (`components/ui.tsx`): `Card`/`PageHeader` · `Button` (primary/ghost/danger/outline) · `Input`/`NumberInput`/`Select`/`Field` · `Toggle` · `Badge` (6 semantic tints) · `StatCard` (gradient value, optional sparkline, delta chip, `waiting` pulse at zero traffic) · `Table` · `Dialog` · `Drawer` · `CopyButton` · `Spinner` · `LiveBadge` · `EmptyState` · `ErrorText` · `Alert` · `ProgressBar`.

Four notes on the kit's contract:

- **`Button` has an `href` variant** that renders an `<a>` with the same styling. Use it instead of `window.open` for anything that launches an external site: `window.open` is only permitted inside a user gesture, so calling it from an async callback is routinely popup-blocked, and its return value cannot report the block — `window.open(url, "_blank", "noopener")` returns `null` on *success* in Chrome and Firefox. An anchor is driven by a real click and never blocked.
- **`Toggle` requires a `label` prop** (rendered as `aria-label`). It has no visible text of its own, so an unlabelled switch is announced as "switch, on" with no name. In a table cell, build the label per row rather than reusing the column header.
- **`Alert`** is the block status notice (info/success/warning/danger), with an optional `onDismiss` that renders a 44×44 ghost close. Prefer it over hand-rolled banner `div`s — the console had accumulated ~17 of those with hardcoded palette values that bypassed the `--admin-*` tokens, and none of which could be dismissed. `ErrorText` remains the tight inline form-error register; it carries `role="alert"`.
- **`EmptyState`** accepts optional `icon`/`title`/`action`. An empty state that names a button in its prose is asking the reader to go find it — offer the button.

All motion is gated behind `@media (prefers-reduced-motion: no-preference)` and disables cleanly under `reduce`.

### Screenshots

`docs/assets/shots/` holds the four console screenshots embedded in the root `README.md` (dashboard, request logs, providers, virtual keys). They were captured from a **scrubbed copy** of a local database — provider account names, base URLs, key labels, and key secrets are replaced with neutral placeholders before capture, so nothing identifying ships with the repo. Regenerate with Playwright against a throwaway DB rather than a live one; `.verify/` is gitignored and is the right scratch space.

## Response cache operations

Two admin routes manage the gateway response cache (master bearer key or admin session cookie):

- `GET /admin/cache/stats` — backend type, lifetime counters (`hits`, `stale_hits`, `misses`, `stores`, `errors`, `invalidations`), memory byte/entry gauges, Redis `degraded` state, semantic-cache counters, and singleflight counters (`leaders`, `joined`, `bypassed`).
- `POST /admin/cache/invalidate` — purge cached entries without restarting. Query params (one required, else 400):
  - `model=<name>` — invalidate entries tagged `model:<name>` (tags include both requested alias and serving model name, plus `group:<group>` tags for tag-based purge).
  - `tag=<tag>` — invalidate an explicit tag (e.g. `tag=group:my-group`; `tag=*` clears everything).
  - `all=true` — clear the whole response-cache namespace.
  Invalidation also clears the in-memory semantic index and writes a `cache.invalidate` audit-log row. Returns `{"enabled", "backend", "scope", "invalidated": <count>}`.

`/health` includes a `response_cache` block (`enabled`, `backend`, `degraded`, hit/miss counters). Prometheus (`/metrics` when enabled) exports `wiwi_response_cache_backend_lookups_total`, `wiwi_response_cache_backend_stores_total`, `wiwi_response_cache_backend_invalidations_total`, `wiwi_response_cache_backend_errors_total`, `wiwi_response_cache_backend_degraded`, `wiwi_response_cache_backend_entries`, `wiwi_response_cache_backend_bytes`, `wiwi_response_cache_avg_fill_seconds`, and (when semantic cache is on) `wiwi_semantic_cache_*`.
