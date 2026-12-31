# Rust patterns review — wiwi-rust

**Date:** 2026-11-29 · **Method:** ecc:rust-patterns skill pass — all four cargo gates plus rubric-pattern greps
**Reviewed:** the wiwi-rust workspace (15 members: 14 library crates + the wiwi-server bin; 98 src files, ~61k lines) at main @ cc379ec **plus the uncommitted WIP** (3 modified files, 2 new test dirs).

> **Update 2026-12-28 — where the findings below stand now.** F1 (fmt) and F5
> (clippy noise + unused workspace deps) are resolved: `cargo fmt --check` and
> `cargo clippy --workspace --all-targets -- -D warnings` are clean, anyhow
> was dropped from the workspace manifest, and `wiwi-config` moved to
> `wiwi-providers`' `[dev-dependencies]` (it now also carries the property
> tests' `wiwi-wire` + `proptest`). F6 is resolved: CI gained a `rust`
> job running all three gates (AUDIT #801). F2/F7 are largely resolved — the
> router's lock-unwraps were already migrated to parking_lot, the gateway's
> remaining std locks (`live_metadata`, `refresh_hooks`, pump
> `pending`) are finished in the 2026-12-28 pass — including the three
> multi-line `.lock()` chains the first pass missed, which only surfaced when
> clippy failed — and the guarded bare `unwrap()`s now carry `expect`
> reasons. The surviving population is 23 sites, all safe-by-construction:
> regex literal `LazyLock`s, `json!(...).as_object()` literals,
> `HeaderValue::from_str` on numeric strings, all-static `Response::builder`
> chains, and the `rposition`-guarded `events.remove(pos)` site. F3 was examined and deliberately left: every
> `Result<_, String>` site terminates in a log line or an HTTP error body, and
> no production code matches on those strings (the one substring-match in the
> tree — signup's 409-vs-400 on `AuthError::Invalid("username already taken")`,
> `routers/auth.rs:140` — mirrors the Python twin and is not one of these
> signatures). While gating this pass, three flaky tests surfaced in
> `wiwi-streaming` (process-global heal counters plus a tracing
> interest-cache race) — fixed under AUDIT #802–#803; a later gating pass
> surfaced one more in `wiwi-server` (the SWR test's per-serve `stale_hits`
> pin, which raced the refresh-store window) — fixed under AUDIT #806.
> F4/F9 remain opportunistic as written.
>
> **Update 2026-12-31 — cross-language conformance gates.** The Python↔Rust
> parity nets now cover more than the IR: `scripts/gen_wire_conformance.py`
> writes `tests/fixtures/wire_conformance.json`, asserted by
> `tests/test_wire_conformance.py`, `wiwi-wire/tests/conformance.rs`
> (decode / encode_response / error_body / SSE stream across the four dialects)
> and `wiwi-providers/tests/conformance.rs` (encode_request across all provider
> types). F3/F4/F9 are still open as written; re-check them against the current
> test and `cargo clippy -D warnings` state before acting on old line numbers.

## Method note: the tree changed during the review

state.rs was edited at 09:48 while the gates were running. Mid-review, state::tests::pooler_flag_and_scheme_aliases was red because normalize_db_url did not rewrite plain postgresql:// while the test demanded postgres://. The concurrent edit relaxed the assertion to a postgres *prefix* check — sqlx parses postgresql:// natively and open_db only branches on the prefix — and the final gate run is green. **Every number below is from the final, post-edit tree.**

## Gate results

| Gate | Result |
|---|---|
| cargo test --workspace | ✅ exit 0 — 752 passed, 0 failed, 1 ignored |
| cargo clippy --workspace --all-targets | ✅ exit 0 — 156 warning lines |
| cargo fmt --check | ❌ exit 1 — 1,238 diff hunks across 80 files |
| cargo check | ✅ subsumed by the test/clippy builds |

## Findings

### 🟠 F1 — Formatting has never been applied (1,238 hunks; no rustfmt.toml)

cargo fmt --check reports **1,238 diff hunks across 80 distinct files** — the workspace has never been formatted. Largest offenders: wiwi-wire/src/anthropic_messages.rs (115), wiwi-server/src/routers/admin.rs (112), wiwi-wire/src/openai_responses.rs (88), wiwi-server/src/backup.rs (80), wiwi-logging/src/db_sink.rs (63), wiwi-core/src/gateway.rs (40).

**Fix:** one-time cargo fmt in its own commit (keep the mechanical diff separate from logic changes), then cargo fmt --check in CI. Do it before more code lands — every day it waits, the eventual diff grows.

### 🟠 F2 — 188 production unwrap()s + 32 expect()s, dominated by lock().unwrap()

Production code (everything above each file's first #[cfg(test)]) holds **188 .unwrap() and 32 .expect() sites**. Top files:

| File | unwrap | expect |
|---|---|---|
| wiwi-router/src/router.rs | 45 | 1 |
| wiwi-router/src/deployment.rs | 18 | — |
| wiwi-streaming/src/tape_store.rs | 17 | 2 |
| wiwi-auth/src/service.rs | 12 | — |
| wiwi-core/src/gateway.rs | 8 | — |
| wiwi-router/src/key.rs | 8 | — |
| wiwi-auth/src/spend_buffer.rs | 8 | — |
| wiwi-ratelimit/src/lib.rs | 6 | — |
| wiwi-providers/src/base.rs | 6 | — |
| wiwi-providers/src/nim_tool_schema.rs | 6 | — |
| wiwi-logging/src/db_sink.rs | 5 | 11 |
| wiwi-auth/src/users.rs | — | 7 |

The dominant form is **lock().unwrap() on std::sync::Mutex/RwLock** — a poison-handling unwrap (cluster at router.rs:403–482). The mechanical fix is to **finish the parking_lot migration**: parking_lot locks return the guard directly, no Result, no poison — the unwraps delete themselves. Six files already use parking_lot; subsystem.rs and state.rs currently mix both flavors in one file (see F7). For the non-lock remainder, prefer ?/typed errors at boundaries and unwrap_or_else with context where an invariant genuinely holds.

Two sites are guarded and defensible — annotate rather than refactor: router.rs:309 (keys().next().unwrap() behind an is_empty() early return) and gateway.rs:2455 (Router::new(&cfg).unwrap() at construction, config already validated).

### 🟡 F3 — Stringly-typed errors: 11 Result<_, String> sites; anyhow declared but unused; thiserror in only 4 of 98 files

- **11 Result<_, String> production sites**: wiwi-server/src/state.rs ×4 (open_db, pg_options, …), wiwi-router/src/router.rs ×3, wiwi-server/src/playground.rs ×2, wiwi-server/src/main.rs ×1, wiwi-server/src/stats.rs ×1. Stringly errors cannot be matched by callers — only substring-matched.
- anyhow is in [workspace.dependencies] but used nowhere in src/.
- thiserror appears in only 4 src files, so most crates have no typed error enum at all.

**Fix (per the rubric):** thiserror enums at library-crate boundaries — e.g. a DbError for open_db/pg_options, a config error for the router sites — and anyhow in the wiwi bin crate (or drop the dependency). Twelve sites is a contained refactor.

### 🟡 F4 — Maximal visibility: 616 pub fn vs 7 pub(crate) fn; 138 pub struct vs 0

Nearly everything is pub (also 35 pub enum). With 15 library crates this makes every internal helper part of a de-facto public API, and refactors cannot tell what is load-bearing.

**Fix:** opportunistic visibility diet — internal helpers become pub(crate); make pub(crate) the default for new code. No sweep required now.

### 🟡 F5 — Clippy: 156 warning lines / 37 distinct lints / 7 unused workspace deps

Nothing is fatal (exit 0), but the noise floor hides signal. Highlights with citations:

- clippy::unnecessary_unwrap — wiwi-auth/src/spend_buffer.rs:173:29: "called unwrap on info.max_budget after checking its variant with is_some". Rewrite as map_or / if let.
- clippy::type_complexity ×4 — e.g. wiwi-cost/src/lib.rs:364:19; introduce type aliases.
- Dead code: HEAVY_FIELDS never used (wiwi-logging/src/subsystem.rs:38:7), new never used (wiwi-ir/src/types.rs:435:8), unused import DBSink (wiwi-logging/src/retention.rs:31:22), unused variable k (wiwi-logging/src/db_sink.rs:2063:21).
- clippy::manual_range_contains ×3 (wiwi-streaming/src/sse.rs:126–130), manual_clamp (wiwi-logging/src/hist.rs:70), manual_is_multiple_of ×3, neg_cmp_op_on_partial_ord ×2 (wiwi-config/src/models.rs:889,934), len_without_is_empty (wiwi-cache/src/response_cache.rs:35), result_large_err ×1, plus collapsible_*, needless_*, redundant_* singletons.
- **7 unused workspace dependencies** (workspace Cargo.toml): rusqlite (bundled — line 71), tokio-util (66), urlencoding (58), pin-project-lite (56), itertools (67), http (69), http-body-util (61). Drop them; re-add when a crate actually consumes them.

**Fix:** cargo clippy --fix, hand-fix the rest, then add [workspace.lints] with the level you intend to enforce, and -D warnings in CI once clean.

### 🟡 F6 — Process gaps: no cargo job in CI; AUDIT.md has zero wiwi-rust coverage

- .github/workflows/ci.yml runs Python + web jobs only — **no cargo job exists**. A three-line job (cargo fmt --check, cargo clippy --workspace --all-targets -- -D warnings, cargo test --workspace) would have caught F1 and F5 on day one.
- The AUDIT.md defect register (numbered up to #619) has **no wiwi-rust entries** — this is the first Rust-port review, so the register is silent on it until a live defect exists.

### 🟡 F7 — Mixed lock flavors inside single files

wiwi-logging/src/subsystem.rs and wiwi-server/src/state.rs use both parking_lot and std::sync locks. This is what keeps the poison-unwrap population alive (F2). Migrate fully to parking_lot.

### ⚪ F8 — Clean where it matters (verified — keep it that way)

- **Zero unsafe** in the workspace; zero todo!()/unimplemented!().
- **Zero std::thread::sleep / block_on** — nothing blocks the async executor.
- Channels are **bounded** (capacity 64: wiwi-server/src/routers/admin.rs:1588, app.rs:608) — backpressure by construction.
- Box<dyn Adapter> for the provider registry (wiwi-providers/src/registry.rs:28,41; wiwi-recovery/src/lib.rs:61,73; wiwi-router/src/retries.rs:36) is the *right* use of trait objects — a heterogeneous collection, not lazy generics.
- The preserve_order rationale comment on serde_json (workspace Cargo.toml:35-37) is load-bearing and correctly documented — exactly the kind of comment that prevents a future "cleanup".
- Iterator chains are idiomatic overall; no clone-to-satisfy-the-borrow-checker hotspots in the sampled paths.

### ⚪ F9 — Craft gaps vs the rubric (non-blocking)

- **Cow is never used (0 sites).** String-normalization paths (normalize_db_url, scheme/URL handling) are natural Cow<'_, str> candidates: borrow when unchanged, allocate only when rewritten.
- **No newtypes.** model_name, provider names, virtual-key ids are bare Strings everywhere; ModelName(String)-style newtypes would make swap-mistakes unrepresentable. Worth introducing with the next new stringly domain concept, not as a sweep.
- **44 empty _ => {} catch-alls** — sampled and mostly benign filter arms (service.rs:629, gateway.rs:349/1266/1854, base.rs:162, gemini_adapter.rs:353, ifm_adapter.rs:58, anthropic_adapter.rs:874/998). The rubric's "no catch-all on business enums" is not violated in the sample; keep an eye on new domain enums.
- Brittle test assertion in state.rs: format!("{opts:?}").contains("statement_cache_capacity: 0") couples the test to sqlx's Debug representation. Assert on a getter or on behavior instead.

## WIP diff review (uncommitted: +273/−33 across 3 files, 2 new test dirs)

Good work, ship-able after the two notes:

- **wiwi-server/src/state.rs (+173)** — open_db / normalize_db_url / pg_options: PgBouncer handling (statement_cache_capacity(0) for -pooler hosts or pgbouncer=true), application_name("wiwi"), Neon-aware 60s acquire_timeout, SQLAlchemy scheme aliases, SQLite arm with foreign_keys(true). The doc comments explain *why* (transaction-mode pooling cannot carry prepared statements; Neon scale-to-zero) — the right kind of comments. Tests green.
- **wiwi-auth/src/lib.rs (+95)** — DbRow width ladder: pg_int tries i64→i32→i16 and errors naming the real SQL type via pg_type_name; opt_real f64→f32; opt_num int→real fallback. This is the correct shape — sqlx's typed decode refuses width mismatches, and the ladder documents actual column widths.
- **wiwi-logging/src/db_sink.rs (+38)** — LogRow::opt_num gets the same ladder.
- **New integration tests** (crates/wiwi-auth/tests/pg_int_widths.rs, crates/wiwi-logging/tests/pg_int_widths.rs) — opt-in via WIWI_TEST_PG_URL, skip-clean when unset; both ran green in the workspace suite.

Notes: (a) the Debug-repr assertion above; (b) the mid-review red test (postgresql:// vs postgres://) was resolved by your concurrent edit — the final semantics is coherent and now documented in the test. **No AUDIT.md entry filed**: the defect existed only inside an uncommitted, in-flight edit, was resolved before this review concluded, and never reached a commit — the register's job is telling a fresh agent what is *still live*. If you want it archived anyway, the next slot is #620.

## Recommended order

1. **cargo fmt** — one-time, own commit — F1.
2. **Finish the parking_lot migration** — deletes most of the 188 unwraps — F2/F7.
3. **Clippy cleanup + drop the 7 unused deps + [workspace.lints]** — F5.
4. **Typed errors for the 12 Result<_, String> sites**; adopt anyhow in the bin or drop it — F3.
5. **Add the cargo job to ci.yml** — F6.
6. Visibility diet, Cow, newtypes — opportunistically — F4/F9.
