# Fionn / wiwi — End-to-End Bug Audit

**Date:** 2026-08-26
**Baseline:** 532 tests pass, ruff clean. Bugs below exist in paths not covered by the thematic regression suite.

Each finding verified against source by reading the cited lines. Severities: 🔴 critical · 🟠 high · 🟡 medium · ⚪ low.


---

## How to read this register

**Live entries only.** Every closed *round* lives in
[`docs/audit-archive/fixed.md`](docs/audit-archive/fixed.md) — 77 sections,
preserved verbatim with the round and regression test that closed each one.
The most recent rounds stay here instead of moving, carrying their own
`**Status: fixed**` under a section header marked ✅ — a section's badge states
what its *entries* say; the last round to close a section is named in the
`**Section status:**` line under the header, not in a rewritten history.

**Oops-proofing the header rule.** A section header is prose and drifts; the
badges inside it do not. So the grid below is the authority, and the text
under each header restates it. After any fix that empties a section, update the
header line and the `**Section status:**` line in the same edit.

**Status markers are binding** (`scripts/audit_lint.py`, run in CI). Every
`###` entry must carry its own `**Status:**` line, or sit under a section that
declares a `**Section status:**`. That rule exists because #340 found the
register had drifted in both directions: entries marked open that were fixed,
and entries fixed with no marker at all. An entry with no status is now a
build failure, not a judgment call.

**Header badges obey the same rule, checked** (`scripts/audit_lint.py`, 2026-11-09).
A section header may no longer claim `🔴/🟠/🟡/⚪ Open` while every entry under it
is fixed — that is #596, the drift that left eight "Open" headers over closed
sections. Headers now use ✅ Fixed (code done, nothing live) or 🟢 Partial
(something under it is still open); any entry that is not fixed must carry a
`**Status: open` or `**Status: partial` line, so a badge can never lie again.
Old `(new)` / `Addendum` sections predate the rule and are exempt.

**"Unverified" is not "open".** Sections headed `🟠/🟡/🔴 … (new)` or
`Addendum — …` are historical audit records from 2026-08/09. Their entries were
triaged by the rounds that followed, but not every one carries a marker, so the
section says so explicitly. Re-check the source (and the matching
`tests/test_fix_roundN.py`) before acting on one; do not assume it is live.

**Adding a finding:** give it the next number, a severity badge, `file:line`
citations, the trigger, and a one-line fix sketch. Add `**Status: open**` if it
is not fixed in the same change.

---

## 🟢 Partial — marketing copy overstates the provider-type count (2026-12-31)

**Section status:** partial — #820 (pricing page corrected; other copies remain stale).

### 820. Public pricing page and other marketing surfaces advertise 12–13 provider types; `PROVIDER_TYPES` has 11

**Severity:** ⚪ Low · **Status: partial — pricing page fixed 2026-12-31; other copies still stale**
**Files:** `web/src/pages/Pricing.tsx:66` (plan feature, was "All 12 provider types") and `:173` (hero stat, was "13") — fixed to 11. Still stale: `web/src/pages/Landing.tsx:85`, `web/src/components/landing/Navbar.tsx:47`, `web/src/pages/Compare.tsx:70`, `web/src/pages/OpenSource.tsx:233`, `web/src/data/blog.ts:34`, `web/src/data/competitors.ts:40` (all "twelve"/"12", found 2026-12-31); `docs/CONFIG.md:468`, `:490`, `:501`, `:618` ("12"/"13"); `docs/MVP.md:3` and `docs/DEVELOPMENT.md:123` ("13").
**Trigger:** `PROVIDER_TYPES` in `wiwi/config.py` has eleven entries (`docs/PROVIDERS.md:3` agrees, as does the Landing FAQ's "Eleven outbound provider types"), while the pricing page's stat strip said 13 and its self-hosted feature list said 12. The same stale count survives in two other marketing surfaces and three docs pages. Fix sketch: derive the displayed number from a single source (or correct each copy to 11).

---

## 🟡 Open — wiwi-rust test flake: the OpenCode spoof-session tests share a process-global cache (2026-12-31)

**Section status:** open — #819 (test-only flakiness in the Rust port; no runtime defect — the cache is product behaviour and the Python twin shares it).

### 819. `spoof_session_is_cached_per_adapter_until_reset` raced the process-global stable-session map against other tests

**Severity:** 🟡 Medium · **Status:** open
**Files:** `wiwi-rust/crates/wiwi-providers/src/opencode_adapter.rs:1636-1649` (the test), `:160-204` (`stable_sessions()`, `stable_session_id`, `reset_stable_sessions_for_tests`), reset callers at `:1601`, `:1612`, `:1768`.
**Trigger:** a full `cargo test --workspace --no-fail-fast` run failed `opencode_adapter::tests::spoof_session_is_cached_per_adapter_until_reset` at `:1648` with two different random session ids for the same bucket (`left: "ses_d3392b138ffej3E9740lZI3iVF"`, `right: "ses_d3392b138ffe6a0MDNjEDfKLfn"` — the deterministic prefix matches; the random tails differ). `stable_session_id` mints a random `canonical_session_id` on a cache miss into a process-global map, and the test compares `after_reset` against a *second* fresh `stable_session_id(...)` call; a concurrent `reset_stable_sessions_for_tests()` from another test in the same binary between the two calls empties the map, so the second call mints a new id. The map's own lock covers each call, not the test's read-assert sequence. Isolated runs pass (the target 5/5, the providers lib 8/8), so it surfaces only under cargo's parallel harness — the #802–#803/#806 class. Fix sketch: serialize every test that touches the stable-session map behind a shared test-only mutex (acquired for the whole test body), so no parallel reset can interleave.

---

## ✅ Fixed — live-stream keep-alive covered only the Anthropic surface (2026-12-30)

**Section status:** fixed — #818 (silent-idle connection on three of the four inbound surfaces; both backends).

### 818. `ping_frame` was built only for `surface == "messages"`, so Chat / Responses / Completions streams emitted no bytes while waiting for a first token

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-30 (comment keep-alive on every surface)
**Files:** `wiwi/core/gateway.py:1372-1386` (`ping_frame`), `wiwi-rust/crates/wiwi-core/src/gateway.rs:1492-1503`.
**Trigger:** the keep-alive frame was gated on the inbound surface because only Anthropic's wire has a named `ping` event:
```python
ping_frame = (b'event: ping\ndata: {"type": "ping"}\n\n'
              if ctx.surface == "messages" and ping_s > 0 else None)
```
On OpenAI Chat, OpenAI Responses and legacy Completions that left `_wait_timeout()` / `wait_timeout()` returning None, so a client waiting on a cold first token received no bytes at all — an idle proxy/ALB can reap the connection in exactly that window (the same failure the keep-alive exists to prevent for Messages). The replay tail already sends `: keep-alive\n\n` SSE comments to all four surfaces (`app.py:2663`, `app.rs:1221`); the live path did not.
**Fix:** for a non-Anthropic surface, build the keep-alive as the SSE **comment** form (`: keep-alive\n\n`) on the same `stream_ping_interval_s` cadence; the Anthropic surface keeps its named `ping` event unchanged. Comments are ignored by every conforming SSE parser, so no client sees a change while the connection is kept alive. Regressions: `tests/test_fix_round242.py::test_keep_alive_comment_fires_on_the_openai_chat_surface` and `wiwi-rust/crates/wiwi-core/src/gateway.rs::gateway::tests::keep_alive_comment_fires_on_non_anthropic_surfaces` (both fail pre-fix, pass post-fix).

---

## ✅ Fixed — oversized `Result` Err variant tripped clippy `result_large_err` in the Hermes OAuth bootstrap (2026-12-30)

**Section status:** fixed — #817 (lint-level, no runtime defect; introduced by the #814 fix in commit 9705f20, the boxed Err changes nothing callers observe).

### 817. `bootstrap_hermes_provider` returned `Result<(), Response>` whose `Err` arm was ≥128 bytes, failing `cargo clippy --workspace --all-targets -- -D warnings`

**Severity:** ⚪ Low · **Status:** fixed — 2026-12-30 (boxed the `Err` variant)
**Files:** `wiwi-rust/crates/wiwi-server/src/routers/oauth.rs:207` (signature), `:228`, `:242` (Err construction sites), `:324` (caller unpack).
**Trigger:** introduced by commit 9705f20 (the #814 fix): `async fn bootstrap_hermes_provider(...) -> Result<(), Response>` put axum's `Response` (~128 bytes) in the `Err` position, so clippy 1.100's `result_large_err` failed the workspace gate — including CI's `rust` job, which pins no toolchain and runs the same clippy.
**Fix:** boxed the variant to `Result<(), Box<Response>>` (`Err(Box::new(err(...)))` at both DB-failure sites; the caller dereferences with `return *resp`). Tests keep `.expect_err(...).status()` unchanged — method calls auto-deref through `Box`. Full Rust gate re-verified green after the change.

---

## ✅ Fixed — dead `suppressed_builtin` flag only silenced a dead-code lint in the Chat stream encoder (2026-12-30)

**Section status:** fixed — #816 (dead code, no runtime defect; both backends carried an unread flag, and the Rust copy needed `#[allow(dead_code)]` to stay clippy-clean).

### 816. `ChatStreamEncoder.suppressed_builtin` is written but never read — it exists only to silence a dead-code lint

**Severity:** ⚪ Low · **Status:** fixed — 2026-12-30 (removed in both backends)
**Files:** `wiwi-rust/crates/wiwi-wire/src/openai_chat.rs:939-941` (field + `#[allow(dead_code)]`), `:974` (init), `:1105` (write); `wiwi/wire/openai_chat.py:712-714` (init), `:829` (write).
**Trigger:** the flag is set to `true` when a provider-hosted builtin `ToolCallOpen` is suppressed and is never consulted — the A1 finish guard reads `saw_tool_calls`, not this flag. Its only effect is the `#[allow(dead_code)]` on the Rust copy that keeps `cargo clippy --all-targets -- -D warnings` green. Sitting next to `suppressed_indices` with an "A1 stop_reason guard" comment, it read as the thing that drives the builtin A→stop downgrade, so a future reader could grow behaviour on a flag that has none.
**Fix:** removed the field, its initializer, its write site and the `#[allow(dead_code)]` in both the Rust `wiwi-wire` codec and `wiwi/wire/openai_chat.py`. The `suppressed_indices` set (which *is* read) is untouched, so behaviour is identical; the regressions `tests/test_fix_round94.py::test_chat_stream_suppressed_builtin_still_downgrades` and `::test_chat_encoder_drops_a_suppressed_builtins_args` still pass, and `wiwi-wire` clippy stays clean without the allow.

---

## ✅ Fixed — Rust IR arithmetic panicked on overflow (2026-12-30)

**Section status:** fixed — #815 (latent panic in the Rust IR port; no Python twin defect, and no live request could reach it, but it contradicted the helpers' documented totality contract).

### 815. Rust `inclusive_prompt`/`exclusive_prompt` panic on i64 overflow, violating their documented totality contract

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-30 (saturating arithmetic; regression in `wiwi-rust/crates/wiwi-ir/tests/prop_totality.rs::prompt_rebase_is_total`)
**Files:** `wiwi-rust/crates/wiwi-ir/src/translation/usage.rs:44-85` (`inclusive_prompt`, `exclusive_prompt`).
**Trigger:** both helpers are documented "total by construction (AUDIT #682) ... junk degrades to 0 rather than raising mid-encode", and the Python twin honours that because Python ints are arbitrary-precision. The Rust port used bare `prompt + cached` / `prompt - cached` on `i64`, so any pair whose sum/difference leaves the i64 range aborts the request in a debug build (`attempt to add with overflow`) instead of returning. Only a synthetic `i64::MIN`/`i64::MAX` pair reaches it — real token counts are bounded by a context window — so this was latent, but it is the one place in `wiwi-ir` where the arithmetic contract and the code disagreed. Found by the new `prop_totality` proptest suite on its first run.
**Fix:** `saturating_add`/`saturating_sub`. Saturation clamps a result that is already meaningless, which is strictly better than aborting the encode; no real input changes behaviour. The Python twin needed no change (it cannot overflow), and the golden conformance fixture records the in-range vectors both sides agree on.

---

## ✅ Fixed — adding a provider always persists to the database immediately (2026-12-30)

**Section status:** fixed — #814 (the Hermes OAuth bootstrap could leave a runtime-only provider behind, and the console still told operators new accounts were "Runtime-only until restart").

### 814. Provider creation could stay runtime-only: Hermes OAuth bootstrap swallowed DB failures and the console claimed runtime-only persistence

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-30
**Files:** `wiwi/server/routers/hermes_oauth.py:152-183` (bootstrap inserted the placeholder `ProviderAccount` into `state.router.providers` first, then wrote the DB inside a `try/except Exception` that only logged `hermes_oauth_bootstrap_db_write_failed`), `wiwi-rust/crates/wiwi-server/src/routers/oauth.rs:207-264` (same order, with `let _ = store.add_provider(...)` / `add_key(...)` discarding the `Result`), `web/src/pages/Providers.tsx:1071-1073` (the Add-provider dialog said "Runtime-only until restart: point a model group at this account in wiwi.yaml to persist it", contradicting `POST /admin/providers`, which has persisted first since AUDIT #364).
**Trigger:** `POST /admin/hermes/oauth/device-code?provider=<new>` for a provider name not yet in the router while a `ConfigStore` write fails (`add_provider`, or the follow-up `add_key`). The handler answered 200 and left the placeholder account live in the router while the DB held no provider row — or a keyless provider row when only the key write failed — so the account vanished on the next restart and the operator had no signal. Separately, the Add-provider dialog told operators the same thing was expected even for the already-durable `POST /admin/providers` path.
**Fix:** both backends' bootstrap now persists the provider row + placeholder key BEFORE the account enters the live router (Python inline block in `hermes_oauth.py`; Rust `bootstrap_hermes_provider` in `oauth.rs`), rolling the provider row back and failing the request with 500 if either write fails — no ghost account, no runtime-only provider. `web/src/pages/Providers.tsx` now states the account, its first key and its routing are saved to the database immediately, and the add mutation invalidates `providers`, `provider-catalog` and `model-groups` so the ledger and catalog reflect it at once. `docs/ADMIN.md` §5 step 1 documents the ordering. Regression: `tests/test_fix_round241.py` (created-provider rows read straight from SQLite while the app still runs and survive a restart; Hermes bootstrap `add_provider`/`add_key` failure leaves no in-memory or DB provider; console copy no longer claims runtime-only) and the `hermes_bootstrap_tests` unit tests in `wiwi-rust/crates/wiwi-server/src/routers/oauth.rs`.

---

## ✅ Fixed — clippy version skew reddened the local Rust gate in the ported property test (2026-12-30)

**Section status:** fixed — #812 (tooling hygiene, no runtime defect in either backend; the committed expression fails clippy 1.93's nonminimal_bool while CI's newer clippy accepts it, so the gate is red only on the 1.93-class toolchain).

### 812. prop_roundtrip's null-content property trips clippy 1.93 nonminimal_bool, reddening the local Rust gate

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-30
**Files:** `wiwi-rust/crates/wiwi-providers/tests/prop_roundtrip.rs:242` (introduced whole by commit 847aea5, "Port the Rust wire-codec logging and property tests").
**Trigger:** `cargo clippy --workspace --all-targets -- -D warnings` fails on the committed `!(content_null && !m.contains_key("tool_calls"))` with `clippy::nonminimal_bool` on the 1.93.1 toolchain this Studio mount pins (the rustup shim cannot run — read-only `RUSTUP_HOME` — so the gate runs through `.rustup/toolchains/1.93.1-…/bin` directly). CI's `rust` job runs on `ubuntu-latest`'s newer clippy (1.100-class, AUDIT #810's toolchain), which accepts the expression — verified both ways with a minimal probe crate reproducing the exact expression: clippy 1.93.1 → exit 101 `nonminimal_bool`; clippy 1.100.0 → exit 0, clean. So #810's "clippy … clean including the new proptest suites" note was true on 1.100 only; the version skew is the finding, and any 1.93-class toolchain (or a local gate on this mount) is red at the lint step before a single test executes.
**Fix:** rewritten to clippy's own suggested de Morgan form — `!content_null || m.contains_key("tool_calls")` (boolean-equivalent, test-only). Verified clean on both toolchains via the same probe. Full workspace gate re-verified on 1.93.1 after the fix: `cargo fmt --check` clean, `cargo clippy --workspace --all-targets -- -D warnings` clean, `cargo test --workspace --no-fail-fast` green (48 suites, 0 failed).

---

## ✅ Fixed — pushed CI red: Rust gate drift in 39a914a, and Python tests that pass only on a dev machine (2026-12-29)

**Section status:** fixed — #810–#811 (test/tooling hygiene, no runtime defect in either backend — but the last four pushes to `main` all ran red CI because of them: the python job every time, the rust job starting with 39a914a).

### 810. Commit 39a914a shipped unformatted Rust plus a clippy error, reddening the CI rust job

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-29
**Files:** `wiwi-rust/crates/wiwi-server/src/backup.rs:1918` (clippy `collapsible_match` in `validate_settings`), `wiwi-rust/crates/wiwi-providers/src/hermes_auto_refresh.rs`, `wiwi-rust/crates/wiwi-server/tests/admin_gap_parity.rs`, `wiwi-rust/crates/wiwi-server/tests/admin_rest_parity.rs` (rustfmt drift).
**Trigger:** the `rust` CI job runs `cargo fmt --check` and `cargo clippy --workspace --all-targets -- -D warnings` before any test. Commit 39a914a ("Remove Cline and WorkBuddy providers") was pushed with rustfmt drift in three files it touched (e.g. `refresh_key_now` needing re-collapse, the provider-name vec needing re-wrap) and a clippy 1.100 `collapsible_match` error in `validate_settings` (`"alert_rules" => { if !value.is_array() { … } }` — clippy wants the guard form). CI run 52468400806 for that push: **rust failure**, the job dying at the fmt/clippy gate before a single test executes, on a commit whose runtime behavior is fine.
**Fix:** `cargo fmt` applied (the three drifted files reformatted, nothing semantic) and the `alert_rules` arm collapsed to a match guard — `"alert_rules" if !value.is_array() => { return Err(BackupError::new("settings.alert_rules must be a list")); }`. Full workspace gate re-verified after the fix: `cargo fmt --check` clean, `cargo clippy --workspace --all-targets -- -D warnings` clean, `cargo test --workspace` green including the new proptest suites (`wiwi-wire/tests/prop_stream.rs`, `wiwi-providers/tests/prop_roundtrip.rs`).

### 811. Nine Python tests pass only on a dev machine: six need the gitignored SPA build, three need the redis extra CI never installs

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-29
**Files:** `tests/test_fix_round171.py` (4 CI failures), `tests/test_fix_round197.py` (2), `tests/test_fix_round177.py:125,135` (3); root dependencies `.gitignore:66` (`wiwi/server/static/` — the built SPA is untracked, a clean checkout mounts only the committed logo) and `.github/workflows/ci.yml` (the python job installs `pip install -e ".[dev]"`, no `.[redis]` extra — so `build_response_cache`'s `import redis.asyncio` probe fails and it falls back to the memory backend with a warning).
**Trigger:** the python CI job was red on every recent push while the suite was green on the dev machine — two independent hermeticity leaks. (a) round171/round197 mount the SPA through the default `wiwi/server/static/` and assert on its serving policy; a clean checkout has no `index.html`, so SPA routes answer a JSON 404 and the tests fail (`assert 404 == 200`, `'text/html' in 'application/json'`, or an empty assert). (b) round177's three backend-selection tests assert `isinstance(backend, RedisResponseCache)` after `create_app(..., redis_url="redis://127.0.0.1:6379/0")`; without the redis package the probe selects memory and the assert fails. Both pass locally only because this machine has a built SPA and the redis extra installed.
**Fix:** the behaviors under test never depended on the bundle content or a live Redis, so the tests are now hermetic. round171's and round197's `client` fixtures build a synthetic static shell (`index.html` + `assets/app-abc123.js`) under `tmp_path` and point `WIWI_STATIC_DIR` at it — the same idiom as `tests/test_admin_api.py`; round171's `test_real_asset_keeps_default_cache_control` dropped its copytree-of-the-repo-build + skip (which never fired on CI: the directory exists there, only `index.html` doesn't) and now uses the fixture. round177's three redis-selection tests carry the `requires_redis_extra` skipif — the round 34 idiom (parent-first `importlib.util.find_spec` probe, because `find_spec("redis.asyncio")` raises when the parent is absent) — so they still run wherever the extra is installed and skip with a reason on CI. Verified both ways: with the real build parked out (exact clean-checkout conditions) the three files pass 28/28, and with the build restored they stay green.

---

## ✅ Fixed — Rust wire codecs: UPDATE.md Round 238 drop logging ported (2026-12-29)

**Section status:** fixed — #807 (found by the 2026-12-29 Python→Rust parity survey; the arms were ported the same day, with per-codec regression tests in the wiwi-wire crate).

### 807. The Rust wire codecs have no twin of UPDATE.md Round 238's silent-drop debug logging

**Severity:** ⚪ Low · **Status:** fixed — 2026-12-29
**Files:** `wiwi/wire/openai_chat.py` (17 debug arms), `wiwi/wire/anthropic_messages.py` (19), `wiwi/wire/openai_responses.py` (13), `wiwi-rust/crates/wiwi-wire/src/openai_chat.rs:252` and `:334` (silent `continue; // malformed …` sites), `wiwi-rust/crates/wiwi-wire/src/anthropic_messages.rs:1331` (the crate's only Anthropic arm), `wiwi-rust/crates/wiwi-wire/src/openai_responses.rs:519,640,707,715,829` (the only ported arms)
**Trigger & fix:** UPDATE.md Round 238 (commit 2486a81, 2026-12-24) named a per-codec structlog logger (`wiwi.wire.*`) and put a debug arm on every malformed or unsupported block drop in the Chat, Anthropic and Responses decoders, so silent None-drops became diagnosable. The Rust port kept the *dropping* behaviour (the None-drop contract is unchanged and correct) but not the logging: the whole wiwi-wire crate holds 4 `tracing::debug` + 2 `tracing::warn`, and `openai_chat.rs` — the busiest decoder — holds none, so a decode drop is invisible at any log level on the Rust backend while the same request through Python is traceable. The Completions codec stays loud on both sides (0 arms) — parity as designed. Fix sketch: mirror the ~40 missing arms as `tracing::debug!` with the same snake_case event names (`openai_chat_malformed_message_skipped`, `openai_chat_unsupported_content_block`, …) at each drop site — the crate already depends on `tracing`; behaviour changes by nothing.
**Fix:** ported 2026-12-29. New `wiwi-rust/crates/wiwi-wire/src/test_capture.rs` (a thread-local tracing capture — the `structlog.testing.capture_logs` twin, behind `#[cfg(test)]` with a `tracing-subscriber` dev-dependency) made the Python event sequences empirically pinnable; the arms were then mirrored with the same event names and fields — Python-silent sites (a type-gate miss, a missing or explicit-null `tool_choice`, non-dict `text`/`format`) stay silent. Regression tests: `openai_chat.rs` 7 (`unknown_content_block_drop_is_logged` …), `anthropic_messages.rs` 3 (`anthropic_prologue_drops_are_logged` …), `openai_responses.rs` 3 (`responses_decode_drop_ladder_is_logged`, `responses_image_url_drop_reasons_match_python`, `responses_function_call_output_image_drops_are_logged`); `cargo test -p wiwi-wire` 245 passed / 0 failed, clippy `-D warnings` clean. The Completions codec stays loud on both sides — parity as designed.

---

## ✅ Fixed — Python admin writes can leave live routing ahead of durable state (2026-12-30)

**Section status:** fixed — #808, #809 (fixed 2026-12-30, commit 8dfd170; regressions `tests/test_fix_round240.py` and the Rust twin `fix_round240.rs`).

### 808. Deployment, alias and provider-key mutations change live state before DB writes

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-30, commit 8dfd170: persist-before-mutate on every cited path (deployment add/delete, alias batch, key add/patch/delete), pinned by `tests/test_fix_round240.py` and the Rust twin `wiwi-rust` fix_round240.rs
**Files:** `wiwi/server/routers/admin_models.py:136-140,173-182,296-313`, `wiwi/server/routers/admin_providers.py:250-284,324-326,344-349`.
**Trigger:** force `add_deployment`, `delete_deployment`, `set_setting("model_group_alias", ...)`, `update_key`, `add_key` or `delete_key` to raise after the request has been admitted. The corresponding handler returns 500 but has already attached/detached a deployment, replaced the live alias map, rotated/disabled/recovered a key, or added/removed a pool key. No audit row is written, a retry can return a misleading 409, and a restart restores the old database state. **Verification:** live ASGI repro returned 500 while `new-group` remained routable after failed add, disappeared after failed delete, the alias map contained `new-alias` instead of `old`, and key add/patch/delete all left their in-memory edits applied; restart reverted every case. Fix sketch: validate into locals, persist first, then mutate router/pool state (and only then audit), matching the provider PATCH path and the already-fixed #662 pattern.

### 809. Deployment and provider-key add endpoints accept unbounded integer weights

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-30, commit 8dfd170: weights bounded to MAX_INT64 before any live mutation, pinned by `tests/test_fix_round240.py` and the Rust twin fix_round240.rs
**Files:** `wiwi/server/routers/admin_models.py:124-140`, `wiwi/server/routers/admin_providers.py:319-326`.
**Trigger:** POST a deployment or provider key with `weight: 10**30`. `int()` accepts it, the live deployment/key is installed, then SQLite raises `OverflowError` binding the oversized SQL integer and the endpoint returns 500. The unpersisted deployment group remains live and blocks a corrected retry with 409; restart removes it. **Verification:** `POST /admin/model-groups/huge-group/deployments` with `weight: 10**30` returned 500 while `huge-group` remained in `router.groups` with weight `1000000000000000019884624838656`. Fix sketch: use the existing `integer(..., maximum=MAX_INT64)` validator before constructing or mutating the deployment/key, returning 400 and leaving no live side effect.

---

## ✅ Fixed — wiwi-rust test flake: SWR stale_hits assertion raced the refresh store window (2026-12-29)

**Section status:** fixed — #806 (test-only flakiness in the Rust port; the per-serve counter is product behavior and Python-parity — the hardened test is its own regression proof).

### 806. cache_wiring SWR test pinned the per-serve stale_hits counter to exactly 1

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-29
**Files:** `wiwi-rust/crates/wiwi-server/tests/cache_wiring.rs:365` (test `stale_entry_is_served_and_refreshed_once_in_the_background`)
**Trigger & fix:** `stale_hits` counts every stale serve, not every stale entry — product behavior and Python parity (`wiwi/cache/response_cache.py:80` and `redis_cache.py:201` increment per serve; the Rust mirrors are `wiwi-rust/crates/wiwi-cache/src/response_cache.rs:130` and `redis_cache.rs:324`). The test serves one STALE response, then waits for the background refresh's *upstream call* (`up.calls == 2` — the mock counts at handler entry), then polls every 20 ms until it sees a HIT. But the entry only becomes fresh when the refresh *stores*, a moment after that call: a poll landing in between finds the old entry, is legitimately served STALE again, and bumps the counter to 2 while the per-key in-flight guard (`state.cache_refreshing` at `app.rs:1681`, mirroring Python's `state_._cache_refreshing` at `app.py:2831`) correctly dedupes so no second upstream call happens. The hardcoded `== 1` therefore holds only when the store wins the race against the first poll — under cargo's parallel harness it lost once (`left: Number(2)`, both load-bearing invariants green: `up.calls == 2` at 349/362 and the eventual HIT). Both isolated re-runs of the target passed 6/6 — the AUDIT #802–#803 harness class. Python's twin (`tests/test_fix_round237.py:235`) waits for the refresh worker to finish (`not state._cache_refreshing`) and never asserts the counter, so pytest is unaffected. Fixed: the assertion is now `stale_hits >= 1` — the first STALE serve is guaranteed by the header assertion above, and the counter-wiring coverage (that the stale path records the hit) is preserved — with the per-serve semantics documented at the site.

---

## ✅ Fixed — CI red on GitHub runners: Studio-absolute cargo target-dir, unfixable orjson advisories (2026-12-29)

**Section status:** fixed — #804–#805 (CI workflow + cargo config only; no runtime defect in either backend).

### 804. Tracked cargo config pinned build.target-dir to a Studio-absolute path, breaking every off-Studio build

**Severity:** 🟠 High · **Status:** fixed — 2026-12-29
**Files:** `wiwi-rust/.cargo/config.toml` (deleted), `start.sh:324`, `Dockerfile:56`
**Trigger & fix:** the tracked `[build] target-dir = "/teamspace/studios/this_studio/.cache/cargo-target/wiwi-rust"` (from 0917e25) made every fresh clone try to create that absolute path — the new CI rust job (AUDIT #801) died at its clippy step with `failed to create directory /teamspace/... (Permission denied)` on the GitHub runner (`cargo fmt` passed because fmt never touches the target dir), and any non-root build off this Studio fails the same way; Docker builds only survived because the Dockerfile passes `--target-dir /src/target` explicitly. One dead end worth recording: rewriting the value to `~/.cache/...` does not work — cargo treats a `~`-prefixed `target-dir` as a literal relative path and builds into `./~/.cache/...` (verified via `cargo metadata` reporting `target_directory`); cargo does not expand `~` to `$HOME`. Fixed by deleting the tracked override entirely: restart safety on this Studio comes from the untracked global `$HOME/.cargo/config.toml`, which redirects every build to `.cache/cargo-target/_shared` (a path Lightning restarts do not wipe), and off-Studio the cargo default `wiwi-rust/target/` is correct. `start.sh` now asks `cargo metadata` for the target directory instead of hardcoding the old cache path (keeping the `wiwi-rust/target/debug/wiwi` fallback), and the Dockerfile comment no longer describes the deleted file.

### 805. pip-audit failed the python CI gate on orjson advisories that have no fixed release, masking pytest

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-29
**Files:** `.github/workflows/ci.yml:44` (python job, "Vulnerability audit (pip-audit)" step)
**Trigger & fix:** orjson 3.13.0 — the newest release on PyPI, and what `pip install -e ".[dev]"` resolves to — carries eight advisories with **no fixed version published** (PYSEC-2026-4403/4404/4405/4406 plus GHSA-8w9h-qcf8-jg86/GHSA-gxwc-9pfr-x84p/GHSA-x24x-6cph-g679/GHSA-xx49-6mph-j9xm: hash-collision key substitution, two `dumps` heap-buffer overflows, a `loads` use-after-free); the locked 3.12.0 is affected identically, so there is nothing to upgrade to. The audit step went red in every run since 2026-12-27 and, running before pytest in the same job, masked the entire Python gate. Fixed: the step passes `--ignore-vuln` for exactly those eight ids with a comment; drop the flags as soon as a fixed orjson release ships. Every other advisory still fails the step.

---

## ✅ Fixed — wiwi-rust test flakes: global heal counters, tracing interest-cache race (2026-12-28)

**Section status:** fixed — #802–#803 (test-only flakiness in the Rust port; no runtime defect — the hardened tests are their own regression proof).

### 802. Process-global heal counters made the two heal-stats tests order-dependent in cargo's parallel harness

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-28
**Files:** `wiwi-rust/crates/wiwi-streaming/src/partial_json.rs` (`record_heal`, new `#[cfg(test)]` `RECORD_HEAL_STATS` + `HealStatsRecorder`; tests `heal_stats_match_python_differential_table`, `heal_stats_overflow_records_once`)
**Trigger & fix:** `record_heal` mutates a process-global counter while the two heal-stats tests assert on `reset_heal_stats(); repair_to_object(input); heal_stats()` — and every other repair-calling test in the crate writes the same global from cargo's parallel test threads without holding `HEAL_TEST_LOCK`. Measured 2/40 full-crate runs failing with foreign categories (`comma`, `trailing_garbage`) in the assertions. Rust-port-only: pytest runs tests sequentially in one thread, so the Python twin cannot hit it. Fixed: in test builds `record_heal` is thread-local opt-in (`RECORD_HEAL_STATS`, default off, RAII `HealStatsRecorder` held by the two stats tests alongside `HEAL_TEST_LOCK`); production builds record unconditionally.

### 803. Tracing callsite interest-cache race could capture zero repair events

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-28
**Files:** `wiwi-rust/crates/wiwi-streaming/src/partial_json.rs` (test `repair_to_object_emits_tool_args_repaired_debug_event`)
**Trigger & fix:** tracing-core caches a callsite's `Interest` at its first fire, and with a single registered dispatcher the evaluation runs against the *firing thread's* default (`Rebuilder::JustOne`, tracing-core 0.1.36 `callsite.rs`). A parallel test firing the `tool_args_repaired` `debug!` callsite for the first time inside the window after this test's `set_default` caches `Interest::never` against that thread's `NoSubscriber`, so the event short-circuits and the test asserts on 0 events. Observed once across gate runs (142 passed, 1 failed). Fixed: the test's `Capture` subscriber answers `register_callsite` with `Interest::always()`, and the test calls `tracing::callsite::rebuild_interest_cache()` right after `set_default` so the callsite re-evaluates while `Capture` is the thread default.

---

## ✅ Fixed — docs and CI drift: stale provider lists, round numbering, Rust-port status, cargo CI job (2026-12-28)

**Section status:** fixed — #800–#801 (documentation and CI workflow only; no runtime defect, so no regression test, per the #727 precedent).

### 800. Root docs still described the removed Legacy provider and stale measured facts

**Severity:** ⚪ Low · **Status:** fixed — 2026-12-28 (commit "Refresh repository docs and OAuth expiry comments")
**Files:** `knowledge.md` (provider list, round numbering, suite baseline, page counts); `wiwi/providers/token_expiry.py:3` and `wiwi-rust/crates/wiwi-providers/src/token_expiry.rs:4` (present-tense OAuth-provider lists); `rs.md` (port status line, §5 gap table).
**Trigger & fix:** Legacy was removed in `e97ce21`, but `knowledge.md` still advertised "13 outbound provider types … legacy" and both `token_expiry` docstrings said every OAuth provider wiwi supports is "(Legacy, Legacy, Hermes)" in the present tense; `knowledge.md` also pinned a stale round number (`test_fix_round194` → next 195; actual 238 → 239), a stale suite baseline (~4,000 tests; actual 4935 passed, 12 skipped, 2026-12-24) and volatile page counts; `rs.md`'s status line still said "apart from the five gaps in §6" although §5's items 2–5 were closed by the 2026-12-25→27 parity batches (AUDIT #728–#799). Fixed: all corrected; the `token_expiry` docstrings keep the *historical* Legacy mention (the AUDIT #425-class defect was found there) while dropping the present-tense claim.

### 801. No cargo job in CI for the Rust backend

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-28 (commit "Add Rust CI job and document its gates")
**Files:** `.github/workflows/ci.yml` (new `rust` job); `wiwi-rust/README.md` (gates-in-CI note); `wiwi-rust/RUST_REVIEW.md` F6 (process finding).
**Trigger & fix:** CI ran only the `python` and `web` jobs — `cargo fmt`/`clippy`/`test` never executed for a 15-crate, ~33k-line backend with ~1,100 tests, which is how F1-class drift (1,238 rustfmt hunks at the 2026-11-29 review) and F5-class clippy noise shipped unnoticed. Fixed: a `rust` job runs `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace --no-fail-fast` on every push/PR. Both static gates verified locally on the pre-addition tree (fmt clean, clippy zero warnings — the 2026-12-27 parity batches had already cleared both).

---

## ✅ Fixed — Rust port deep parity audit: gateway, settlement, backup, config and adapters (2026-12-27)

**Section status:** fixed — #784–#799. Cargo fmt, clippy `-D warnings`, and workspace tests verified.

### 784. Rust server pre-seeded phantom `$0` price rows for every YAML model, shadowing DB prices and defeating unpriced-model policy

**Severity:** 🟠 High · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-server/src/state.rs` (`AppState::new`)
**Trigger:** `AppState::new` called `cost.register("{provider}/{model}", 0.0, 0.0)` for every `model_list` entry whereas Python starts `CostEngine()` empty (`app.py:937`) and inserts only DB pricing rows (`app.py:1405-1408`). When provider account name equaled provider type (e.g. `openrouter`), the `"{provider_type}/{model_id}"` lookup candidate hit the 0-rate row before bare `model_id`, shadowing real DB prices (billing $0), listing phantom `$0.00` entries in `/admin/pricing`, marking unpriced models priced (bypassing `unpriced_model_policy` reject/warn and first-price spend true-up).
**Fix:** removed the `model_list` `cost.register` loop; cost table starts empty and is populated solely from stored DB prices as in Python. Regression: `state::parity_fix_tests::yaml_models_are_not_seeded_with_fake_zero_prices`.

### 785. Rust `AuthService` startup hardcoded `max_keys_per_user=50`, `shared_database=false`, `reservation_stale_s=600`

**Severity:** 🟠 High · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-server/src/state.rs` (`AppState::init_db`), `wiwi-rust/crates/wiwi-server/src/main.rs`, `wiwi-rust/crates/wiwi-server/src/routers/admin.rs`
**Trigger:** `init_db` used `AuthService::with_defaults` (`50, false, 600.0`) instead of Python's `AuthService(..., gs.max_keys_per_user, shared_database=gs.shared_database, reservation_stale_s=gs.reservation_stale_s)` (`app.py:1158-1161`). On a shared Postgres with `shared_database: true`, every replica startup ran the unconditional `budget_reserved = 0` reset, wiping sibling replicas' live reservations. Also in shutdown path: `main.rs` only handled Ctrl-C (SIGINT), had no SIGTERM handler and no graceful drain bound, and `/admin/stream` never checked shutdown state — a container SIGTERM skipped final spend/log flush, and an open admin SSE stream hung unbounded drain. Also whitespace-only `WIWI_CONFIG` fell through to `wiwi.yaml` instead of Python's `if config_yaml:` truthiness (`main.py:32-34`).
**Fix:** pass `gs.max_keys_per_user`, `gs.shared_database`, `gs.reservation_stale_s` to `AuthService::new`; handle both SIGINT and SIGTERM (`SignalKind::terminate`) and bound graceful drain to 5s after `state.shutdown()` like uvicorn `timeout_graceful_shutdown=5`; make `admin_stream` exit when `state.shutdown` is set; use `!raw.is_empty()` for `WIWI_CONFIG`. Regression: `whitespace_only_wiwi_config_loads_defaults_like_python`; SIGTERM handling and 5s drain verified by live binary smoke test.

### 786. Rust stream pump swallowed `StreamStart` so clients always got zero opening prompt/cache usage

**Severity:** 🟠 High · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-core/src/gateway.rs` (`pump_once` / `apply_pump_deltas`, `drive_stream`)
**Trigger:** `pump_once` stored `ctx.stream_start_usage` on `StreamStart` and never queued the delta to `q`, so `drive_stream` hit its fallback branch and emitted `StreamStart { ..Default::default() }` with `prompt=0, cached=0, cache_creation=0` (and `parser.flush()` also swallowed `StreamStart`). Python forwards the first `StreamStart` with `d.prompt, d.cached, d.cache_creation` (`gateway.py:1503-1511`). Anthropic `message_start` therefore reported `input_tokens: 0`, breaking Claude Code's context meter (AUDIT #156 regression).
**Fix:** forward `StreamStart` through `put_content_frame` when `!client_gone` in shared `apply_pump_deltas` (used by main loop and flush); `drive_stream` emits the single opening `StreamStart` with real usage and suppresses resumed-attempt `StreamStart`s per AUDIT #159. Regression: `gateway` `pump_forwards_stream_start_usage_once_on_opening_frame`.

### 787. Rust `force_stream` non-stream path reused live-stream pump, double-counting health/usage and misclassifying errors

**Severity:** 🟠 High · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-core/src/gateway.rs` (`complete_via_stream`), `wiwi-rust/crates/wiwi-server/src/app.rs`
**Trigger:** `complete_via_stream` delegated to `spawn_pump` → `pump_once`, which credited `on_result(200)`/`record_success()` and noted stream failures inside the pump while `execute_with_retries` credited/charged them again (`defer_key_credit=false`): `key.req_count` doubled and failure streaks popped twice. Loop trips mapped to retryable 502 failover instead of Python's non-retryable 400 (`gateway.py:1135,1211`, AUDIT #108), idle timeouts became 502 instead of 504 `timeout`, and non-stream error exits always called `release_reservation` (refunding partial usage already priced into `ctx.usage` and dropping TPM charge) while `release_reservation` swallowed DB release errors yet zeroed `ctx.budget_reserved`.
**Fix:** rewrote `complete_via_stream` as a dedicated inline loop matching Python `_complete_via_stream` (`gateway.py:843-1298`): no pump credit/failure side effects, loop → non-retryable 400 `api_error`, idle → 504 `timeout`, adapter `StreamError` → 502 with `retryable=(kind != "status")`, partial usage priced before returning. Added `settle_partial_or_release` (settles TPM+spend when `ctx.usage` is set, else releases; master-key budget release semantics) on non-stream error and stream pre-connect exits, and fixed `release_reservation` to skip when `ctx.usage` is set and keep `ctx.budget_reserved` (incrementing `spend_charge_failures` and logging) on DB release error. Regressions: `gateway` `via_stream_success_credits_key_once_without_pump_side_effects` and related `gateway_gap_tests`, `app_gap_tests::release_reservation_never_refunds_request_with_usage`.

### 788. Rust `percentile_with_samples` indexed unsorted insertion-order samples when histogram absent

**Severity:** 🟠 High · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-logging/src/hist.rs`
**Trigger:** `merged.sort_by` sat inside `if let Some(h) = hist` non-empty branch (`hist.rs:188`), unlike Python's unconditional `sorted(samples)` (`hist.py:154`). `read_overview` samples are selected `ORDER BY id DESC` (insertion order), so `ttft_p95_ms`/`tps_p95`/`latency_p95_ms` on recent/raw windows without rolled-up histogram bins indexed insertion order and returned arbitrary values.
**Fix:** sort `merged` unconditionally after optional histogram midpoint extension (using non-panicking `partial_cmp` fallback for NaN). Regression: `hist` `percentile_with_unsorted_raw_samples_and_no_hist`.

### 789. Rust stream truncation, pre-connect errors, first pump `StreamError` and stream error logs diverged from Python

**Severity:** 🟠 High · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-core/src/gateway.rs`, `wiwi-rust/crates/wiwi-server/src/app.rs`
**Trigger:** (1) EOF without `Finish`/`[DONE]` emitted `StreamError` without `note_stream_failure`, so truncated upstreams never cooled/penalized the key or entered `stream_failed_keys`, letting mid-stream resume re-pick the same broken key. (2) `drive_stream` converted pre-connect `WiwiError` into a `StreamError` item dropping `retry_after`, and `start_stream` read `pctx.error` before setting it — pre-connect 429/529 stream refusals lost status/etype and `Retry-After` (AUDIT #600). (3) An in-band pump `StreamError` as the first delta was turned into a non-SSE JSON HTTP error instead of Python's HTTP 200 SSE error frame + terminal frames (`app.py:3563-3567`). (4) Streaming request logs never set `ctx.stop_reason` or `ctx.metadata["response_body"]` even with `store_prompts_in_spend_logs`, and `StreamError` set status 502 without `ctx.error` (blank `error_code`/`error_message`).
**Fix:** truncation calls `note_stream_failure` before emitting the single `StreamError`; pre-connect `retry_task` errors close stream after recording `ctx.status`/`ctx.error` with the original `WiwiError` and `start_stream` renders the JSON dialect error with `e.status`/`e.etype`, `Retry-After: int(max(1.0, r))`, journal abandon and settlement; in-band pump `StreamError` (even first) streams over HTTP 200 via dialect encoder + terminal frames and journal append/finish; stream loop updates `ctx.stop_reason`, builds Python-shaped `response_body` when prompt logging enabled, and records `ctx.error` (`502 api_error`) on `StreamError`. Regressions: `tests/gateway_gap_parity.rs` `preconnect_stream_429_is_json_with_retry_after_and_refunds_rpm_slot`, `pump_stream_error_is_inband_sse_200_and_logs_502_with_message`, `anthropic_inband_error_emits_error_frame_and_message_stop_over_200`, `translation_warning_headers_on_nonstream_and_stream_and_log_response_body`.

### 790. `wiwi_settings` gateway/transport knobs and `general_settings` DB pool settings were dead config in Rust

**Severity:** 🟠 High · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-server/src/state.rs`, `wiwi-rust/crates/wiwi-core/src/gateway.rs`, `wiwi-rust/crates/wiwi-config/src/models.rs`
**Trigger:** `state.rs` hardcoded `Gateway::new(..., true)` ignoring `wiwi_settings.drop_params: false`; `Gateway::new` hardcoded `pool_max_idle_per_host(128)` ignoring `http_max_connections`/`http_max_keepalive_connections`/`http_keepalive_expiry_s`; `open_db` hardcoded PG `max_connections(10)` (Python default allows `10+20=30` via size+overflow) with no `max_lifetime` recycle, ignoring `db_pool_size`/`db_max_overflow`/`db_pool_recycle_s`; `configure_schema_cache` was implemented but never called so `tool_schema_cache_entries` (incl. 0 disable) never applied. Also `StreamResume`/`FailoverMode` lacked lowercase serde renames on `Off`/`Enabled`/`Standard` so valid YAML `stream_resume: off` or `failover_mode: standard` failed config load, and `CacheSettings` had non-Python `deny_unknown_fields`.
**Fix:** added `HttpPoolLimits` and `Gateway::with_http_limits` (wiring `pool_max_idle_per_host` and `pool_idle_timeout`; reqwest has no total `max_connections` knob, documented), pass `ws.drop_params` through, added `open_db_with_pool` using `max_connections(pool_size+max_overflow)` and `max_lifetime(pool_recycle_s)` for PG, call `configure_schema_cache` at `init_db`, added exact `#[serde(rename = ...)]` variants, and removed `deny_unknown_fields` from `CacheSettings` (verified `ModelAliasEntry` matches Python `extra="forbid"`). Regressions: `wiwi-config` `stream_resume_and_failover_mode_lowercase_literals`, `cache_settings_unknown_field_is_ignored_like_pydantic`, `gateway` `http_pool_limits_defaults_match_python_httpx_limits`, `with_http_limits_builds_custom_pool_client`.

### 791. `force_mapping: false` ignored, warning headers missing, `count_tokens` wrong estimator, `session_id` query fallback missing

**Severity:** 🟠 Medium · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-server/src/app.rs`, `wiwi-rust/crates/wiwi-server/src/routers/v1.rs`, `wiwi-rust/crates/wiwi-core/src/gateway.rs`
**Trigger:** (a) `resp_model` hardcoded to `ir_req.model`, ignoring `ModelAliasEntry(force_mapping=False)` rewriting `resp_model = group` (`app.py:2506-2515`). (b) Core populated `translation_warnings`/`tool_args_violations` in metadata but server never emitted `x-wiwi-translation-warnings` or `x-wiwi-tool-args-warnings` headers (`_with_warnings`, `app.py:736-742`). (c) Server defined a divergent `estimate_request_tokens` skipping `ToolUse`/`Document` text and pre-converting base64 before `estimate_media_tokens` divided by 4/3 again (~25% low media estimates), used by both `count_tokens` and empty-body admission fallback, while `wiwi-core` had the faithful estimator. (d) `?session_id=` query fallback (`app.py:1762-1763`) never passed. (e) Resume attempt span hardcoded `attempt_offset: 0` reporting `wiwi.attempt = 1` on every resumed attempt instead of `len(ctx.attempts) + 1`.
**Fix:** compute `resp_model` from first-hop `AliasValue::Entry` with `!force_mapping`; add Python-equivalent `_with_warnings` header formatting (latin-1 coercion, 900-char cap, space join rules) on non-stream and live stream success responses; delete server estimator and call `wiwi_core::gateway::estimate_request_tokens` (`count_tokens` `.max(1)` per `v1_api.py:159`); parse `session_id` query fallback in `run_chat_like_with_query` wired from `v1.rs` (header wins, Python bounds); pass `prior_attempt_count` offset for resume pump spans. Also `parser.flush()` now routes deltas through the same loop detector / char-count `text_len` / content-flag logic as the main pump loop and pump `text_len` uses `.chars().count()` (Python `len(str)`). Regressions: `tests/gateway_gap_parity.rs` `force_mapping_false_uses_first_hop_alias_for_response_model`, `count_tokens_matches_core_estimate_request_tokens_with_tools_and_thinking`, `app_gap_tests` `session_id_header_authority_query_fallback_and_bounds`, `warning_header_join_filter_latin1_and_truncation`.

### 792. Backup restore lacked transactions, swallowed store errors, and dropped `legacy_default_models` live reconciliation

**Severity:** 🟠 High · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-server/src/backup.rs`, `wiwi-rust/crates/wiwi-server/src/routers/admin.rs`
**Trigger:** `apply_bulk` ran row-by-row autocommits yet its error message claimed `"rolled back in full"`; per-row rollup/response failures on Postgres could abort subsequent statements; no `sink.invalidate_cache()` after import; `apply_users` committed partial user sets on failure. `apply_keys`/`apply_deployments`/`apply_aliases`/`apply_settings`/`apply_prices` discarded `store` write `Err`s via `let _ =` and counted rows `applied` while mutating in-memory state that would revert on restart. `apply_backup` omitted `legacy_default_models` from `result` so the route's reconciler was dead code and Legacy default deployments only appeared after restart. New imported deployments passed `opencode_free_tier_cloak = false` instead of default `True` (`router.py:509`).
**Fix:** wrap bulk sections in one `Db::begin()` transaction with per-row SQL `SAVEPOINT`/`ROLLBACK TO SAVEPOINT`/`RELEASE` for rollups/responses matching Python `backup.py:1819-1864,2595,2645`, log insert failure rolling back the full transaction with Python's 500 message, call `sink.invalidate_cache()` after commit, and run `apply_users` in one transaction mapping errors to Python's 500 message. Propagate all store write errors (`?`) before in-memory mutation so failures return 500 and never report false `applied`. Insert `legacy_default_models` into `result` under Python's exact condition so `admin.rs` pops and applies it live. Pass `opencode_free_tier_cloak = true`. Regressions: `tests/admin_gap_parity.rs` `bulk_log_failure_rolls_back_earlier_sections_and_returns_500`, `rollup_and_response_bad_rows_fail_alone_via_savepoints`, `users_section_error_rolls_back_whole_section_and_returns_500`, `legacy_default_models_reconciled_via_route_and_cloak_defaults_true`, `backup_section_store_write_errors_propagate_not_reported_applied`.

### 793. Admin mutations and Legacy single-use OAuth grant writes swallowed ConfigStore DB errors

**Severity:** 🟠 High · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-server/src/routers/admin.rs`, `wiwi-rust/crates/wiwi-server/src/routers/oauth.rs`
**Trigger:** `add_deployment`/`delete_deployment` ignored `store` errors after mutating router and returned 200/201; `put_alert_rules` mutated in-memory `alert_rules` before ignoring `set_setting` failure. Legacy `connect`, OAuth callback and `disconnect` discarded `set_setting`/`delete_setting` failures via `let _ =`, then overwrote pool keys and returned 200 — losing the only durable copy of a rotated single-use refresh token when the DB write failed (Python `legacy_oauth.py:196-203,308-310,432-434` persists unguarded before touching pool keys). `ConfigStore` `update_provider_renamed`/`delete_provider`/`delete_price`/`update_key` and `AuthService::expire_keys` also ran multi-statement writes as separate autocommits in Rust.
**Fix:** persist admin deployment/alert-rule changes to `ConfigStore` before live memory mutation and propagate DB errors as 500; propagate Legacy OAuth `set_setting`/`delete_setting` failures before pool-key mutation (`500 api_error`); wrap `ConfigStore` multi-statement methods and `expire_keys` in `Db::begin()` transactions with awaited `tx.rollback()` on every failure/non-applied path (avoiding sqlx's async drop-rollback race) and cache eviction only after commit. Left best-effort paths matching Python's explicit `try/except` (Hermes `delete_setting`, `apply_legacy_defaults`, `delete_legacy_default`) unchanged. Regressions: `tests/admin_gap_parity.rs` `admin_handlers_propagate_store_errors_without_mutating_memory`, `legacy_connect_and_disconnect_abort_on_grant_db_failure`, `state::parity_fix_tests::failed_rename_rolls_back_tombstone_cleanup_and_limit_clear`, `wiwi-auth` `expire_keys_rolls_back_partial_updates_on_failure`.

### 794. Route method-mismatch and `/v1/realtime` non-WebSocket responses diverged from FastAPI/Starlette

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-server/src/routers/admin.rs`, `wiwi-rust/crates/wiwi-server/src/routers/oauth.rs`, `wiwi-rust/crates/wiwi-server/src/routers/realtime.rs`
**Trigger:** wildcard `/admin/model-groups/{*rest}` returned 404 for `POST`/`DELETE` `/admin/model-groups/{group}` without `/deployments` where Python returns 405, and custom 405 for group names ending in `/deployments` where Python matches `{name:path}` and returns handler 404 `unknown model group` (verified live: `PATCH /admin/model-groups/team/a/deployments` → 404 `unknown model group 'team/a/deployments'`). Axum default 405 had empty body instead of Python's `{"detail":"Method Not Allowed"}`. `/v1/realtime` was registered with `any(...)` and extracted `WebSocketUpgrade` before admission, returning 400 extractor rejection on plain HTTP where Python's WebSocket-only route returns 404 on GET (and 405 on POST via StaticFiles — verified via Python `TestClient`).
**Fix:** return 405 JSON `{"detail":"Method Not Allowed"}` on non-`/deployments` model-group POST/DELETE, remove `patch_model_group_path` custom 405, add `method_not_allowed_fallback` returning `405` `{"detail":"Method Not Allowed"}` on admin/oauth routers, and make `/v1/realtime` return Python's exact plain-HTTP 404 `not_found_error` envelope with `cache-control: no-store` (GET/HEAD) or 405 JSON (other non-upgrade methods) while preserving upgrade admission. Regressions: `tests/admin_gap_parity.rs` `model_group_and_admin_wrong_method_return_python_405`, `realtime_plain_http_returns_404_like_websocket_only_route`; updated `tests/realtime.rs` and `tests/route_parity.rs` assertions to Python-verified behavior.

### 795. `speaks_messages` adapter overrides missing, Legacy platform header and base64/ISO decode narrower than Python

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-providers/src/{anthropic_adapter,opencode_adapter,registry,legacy_adapter,legacy_oauth}.rs`
**Trigger:** `AnthropicAdapter` and `OpencodeAdapter` didn't override the `speaks_messages` trait method so it defaulted to `false` (masked only because callers used a hardcoded helper); `registry::speaks_messages` hardcoded provider types instead of dispatching to the adapter. Legacy `X-PLATFORM` used Rust `std::env::consts::OS` (`"macos"`/`"windows"`) instead of Python/Node `sys.platform` (`"darwin"`/`"win32"`), breaking Legacy fingerprint checks on macOS/Windows. Legacy `exchange_code` base64 used strict `STANDARD`/`URL_SAFE` rejecting whitespace and mixed alphabets that Python's `b64decode(..., altchars=b"-_", validate=False)` accepts; `parse_expires_at` rejected date-only ISO strings and space-separated `+HH:MM` offsets accepted by `datetime.fromisoformat`.
**Fix:** add `speaks_messages` overrides (`true` on Anthropic; `route_for_model(model_id) == Route::Messages` on OpenCode) and make `registry::speaks_messages` delegate to the adapter; map OS to `darwin`/`win32`/`linux`; port non-strict two-pass base64 decode with `validate=False` character filtering and trailing-bit tolerance; extend `parse_expires_at` for date-only midnight UTC and space-separated offsets. Regressions: provider unit tests `speaks_messages_and_unknown_types`, `b64_decode_matches_python_non_strict_alphabets_and_padding`, platform/expiry unit tests.

### 796. Provider small-behavior divergences: NIM ints/ids/whitespace, OpenCode session pin/etype/file_id, OpenRouter warnings, Anthropic bool min_tokens

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-providers/src/{nim_native_tools,opencode_adapter,openai_adapter,openrouter_adapter,anthropic_adapter}.rs`
**Trigger:** NIM native integer args rejected Python-accepted `int()` forms (underscores like `1_000`, `u64` range) falling back to raw text, minted 40-char timestamp hex ids instead of `call_nim_<uuid hex>`, and skipped only ASCII bytes as whitespace. OpenCode `spoof_session` was read but never populated so reused adapter instances rotated session ids; stream `etype` didn't apply Python `str(...)` to non-string `type`; empty `file_id: ""` warned where Python truthiness skipped. OpenRouter `encode_request` ran OpenAI's base `_encode_tools` drop warnings which Python's polymorphic `OpenRouterAdapter._encode_tools` never emits. Anthropic `prompt_cache_min_tokens: true` rejected where Python `isinstance(True, int)` treats it as `1`.
**Fix:** port Python `int()` sign/underscore grammar over `i64`/`u64` (wider integers parse as finite JSON numbers rather than dropping the tool call into text — narrow residual vs arbitrary-precision ints), use `Uuid::new_v4().simple()` `call_nim_` ids, skip Unicode whitespace via `char::is_whitespace()`; cache `spoof_session` in `parking_lot::Mutex<Option<String>>` until `reset()`; format `etype` via Python `str()` for truthy non-strings and require non-empty `file_id`; add `suppress_tool_drop_warnings` encode path for OpenRouter; treat bool `true` as `1` in `prompt_cache_min_tokens`. Regressions: `opencode_adapter` `spoof_session_is_cached_per_adapter_until_reset`, `anthropic_adapter` `prompt_cache_min_tokens_bool_true_behaves_as_one`, NIM/OpenRouter unit tests.

### 797. `fold_thinking_parts` split on empty signature; Chat codec emitted empty `refusal`/`stop_sequence`

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-streaming/src/resume.rs`, `wiwi-rust/crates/wiwi-wire/src/openai_chat.rs`
**Trigger:** `resume.rs` `if let Some(sig) = &d.signature` treated `Some("")` as a block end and flushed, splitting one thinking block and leaving the tail unsigned on failover continuation, whereas Python `if d.signature:` (`resume.py:84`) is falsy for `""`. Chat encoder checked `if let Some` for `turn.refusal` and `stop_sequence` (`openai_chat.rs:705,780,1107`), emitting `"refusal": ""`/`"stop_sequence": ""` where Python's truthiness omits them, and emitting an extra finish SSE chunk for `stop_sequence: Some("")`.
**Fix:** require non-empty `signature` in `fold_thinking_parts`; filter empty strings for `refusal` and `stop_sequence` in sync and stream Chat encoders. Regressions: `empty_signature_neither_signs_nor_flushes_thinking_run`, `empty_refusal_and_stop_sequence_are_omitted`, `stream_empty_stop_sequence_emits_no_extra_chunk`.

### 798. `partial_json` recursion limit, heal char budget and repair log, and journal overflow batch semantics

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/Cargo.toml`, `wiwi-rust/crates/wiwi-streaming/src/{partial_json,tape_store}.rs`
**Trigger:** `serde_json::from_str` default 128 nesting limit rejected deeply nested valid tool args Python parses, `validation.rs` reported valid JSON as invalid and history decode fell back to `{}`. Heal budget used UTF-8 bytes instead of Python's `len(piece)` characters, truncating CJK/emoji heals ~2–4× early. `repair_to_object` omitted Python's `tool_args_repaired` debug log (`partial_json.py:1040-1047`). `StreamJournal` overflow wrote the largest fitting prefix of a batch instead of Python's drop-whole-batch (`tape_store.py:390-393`).
**Fix:** enable serde_json `unbounded_depth` with a shared `from_json_str` (`disable_recursion_limit` + `de.end()` trailing-data check like `json.loads`) guarded by an iterative bracket pre-scan cap (`MAX_JSON_DEPTH = 512`, verified not to overflow a 2 MiB tokio stack in debug builds — Python C scanner accepts up to 9997 so >512 cleanly rejects rather than crashing); count heal budget in Unicode `chars` via `MAX_HEALED_CHARS`; emit `tool_args_repaired` tracing debug event with sorted categories and char count only on repaired object results; drop whole crossing batch on journal byte overflow and keep terminal `done` bypass. (Residual narrow edges: >512 nesting and `1e400` float-overflow-to-inf not matched, both requiring stack/serde trade-offs.) Regressions: `heal_budget_counts_characters_not_utf8_bytes`, `deep_json_parses_up_to_bounded_limit_and_rejects_deeper`, `repair_to_object_emits_tool_args_repaired_debug_event`, `overflow_drops_whole_crossing_batch_and_all_later_data`.

### 799. Cache-key cross-runtime hash mismatch, Redis rate-limit cooldown, cold `/metrics` and minor stat/healer math

**Severity:** 🟡 Medium · **Status:** fixed — 2026-12-27
**Files:** `wiwi-rust/crates/wiwi-cache/src/keygen.rs`, `wiwi-rust/crates/wiwi-ratelimit/src/redis.rs`, `wiwi-rust/crates/wiwi-server/src/{metrics,healer,stats}.rs`
**Trigger:** `response_cache_key` serialized Rust `ResponseFormat` externally-tagged enum and untagged `ToolResultPart.images` items instead of Python's `_encode` dataclass shape (`{"__t":"ResponseFormat", ...}` and `{"__t":"ImagePart", ...}` including null fields), so a Python and a Rust gateway sharing a Redis cache never hit each other's keys. `RedisRateLimiter` had a Rust-only 2s connect-failure cooldown that suppressed Redis for 2s after a blip whereas Python `ratelimit/redis.py` falls back to memory per failed call with no cooldown. `metrics.rs` early-returned when `totals.requests == 0` dropping zero-valued counter series on cold process (Python checks `totals is None` only). Healer `retry_after=0` clamped to 1s instead of Python's falsy `or 30.0`; ring `stats.timeseries` truncated float timestamps before integer division instead of Python `int((e.ts - first_t) // size)` floor division.
**Fix:** explicit `ResponseFormat` and `ImagePart` `_encode`-equivalent value builders verified byte-identical to `orjson.dumps(..., OPT_SORT_KEYS)` digests; remove 2s failure cooldown so each failed Redis call falls back to memory immediately like Python; remove `totals.requests == 0` from `/metrics` early return; use `retry_after.filter(|r| *r != 0.0).unwrap_or(30.0)`; use float `.floor()` bucket math in `stats.rs`. Regressions: `cross_language_digests_match_python_orjson` (7 fixtures vs Python digests), `failed_connect_has_no_cooldown_before_recovery`, `cold_process_with_totals_emits_zero_counters`, `extend_cooling_treats_zero_retry_after_as_30s_default`, `stats` fractional floor tests.

---

## ✅ Fixed — docs drift sweep: CLAUDE.md refresh + realtime docstring (2026-12-24)

**Section status:** fixed — #727 (documentation-only, no regression test needed).

### 727. `RealtimeSettings` docstring names a provider config field that does not exist

**Severity:** ⚪ Low · **Status:** fixed — 2026-12-24 (docstring rewritten in the same change)
**Files:** `wiwi/config.py:527` (`RealtimeSettings` docstring); actual mechanism at `wiwi/providers/base.py:554` (`ProviderAdapter.realtime_url`) and `wiwi/server/routers/realtime.py:173-178`.
**Trigger & fix:** The docstring claimed a provider must also declare ``realtime_url`` — no such field exists on `ProviderDef`/`DeploymentParams`, so an operator following it adds a YAML key Pydantic silently drops. The real gate is the adapter-contract method `realtime_url(base_url)`; ``None`` → the route refuses with a 501. Fix: docstring rewritten to name the method and the 501 refusal. Documentation-only, no runtime defect; found during the 2026-12-24 CLAUDE.md accuracy pass (the CLAUDE.md inbound-surface sentence and config-key list carried the same false claim and were corrected in the same sweep).

---

## ✅ Fixed — round 235: deep audit of `wiwi/ir/` and `wiwi/server/` (39 defects) (2026-12-24)

**Section status:** fixed — #688–#726 (round 235). Tests: `tests/test_fix_round235.py` (and updated `tests/test_fix_round18.py` alias-chain bound).

Multi-pass audit over `wiwi/ir/` and `wiwi/server/` (cross-checked against `wiwi/wire/` and `wiwi/providers/` callers). Every entry below was reproduced on the pre-fix tree (live ASGI app, real SQLite persistence/restart, or a real uvicorn socket) and covered by a failing-first regression test before the fix. All 39 are fixed in this round.

---

### 688. Deleted YAML provider key resurrects after restart when it had a DB override

**Severity:** 🟠 High · **Status:** fixed — round 235
**Files:** `wiwi/server/config_store.py:615-640` (`delete_key`).
**Trigger & fix:** A YAML key given a DB override row (secret rotation / OAuth token write) and then deleted ran `DELETE` and returned on `rowcount == 1` without a `detached=1` tombstone, so the deleted upstream credential resurrected on restart. Fix: default tombstone upsert (`detached=1, enabled=0, secret=''`) for every key delete, plus `hard=True` physical delete for Hermes OAuth's DB-only pool cleanup. **Verification:** Tombstone keys are never re-added to the pool (verified across restart) and carry no secret.

### 689. Cancelled requests leak admission budget reservations into permanent false 402s

**Severity:** 🟠 High · **Status:** fixed — round 235
**Files:** `wiwi/server/app.py:1946, 2000, 2579, 2638, 2780, 2893, 3077-3102` (`_chat_like` / `_release_admission_on_cancel`).
**Trigger & fix:** Cancelling an in-flight non-stream task (`task.cancel()` during `gateway.complete`) or stream connect bypassed `except Exception` (only `finally` closing the span ran), stranding `ctx.budget_reserved` in SQLite permanently (only zeroed at startup) and holding limiter slots — follow-up requests got false 402 `budget exhausted` with `$0` spend. Fix: shielded cancellation cleanup releasing budget + limiter reservations (and settling priced partial usage instead of refunding it), closing failed streams/journals, idempotent via `budget_reserved` zeroing. **Verification:** `except asyncio.CancelledError` runs shielded `_settle_partial_or_release` and stream/journal close before re-raising.

### 690. Backup partial/scoped price import zeroes DB base rates and bills $0 after restart

**Severity:** 🟠 High · **Status:** fixed — round 235
**Files:** `wiwi/server/backup.py:2220-2254` (`_apply_prices`), `wiwi/server/config_store.py` (`upsert_price` 0-defaults).
**Trigger & fix:** Importing a price entry missing base input/output rates (cache-only or pure-scope entry) wrote the unmerged partial `base` to `upsert_price`, zeroing `model_prices` base rates in DB while memory kept merged rates — after restart base tokens billed at $0, and scoped-only imports flipped unpriced models to priced-at-$0 (bypassing `unpriced_model_policy: reject`). Fix: merge over existing DB base row for `upsert_price` and never write a base row when neither DB nor import carries base rates. **Verification:** Partial cache-only import keeps $15 per-1M cost after restart; pure scoped import writes no `model_prices` row.

### 691. Unversioned Anthropic tool-search calls emitted as fake `web_search_call` on `/v1/responses`

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/ir/builtin_tools.py:142` (`canonical_for`), `wiwi/wire/openai_responses.py:725-749, 821, 969`.
**Trigger & fix:** Anthropic emits `server_tool_use` with unversioned `name` `tool_search_tool_regex` / `tool_search_tool_bm25` (per official Tool Search docs), but `canonical_for('anthropic', ...)` only matched `stem_*` versioned wire types — so Responses clients got a fabricated `web_search_call` with empty `query` instead of `tool_search_call` (sync and stream), and regex `pattern` input was dropped. Fix: match exact stem or `stem_` prefix (preserving first-declared `_REVERSE` ownership and boundary check) and fall back to `pattern` for tool-search query extraction only. **Verification:** `canonical_for('anthropic', 'tool_search_tool_regex') == 'tool_search_regex'`; Responses emits `tool_search_call` with `arguments.query` from `pattern`/`query`.

### 692. 401-digit `thinking.budget_tokens` string raises `OverflowError` into a live HTTP 500

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/ir/types.py:498` (`thinking_budget_to_effort`), entry `wiwi/wire/anthropic_messages.py:511-514`.
**Trigger & fix:** `POST /v1/messages` `thinking.budget_tokens` as a 401-digit numeric string passed `isdigit()` `int()` coercion, then `math.isfinite(budget)` raised `OverflowError: int too large to convert to float` inside `effective_reasoning_effort()` during adapter encode (outside retry/failover) — HTTP 500 with 0 upstream calls on a healthy provider. Fix: run `math.isfinite` only on floats and compare ints directly on the existing ladder (huge positive int → `'xhigh'`). **Verification:** Threshold pins unchanged (`test_fix_round124.py`); 401-digit budget string returns 200 with upstream called.

### 693. Non-streaming errors discard gateway-priced partial usage and refund its reservation

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/app.py:1946-1960, 2000, 2880, 3110, 3118` (`_settle_partial_or_release`).
**Trigger & fix:** `Gateway._complete_via_stream._bill_partial()` prices partial tokens into `ctx.usage`/`ctx.cost` before raising, but non-stream error branches called `_release_tpm_reservation` (which released `budget_reserved` before checking `ctx.usage`), refunding budget and never charging `record_spend` while logging the cost in `request_logs`. Fix: settle `record_spend` + `_record_tpm_usage` when `ctx.usage` is set, release reservation only when usage is None. **Verification:** Real-gateway forced stream cut off mid-generation returns 502 and charges `spend_to_date` matching logged cost.

### 694. `reserve_budget` DB outage misreported as 402 `budget_exceeded` on a funded key

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/app.py:2515-2532` (`reserve_budget` admission gate).
**Trigger & fix:** A transient DB error raising out of `state.auth.reserve_budget` was caught and logged as 'admission gate degrades to post-hoc' but set `ok=False`, returning HTTP 402 `budget exhausted (0.0000/100.0)` on a funded key with 0 upstream calls (telling SDKs not to retry). Fix: on exception admit with `reserved=0.0` (`ctx.budget_reserved=0.0`) for post-hoc budget settlement; genuine `False` return still refuses with 402. **Verification:** Patched `reserve_budget` raising on a $100-budget key now serves 200 and accrues post-hoc spend.

### 695. Non-stream `/v1/responses` `response_store.put` failure turns a billed turn into a 500

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/app.py:3052-3071` (non-stream `/v1/responses` store put).
**Trigger & fix:** `await state_.response_store.put(...)` was unguarded on the fresh non-stream Responses path, so a `stored_responses` write failure threw into the generic 500 handler AFTER `record_spend` had charged the caller — causing paid-for 500s and duplicate upstream retries on client retry. Fix: best-effort `try/except Exception` with `log_proxy` error + structlog warning, still returning 200 (matching the 3 sibling sites from #574). **Verification:** With `stored_responses` table dropped, `POST /v1/responses` returns 200 with normal body and `spend_to_date` charged once.

### 696. SPA history fallback serves `200 text/html` on API 404s and wrong-method GETs

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/app.py:3620-3700` (`SPAStaticFiles._api_404`).
**Trigger & fix:** The root-mounted SPA `index.html` history fallback served unmatched `/v1/*`, `/admin/*`, `/auth/*`, `/public/*`, `/health*` and metrics paths with `200 text/html` (unauthenticated, and for wrong-method GETs like `GET /v1/chat/completions` that should be 404/405) — same class as #349 fixed only for the metrics path. Fix: API-namespace paths never use SPA fallback and return JSON 404 (`/v1` in the caller's dialect, `Cache-Control: no-store`). **Verification:** `/login`, `/playground`, `/docs` still serve SPA HTML; `/v1/does-not-exist` and `/admin/does-not-exist` return JSON 404.

### 697. Partial `PUT /admin/pricing` drops cache rates and token limits after restart

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/routers/admin_pricing.py:157` (`admin_put_pricing`).
**Trigger & fix:** A base-rate PUT merged `entry` over `existing` for live `state.cost.prices` but persisted the unmerged `entry` via `upsert_price`, writing NULL for omitted `cache_read`/`cache_creation`/`max_input_tokens`/`max_output_tokens`/`mode` columns — cache rates vanished after restart and cache reads billed at full input rate. Fix: pass `updated_entry` minus `providers` to `upsert_price` so persisted base row matches live merged base. **Verification:** Partial base PUT retains cache rates, token caps and mode after app restart.

### 698. Scoped-only prices omitted from whole-gateway backups and lost on restore

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/backup.py:629-651` (`_export_prices`).
**Trigger & fix:** `_export_prices` iterated only `load_prices()` (`model_prices` base rows), omitting models priced only via `PUT /admin/pricing/{m}?provider=...` (`model_price_scopes`) — backup `prices` was `[]` and restore lost scoped pricing (cost became $0 on target). Fix: iterate union of base model IDs and `scopes_by_model` keys and emit pure-scope entries without base fields (pairs with #690 on import). **Verification:** Scoped-only PUT exports its `providers` entry and restores to a fresh gateway with correct scoped cost.

### 699. Backup import accepts negative prices and negative deployment `rpm`/`tpm`

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/backup.py:300-315, 1183-1233, 1391-1445` (`_as_int`, `_as_float`, `_validate_deployments`, `_validate_prices`).
**Trigger & fix:** Backup price and deployment limit validators omitted `minimum` (and max int bounds), accepting negative rates (`cost=-3.0` logged to `request_logs.cost` while `update_spend` skipped budget charge — contradicting #657's claim) and negative `rpm`/`tpm` (`rate_limited()` always True on an empty window, permanently blackholing the deployment), plus SQLite `OverflowError` on huge ints. Fix: rates `minimum=0.0`, token caps/`rpm`/`tpm`/`max_tokens` `minimum=1` and `maximum=MAX_INT64`, `timeout` positive, and validate `mode` as `str`. **Verification:** Admin PUT rules and backup import validation now agree; negative inputs are rejected 400.

### 700. Backup `aliases` import bypasses `/admin/aliases` rules and shadows model groups

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/backup.py:1252-1340` (`_validate_aliases`).
**Trigger & fix:** Backup `aliases` validation only called `coerce_alias_value`, bypassing `/admin/aliases` rules — importing `{"gpt-4o": "cheap"}` returned 200 and hijacked the `gpt-4o` model group's traffic to `cheap` (persisted in settings across restart), and cycles / `fork: true` were accepted. Fix: validate against `router.groups`, provider aliases, rich-entry shape/`fork`, self-loops and merged-map cycles via `seen` walk, honoring `None` removals. **Verification:** Shadowing alias, cycle and `fork: true` all 400 via backup import just as via `/admin/aliases`; `None` removal still works.

### 701. Backup `alias_id` cross-account moves silently dropped and name collisions allowed

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/backup.py:1040-1127, 1869-1931` (`_validate_providers`, `_apply_providers`).
**Trigger & fix:** (a) Moving `alias_id` between providers in alphabetical order `[b-prov(alias=X), a-prov(alias=None)]` claimed `X` on `b` before clearing `a`, hit swallowed `ValueError` and ended with both aliases `None` in memory and DB despite 200. (b) `alias_id` equal to another live provider's name passed validation. Fix: clear claims for all `alias_id_set` imported providers first, then apply claims and persist actual `acct.alias_id`, raise `BackupError(409)` on conflict instead of swallowing, and reject `alias_id` colliding with another provider's name. **Verification:** Cross-account alias move lands on `b-prov` in memory and DB after restart; name-collision alias rejected 400/409.

### 702. Deselected `settings` section still creates and persists Legacy default deployments

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/backup.py:1811`, `wiwi/server/routers/admin_backup.py:151-156`.
**Trigger & fix:** `_validate_settings` populated `plan['legacy_default_models']` from the document even when `settings` was not in `sections`, and `apply_backup` returned it (popped and applied by the route), so `POST /admin/backup/import?sections=providers` created and persisted `legacy:*` model-group deployments invisibly — not shown in dry-run preview counts or response. Fix: gate `legacy_default_models` production/application on `'settings' in selected` (plus only validating selected sections, #719). **Verification:** Deselecting `settings` leaves Legacy groups, `deployments` rows and `legacy_settings` untouched.

### 703. `include_secrets=False` backup export leaks `extra_headers` credentials

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/backup.py:434-469, 1892-1896` (`_export_providers`, `_apply_providers`).
**Trigger & fix:** `_export_providers` ignored `include_secrets` and exported `extra_headers` verbatim, leaking static upstream `Authorization`/`x-api-key` credentials into files labelled `include_secrets: false` (contradicting `docs/API_REFERENCE.md`'s 'The only live credentials in the file' and UI 'no secrets'). Fix: omit `_SECRET_HEADER_NAMES` case-insensitively when `include_secrets=False` (verbatim when True), and merge exported `extra_headers` over existing target headers on import so omitted redacted headers are not wiped. **Verification:** Serialized no-secrets export contains no header secret; merge-import preserves target's existing secret headers after restart.

### 704. Non-admin self-assigns operator-only priority lane via key generation

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/services/key_admin.py:96-99` (`KeyAdminService.generate`).
**Trigger & fix:** Non-admin tenants could pass `priority` to `POST /admin/keys/generate` and self-assign an operator-only `priority_lanes` lane that `PATCH /admin/keys/{id}` refused with 403 (violating the lane-boundary rationale in `OWNER_FACING_FIELDS`). Fix: raise `APIError(403, 'permission_error', ...)` in `generate` when `body.priority is not None` and `actor.role != 'admin'`. **Verification:** Non-admin generate with `priority` returns 403 and mints no key; admin generate with lane and non-admin without lane both succeed.

### 705. Concurrent cold-cache playground requests mint rival live keys past the cap of 1

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/services/playground.py:34-44, 128-134` (`playground_bearer`).
**Trigger & fix:** Cold-cache playground key lookup ran count → drop → mint across awaits without per-user serialization, so 20 concurrent `POST /auth/playground-key` requests minted 20 distinct live `playground` keys (all 200), breaking `MAX_PLAYGROUND_KEYS_PER_USER = 1` and splitting per-key budget/RPM accounting. Fix: per-actor lock via weak-valued `WeakValueDictionary` (same pattern as `AuthService._owner_lock`) around re-check and mint. **Verification:** 20 concurrent requests return one shared plaintext and exactly one live playground `vkeys` row.

### 706. Legacy OAuth connect/auto-connect overwrites non-Legacy provider pool secrets

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/routers/legacy_oauth.py:175-178, 237-239, 293-295`.
**Trigger & fix:** `POST /admin/legacy/oauth/connect` and `auto-connect` checked only provider existence — running Legacy connect on an `openai` provider overwrote its pool key in memory and DB with a Legacy OAuth access token, sending that Legacy token to `api.openai.com` on subsequent requests. Fix: reject `provider_type != 'legacy'` with 400 in `connect`/`auto-connect` and guard `/legacy/oauth/callback` before token exchange/storage. **Verification:** Legacy connect on `openai` provider returns 400 with original pool and DB secret untouched; real Legacy flow unaffected.

### 707. Hermes `/poll` ignores `single_poll=True` on slow_down/429/5xx and loops forever

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/providers/hermes_oauth.py:119-131` (`poll_token`), caller `wiwi/server/routers/hermes_oauth.py:201`.
**Trigger & fix:** `poll_token(..., single_poll=True)` looped on `while single_poll or ...` and slept + continued on `slow_down` and HTTP 408/429/5xx, so one `POST /admin/hermes/oauth/poll` could sleep repeatedly or loop forever during a Nous outage, leaking `asyncio.to_thread` workers shared with PBKDF2 password verification. Fix: return `None` immediately with no sleep on those branches when `single_poll=True` (route already maps `None` to 200 `{'pending': True}`); `single_poll=False` unchanged. **Verification:** One `/poll` on persistent 503/slow_down makes 1 upstream POST, 0 sleeps and returns pending promptly.

### 708. Provider rename onto a deleted tombstoned name crashes with 500 UNIQUE violation

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/config_store.py:377-400` (`update_provider` rename branch).
**Trigger & fix:** Deleting provider `victim` left `detached=1` tombstone rows in `providers`, `provider_keys` and `deployments`; `admin_patch_provider` only checked live `router.providers`, so renaming `other` → `victim` crashed with unhandled HTTP 500 `UNIQUE constraint failed: providers.name` (or deployment tombstone collision). Fix: inside the same transaction, delete `detached=1` tombstone rows for target name `nn` before moving child rows and renaming. **Verification:** Create→delete `victim` then rename `other` to `victim` succeeds (200) and survives restart with `other`'s keys and deployments.

### 709. `/admin/providers/import` fails to persist provider fields on YAML-defined accounts

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/routers/admin_providers.py:1040-1062` (`/admin/providers/import`).
**Trigger & fix:** For an existing YAML-defined account, provider import called `update_provider` which raised `ConfigStoreNotFound` and only logged 'in-memory only', so `base_url`/`enabled` reverted to YAML on restart while imported keys persisted — pairing new secrets with old endpoints. Fix: on `ConfigStoreNotFound`, persist full desired-state override via `add_provider` (mirroring `admin_patch_provider`'s fallback). **Verification:** Imported `base_url`/`enabled` and imported key secret all survive restart on a YAML-defined account.

### 710. `/admin/providers/import` mutates live router before DB and overflows weight to 500

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/routers/admin_providers.py:929-933, 966-970, 1014-1126`.
**Trigger & fix:** `/admin/providers/import` mutated `router.providers`/`router.groups` before DB writes and accepted unbounded `weight` (`10**30`), so a SQLite `OverflowError` on `add_deployment` returned 500 with the provider and deployment group already live in memory (or vice versa). Fix: bound weights via `integer(..., maximum=MAX_INT64)` returning 400 (preserving `weight=0`→1 clamp) and persist each provider/key/deployment to DB before applying the corresponding live router change. **Verification:** `weight=10**30` returns 400 with no live side effects; simulated DB failure leaves no unpersisted group/provider in `router`.

### 711. `/admin/stream` leaks SSE subscriptions and child tasks on close/cancellation

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/routers/admin_logs.py:144-222` (`/admin/stream` `gen()`).
**Trigger & fix:** Subscriptions, `forward` tasks and the first `yield` ran before `try:`, and `finally` neither awaited `fwd_tasks` nor cancelled per-iteration `Queue.get`/`Event.wait` tasks — closing the SSE stream after the first chunk leaked subscriptions (`+1` request, `+1` proxy in `_subs`) and 2 tasks; cancelling mid-wait leaked loop tasks. Fix: wrap all setup/yields in `try`, bound and await-cancel all spawned tasks in `finally`, and unsubscribe cleanly. **Verification:** After `aclose()` post-first-chunk or mid-wait cancel, subscriber deltas are `(0, 0)` and no spawned tasks remain running.

### 712. `/admin/stream` unbounded merge queue defeats slow-client drop protection

**Severity:** 🟡 Medium · **Status:** fixed — round 235
**Files:** `wiwi/server/routers/admin_logs.py:155-170`.
**Trigger & fix:** `/admin/stream` drained the bounded 1,000-event subscriber queues via two `forward` tasks into an unbounded `combined: asyncio.Queue()`, so a stalled admin SSE client accumulated unbounded memory (4,999 items buffered after 5,000 publishes while source queues stayed at 0, never triggering `QueueFull` drops). Fix: bound `combined` (`maxsize=1000`) and use `await combined.put(...)` backpressure so blocked forwarders cancel cleanly on teardown. **Verification:** Burst of 5,000 events to a non-reading consumer keeps `combined.qsize()` ≤ 1000 and teardown still cleans up.

### 713. Early Content-Length 413 on `/v1/messages` returns OpenAI error envelope (old #236)

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/server/app.py:105-122, 179-194` (`RequestIdMiddleware` early 413, module-level `_surface_for_path`).
**Trigger & fix:** Content-Length early 413 rejection hardcoded the OpenAI `{'error': {...}}` envelope, so oversized `POST /v1/messages` bodies returned OpenAI shape on the standard path and Anthropic `{'type': 'error', ...}` shape on chunked requests (previously filed as AUDIT #236 and accidentally dropped unfixed by the #340 register split). Fix: module-level `_surface_for_path` shared by middleware/handlers and per-dialect `error_body` (`am` with `request_id`, `orp` for `/v1/responses`, `oc` otherwise). **Verification:** Content-Length and chunked 413 bodies on `/v1/messages` and `/v1/responses` match field-for-field.

### 714. `x-wiwi-unpriced-model` header carries CR/LF/C0 controls and crashes wire response

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/server/app.py:662, 2604` (`_latin1_header_value`).
**Trigger & fix:** `x-wiwi-unpriced-model` coerced to latin-1 but left C0/DEL control characters from an operator model-group/alias name containing `\r\n`/`\x00`, causing uvicorn/h11 to raise `RuntimeError: Invalid HTTP header value` AFTER upstream execution and billing (client saw dropped connection while log recorded 200). Fix: shared `_latin1_header_value` replacing C0/DEL with spaces and stripping leading/trailing spaces/tabs (h11 rule), used by both warning and unpriced headers. **Verification:** CRLF/NUL group names produce a valid h11 header value and a completed 200 response on real uvicorn.

### 715. `_validate_alias_batch` keeps obsolete 8-hop cap removed from `Router.resolve_group`

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/server/app.py:742, 827-847` (`_validate_alias_batch`).
**Trigger & fix:** Admin alias validation still enforced the 8-hop chain budget that `Router.resolve_group` removed in #304 (runtime walks `while True` with `seen` cycle set), rejecting valid 9+ hop acyclic chains with 400 while YAML config and router resolved them. Fix: remove `_ALIAS_CHAIN_MAX_HOPS` cutoff and validate cycles via `seen` walk matching `resolve_group` (and update `tests/test_fix_round18.py` which pinned the obsolete 8-hop rejection). **Verification:** 9–12 hop acyclic alias chains accepted via `POST /admin/aliases` and resolve to target group; cycles still 400.

### 716. `coerce_float` and `wire_number` raise `OverflowError` on huge ints (latent)

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/ir/translation.py:214-218` (`coerce_float`), `:277-283` (`wire_number`).
**Trigger & fix:** `coerce_float(10**400)` (`float(value)`) and `wire_number(10**400)` (`math.isfinite(value)`) raised `OverflowError`, breaking their exported totality contracts (`drop_malformed` / `wire_number_map` too) for hand-built internal callers. Latent over HTTP because `orjson.loads` turns >u64 ints into finite floats and rejects >f64 numbers as invalid JSON (400). Fix: catch `OverflowError` in `coerce_float` → `None`; short-circuit non-`bool` `int` in `wire_number` → `True` and run `math.isfinite` only on floats. **Verification:** Hostile huge-int helpers return `None`/`True`/keep-keys without raising.

### 717. Provider PATCH `name`/`alias_id` namespace collision guards broken

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/server/routers/admin_providers.py:595-604, 650-654` (`admin_patch_provider`).
**Trigger & fix:** PATCH `name` guard tested `new_name in alias_to_provider.values()` (owner names) instead of alias keys, letting provider `p2` rename to `p1`'s alias `shared-alias` (200, so that name resolved to `p1`); `alias_id` branch also allowed an alias equal to another provider's name. Fix: check `alias_to_provider.get(new_name)` owner != current provider and reject `new_alias` in `router.providers` for another account with 409. **Verification:** Both collision PATCHes return 409 leaving maps unchanged; own-alias and non-colliding PATCHes still succeed.

### 718. Model-group weight keys misparsed for provider names containing `/`

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/server/routers/admin_models.py:253-256` (`admin_patch_model_group`).
**Trigger & fix:** Weight update persisted `ident.split('/', 1)` as `(provider_name, model_id)` — for provider `team/p` serving model `m/x` it updated live weight but persisted bogus `('team', 'p/m/x')` DB row, reverting after restart. Fix: look up `dep = idents[ident]` and persist `dep.provider.name` and `dep.model_id`. **Verification:** Weight 7 for `team/p/m/x` persists as `('team/p', 'm/x', 7)` and survives restart.

### 719. Backup section selection ignored during validation and cross-reference resolution

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/server/backup.py:936-1015, 1934-1940, 2032-2040` (`validate_backup`, `_apply_keys`, `_apply_deployments`).
**Trigger & fix:** All 12 backup validators ran regardless of `sections` selection and cross-references included `plan['providers']` even when unselected — so an invalid unselected `prices` entry 400-blocked `?sections=keys` imports, while deployments referencing a provider only in unselected `providers` passed validation and silently skipped (`200 {'deployments': 0}`). Fix: pre-seed empty plans and only run validators for selected sections; resolve `known`/`valid_scopes` against live router unless `providers` is selected; raise `BackupError` naming missing provider instead of silent `continue`. **Verification:** Keys-only import ignores bad unselected prices; deployments-only referencing an absent provider fails with a clear 400.

### 720. Backup `_apply_users` source `id` collision causes unhandled 500 mid-section

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/server/backup.py:2255-2328` (`_apply_users`).
**Trigger & fix:** `_apply_users` inserted source `u['id']` in per-user transactions, so a source user id already belonging to a different username on target raised raw `IntegrityError` → HTTP 500 after earlier users had already committed (and left `id_map` unresolved for vkeys). Fix: single transaction for the section, re-key colliding source ids to collision-free target ids and map `id_map` to the actual new id, wrapping `IntegrityError` in `BackupError`. **Verification:** Colliding `id` for new username `bob` alongside existing `alice`/`u-shared` imports cleanly with `bob` owning imported vkeys.

### 721. Backup log rows keep caller `id`, causing PK collision 500 / Postgres sequence desync

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/server/backup.py:1575-1610` (`_validate_logs`).
**Trigger & fix:** Hand-edited log rows kept caller-supplied `id` through validation into `_insert_rows`, causing `request_logs.id` PK-collision 500s even when merge-key `request_id` was new — and on Postgres inserting explicit IDs without advancing `SERIAL` would later drop live request logs on sequence collision. Fix: `entry.pop('id', None)` in `_validate_logs` so target assigns surrogate ids. **Verification:** Import with colliding explicit `id` but fresh `request_id` inserts with fresh auto-assigned id and 200.

### 722. Backup merge resets target `prompt_cache=True` to `False`

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/server/backup.py:501-532, 1236-1242` (`_export_deployments`, `_validate_deployments`).
**Trigger & fix:** `prompt_cache` defaulted `False` on `Deployment` so every export carried `'prompt_cache': False` and `None` was coerced to `False`, overwriting target `prompt_cache=True` to `False` on merge — violating 'Absent means unknown, never reset'. Fix: export `prompt_cache` only when `True` and omit `None`/absent on validation/import (explicit boolean `False` in a hand-edited doc still disables). **Verification:** Target `prompt_cache=True` survives merge of backups that never enabled it; explicit `False` still applies.

### 723. Above-int64 integers cause unhandled `OverflowError` 500s on key/log/pricing routes

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/server/services/key_admin.py:101-105, 165-173`, `wiwi/server/routers/admin_logs.py:45`, `wiwi/server/routers/admin_pricing.py:133`, `wiwi/server/validation.py:48-64`.
**Trigger & fix:** Integers above SQLite's signed 64-bit integer domain (`10**30`) raised unhandled `OverflowError` → HTTP 500 on `PATCH`/`POST` key `rpm`/`tpm`, `GET /admin/logs/requests?offset=...` (also for non-admin `CurrentUser` callers), and pricing `max_input_tokens`/`max_output_tokens`. Fix: `integer(..., maximum=MAX_INT64)` + `except (ValueError, OverflowError)` → 400 on keys/pricing (preserving pinned `rpm must be > 0` message) and clamp `offset` to `MAX_INT64`. **Verification:** `10**30` inputs return clean 400 on key/pricing writes and 200 on log pagination.

### 724. `POST /admin/keys/{id}/disable` without a body returns 400 despite docs

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/server/routers/admin_keys.py:68-80` (`admin_disable_key`).
**Trigger & fix:** `body: KeyDisableRequest` was required, so `POST /admin/keys/{id}/disable` with no body returned 400 despite the schema docstring (`disabled: bool = True`) and `docs/API_REFERENCE.md` no-body curl promising disable. Fix: optional body defaulting to `KeyDisableRequest()` when absent. **Verification:** Bodyless POST disables (200 `disabled=True`), `{'disabled': False}` re-enables, and ownership checks are unchanged.

### 725. Deployment on a `model_group_alias` name creates a persisted unreachable group

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/server/routers/admin_models.py:108-115` (`admin_add_deployment`).
**Trigger & fix:** Adding a deployment to a name held by `model_group_alias` (`shared` → `real-group`) returned 201 and persisted a literal `groups['shared']`, but `resolve_group('shared')` always walked `model_group_alias` first — an unreachable group that survived restart. Fix: reject creating a new deployment group whose `gname` is in `model_group_alias` with 400. **Verification:** POST on alias name returns 400 with no group or DB row; POST on real group still returns 201.

### 726. Hermes `/device-code` malformed upstream body 500s and leaves orphan `hermes:pending` account

**Severity:** ⚪ Low · **Status:** fixed — round 235
**Files:** `wiwi/server/routers/hermes_oauth.py:101-200` (`hermes_device_code`).
**Trigger & fix:** `/admin/hermes/oauth/device-code` created an enabled bootstrap provider and active `hermes:pending` pool key (in memory and DB) BEFORE calling Nous, then caught only `httpx.HTTPError` — so an upstream 200 with malformed/missing fields (`interval`, URLs, `device_code`), bad interval, or malformed JSON returned 500 and left a dead `hermes:pending` account live. Fix: fetch and validate all device fields into locals before bootstrap creation, mapping transport/`HermesAuthError`/`ValueError`/`KeyError`/`TypeError` failures to clean 502 with zero side effects. **Verification:** All malformed upstream device responses return 502 with no `router.providers` entry and no `providers`/`provider_keys`/`oauth_pending` rows.

---

## ✅ Fixed — Rust-port parity sweep: cache wiring, config knobs, prefix affinity, realtime, state machines (2026-12-25)

Module-by-module comparison of the Python backend against `wiwi-rust/` (baseline:
cargo test --workspace 807 passed / 0 failed / 1 ignored on the WIP tree). Five gaps
where the port accepts the same config but diverges in behaviour. Entries #728–#732.

---

### 728. Rust port: response cache subsystem is built but never wired into the request path

**Severity:** 🟠 High · **Status:** fixed**
**Files:** `wiwi-rust/crates/wiwi-cache/src/lib.rs` (crate exists, zero callers); `wiwi-rust/crates/wiwi-server/src/routers/admin.rs:2224` (honest stub: "The exact-match response cache subsystem (wiwi/cache/) is not yet wired into this port"); `wiwi-rust/crates/wiwi-server/src/app.rs` (no cache in state or `run_chat_like` equivalent path).
**Trigger:** a `wiwi.yaml` with `cache_settings.enabled: true` under `WIWI_BACKEND=rust` serves zero cache hits; `/admin/cache/stats` reports `enabled: false` regardless of config — the Python backend hits and reports as configured. Same config, divergent behaviour, silently.
**Fix sketch:** wire `build_response_cache` into Rust server state; consult the cache in the non-streaming request path after decode/auth, honor `bypass_header`, set `response_cache_hit` in the log context (never `cache_hit`), and give the admin stats/invalidate endpoints real counters — route shapes unchanged.
**Fix (2026-12-25):** `wiwi-cache` gained `stats.rs` and `policy.rs` (ports of `CacheStats` and SWR/XFetch `classify_entry_age` / `should_xfetch_recompute`), a widened `CacheBackend` trait (`get_for_freshness`, `delete_by_tag`, `clear`, `stats_snapshot`, `record_fill`), full memory and Redis implementations (LRU + monotonic TTL + `max_bytes` + tag index for memory; zlib compression, stale grace, tag sets, bounded connect timeout and failure cooldown for Redis), `build_response_cache`, and `SingleFlight::run_owned` (carries the caller's `RequestContext` so the leader's spend/tokens are booked on its own context and a joiner's context is refunded). `AppState` builds `response_cache` and `singleflight` from `cache_settings` / `wiwi_settings` and closes the cache in `shutdown()`. `run_chat_like` (`crates/wiwi-server/src/app.rs`) consults the cache on non-streaming deterministic requests, honours the bypass header, rebases hit/joiner ids (`rebase_cached_body`), refunds the reservation, sets `response_cache_hit` (never `cache_hit`), persists cached bodies on Responses, serves stale entries once per key with a single background refresh (`schedule_stale_refresh`), coalesces concurrent identical requests via singleflight, and stores only after the budget check passes (AUDIT #116). `/admin/cache/stats` and `/admin/cache/invalidate` read real counters and purge by tag/model/all with audit logging; scope validation returns 400. The semantic cache (`cache_settings.semantic_enabled`) is still not ported and logs a startup warning if enabled. **Verification:** `wiwi-server/tests/cache_wiring.rs` (6 tests against a real HTTP upstream counting calls), plus unit tests in `wiwi-cache`.

### 729. Rust port: `CacheSettings` silently drops 12 cache config fields (semantic, SWR, XFetch, byte caps)

**Severity:** 🟠 High · **Status:** fixed**
**Files:** `wiwi-rust/crates/wiwi-config/src/models.rs:815` (`CacheSettings` — 4 fields; `#[serde(default)]` with no `deny_unknown_fields`); Python `wiwi/config.py` (`CacheSettings` — 16 fields).
**Trigger:** any `wiwi.yaml` carrying `stale_grace_s`, `xfetch_enabled`, `xfetch_beta`, `max_bytes`, `compress_min_bytes`, `semantic_enabled`, `semantic_threshold`, `semantic_max_entries`, `semantic_base_url`, `semantic_api_key`, `semantic_embedding_model`, or `semantic_timeout_s` parses cleanly in Rust and the knobs silently do nothing. An operator switching backends gets different cache behaviour with no warning. (`redis_cache.rs` correspondingly has no zlib-compression path.)
**Fix sketch:** extend the struct with the missing fields (defaults from the Python twin), add `deny_unknown_fields` so future divergence fails loudly, port `compress_min_bytes` zlib compression into `redis_cache.rs`, and port `wiwi/cache/policy.py` (45 lines: `classify_entry_age`, `should_xfetch_recompute`) as the freshness authority for both backends.
**Fix (2026-12-25):** all 16 Python `CacheSettings` fields now exist on Rust `CacheSettings` (`crates/wiwi-config/src/models.rs:823`) with identical defaults (`max_bytes`, `stale_grace_s`, `xfetch_enabled`, `xfetch_beta`, `compress_min_bytes`, and the seven `semantic_*` fields). `compress_min_bytes` zlib compression and legacy uncompressed decode live in `redis_cache.rs`; `policy.rs` (`classify_entry_age`, `should_xfetch_recompute`) is the single freshness authority for memory and Redis; `app.rs` applies SWR (`STALE` + single background refresh) and XFetch revalidation; the seven `semantic_*` fields now drive `build_semantic_cache` and the request-path semantic lookup/store (`wiwi-cache/src/semantic.rs`). `deny_unknown_fields` was deliberately not added: Python's Pydantic `BaseModel` defaults to `extra='ignore'`, so rejecting extra keys would diverge from Python in the opposite direction. **Verification:** `semantic.rs` unit tests + `wiwi-server/tests/semantic_cache_wiring.rs` (2 E2E tests), plus existing cache unit tests.

### 730. Rust port: prefix affinity is the legacy single-key pin, not the longest-prefix index

**Severity:** 🟡 Medium · **Status:** fixed**
**Files:** `wiwi-rust/crates/wiwi-router/src/router.rs:369-371` (`prefix_affinity: IndexMap<String,(u64,f64)>` — one key, one pin); `wiwi-rust/crates/wiwi-router/src/router.rs:781` (`prefix_key` hashes only leading system text + tools).
**Trigger:** with `router_settings.prefix_affinity: true`, a conversation with no system prompt and no tools pins nothing in Rust; two turns sharing a long message history but differing in the last message do not pin. The Python twin (`wiwi/cache/prefix_index.py`, 103 lines) builds cumulative prefix-hash chains and pins longest-first with fallback to shorter prefixes — same config, materially different routing.
**Fix sketch:** port `PrefixAffinityIndex` (cumulative prefix hashes, longest-first candidate iteration, `record` on dispatch) into `wiwi-router` (it may not import `wiwi-cache` — layering: router must not depend on cache; Python keeps the index in `wiwi/cache/prefix_index.py` but Rust router crate has no cache dep, so the index lives beside the router's own affinity map).
**Fix (2026-12-25):** ported `wiwi/cache/prefix_index.py` into `wiwi-rust/crates/wiwi-cache/src/prefix_index.rs` (`prefix_hashes` — SHA-256 chain over sorted JSON of base `model + system + tools` and then each body message up to `max_chain`, reusing keygen's dataclass projection — plus `PrefixAffinityIndex` with 4096-entry LRU floor 64, 4 deployments per prefix, 32-hash record fan-out, longest-prefix-first deduplicated lookup and lazy TTL pruning). `wiwi-router/src/router.rs` replaces the legacy single-hash `prefix_key` map with `PrefixAffinityIndex` (`prefix_pin` walks `iter_candidates` longest-first against the already-filtered `avail`/`exclude`/lane candidates; `prefix_hashes_for` caches the chain on `ctx.metadata["_prefix_hashes"]`). Pinning still happens only on successful attempts (`pin_prefix_after_success` in `retries.rs`), never on choice. **Verification:** 8 unit tests in `prefix_index.rs` + 2 router tests (`prefix_affinity_pins_the_shared_conversation_prefix`, `prefix_affinity_falls_back_to_a_shorter_shared_prefix_when_closest_is_excluded`).

### 731. Rust port: `WS /v1/realtime` relay is absent — config parses, route never registered

**Severity:** 🟡 Medium · **Status:** fixed**
**Files:** `wiwi-rust/crates/wiwi-config/src/models.rs:764` (`RealtimeSettings` ported); `wiwi-rust/crates/wiwi-server/src/route_inventory.rs` (no realtime route); `wiwi-rust/crates/wiwi-server/src/routers/mod.rs` (no realtime module); `wiwi-rust/crates/wiwi-server/src/routers/system.rs:46` (stubbed `"realtime_usage_missing": 0` counter).
**Trigger:** a client connects to `ws://…/v1/realtime` on the Rust backend and gets a 404; on Python the same URL upgrades and relays to the provider's realtime endpoint (spec E). `realtime.enabled` is accepted by Rust config and ignored.
**Fix sketch:** port `wiwi/server/routers/realtime.py` (259 lines) + `wiwi/server/services/realtime.py` (243 lines) into a `routers/realtime.rs` — admission (auth, model, rate/TPM) before the 101 upgrade, bidirectional relay via the adapter's `realtime_url()`, session billing tail, wire to `route_inventory.rs`. axum's `ws` feature is already enabled in the workspace.
**Fix (2026-12-25):** `wiwi-rust/crates/wiwi-server/src/routers/realtime.rs` (new) ports the route, the relay and the billing tail: the full admission sequence (enabled → key → auth → disabled/expired → budget → unpriced gate → model allowlist → resolve_group → pick_deployment → pick_key → realtime_url → key rpm/tpm) runs before `on_upgrade`, so refusals are real HTTP statuses (axum answers before the 101; Python hand-writes the `websocket.http.response` pair for the same property); refusals render through the OpenAI Chat dialect's error body. The relay is two spawned pumps (Python's `ensure_future` pair) over tokio-tungstenite 0.29 (rustls TLS, added to `[workspace.dependencies]`), byte-faithful both ways, binary frames untouched, peak usage (not the sum of restated windows) billed once at close, `max_session_s` enforced with a 0.75 s usage-grace window, the key reservation released or confirmed (never both/neither) after `settle_tokens`, and the deployment slot released only after billing (AUDIT #655 ordering). `REALTIME_USAGE_MISSING` replaces the `/health` and `/metrics` stub counter; `route_inventory.rs` carries `GET /v1/realtime` (v1 count 9 → 10). **Verification:** `wiwi-rust/crates/wiwi-server/tests/realtime.rs` (16 tests — off-by-default 404, bad key 401, unknown model 404, provider without a realtime surface, query-key gating, refusal body shape, end-to-end relay against an in-process upstream, unreachable-upstream prompt close, URL derivation, usage extraction incl. malformed frames), plus `route_parity.rs`.

### 732. Rust port: observational state machines have no twin

**Severity:** ⚪ Low · **Status:** fixed**
**Files:** `wiwi/state_machines.py` (319 lines, no Rust counterpart); inventory doc `docs/STATE_MACHINES.md`.
**Trigger:** purely observational gap — illegal lifecycle transitions in the Rust backend are not recorded anywhere, so parity bugs between the backends ship silently. No serving behaviour depends on it.
**Fix sketch:** port as a `wiwi-server` module (or `wiwi-logging` extension) — `Transition`, `StateMachine::fire` (record + log illegal, never raise), `explain`, `snapshot`; declare the same machines Python declares and wire the response-store one to the existing `ResponseStore`.
**Fix (2026-12-25):** ported `wiwi/state_machines.py` into `wiwi-rust/crates/wiwi-core/src/state_machines.rs`: `StateMachine` (`state`, `fire`, `fire_with`, `explain`, `snapshot`, `illegal_count`, 8-entry per-instance history, `max_instances` eviction), all nine declarations (`DEPLOYMENT`, `KEY`, `BUDGET`, `OAUTH`, `RESPONSE`, `JOURNAL`, `HEALER`, `SESSION`, `CONFIG_OVERLAY`), `MACHINES`, `snapshot_all`, and the four derived state helpers (`deployment_state`, `budget_state`, `oauth_state`, `response_state`). Wired `RESPONSE` into `ResponseStore` (`state.rs`): `put` fires `put`, read-time expiry uses `response_state` and fires `expire`, a successful `delete` fires `delete`. Aligned `ResponseStore` with Python at the same time: `init_db` builds it only when `wiwi_settings.store_responses` is true with `response_store_ttl_s` (was hardcoded 3600s regardless of config); non-positive TTL never expires; `get`/`delete` let the master key (`key_id == "master"`) read/delete any key's response while other keys get `None` (404); corrupt non-array/non-object JSON is logged and treated as a miss. **Verification:** 4 unit tests in `state_machines.rs` + `wiwi-server/tests/response_store_sm.rs` (4 tests).

---

## ✅ Fixed — round 234: SSE decoding, admin-stream cursor, pre-content idle budget (2026-12-23)

**Section status:** fixed — #685–#687 (round 234). Tests: `tests/test_fix_round234.py` plus Rust `wiwi-logging` / `wiwi-core` tests.

### 685. Upstream SSE decoded with `resp.encoding` instead of UTF-8

**Severity:** 🟡 Medium · **Status:** fixed — round 234
**Files:** `wiwi/core/gateway.py:1160` and `:2256` (the two `iter_sse_lines` callers); docstring `wiwi/streaming/sse.py:124-135`.
**Trigger:** the SSE spec (WHATWG HTML §9.2.6) defines the wire encoding as always UTF-8 regardless of any `Content-Type` `charset` parameter, but both stream arms passed `resp.encoding`. An intermediary `charset=utf-16` / `utf-32` header crashed the incremental decoder with `UnicodeError: UTF-16 stream does not start with BOM` even with `errors="replace"`, killing the stream mid-flight; a `charset=windows-1251` header silently mojibake'd raw UTF-8 non-ASCII text (`héllo` → `hГ©llo`). Latent while upstreams declare `utf-8` or omit charset. The Rust `IncrementalUtf8` pump already decoded UTF-8 unconditionally. **Fix:** call `iter_sse_lines(resp.aiter_bytes())` with its default `"utf-8"` in both arms and document why `resp.encoding` must not be passed for SSE.

### 686. `/admin/stream` live feed silently muted by a `Last-Event-ID` ahead of process seq

**Severity:** 🟡 Medium · **Status:** fixed — round 234
**Files:** `wiwi/server/routers/admin_logs.py:166-169` (`/admin/stream` `gen()`); `wiwi/logging_core/subsystem.py:77-101` (`SSEBroadcastSink`); Rust ports `wiwi-rust/crates/wiwi-server/src/routers/admin.rs:1996` and `wiwi-rust/crates/wiwi-logging/src/subsystem.rs` (`replay_cursor`).
**Trigger:** `SSEBroadcastSink._seq` restarts from 0 on every process restart, but `gen()` seeded `last_sent` from the client header unclamped. A browser tab reconnecting after a gateway restart/reload with its pre-restart `Last-Event-ID` (or any bogus large `Last-Event-ID`) got an open, keep-alive-pinging SSE stream whose every live `"request"` event matched `seq <= last_sent` and was dropped until `_seq` passed that stale value — potentially forever on a quiet gateway. **Fix:** `replay_cursor(stream, last_event_id)` resolves the cursor atomically under the sink lock, resetting cursors outside `[0, self._seq]` to `0` and returning the matching ring snapshot; `/admin/stream` and its Rust port seed `last_sent` from it.

### 687. Empty content deltas shortened the pre-content upstream idle budget

**Severity:** 🟡 Medium · **Status:** fixed — round 234
**Files:** `wiwi/core/gateway.py:1058-1068` (`_complete_via_stream` `_apply_event`) and `:2320-2326` (`_pump` `_apply_delta`); Rust port `wiwi-rust/crates/wiwi-core/src/gateway.rs:1858-1864`.
**Trigger:** round 232 guarded the TTFT/TPS timers with `_delta_has_content`, but `saw_content` in `_pump` and `content` in `_apply_event` were still set on any `isinstance(d, (TextDelta, ThinkingDelta))`. One empty `TextDelta("")` or signature-only `ThinkingDelta` therefore flipped the idle budget from `stream_first_chunk_timeout_s` (default 300 s) down to `stream_idle_timeout_s` (default 30 s) before a single real token arrived, aborting long-silent thinking models after 30 s of quiet. **Fix:** gate both flags on `_delta_has_content(d)` (and Rust `delta_has_content`); `text_parts`/`think_stream` accumulation is unchanged.

---

## ✅ Fixed — round 233: IR translation-helper totality (2026-12-23)

**Section status:** fixed — #681–#684 (round 233). Tests: `tests/test_fix_round233.py` (a round-225 property invariant unsound for JSON `null`, #684, closed in the same gate).

A hostile-input sweep over the exported helpers of `wiwi/ir/translation.py`
found three that were not total: junk arguments raised `TypeError`/
`AttributeError` (unhandled 500s) instead of the documented `ValueError`
or a conservative default. All three latent — every live caller pre-coerces —
the same class as the IR totality precedents #591–#593
(`tests/test_fix_round202.py`), so the guards live in the exported helpers
and close the class for all callers.

### 681. `check_output_cap` raised `TypeError` on a non-integer cap

**Severity:** 🟡 Medium · **Status:** fixed — round 233
**Files:** `wiwi/ir/translation.py:377-411` (`check_output_cap`), `:414-416`
(`wire_output_cap`); direct caller `wiwi/wire/anthropic_messages.py:542`.
**Trigger:** a cap that is not an integer (a hostile-body `list`, a mis-wired
caller `str`) raised `TypeError` from the range comparison — an unhandled
500 — where every documented failure of this helper is a `ValueError` the
surfaces render as a 400; NaN/inf silently passed the comparisons. Latent:
every live caller pre-coerces via `wire_output_cap`. **Fix:** route through
`ir.coerce_int`: non-integer junk raises `ValueError` naming the field, an
integral float widens, `0` still passes (Round 198 / #584), and
the `wire_output_cap` None-drop is unchanged.

### 682. `inclusive_prompt`/`exclusive_prompt` raised on junk usage counters

**Severity:** 🟡 Medium · **Status:** fixed — round 233
**Files:** `wiwi/ir/translation.py:420-478` (`_wire_count`, `inclusive_prompt`,
`exclusive_prompt`).
**Trigger:** `Usage` is a plain dataclass with no runtime enforcement and
these helpers are exported, so a caller that skips the adapter coercion
handed a typed-wrong counter (a JSON `null`, a string off a lenient proxy)
and the re-base arithmetic raised `TypeError` mid-encode. Latent: all live
callers pass `Usage` fields pre-coerced by `_token_count` (AUDIT #194).
**Fix:** a module-private `_wire_count` (coerce_int, junk → 0) applied to
both counters; the round-213 re-base math is unchanged.

### 683. `drop_malformed` crashed on hostile `extras`/`typed` arguments

**Severity:** 🟡 Medium · **Status:** fixed — round 233
**Files:** `wiwi/ir/translation.py:327-363` (`drop_malformed`).
**Trigger:** a non-dict `extras` raised `AttributeError` on `.items()`; a
non-mapping table raised on `.get`; a non-callable table entry raised
`TypeError` on call — each an unhandled 500 for a mis-wired caller. Latent:
every live caller passes a dict and a real table. **Fix:** non-dict `extras`
→ `{}`; an unusable table keeps every key (the conservative #593 reading —
losing an unmodelled body key is the defect this family exists to prevent);
a non-callable entry is no predicate for the key it names. The round-218
contract is unchanged.

### 684. The round-225 `parse_partial` property asserted an impossible invariant for JSON `null`

**Severity:** ⚪ Low · **Status:** fixed — round 233 gate
**Files:** `tests/test_fix_round225.py:174-179`
(`test_partial_json_never_raises_on_arbitrary_text`);
`wiwi/streaming/partial_json.py:1001-1046` (`parse_partial`, unchanged).
**Trigger:** the Hypothesis property asserted `value is not None or complete
is False`, but `null` is a complete JSON document and `parse_partial`
correctly returns `(None, True)` for it (probe-verified:
`parse_partial("null")` → `(None, True)`, `parse_partial("nul")` →
`(None, False)`). Not a parser defect — `partial_json.py` imports only the
stdlib and structlog, nothing from the round-233 change. Once the persistent
`.hypothesis/` DB drew and cached `text='null'`, the suite failed
deterministically on every run. **Fix:** the assertion now accepts
`(None, True)` only when the input is whitespace around `null` (BOM-aware,
trailing-whitespace-aware, matching what `json.loads` accepts); any other
complete parse returning `None` is still a sentinel leak and still fails.

---
## ✅ Fixed — round 231: SSE splitter scaling and multiline frame payloads (2026-12-23)

**Section status:** fixed — #679–#680 (round 231). Test: `tests/test_fix_round231.py` plus the Rust `wiwi-streaming` tests.

### 679. `SSELineSplitter` rescanned and recopied a growing line on every chunk

**Severity:** 🟡 Medium · **Status:** fixed — round 231
**Files:** `wiwi/streaming/sse.py:46-103`; `wiwi-rust/crates/wiwi-streaming/src/sse.rs:25-118`.
**Trigger:** a single long `data:` line split across many transport chunks (e.g. a large streamed tool-call argument) was appended to an immutable buffer and rescanned from index 0 on every feed, making the splitter O(n^2) in both copying and terminator scanning. **Fix:** accumulate the current line as fragments and scan only the new chunk, holding a trailing CR for the CRLF boundary; join once when the line terminates.

### 680. `sse_frame` left raw payload newlines unprefixed

**Severity:** ⚪ Low · **Status:** fixed — round 231
**Files:** `wiwi/streaming/sse.py:290-316`; `wiwi-rust/crates/wiwi-streaming/src/sse.rs:369-409`.
**Trigger:** `event`/`id` were sanitized but the payload was written after one `data: ` prefix; a future caller passing raw multiline bytes could terminate the frame early or forge an `event:`/`data:` line. All current callers pass single-line JSON, so it was latent. **Fix:** encode each payload line as its own `data:` line (normalizing CRLF/CR to LF), preserving the payload under SSE's multiline-data rules and preventing any forged frame.

---

## ✅ Fixed — round 230: inbound wire codec hardening (2026-12-22)

**Section status:** fixed — #672–#678 (round 230). Tests: `tests/test_fix_round230.py` plus the Rust `wiwi-wire` tests.

### 672. Chat decoded `tool_calls` on non-assistant messages

**Severity:** 🟠 Medium · **Status: fixed** — round 230
**Files:** `wiwi/wire/openai_chat.py:147`; `wiwi-rust/crates/wiwi-wire/src/openai_chat.rs:414`.
**Trigger:** a user/system/tool message carrying a `tool_calls` field (malformed or shared-template junk) became a `ToolUsePart` in that role, which adapters render as a `tool_use` block inside a user turn and Anthropic rejects; a tool-role entry without an `id` even raised. **Fix:** decode `tool_calls` only for assistant messages.

### 673. Empty `data:` URL payloads became empty image/document parts

**Severity:** 🟡 Medium · **Status: fixed** — round 230
**Files:** `wiwi/wire/openai_chat.py:174`, `:225`, `:336`; `wiwi/wire/openai_responses.py:50-100`; `wiwi-rust/crates/wiwi-wire/src/openai_chat.rs:100`; `wiwi-rust/crates/wiwi-wire/src/openai_responses.rs:112-160`.
**Trigger:** `data:image/png;base64,` (empty payload) was forwarded upstream as an empty blob instead of being dropped, the AUDIT #168 class on the two remaining decoders. **Fix:** require a non-empty payload before constructing `ImagePart`/`DocumentPart`.

### 674. Anthropic streaming error type disagreed with sync `error_body`

**Severity:** 🟡 Medium · **Status: fixed** — round 230
**Files:** `wiwi/wire/anthropic_messages.py:1471-1524`, `:1572`; `wiwi-rust/crates/wiwi-wire/src/anthropic_messages.rs:2402-2440`.
**Trigger:** an unknown vendor etype with an observed status was preserved verbatim on the stream path while the sync body mapped it from the status, so the same failure rendered two different Anthropic error types. **Fix:** one shared mapping table; unknown etypes fall back to the status vocabulary, and are preserved only when no status was observed.

### 675. Anthropic opened a block for an empty thinking delta

**Severity:** ⚪ Low · **Status: fixed** — round 230
**Files:** `wiwi/wire/anthropic_messages.py:1148-1153`; `wiwi-rust/crates/wiwi-wire/src/anthropic_messages.rs:1959`.
**Trigger:** a provider emitting an empty `ThinkingDelta` with no signature opened an empty thinking block and a `thinking_delta` frame; the Chat and Responses encoders already dropped this shape. **Fix:** return `None` for an empty unsigned thinking delta.

### 676. Responses dropped the schema of a typeless tool entry

**Severity:** 🟠 Medium · **Status: fixed** — round 230
**Files:** `wiwi/wire/openai_responses.py:143`; `wiwi-rust/crates/wiwi-wire/src/openai_responses.rs:248`.
**Trigger:** the function-tool branch matched only `type == "function"` (or absent), but the wire permits a typeless function tool; a typeless tool lost its `description`/`parameters` into the generic branch. **Fix:** treat absent type and `"function"` alike, matching the comment and the Rust port.

### 677. Responses copied a non-string hosted-call query

**Severity:** ⚪ Low · **Status: fixed** — round 230
**Files:** `wiwi/wire/openai_responses.py:697-707`; `wiwi-rust/crates/wiwi-wire/src/openai_responses.rs:1083`.
**Trigger:** a `web_search_call` whose arguments carried a non-string `query` (e.g. an integer) was copied into the Responses item, violating the item schema. **Fix:** coerce a non-string query to `""` in `_builtin_call_item` / `builtin_call_item`, covering sync and streaming paths.

### 678. Deferred buffers: quadratic eviction and uncounted opaque payloads

**Severity:** 🟡 Medium · **Status: fixed** — round 230
**Files:** `wiwi/wire/openai_chat.py:687`; `wiwi/wire/anthropic_messages.py:972-1005`; `wiwi/wire/openai_responses.py:992-1020`; `wiwi-rust/crates/wiwi-wire/src/anthropic_messages.rs:1705`; `wiwi-rust/crates/wiwi-wire/src/openai_responses.rs:1549`.
**Trigger:** Chat and Responses evicted deferred content from a list with `pop(0)` (quadratic under sustained backpressure); Anthropic and Responses did not charge thinking signatures / encrypted blobs against the deferred byte cap, letting an unbounded run of opaque payloads bypass the bound. **Fix:** use `deque`/`VecDeque`; count signatures and blobs toward the cap and trim them on eviction.

---

## ✅ Fixed — round 229: streaming hardening — contract terminals, journal records, tape sizing, partial JSON (2026-12-22)

**Section status:** fixed — #667–#671 (round 229). Test: `tests/test_fix_round229.py`.

### 667. `DeltaStreamState` accepted `StreamError` after a terminal phase

**Severity:** 🟡 Medium · **Status: fixed** — round 229
**Files:** `wiwi/streaming/machine.py:87-101`; `wiwi-rust/crates/wiwi-streaming/src/machine.rs:85-104`.
**Trigger:** the contract says "exactly one of `StreamEnd | StreamError`", but `_advance` checked `StreamError` before the `terminal` guard, so a second `StreamError` or a `StreamError` after `StreamEnd` was accepted and silently rewrote the phase to `FAILED`. **Fix:** check `terminal` first, so only a non-terminal phase accepts the abnormal terminal.

### 668. Journal reader crashed on malformed lines

**Severity:** 🟠 Medium · **Status: fixed** — round 229
**Files:** `wiwi/streaming/tape_store.py:184-218` (`JournalTail.read_next`), `:757-782` (`JournalStore._parse_records`).
**Trigger:** a syntactically valid JSON line that was not an object (`123`, `[]`), a non-string `data`, or invalid base64 raised `AttributeError`/`binascii.Error` out of the reconnect gate (`replay_state`/`owner_of`/`read_after`) and the tail loop. The Rust port already skipped such lines. **Fix:** require a record object, a non-bool int `seq`/`fs`, a string `data`, and strict base64 decoding; skip anything else as a torn line.

### 669. `StreamTape` sizing raised on unserializable logprobs

**Severity:** 🟡 Medium · **Status: fixed** — round 229
**Files:** `wiwi/streaming/resume.py:283-298`.
**Trigger:** `_delta_size` called `orjson.dumps(delta.logprobs)` unguarded inside `StreamTape.append` on the live stream loop; a lone surrogate in provider logprobs raised `TypeError` and aborted the response. **Fix:** catch serialization failures and charge 0, matching the Rust port's `unwrap_or(0)`.

### 670. Partial-JSON parsers stripped trailing spaces from open strings

**Severity:** ⚪ Low · **Status: fixed** — round 229
**Files:** `wiwi/streaming/partial_json.py:1015-1023` (`parse_partial`), `:1136-1138` (`PartialJSONParser.finalize`); `wiwi-rust/crates/wiwi-streaming/src/partial_json.rs:955-961`, `:1113-1117`.
**Trigger:** both entry points did `text.strip()` / `text.trim()`, so an unterminated string value ending in spaces (`{"a": "hello  `) lost them in the partial view and in `finalize()`; `repair_to_object` preserved them, so the two paths disagreed. **Fix:** strip leading whitespace only; trailing whitespace outside a string is already handled by the repair pass and `json.loads`.

### 671. Journal byte-cap dropped the terminal done marker

**Severity:** 🟡 Medium · **Status: fixed** — round 229
**Files:** `wiwi/streaming/tape_store.py:344-352` (`StreamJournal.append`), `:376-396` (`_write_locked`); `wiwi-rust/crates/wiwi-streaming/src/tape_store.rs:522-530`, `:564-593`.
**Trigger:** once a journal crossed `max_bytes`, `_write_locked` rejected every later write including the tiny `done` record, so a reconnecting tail loop (`server/app.py:_replay_iter`) waited for the full journal TTL instead of terminating. **Fix:** let the terminal record bypass the data cap while data records remain capped; also update `last_seq` on the done write.

---

## ✅ Fixed — round 228: server observability and structured operational logs (2026-12-22)

**Section status:** fixed — #663–#666 (round 228). Test: `tests/test_fix_round228.py`.

### 663. Admin mutations had a durable audit row but no structured operational log

**Severity:** 🟡 Medium · **Status: fixed** — round 228
**Files:** `wiwi/server/observability.py:21-65` (`get_logger`, `request_fields`, `elapsed_ms`, `audit_admin`); `wiwi/server/routers/admin_*.py`, `legacy_oauth.py`, `hermes_oauth.py`.
**Trigger:** every admin route called `state.logs.log_audit(...)` directly, so stdout had no correlated `admin_action` event and a naive replacement would have logged full diffs (secret values, emails, operator data). **Fix:** add `audit_admin`, which keeps the durable full diff and emits an `admin_action` log carrying only `diff_keys` plus explicit safe fields; adopt it across the admin/OAuth routers and add safe request fields that deliberately exclude query strings.

### 664. Auth lifecycle events had no structured logs

**Severity:** ⚪ Low · **Status: fixed** — round 228
**Files:** `wiwi/server/routers/auth.py:78-227`.
**Trigger:** signup throttling/rejections, login throttling/failures/success and logout were visible only through HTTP responses, so an operator could not distinguish an attack from a client typo or correlate an auth failure to a request id. **Fix:** emit structured `auth_signup_*`, `auth_login_*` and `auth_logout` events with request ids, method/reason codes and user ids (never passwords or session tokens).

### 665. HTTP lifecycle and startup had no operational correlation logs

**Severity:** 🟡 Medium · **Status: fixed** — round 228
**Files:** `wiwi/server/app.py:161,242` (`RequestIdMiddleware`), `:1144,1350` (`init_db` / `_load_db_config`), `:1504,1573` (`lifespan`), `:2153-2175` (error handlers).
**Trigger:** oversized-body 413s, API errors, validation failures, DB readiness, startup configuration counts and graceful shutdown left no structured log line, making the gateway's lifecycle and rejected requests hard to diagnose from stdout. **Fix:** log `request_body_too_large` / `request_body_too_large_streamed`, `database_ready`, `db_config_loaded`, `gateway_ready` (with startup duration and enabled subsystems), `gateway_shutdown_complete`, `api_error` and `request_validation_failed`, all using safe request fields and no credential/query-string material.

### 666. Admin upstream fetch, backup and realtime failures were only HTTP errors

**Severity:** ⚪ Low · **Status: fixed** — round 228
**Files:** `wiwi/server/routers/admin_providers.py:1153`, `wiwi/server/routers/admin_legacy_settings.py:94`, `wiwi/server/routers/admin_backup.py:86`, `wiwi/server/routers/realtime.py:59`, `wiwi/server/services/realtime.py:238`.
**Trigger:** provider/Legacy model-list failures, rejected backup imports/exports, realtime refusals and realtime session start/billing/usage gaps had no structured success/failure logs, so operator troubleshooting required inferring them from response bodies or the request log. **Fix:** add component-scoped `wiwi.admin.providers`, `wiwi.admin.legacy`, `wiwi.admin.backup` and `wiwi.realtime` events with safe provider/status/duration/usage fields; never log secrets or upstream credential-bearing URLs.

---

## ✅ Fixed — round 227: server validation, middleware trust, realtime accounting, and store hardening (2026-12-22)

**Section status:** fixed — #653–#662 (round 227). Test: `tests/test_fix_round227.py`.

### 653. Session-cookie renewal trusted `X-Forwarded-Proto` from any peer

**Severity:** 🟠 Medium · **Status: fixed** — round 227
**Files:** `wiwi/server/app.py:103` (`RequestIdMiddleware.__init__` / `__call__`), `:2308` (middleware construction).
**Trigger:** the sliding-renewal middleware built the renewal `Set-Cookie` from any `X-Forwarded-Proto: https` header, bypassing the `trusted_proxies` gate that `request_is_https()` applies to login cookies. An untrusted plain-HTTP peer could make the renewed cookie `Secure` (breaking the session in a browser) or hide a real downgrade. **Fix:** pass `trusted_proxies` into the middleware and honour the header only when the direct peer matches `peer_is_trusted`.

### 654. Warning response headers could contain CR/LF/NUL control characters

**Severity:** 🟡 Medium · **Status: fixed** — round 227
**Files:** `wiwi/server/app.py:629` (`_warning_header_value`).
**Trigger:** translation/tool-argument warnings are built from model/tool metadata and placed into response headers. The helper coerced latin-1 and truncated length but left C0 controls intact, so a warning containing `\r\n` could split or poison the HTTP response headers. **Fix:** replace all C0 controls and DEL with spaces after latin-1 coercion.

### 655. Successful realtime sessions escaped the deployment's RPM cap

**Severity:** 🟠 Medium · **Status: fixed** — round 227
**Files:** `wiwi/server/routers/realtime.py:209-241` (session teardown), `wiwi/server/services/realtime.py:177` (`_bill_realtime_session`).
**Trigger:** the route refunded the deployment's estimated RPM/TPM slot in its `finally` block before calling `_bill_realtime_session()`. `settle_tokens()` resolves the reservation by `ctx.request_id`; once the refund dropped it, the actual tokens were appended to TPM but the RPM event was never restored, so a long realtime session ran outside the deployment's RPM cap. The narrow `except (OSError, WebSocketException)` also let any other failure skip the billing row. **Fix:** decrement inflight and close the socket in `finally`, bill/settle first, then refund the estimated slot in a `finally` around billing; catch any admitted-session failure as a logged 502 session. The relay/billing helpers now live in `server/services/realtime.py` (re-exported by `app.py`).

### 656. A failed budget-reservation release on the error path was silently zeroed

**Severity:** 🟠 Medium · **Status: fixed** — round 227
**Files:** `wiwi/server/app.py:1876` (`_release_tpm_reservation`).
**Trigger:** when an upstream error path refunded admission, a failed `release_budget_reservation()` was swallowed by `contextlib.suppress` and `ctx.budget_reserved` was cleared anyway. `budget_reserved` is an additive term in `over_budget`, so the key's headroom shrank silently and permanently. **Fix:** catch/log the failure as `spend_reservation_release_failed`, increment `spend_charge_failures`, and retain `ctx.budget_reserved` so a later teardown/retry can free it (matching `record_spend`).

### 657. Admin pricing accepted negative and boolean rates

**Severity:** 🟡 Medium · **Status: fixed** — round 227
**Files:** `wiwi/server/routers/admin_pricing.py:77` (`admin_put_pricing`), `wiwi/server/validation.py` (new shared helpers).
**Trigger:** `isinstance(value, (int, float))` accepts `True`/`False`, and negative or non-finite rates flowed into the cost engine; `max_input_tokens: true` was stored as `1`. **Fix:** shared `finite_float`/`integer`/`boolean` helpers reject bools, non-finite values, negative rates and non-positive token limits, and the admin/backup paths use them.

### 658. Admin key, provider-import, model-group and stats validation gaps

**Severity:** 🟡 Medium · **Status: fixed** — round 227
**Files:** `wiwi/server/routers/admin_providers.py:196,790`, `wiwi/server/routers/admin_models.py:201`, `wiwi/server/routers/admin_stats.py:68`.
**Trigger:** `reset_status: "false"` was truthy and reset a key; a key patch with valid `enabled` plus an invalid later field left a partial mutation; provider import accepted `timeout_s: true` / `"nan"`; `weights` as a list was silently ignored; and `GET /admin/stats/timeseries?bucket=hour` returned 200 on the DB path because only the ring path validated `bucket`. **Fix:** validate all key-patch fields before applying; require boolean `reset_status`; use finite-positive timeout validation; require a `weights` object; validate bucket and metric before either stats branch.

### 659. Backup numeric validation accepted non-finite values and overflowed on `inf`

**Severity:** 🟡 Medium · **Status: fixed** — round 227
**Files:** `wiwi/server/backup.py:299,306` (`_as_int`, `_as_float`).
**Trigger:** `_as_float` accepted `NaN`/`Infinity`; `_as_int(float("inf"))` raised `OverflowError` (uncaught, HTTP 500) because only `TypeError`/`ValueError` were caught. **Fix:** route both through the shared finite/integer validators, converting `ValueError` to `BackupError`.

### 660. Malformed upstream model listings caused a 500, and the unframed-provider list was duplicated

**Severity:** 🟡 Medium · **Status: fixed** — round 227
**Files:** `wiwi/server/app.py:804` (`_parse_models_response`), `wiwi/server/routers/admin_providers.py:169`.
**Trigger:** a 200 response with malformed JSON or a non-list `data`/`models` field made `_parse_models_response` raise out of the admin models routes; the key-test route hard-coded `("legacy", "opencode")` beside the registry constant. **Fix:** return `[]` for malformed bodies and skip malformed entries; import `UNFRAMED_STREAM_PROVIDERS` from the provider registry.

### 661. Corrupt stored Responses rows raised on read, and non-string deletes hit the driver

**Severity:** 🟡 Medium · **Status: fixed** — round 227
**Files:** `wiwi/server/response_store.py:103,134` (`get`, `delete`).
**Trigger:** a stored row with invalid JSON in `input_json`/`output_json` made `GET /v1/responses/{id}` raise a 500; `delete()` lacked the non-string guard `get()` had, so a non-string id bound into SQL could raise a driver error. **Fix:** treat corrupt/non-object rows as a logged miss and return `False` for non-string deletes.

### 662. Admin pricing, alert-rule and routing mutations updated live state before DB persistence

**Severity:** 🟡 Medium · **Status: fixed** — round 227
**Files:** `wiwi/server/routers/admin_pricing.py:77,218,252`, `wiwi/server/routers/admin_models.py:201`.
**Trigger:** a failed `ConfigStore` write left `state.cost.prices`, `state.alert_rules`, deployment weights or `routing_strategy` already changed in memory while returning a 500; a restart reverted the edit or resurrected deleted pricing. **Fix:** validate first, persist to `ConfigStore`, then mutate live state.

---

## ✅ Fixed — round 226: core telemetry, retry-after, healer, and stream-pump defects (2026-12-22)

**Section status:** fixed — #646–#652 (round 226). Test: `tests/test_fix_round226.py`.

### 646. Attempt spans and refresh/decode attempt records disagreed across the three upstream paths

**Severity:** 🟠 Medium · **Status: fixed** — round 226
**Files:** `wiwi/core/gateway.py:179` (`_end_attempt_span`), `:670-694` (`_note_attempt`/`_decode_attempt`), `:825,946,1270,2202,2428` (refresh/final records).
**Trigger:** `_end_attempt_span` read `ctx.attempts[before]` — the FIRST record — so a successful 401-refresh closed its span as ERROR with the stale `http_401` status/latency. Meanwhile the three call paths recorded refresh/decode attempts differently: `_complete_via_stream` appended `http_401`, `ok_after_refresh`, and a final `ok`; `_pump_once` appended `ok_after_refresh` and a final `ok` (no `http_401`); `_call_once` recorded `ok` before `_decode_response_guarded`, so an undecodable 200 left a success record behind. **Fix:** `_end_attempt_span` reads the last record; `_note_attempt`/`_decode_attempt` centralize recording; all three paths record the initial non-200, record the retry's final status once, and record `decode_error` instead of `ok` when decoding fails.

### 647. `Retry-After: inf` could permanently remove a key from rotation

**Severity:** 🟠 Medium · **Status: fixed** — round 226
**Files:** `wiwi/core/recovery.py:263` (`parse_retry_after`), consumer `wiwi/router/router.py:367`.
**Trigger:** `float("inf")`/`"NaN"` were accepted as retry delays. In standard failover mode a 429 with `Retry-After: inf` called `key.mark_cooling(inf)`, setting `cooldown_until = inf`; `recover()` tests `now >= cooldown_until`, so the key never came back. **Fix:** reject non-finite values (return `None`) and clamp negative delays to `0.0`.

### 648. Exponential backoff overflowed on large attempt/streak values

**Severity:** 🟡 Medium · **Status: fixed** — round 226
**Files:** `wiwi/core/recovery.py:38-46,65,93` (`_exp_backoff`, `Backoff.delay`, `CircuitBreaker.trip`).
**Trigger:** `2 ** attempt` / `2 ** (streak - 1)` raises `OverflowError: int too large to convert to float` once the exponent passes ~1024, crashing the retry path or healer circuit breaker instead of returning the capped delay. **Fix:** compute the exponent through `_exp_backoff`, which returns infinity on overflow so the existing `min(cap_s, ...)` produces the capped result.

### 649. Tracing could raise and break serving despite the “never raises” contract

**Severity:** 🟠 Medium · **Status: fixed** — round 226
**Files:** `wiwi/core/telemetry.py:62-125,138-230` (`configure`, `open`, `span`).
**Trigger:** `configure` only caught `ImportError`; exporter/provider construction or a broken optional extra raised out of startup. `open`/`span` propagated `start_span`/`start_as_current_span` failures into request handling, and `_NoopSpan` lacked `is_recording`. **Fix:** catch configuration/import failures, shut down partial providers, log a warning and stay inactive; degrade `open`/`span` to `_NoopSpan` on SDK errors; guard attribute setting and span exit; add `_NoopSpan.is_recording()`.

### 650. The stream grace drain discarded every frame instead of billing it

**Severity:** 🟡 Medium · **Status: fixed** — round 226
**Files:** `wiwi/core/gateway.py:2367-2383` (`_pump_once`).
**Trigger:** with `stream_grace_drain_s > 0`, after client disconnect the loop `continue`d before `parser.feed_line`, so no drained token or usage frame updated `usage_final`/`text_len`; the “billing accuracy” drain never billed the drained tokens. **Fix:** set the deadline and fall through to parse frames during the drain, still skipping queueing because the consumer is gone.

### 651. Health healer restore streaks carried across healthy periods, and credit could be lost to a sibling race

**Severity:** 🟡 Medium · **Status: fixed** — round 226
**Files:** `wiwi/core/recovery.py:392-443,445-475,520-565` (`_sweep`, `_collect_pairs`, `_probe_pair`), `wiwi/core/recovery.py:75-110` (`CircuitBreaker.prune`).
**Trigger:** `dst.streak` incremented on healthy key probes even when the deployment was not cooling, so a later cooldown could be restored on its first probe; concurrent sibling probes of the same deployment could both run with `credit_dep=False` before the first raised and released the credit; removed targets kept circuit/streak state forever. **Fix:** increment the deployment streak only while cooling and reset it outside a cooldown; run same-deployment probes sequentially so a raised probe releases credit before the next sibling claims it; prune removed key/deployment state and circuits each sweep.

### 652. Pump content bypassed bounded backpressure, and provider/request bookkeeping was duplicated

**Severity:** 🟡 Medium · **Status: fixed** — round 226
**Files:** `wiwi/core/gateway.py:2314-2315` (`_apply_delta`), `:646-678` (`_request_params`, `_refreshed_key`), `wiwi/core/recovery.py:30,650`, `wiwi/providers/registry.py:38` (`UNFRAMED_STREAM_PROVIDERS`).
**Trigger:** `_apply_delta` used an unbounded `await queue.put(d)` while the bounded `_put_frame` helper was reserved for terminal/usage frames, so a slow consumer could stall the pump’s upstream read loop. The three call paths also copied the encode-params dict and refresh-key rebuild, and gateway/recovery each kept their own unframed-provider tuple. **Fix:** route content through `_put_frame`, add `_request_params`/`_refreshed_key` helpers, and share `UNFRAMED_STREAM_PROVIDERS` from the provider registry.

---

## ✅ Fixed — round 224: stale web path in the round-100 regression test (2026-12-22)

**Section status:** fixed — #640 (round 224). Test: `tests/test_fix_round100.py`.

### 640. `test_playground_no_longer_holds_key_material` read a file the web refactor deleted

**Severity:** ⚪ Low · **Status: fixed** — round 224
**Files:** `tests/test_fix_round100.py:130` (reads `web/src/api/auth.tsx`), removed by `f93d8f7` (the web refactor split it into `auth.ts` + `auth-provider.tsx`).
**Trigger:** every full-suite run failed with `FileNotFoundError: web/src/api/auth.tsx`; the contract the test guards (no `ensurePlaygroundKey`, no `wiwi.playground_key`) still holds in the split modules.
**Fix:** read `auth.ts` and `auth-provider.tsx` and concatenate them, preserving the assertions over the auth surface.

---

## ✅ Fixed — round 225: partial-JSON healing gaps, strictness, and hot-path cost (2026-12-22)

**Section status:** fixed — #641–#645 (round 225). Tests: `tests/test_fix_round225.py`,
`tests/fixtures/partial_json_corpus.json`, and the Rust `partial_json` unit tests.

### 641. A control character after a backslash survived healing and produced invalid JSON

**Severity:** 🟡 Medium · **Status: fixed** — round 225
**Files:** `wiwi/streaming/partial_json.py:579` (`_heal_json_text`), `wiwi-rust/crates/wiwi-streaming/src/partial_json.rs:561` (`heal_json_text`).
**Trigger:** a model streamed a string containing a backslash immediately followed by a raw newline, tab, or NUL (`{"a": "x\\\n"}`). The heal pass saw the backslash and copied it, then copied the raw control character verbatim, so the "healed" output was still rejected by `json.loads`/`orjson.loads` and every tool argument fell back to `{}`. **Fix:** when the character after a backslash is a control character, emit the escaped form (`\\` + `\n`/`\t`/`\u0000` etc.) so the decoded value preserves both the backslash and the control character. Pinned by `tests/test_fix_round225.py::test_heal_escapes_control_char_after_backslash` and the golden corpus.

### 642. Trailing garbage after a root scalar was not detected or truncated

**Severity:** 🟡 Medium · **Status:** fixed — round 225
**Files:** `wiwi/streaming/partial_json.py:122` (`_scan_into`), `wiwi-rust/crates/wiwi-streaming/src/partial_json.rs:94` (`scan_into`).
**Trigger:** a root-level number/bool/null/string followed by text (`123 abc`, `true x`, `"abc" x`). The scanner only set `root_done` for containers/strings, so bare root tokens never closed; the heal pass kept appending the garbage and strict parsing failed. **Fix:** bare-token tracking ends a top-level token at whitespace/break characters, sets `root_done`, and flags non-whitespace trailing characters as malformed; healing truncates the trailing garbage and keeps the scalar. Pinned by `test_root_scalar_trailing_garbage_is_truncated` and the shared corpus.

### 643. Missing commas between object members or array elements were not healed

**Severity:** 🟡 Medium · **Status:** fixed — round 225
**Files:** `wiwi/streaming/partial_json.py:122` (`_scan_into`), `wiwi-rust/crates/wiwi-streaming/src/partial_json.rs:94` (`scan_into`).
**Trigger:** models frequently emit `{"a": 1 "b": 2}` or `[1 2]`; strict parsing failed, and the heal pass only removed duplicate/trailing commas, never inserted a missing one. **Fix:** the scanner records `value_end` after a completed value and flags a following value/key without a comma; the healer inserts the comma before the next key, string, container, literal, or number. Pinned by `test_missing_commas_are_healed` and the corpus.

### 644. Python-vs-orjson strictness drift and duplicated repair paths

**Severity:** 🟡 Medium · **Status: fixed** — round 225
**Files:** `wiwi/streaming/partial_json.py:969-1000` (`parse_repaired_json`/`repair_to_object`), `wiwi-rust/crates/wiwi-streaming/src/partial_json.rs:933-949`; call sites in `wire/openai_chat.py`, `wire/openai_responses.py`, `providers/openai_adapter.py`, `providers/openrouter_adapter.py`, `core/gateway.py`, `streaming/resume.py`, `streaming/validation.py` (and Rust counterparts); `wiwi-rust/crates/wiwi-streaming/src/resume.rs`.
**Trigger:** `json.loads` accepted Python-only `NaN`/`Infinity` and lone surrogates while `orjson.loads` rejected them, and each of the seven repair sites hand-rolled its own `json.loads(_repair_truncated_json(...))` with different fallbacks (the Rust resume path even wrapped a repaired scalar into `{"value": ...}`). **Fix:** both ports expose a single never-raise seam (`parse_repaired_json` → `(ok, value)`, `repair_to_object` → object or `None`) that normalizes `NaN`/`Infinity`/`-Infinity` to `null`, drops lone surrogate escapes while preserving valid pairs, and only returns objects for tool args; every repair site now uses it, and the Rust resume path falls back to `raw_args` for non-objects exactly like Python. Extra healing covers `True`/`False`/`None`/`undefined`, `//` and `/* */` comments, stray semicolons, and single-quoted strings. Pinned by `test_shared_repair_helpers`, `test_repair_call_sites_use_shared_normalization`, and the shared corpus.

### 645. Incremental scanning re-walked the buffer, heal/trim copied it, and healed output was unbounded

**Severity:** 🟠 Medium · **Status: fixed** — round 225
**Files:** `wiwi/streaming/partial_json.py:48,64,623,1044` (`MAX_HEALED_CHARS`, `heal_stats`, `PartialJSONParser`), `wiwi-rust/crates/wiwi-streaming/src/partial_json.rs:32,94,561,827,992`.
**Trigger:** Rust `scan_into` restarted from byte 0 on every feed (`char_indices().skip_while(...)`), making streamed tool calls O(n²); the trim/heal helpers allocated a full `Vec<char>` per call and counted chars repeatedly; Python `PartialJSONParser.feed` reparsed the whole buffer on every fragment with no way to throttle; a malformed 1 MiB buffer full of raw control characters could expand to ~6 MiB during healing; and a stray `/` outside a comment could spin the heal loop because `/` was both a bare-token break and an unhandled branch. **Fix:** Rust scanning slices from `st.pos`, trim helpers work on byte indices without full-buffer char vectors, and `heal_json_text` tracks char counts directly; both ports cap healed output at `MAX_BUFFER_BYTES * 2` and fall back to the original text when exceeded; Python adds opt-in `PartialJSONParser(min_interval_ms=...)` (default 0 keeps per-feed exactness) and category-only repair counters (`heal_stats`/`reset_heal_stats`); stray `/` is skipped with a `stray_slash` category and scanner flag. Pinned by `test_reparse_throttle_skips_redundant_parses`, `test_healed_output_cap_returns_original`, `test_repair_telemetry_counts_categories_without_payload`, the large-stream bound test, and Rust `parser_throttle_caches_between_feeds`.

---

## ✅ Fixed — round 223: partial-JSON auto-healing and linear trimming (2026-12-22)

**Section status:** fixed — #638, #639 (round 223). Test: `tests/test_fix_round223.py`.

### 638. Partial-JSON repair dropped common malformed tool-arg shapes instead of healing them

**Severity:** 🟡 Medium · **Status: fixed** — round 223
**Files:** `wiwi/streaming/partial_json.py` (`_scan_into`/`_scan_json` now track `malformed`/`root_done`; new `_has_invalid_escape`/`_heal_json_text`; `_repair_truncated_json`, `parse_partial`, `PartialJSONParser`).
**Trigger:** `_repair_truncated_json` only closed truncated tokens; complete-but-malformed JSON that models actually emit still failed every caller's strict `json.loads`/`orjson.loads` and fell back to `{}` (all tool args lost): trailing commas (`{"a": 1,}`, `[1, 2,]`), duplicate commas, raw newlines/tabs inside strings, invalid escapes (`\'`, `\d`, `\uZZZZ`), mismatched closers (`{"a": [1, 2}`), extra closers, trailing garbage after the root object, and a leading BOM.
**Fix:** the scanner flags those shapes while walking (and records a completed root), and `_repair_truncated_json` runs a string-aware healing pass on the repaired text: escapes control characters, repairs/keeps invalid escapes literally, drops trailing/duplicate commas, inserts missing inner closers / drops unmatched ones, truncates trailing garbage, and strips a leading BOM. Because every caller already routes failed parses through `_repair_truncated_json`, all seven call sites (both wire codecs, OpenAI/OpenRouter adapters, gateway, resume tape, validation) now auto-heal. Pinned by `tests/test_fix_round223.py`.

### 639. The partial-JSON trimmer copied the whole buffer per trailing separator, and every feed re-parsed the raw buffer

**Severity:** ⚪ Low · **Status: fixed** — round 223
**Files:** `wiwi/streaming/partial_json.py` (`_trim_incomplete_value`, `parse_partial`).
**Trigger:** `_trim_incomplete_value` stripped trailing `,`/`:`/`+`/`-` one character per loop iteration with `text = text[:-1]`, so a long run of trailing separators (e.g. `"[" + "," * 50000`, well under the 1 MiB buffer cap) was O(n²) in string copies; and `parse_partial` ran a doomed `json.loads` over the whole accumulated buffer on every streamed feed even when the scanner already knew a container/string was open.
**Fix:** the trimmer now scans the trailing whitespace/separator run with an index and slices once; `parse_partial` skips the strict whole-text parse when the scan reports an open container or string (it can only be incomplete), going straight to repair. Pinned by `tests/test_fix_round223.py` (50k-separator run < 0.25 s; one `json.loads` per incomplete feed).

---

## ✅ Fixed — round 222: streaming helper robustness (2026-12-22)

**Section status:** fixed — #634, #635, #636, #637 (round 222). Test: `tests/test_fix_round222.py`.

### 634. `RecursionError` escaped `validate_tool_args` and the partial-JSON parser, breaking their "never raise" contract

**Severity:** 🟡 Medium · **Status: fixed** — round 222
**Files:** `wiwi/streaming/validation.py:73,86` (`validate_tool_args`), `wiwi/streaming/partial_json.py:439,445,512` (`parse_partial`, `PartialJSONParser.feed`/`finalize`), `wiwi/core/gateway.py:1116,1252` and `wiwi/streaming/resume.py:209,221` (unguarded `json.loads(_repair_truncated_json(...))`).
**Trigger:** a model emitting ~10k nested arrays in a tool call (`"[" * 10000 + "]" * 10000`, ~20 KB, far under the 1 MiB `MAX_TOOL_ARGS_BYTES` cap) makes Python's `json.loads` raise `RecursionError`, which is not a `JSONDecodeError`/`ValueError`. `validate_tool_args` promises "never raise" and the stream pump calls it on every `ToolCallClose`; the exception escaped into the pump's broad handler and became a mid-stream error frame instead of the tool call plus advisory flag. The same exception escaped `parse_partial`/`finalize` and the gateway/resume repair parses.
**Fix:** catch `RecursionError` alongside `json.JSONDecodeError` in `validate_tool_args`, `parse_partial`, `PartialJSONParser.finalize`, and the gateway/resume repair parses, degrading to the existing invalid-JSON / `{}` paths. Pinned by `tests/test_fix_round222.py`.

### 635. `fold_thinking_parts` dropped `ThinkingDelta.encrypted_content`

**Severity:** 🟡 Medium · **Status: fixed** — round 222
**Files:** `wiwi/streaming/resume.py:36-88` (`fold_thinking_parts`), `wiwi-rust/crates/wiwi-streaming/src/resume.rs:55-78` (Rust port).
**Trigger:** `ThinkingDelta.encrypted_content` and `ThinkingPart.encrypted_content` carry the OpenAI Responses reasoning blob the next turn must replay (AUDIT #355), but the shared fold built `ThinkingPart(joined, signature=signature)` without reading the delta's blob. Both consumers — the resume tape continuation and `Gateway._complete_via_stream` — lost it, so a replayed turn would 400 with `'encrypted_content' is required`. Latent until an adapter emits a blob on the delta; the field and the Responses encoder already exist.
**Fix:** carry the run's last non-empty `encrypted_content` onto the flushed `ThinkingPart`, and emit a blob-only run as a `ThinkingPart("", encrypted_content=blob)` rather than dropping it; mirrored in the Rust port. Pinned by `tests/test_fix_round222.py` and the Rust `fold_preserves_encrypted_content` test.

### 636. `LineSSEParser(allow_unframed=True)` leaked a stale `event:` name onto the next framed event

**Severity:** ⚪ Low · **Status: fixed** — round 222
**Files:** `wiwi/streaming/sse.py:205-215` (`LineSSEParser.feed_line`), `wiwi-rust/crates/wiwi-streaming/src/sse.rs:278-281` (Rust port).
**Trigger:** in unframed mode a bare JSON payload line arriving while `_data` is empty was emitted as `SSEEvent("", line)` without clearing `self._event`. A preceding `event: ping` line (no data, so never dispatched) stayed set and attached to the next framed event, producing `SSEEvent("ping", ...)` for a frame whose wire sent no event name.
**Fix:** clear `self._event` before returning the bare payload event in both ports. Pinned by `tests/test_fix_round222.py` and the Rust `parser_unframed_mode` test.

### 637. Streaming tool-call aggregation skipped the sync decoders' non-dict args guard

**Severity:** ⚪ Low · **Status: fixed** — round 222
**Files:** `wiwi/core/gateway.py:1116,1252` (`_complete_via_stream`), `wiwi/streaming/resume.py:209,221` (`StreamTape.replay_tool_calls`); compare the sync guards at `wiwi/wire/openai_chat.py:278`, `wiwi/wire/openai_responses.py:44`, `wiwi/providers/openai_adapter.py:547`.
**Trigger:** a model emitting valid-but-non-object tool args (`[]`, `"x"`, `5`) had `json.loads(...)` assigned straight to `ToolUsePart.args`, violating its `dict` contract; replay/continuation encoders that assume a mapping (Anthropic `"input": p.args`, `unalias_nim_tool_args(...).items()`) could reject the request or raise.
**Fix:** keep `args` as `{}` and preserve the raw text in `raw_args` when the parsed value is not a dict, matching the sync decoders. Pinned by `tests/test_fix_round222.py`.

---

## ✅ Fixed — round 220: the register backfill and the a11y stragglers (2026-12-17)

**Section status:** fixed — #631/#632 (register), #470 (the `Field` primitive general half), #261, #257. The UI halves are pinned by `web/src/components/Field.test.tsx` (vitest); there is no `tests/test_fix_round220.py` because no Python behavior changed this round.

### 631. The #340 archive split dropped 303 register entries while 200 of them were still cited from live files

**Severity:** 🔴 High · **Status: fixed** — round 220
**Files:** `docs/audit-archive/fixed.md` (backfill Addendum at the end), `AUDIT.md` (this section and the section-count correction in the reading rules).
**Trigger:** census 2026-12-17 over every historical `AUDIT.md`/archive blob: 613 entry numbers were ever registered and 310 resolve today; of the 303 dropped by the 2026-11-09 split (`8fba8c1`, AUDIT #340), 200 were still cited from `wiwi/`, `web/src/`, `docs/`, `tests/`, `scripts/` or the register itself — a citation like `AUDIT #101` resolved to nothing. The register is the project bug memory; 200 of its references were dangling.
**Fix:** the 200 cited entries are restored verbatim in the backfill Addendum at the end of `docs/audit-archive/fixed.md` — 153 fixed under a ✅ header, the #272/#323/#573 decisions in a separate closed section (a fixed-section header must not sit over #323 OPEN badge), and 44 untriaged entries in a historical addendum; #257/#261 carry round-220 triage lines. The 103 uncited dropped numbers are title-indexed in the same file with a `git show 8fba8c1^:AUDIT.md` pointer. The archive head preserved-verbatim claim is true again.

---

### 632. Seven cited register numbers were never written

**Severity:** 🟡 Medium · **Status: fixed** — round 220 (retroactive registration)
**Trigger:** the same census found citations to numbers no historical blob ever registered: #129, #156, #292, #591, #592, #593, #596. Each named real, fixed work — the number was simply never recorded, so the citation resolved to nothing. #156 alone was cited from a commit subject and four source comments.
**Fix:** reconstructed and registered retroactively as table rows in the archive retroactive section (after the backfill Addendum): #129 — the OpenAI adapter synthesized-open index not cleared at `finish_reason` (round 47, `tests/test_fix_round47.py`); #156 — Anthropic `/v1/messages` fidelity for Claude Code (commit `4e68062`, `tests/test_fix_round64.py`); #292 — `detached` tombstone rows (`wiwi/server/config_store.py:243`, commit `fc8551e`, `tests/test_config_persistence.py`); #591-#593 — IR reasoning accessors made total, fractional budgets coerced, extras denylist guarded (commit `3d5b7f8`, `tests/test_fix_round202.py`); #596 — the audit-lint header rule (`scripts/audit_lint.py:23`). All seven citations resolve now.

---

## ✅ Fixed — round 221: the admission reserve ignored the model's price (2026-12-19)

**Section status:** fixed — #633 (round 221). Test: `tests/test_fix_round221.py`.

### 633. The admission budget reserve used a flat per-request guess, ~2% of a frontier model's real cost

**Severity:** 🟠 High · **Status: fixed** — round 221
**Files:** `wiwi/server/app.py` (the reserve block in `_chat_like`, and the new `_admission_reserve` helper beside `_provider_models_url`).
**Trigger:** the reservation that keeps concurrent admissions honest (AUDIT #324) computed `est/4 * 1e-6 + 0.0001` for every budget-capped key, whatever the model. Probed against a frontier rate ($15/M in, $75/M out): 4000 estimated prompt tokens reserved **$0.0011** against a real prompt cost of **$0.06** — 1.8%. An operator pricing that model in the console got a cap that admitted ~55 concurrent requests per dollar of headroom.
**Fix:** `_admission_reserve(prompt_tokens, max_output_tokens, input_rate, output_rate)` prices the routed group's own deployment rates through the same `CostEngine._lookup` the biller uses, and reserves prompt tokens at the input rate plus the caller's `max_tokens` (or a 256-token default) at the output rate. An unpriced group keeps the old flat estimate, because the cap cannot price it either and the `unpriced_model_policy` gate (AUDIT #323) owns that case. Pinned by `tests/test_fix_round221.py`: the helper's arithmetic, an expensive model refused at a thin cap, and a cheap model still admitted under the same cap.

---

**Section status:** fixed — #630 (round 219).

### 630. `_speaks_messages` imports a concrete adapter inside `core/` — the import rule's known spirit violation, live in the code but absent from this register

**Severity:** ⚪ Low · **Status: fixed** — round 219 (tests/test_fix_round219.py)
**Files:** `wiwi/core/gateway.py:134` — `from wiwi.providers.opencode_adapter import route_for_model`, function-local inside `_speaks_messages` (`wiwi/core/gateway.py:120`), read by `Gateway._headers` (`wiwi/core/gateway.py:648`) and `prompt_includes_cached` (`wiwi/core/gateway.py:138`); a second, untracked copy of the same import sat in `wiwi/logging_core/db_sink.py:1028` (found while fixing)

**Trigger:** every request to an `anthropic` or `opencode` deployment funnels through `_speaks_messages`; the import runs on the first `opencode` call. Not a runtime defect — a maintainability one: `core/` gains provider-specific branching through a side door that `registry.py`'s import-time `assert` cannot catch (it catches missing registry branches, not out-of-place imports), which is exactly the failure mode the Import Rules exist to prevent.

**Why filed now:** `CLAUDE.md`'s Import Rules state this violation "is tracked in `AUDIT.md`", but no entry for it exists — the register and `docs/audit-archive/fixed.md` were searched for `route_for_model`/`opencode_adapter`/`_speaks_messages` (2026-12-16): no match. The binding doc and the register disagreed; this entry makes the claim true.

**Fix sketch:** move the Messages-route predicate behind the generic contract — e.g. a `speaks_messages(dep)` method on the adapter base dispatched via `registry`, so `core/` asks the registry instead of importing the concrete adapter; `_speaks_messages`/`prompt_includes_cached` then delegate to it.

**Fix:** as sketched (round 219): `ProviderAdapter.speaks_messages(model_id)` is declared on the protocol and stated explicitly on every adapter — Anthropic answers True, opencode consults its own `route_for_model` route table, the OpenAI-shaped rest answer False (BAI/Hermes/IFM inherit OpenAIAdapter's). `providers.registry.speaks_messages(provider_type, model_id)` dispatches it, total over unknown types so db_sink's re-pricing of persisted rows keeps the historical default. `tests/test_fix_round219.py` AST-walks the ruled packages for wire/concrete-adapter imports at any nesting depth, pins the predicate's truth table, and requires every adapter to state its answer.

## ✅ Fixed — Rust cache parity follow-ups: singleflight counter, cache metrics/health, response sweeper (2026-12-25)

### 733. Rust `SingleFlight.joined` counter was never incremented

**Severity:** 🟡 Medium · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-cache/src/singleflight.rs`
**Trigger:** `/admin/cache/stats` reported `singleflight.joined: 0` forever on the Rust backend even when callers coalesced onto a leader. A stale comment in `singleflight.rs` claimed Python never bumped it; Python `wiwi/cache/singleflight.py` increments `self.joined += 1` after `asyncio.shield(fut)` returns (and never on a leader exception, leader cancellation or waiter cancellation).
**Fix:** `run` and `run_owned` increment `joined` on a successful shared `Ok` result only (never on a shared leader error or leader death). Regression: `singleflight::tests` (`joined == 1` on success, `0` on shared error) and `wiwi-server/tests/cache_wiring.rs::singleflight_coalesces_concurrent_identical_requests`.

---

### 734. Rust `/health` and `/metrics` omitted response-cache and semantic-cache metrics

**Severity:** 🟡 Medium · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/routers/system.rs`, `wiwi-rust/crates/wiwi-server/src/metrics.rs`
**Trigger:** `/health` had no `response_cache` object and `/metrics` exported neither `wiwi_response_cache_backend_*` nor `wiwi_semantic_cache_*` series, diverging from `wiwi/server/routers/system.py` and `wiwi/server/metrics.py`.
**Fix:** added `_response_cache_health` equivalent in `system.rs`; `render_metrics` takes `cache_backend_stats` and `semantic_cache_stats` and emits the backend label series (hits, stale_hit, miss, stores, invalidations, errors, degraded, entries, bytes, avg_fill_seconds) and semantic series (hit/miss lookups, embed errors, indexed gauge) before the empty-window early return, with matching HELP/TYPE header lines. Regression: `metrics::cache_metrics_tests` and `wiwi-server/tests/semantic_cache_wiring.rs`.

---

### 735. Rust `ResponseStore` TTL sweeper was never scheduled

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/state.rs` (`init_db`, `shutdown`)
**Trigger:** `wiwi_settings.response_store_sweep_interval_s` was parsed and validated but `ResponseStore::sweep` had zero callers. Expired `stored_responses` rows were hidden on read (`get`) yet never physically deleted from SQLite/Postgres, growing the table without bound; Python starts `response_store.start(interval_s=...)` in lifespan.
**Fix:** `init_db` spawns a background sweeper when `store_responses` is enabled and `response_store_sweep_interval_s > 0`: sleeps the interval, runs `sweep()` (a single TTL-bounded DELETE; skipped for non-positive TTL), logs failures without dying. The task handle lives on `AppState.response_sweep_task` and is aborted in `shutdown()`. Regression: `wiwi-server/tests/response_store_sm.rs::background_sweeper_deletes_expired_rows_and_stops_cleanly` (verifies physical deletion of backdated rows while fresh rows survive, and handle cleanup on shutdown).

---

## ✅ Fixed — Rust Python-to-Rust small-logic parity batch (2026-12-27)

**Section status:** fixed — #736–#771. Cargo test and clippy evidence noted per entry.

### 736. Rust Hermes `poll_token(single_poll=true)` looped and slept past `slow_down`/5xx instead of returning `None`

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-providers/src/hermes_oauth.rs` (`poll_token`)
**Trigger:** In Python `hermes_oauth.py`, a single-shot poll (`single_poll=True`) returns `None` immediately on `slow_down` and HTTP 408/429/5xx so the caller can decide retry policy. Rust guarded its deadline break with `!single_poll` while still sleeping `interval` (6s+) and looping on `slow_down` and transient 4xx/5xx — a browser poll for a logged-in session hung for the full timeout or indefinitely on repeated `slow_down` responses.
**Fix:** `poll_token` (refactored to `poll_token_at` seam) returns `Ok(None)` immediately on `slow_down` and HTTP 408/429/5xx when `single_poll` is set, with no sleep or deadline loop. Regression: `hermes_oauth::tests::single_poll_returns_none_immediately_on_slow_down_and_503` (`wiwi-providers` lib tests pass, clippy clean).

---

### 737. Rust Hermes device-code route leaked a placeholder provider account on upstream failure and skipped device-response validation

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/routers/oauth.rs` (`hermes_device_code`, `validate_hermes_device`)
**Trigger:** Python `hermes_oauth.py` validates an existing account's type/keys, calls `request_device_code` on the upstream, strictly validates the returned `device_code`/`user_code`/`verification_uri` fields, and only then bootstraps an in-memory placeholder account if none existed. Rust bootstrapped the placeholder provider into the live router (and persisted it) *before* calling upstream and never validated the device-code response fields — an upstream 4xx/5xx or malformed payload left a broken `hermes` provider behind and failed later at poll time instead of returning a clean 502 `"Invalid Nous Portal device-code response: …"`.
**Fix:** Reordered `hermes_device_code` to match Python: existing account validation → `request_device_code` (timeout `120s` on bootstrap) → strict field validation with Python's exact error messages (`502` on invalid payload) → placeholder bootstrap only after all checks pass. Regression: `routers::oauth::hermes_validation_tests`.

---

### 738. Rust `hermes_poll` popped pending sessions on network/transport errors and ignored stored `ttl_s`/`kind`

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/routers/oauth.rs` (`hermes_poll`, `hermes_status`, `hermes_refresh`, `hermes_disconnect`)
**Trigger:** Python `hermes_poll` keeps the pending device session alive on transport/network failures (returns 502 `"Nous Portal token poll failed: …"` so the user can keep polling within `ttl_s`) and only pops on upstream OAuth rejections (401/400); it checks session `kind == "hermes_device_code"` and expires against the session's stored `ttl_s`. Rust popped the session on any non-relogin error (including network timeouts), ignored stored `ttl_s` and checked an imprecise kind. `hermes_status` did not trim `provider`, and `key_label` trim/null audit parity diverged on `refresh`/`disconnect`.
**Fix:** Transport errors (`e.code.is_none()` and not relogin) now return 502 without popping `oauth_pending`; OAuth rejections pop and return 401/400. Session expiry uses stored `ttl_s`, `kind == "hermes_device_code"` is enforced, `provider`/`key_label` trimming and audit `null`-when-empty match Python. Regression: `routers::oauth::hermes_validation_tests`.

---

### 739. Rust `ConfigStore::update_key_secret` overwrote stored key `weight`/`enabled`

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/state.rs` (`ConfigStore::update_key_secret`)
**Trigger:** Updating an OAuth key's rotated secret passed caller/default `weight` and `enabled` values into the `ON CONFLICT` update arm, wiping an admin-configured weight or disabled state on every token rotation.
**Fix:** Both the update path and `ON CONFLICT` arm now touch only `secret` and `detached = 0`, preserving stored `weight` and `enabled` exactly as Python's secret-only update does.

---

### 740. Rust `CostEngine` merged provider-type prices over empty account scopes and rounded half-away from zero

**Severity:** 🟡 Medium · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-cost/src/lib.rs` (`merge_scoped`, `py_round`, `cost_with_status`, `cache_savings`)
**Trigger:** Python `_merge_scoped` uses an `elif` chain: when `provider_name` is non-empty and present in `scopes` (even mapped to `{}`), `account_key_present` is set so the provider-type scope is NOT also merged, while `if scoped:` only overlays non-empty maps. Rust's boolean check fell through to the provider-type scope for `{}` account scopes. Separately `(x * 1e8).round() / 1e8` rounded binary-float products half-away from zero rather than Python's decimal half-even `round(x, 8)`.
**Fix:** Ported the exact `elif` presence flag + `if scoped:` non-empty overlay semantics; added `py_round` using Rust's exact binary-float decimal formatter (`format!("{x:.prec$}")`, ties-to-even like CPython `round`) and used it in `cost_with_status` and `cache_savings`. Regression: `wiwi-cost` lib tests (14 passed, clippy clean).

---

### 741. Rust `ConfigStore` lacked Python `_migrate` schema upgrades and `idx_stored_responses_created` index

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/state.rs` (`ConfigStore::startup`, `migrate`, `widen_pg_floats`)
**Trigger:** Starting the Rust backend against a SQLite or Postgres database created by an older wiwi release left `providers` missing `extra_headers`/`round_robin`/`enabled`/`alias_id`/`detached`, `provider_keys.detached`, `deployments` missing `detached`/`rpm`/`tpm`/`timeout`/`max_tokens`/`prompt_cache`, `model_prices.cache_creation_input_cost_per_token`, PG `real` price/timeout columns, and foreign-key/response-created indexes — causing column-not-found SQL errors or wrong REAL precision. `stored_responses` also never got `idx_stored_responses_created`.
**Fix:** Ported `ConfigStore._migrate` (`migrate()`, `table_columns()`, `widen_pg_floats()`) invoked after legacy price-json migration inside `startup`, plus the three FK index DDLs and `idx_stored_responses_created` in the DDL list. Regression: `wiwi-server` startup/DB integration tests (`route_parity`, `backup`, `response_store_sm`).

---

### 742. Rust `SpendBuffer` was never wired and `record_spend` mis-handled `budget_reserved` and true-up failures

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/state.rs` (`init_db`, `shutdown`, `AppState.spend`), `wiwi-rust/crates/wiwi-server/src/app.rs` (`record_spend`), `wiwi-rust/crates/wiwi-server/src/routers/system.rs` (`/health`)
**Trigger:** `wiwi_settings.spend_batching_enabled` parsed cleanly but `AppState` never constructed an `AuthService` `SpendBuffer` (and `/health` hardcoded `spend_flush_failures: 0`), so batched settlement never ran. On the direct path `record_spend` mishandled reservation release and `update_spend` failure: an `update_spend` DB error did not run `apply_spend_trueup` / report success correctly, and reservation release errors silently cleared `budget_reserved`.
**Fix:** `init_db` builds and starts `SpendBuffer` when `spend_batching_enabled` (`auth.set_spend_buffer`, stores on `AppState.spend`) and `shutdown` stops it (final flush). `record_spend` ports Python: batched `spend.charge` + `budget_reserved = 0.0` + `maybe_flush_near_cap`; non-batched `update_spend` `Err` runs `apply_spend_trueup` and treats successful true-up as recorded; over-cap `Ok(false)` true-up failure increments `spend_charge_failures`; reservation release error increments `spend_charge_failures` and preserves `ctx.budget_reserved`. `/health` reads live `SpendBuffer.flush_failures`.

---

### 743. Rust SPA catch-all served `index.html` with HTTP 200 on unmatched API paths and ignored `prometheus_path`

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/spa_static.rs`, `wiwi-rust/crates/wiwi-server/src/app.rs`, `wiwi-rust/crates/wiwi-server/src/routers/system.rs`, `wiwi-rust/crates/wiwi-server/src/state.rs`
**Trigger:** Unmatched `/v1/...` or `/admin/...` paths fell through to the SPA handler and got `200` HTML (scrapers/monitors read green on a broken route; clients failed JSON parsing on HTML). `/metrics` was hardcoded even when `router_settings.prometheus_path` configured a different route. Python `_api_404` answers JSON 404 in the caller's dialect.
**Fix:** `SpaStatic` gained `metrics_path` and an `_api_404` port (exempts `/admin/ui` and `/admin/ui/`): `/v1/messages*` gets Anthropic `error_body`, `/v1/responses*` Responses `error_body`, other `/v1*` Chat `error_body` (with `rid`), other API prefixes `{"detail":"Not Found"}`, all with `Cache-Control: no-store` and `x-wiwi-request-id`; no-static-dir fallback also returns JSON 404. `system::router(&metrics_path)` registers the configured `prometheus_path` and `SpaStatic` skips it. Regression: `spa_static::tests::api_prefixes_return_json_404_not_spa_html`, `route_parity`.

---

### 744. Rust admin model-group, alias, deployment, `:path` routes and `ConfigStore` CRUD diverged from Python

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/routers/admin.rs` (model-group/alias slice), `wiwi-rust/crates/wiwi-server/src/state.rs` (`ConfigStore` CRUD and `apply_stored_config`)
**Trigger:** (a) FastAPI `:path` parameters (`/admin/model-groups/{name:path}`, `.../deployments`, `/admin/pricing/{model_id:path}`, `/admin/legacy/settings/default-models/{model_id:path}`) only matched single segments in Rust so slash-containing names/model ids (`openai/gpt-5`) 404'd at the router. (b) `PATCH /admin/model-groups/{name}` weights mutated router state non-atomically / rebuilt deployments losing cooldown/limits/pool state, and group strategy changes didn't validate or call `set_strategy`. (c) Alias batch validation missed Python's `_validate_alias_batch` validation order, exact messages and cycle detection, and persisted diffs didn't emit null tombstones against the YAML base. (d) `ConfigStore` CRUD diverged on `detached` tombstones vs hard deletes, rename cleanup, `update_key`/`upsert_key_routing`/`add_deployment` preserving unspecified limits/secrets, and `_load_db_config` applying tombstones/limits/weights/aliases in place.
**Fix:** Added `{*rest}` catch-all routes with suffix parsing returning Python's 405 (`allow: POST, DELETE`) / 404 bodies; `patch_model_group` validates all weights then persists then updates weights in place (`router.update_deployment_weight`) and calls `router.set_strategy` with `current_strategy()`/`effective_aliases()` in views; ported `_validate_alias_batch` (exact messages, order, cycle check, `live` `IndexMap`) and `overlay` diff against `alias_yaml_base` with null tombstones (`alias_yaml_base` snapshot initialized at startup); ported `ConfigStore` `_load_db_config` (`apply_stored_config`) and Python-exact `add_provider`/`upsert_provider_row`/`update_provider_renamed`/`delete_provider`/`add_key`/`update_key`/`update_key_secret`/`upsert_key_routing`/`delete_key_with_hard`/`add_deployment`/`upsert_deployment`/`delete_deployment`. Regression: `admin::alias_batch_tests`, `route_parity::multi_segment_path_params_reach_their_handlers`.

---

### 745. Rust admin `validation.rs` numeric parsing rejected Python-valid floats and overflowed before range checks

**Severity:** 🟡 Medium · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/validation.rs` (`finite_float`, `integer`)
**Trigger:** String floats with Python underscores (`"1_0"`) failed `parse::<f64>`; string integers (`"+1_000"`) failed plain integer parse or overflowed `i64` and fell into generic parse errors instead of Python's `"must be at most …"` / `"must be at least …"` messages (Python arbitrary-precision ints compare against min/max first).
**Fix:** `finite_float` uses `parse_py_float_str` with underscore validation; `integer` uses `parse_py_int_str` to `i128` and checks `minimum`/`maximum` before narrowing to `i64`. Regression: `validation` unit tests.

---

### 746. Rust wire `n` and `logprobs`/`echo` validation diverged from Python `in (None, 1)` / `in (None, False)` equality

**Severity:** 🟡 Medium · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-wire/src/openai_chat.rs`, `openai_completions.rs`
**Trigger:** Python checks `body.get("n") not in (None, 1)` (so `1.0` and `true` pass via Python equality while `0` fails) and `logprobs`/`echo` `not in (None, False)` (so numeric `0` and `0.0` pass via `0 == False`). Rust originally rejected `1.0`/`true` for `n` (fixed earlier in session) and rejected numeric `0` for `logprobs`/`echo`.
**Fix:** `n` checks `is_null || as_f64 == Some(1.0) || == Bool(true)` in both OpenAI codecs; `logprobs`/`echo` also accept `Value::Number` with `as_f64() == Some(0.0)`. Regression: `openai_completions::tests::logprobs_and_echo_accept_false_zero_and_null_only` (`wiwi-wire` 215 lib tests pass, clippy clean).

---

### 747. Rust gateway attempt/stream execution diverged from `gateway.py` decode, latency, 401-retry and `StreamError` rules

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-core/src/gateway.rs`
**Trigger:** (a) Latency and price were computed before response decode succeeded, and decode failures lacked Python's `decode_error` outcome and exception suffix (`JSONDecodeError`/`AttributeError`) and non-200 latency recording. (b) 401 token-refresh retry could rebuild/misuse the request body and mapped a transport error on the retry to the wrong error type instead of `502 api_connection_error`. (c) `complete_via_stream` drained the stream channel sequentially so a buffered stream exceeding the 4096-slot channel deadlocked. (d) Leftover tool calls at stream end were not flushed sorted/repaired with advisory validation; `StreamError` didn't map partial billing; success price wasn't unconditionally refreshed from `self.price`; `flatten_request_text` missed Python `or` fallbacks for empty strings.
**Fix:** Ported all of the above in `gateway.rs` (`decode_attempt`/`_call_once` ordering, decode error outcome naming, non-200 latency timing, 401 retry body reuse and 502 mapping, concurrent channel drain in `complete_via_stream`, sorted/repaired leftover tool flush + advisory validation, `StreamError` partial billing, unconditional `self.price` on success, empty-string `or` fallbacks). Regression: `wiwi-core` lib tests (25 passed, clippy clean).

---

### 748. Rust router retry `last_err`, deployment rebuild detachment, pool sharing and rename helpers diverged

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-router/src/retries.rs`, `deployment.rs`, `key.rs`, `router.rs`
**Trigger:** The `Err(e)` retry arm in `retries.rs` didn't store `last_err = Some(e.clone())`, losing the final upstream error on exhaustion. `Deployment::with_provider`/`with_weight`/`with_limits` didn't preserve shared deployment state/`id` cleanly; cloning a `ProviderAccount` for rename detached its smooth-WRR key pool cursor; `upsert_provider` replaced deployments instead of rebinding in place; and tombstone-aware rename/alias/weight/limit helpers (`rename_provider`, `take_deployments_matching`, `set_provider_alias` returning `Result`) were missing for admin/provider persistence.
**Fix:** Set `last_err` on `Err(e)`; Arc-shared deployment state across `with_*` builders preserving `id`; Arc-shared `ProviderAccount` pool plus `clone_renamed(new_name)`; `upsert_provider` rebinds deployments in place; added `rename_provider`, `take_deployments_matching`, `update_deployment_weight`, `update_deployment_limits`, `current_strategy`, `effective_aliases`, and `set_provider_alias(&str, Option<String>) -> Result<(), String>`. Regression: `wiwi-router` lib tests (46 passed, clippy clean).

---

### 749. Rust `AuthService` limit parsing/binding and spend-buffer hooks diverged from Python

**Severity:** 🟡 Medium · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-auth/src/lib.rs`, `service.rs`, `spend_buffer.rs`
**Trigger:** `coerce_limit` used Rust float parsing (rejecting Python underscore digit strings and failing the exact `"… must be a finite number"` check on `nan`/`inf`); `rpm`/`tpm` were bound as floats into integer columns (SQLite float affinity / Postgres integer bind mismatch); `SpendBuffer` lacked the `AuthService` wiring accessors and public `flush_failures` needed by the server.
**Fix:** Made `ct_eq` public; `coerce_limit` parses Python float strings and enforces finiteness with Python's message; `rpm`/`tpm` bound as `SqlVal::Int` via `num_bind`; added `spend_buffer()`, `set_spend_buffer(...)`, `spend_flush_failures()`, and public `SpendBuffer.flush_failures`. Regression: `wiwi-auth` lib tests (70 passed pre-followup, 77 after followup in #756, clippy clean).

---

### 750. Rust `ResponseStore::sweep` queried SQLite/Postgres every tick instead of gating on pending-write/maintenance due time

**Severity:** 🟡 Medium · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/state.rs` (`ResponseStore`)
**Trigger:** Python `ResponseStore` tracks `_pending` write timestamps and `_next_maintenance` so a tick before the oldest write's TTL (and before the maintenance threshold) issues NO SQL — keeping a scale-to-zero database (Neon) asleep (AUDIT #604). Rust ran `DELETE FROM stored_responses` on every sweeper interval.
**Fix:** Added interior-locked `pending: VecDeque<f64>` (pushed in `put`) and `next_maintenance` (initially `0.0`, so the first pass always sweeps). `sweep()` returns `Ok(0)` without SQL unless due, then runs the TTL-bounded DELETE, drops `pending < cutoff` timestamps and sets `next_maintenance = now + ttl_s`. `sweep` signature unchanged. Regression: `wiwi-server` `response_store_sm` tests.

---

### 751. Rust `LogRetention` worker existed in `wiwi-logging` but was never started by the server

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/state.rs` (`AppState::init_db`, `AppState::shutdown`)
**Trigger:** Python `app.py` creates and starts `LogRetention(self)` in `init_db` after attaching `DBSink` so `request_logs` and `audit_logs` roll into `request_rollups` and prune by `log_retention_days`/`log_max_rows` on `log_prune_interval_s`. Rust `LogRetention` was fully implemented in `wiwi-logging` but had zero callers in `wiwi-server`, so the tables grew without bound.
**Fix:** `AppState` gained `log_retention`; `init_db` constructs it right after `self.logs.set_db_sink(...)` with a `Weak<AppState>` live-config closure (no reference cycle, non-blocking `try_read`) and starts it; `shutdown` takes and `.stop().await`s it.

---

### 752. Rust `main.rs` skipped Python `lifespan` background workers (OAuth refresh + 401 hooks, version refreshers, journal TTL loop, Legacy defaults)

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/main.rs`, `wiwi-rust/crates/wiwi-server/src/state.rs`, `wiwi-rust/crates/wiwi-streaming/src/tape_store.rs`
**Trigger:** Python `lifespan` starts `LegacyAutoRefresh` and `HermesAutoRefresh` AND registers their on-demand gateway 401 refresh hooks, runs `OpencodeVersionRefresh` and `LegacyVersionRefresh`, sweeps stale stream journals at boot, probes the journal dir's writability (logging `stream_journal_dir_unwritable` non-fatally), starts the journal TTL sweeper (`min(60, max(1, ttl/4))`), and reconciles stored `legacy_settings:default_models` across all Legacy accounts. Rust `main.rs` called only `init_db` and `create_app` — tokens expired mid-session with no 401 rotation, user agents/fingerprints went stale, and journal sweeper `start()` was never called. `shutdown` also left version-refresh tasks running.
**Fix:** `main.rs` now runs the journal startup sweep + `.writable` writability probe + `journals.start(...)` (when `stream_journal_enabled`), calls `state.start_oauth_refreshers().await` (which wires the gateway 401 hooks), starts and stores `OpencodeVersionRefresh`/`LegacyVersionRefresh` on `AppState`, and runs `apply_stored_legacy_defaults()` (one deployment per Legacy account under `legacy:<model_id>`, persisted via `ConfigStore::add_deployment`). Added `JournalStore::dir()`/`ttl_s()` getters; `shutdown` stops journal sweeper and both version refreshers. Also closes `RedisRateLimiter` on shutdown.

---

### 753. Rust `parse_retry_after` accepted `NaN`/`inf`/negative delays and rejected valid HTTP-dates Python accepts

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-recovery/src/lib.rs` (`parse_retry_after`)
**Trigger:** Python `parse_retry_after` returns `None` for non-finite float strings (`nan`, `inf`) and clamps negative floats to `max(0.0, seconds)` — a `Retry-After: inf` in Rust produced `Some(inf)`, making cooldowns never expire (`now >= inf` always false), and `Some(NaN)` poisoned backoff math. For HTTP-dates Rust used `chrono::DateTime::parse_from_rfc2822`, which rejects dates whose weekday doesn't match the calendar date and rejects RFC 850/asctime/numeric-offset variants that Python's `email.utils.parsedate_to_datetime` accepts.
**Fix:** Float branch returns `None` for non-finite and `Some(secs.max(0.0))` otherwise (without falling through to date parsing, matching Python). Date branch strips any leading weekday token and parses IMF-fixdate (`GMT`/`UTC` or numeric `%z` offsets), RFC 850 (`%d-%b-%y`) and asctime (`%b %e`) formats without weekday cross-checking. Regression: `wiwi-recovery` lib test `retry_after_matches_python_finite_clamp_and_dates` (7 lib tests pass, clippy `-D warnings` clean).

---

### 754. Rust `bai` provider type resolved to `OpenAIAdapter` and NIM tool helpers swallowed/rendered values wrongly

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-providers/src/registry.rs`, `nim_native_tools.rs`, `nim_tool_schema.rs`
**Trigger:** Python `registry.py` registers `bai` in `_SINGLETONS` (`BAIAdapter`) and `fresh_adapter` checks `provider_type == "bai"` BEFORE `_OPENAI_WIRE_TYPES`, but Rust checked `OPENAI_WIRE_TYPES` (which contains `bai`) first — so every `bai` deployment ran the generic `OpenAIAdapter` and never used `BAIAdapter`. Also in `nim_native_tools.rs`: `coerce_text` silently returned `Value::String` on invalid typed argument text instead of raising `NimToolProtocolError("invalid tool argument value: …")`; `_schema_type` early-returned on multi-type `type` lists instead of falling through to `oneOf`/`anyOf`; `enum`/`const` stringified booleans/null as JSON `"true"`/`"null"` instead of Python `str()` `"True"`/`"False"`/`"None"`. `nim_tool_schema.rs` cache hits didn't move entries to MRU end (`move_to_end`), evicting FIFO instead of LRU. `registry.rs` also lacked `UNFRAMED_STREAM_PROVIDERS`.
**Fix:** `fresh_adapter` checks `bai` before `OPENAI_WIRE_TYPES` and `get_adapter` delegates to `fresh_adapter` + `reset()`; added `UNFRAMED_STREAM_PROVIDERS`; propagated `NimToolProtocolError` from NIM argument coercion with Python `str()` rendering and `oneOf`/`anyOf` fallback; made schema sanitize cache hits MRU-recency updates. Regression: `wiwi-providers` lib tests (154 passed, clippy clean).

---

### 755. Rust rate limiter diverged from Python on Redis member costs/fallback, window pre-creation and first-sweep suppression

**Severity:** 🟡 Medium · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-ratelimit/src/lib.rs`, `wiwi-rust/crates/wiwi-ratelimit/src/redis.rs`
**Trigger:** (a) Redis token reservation clamped `est_tokens` at 0 in member cost strings (`cost = est_tokens if is_token else 1` unclamped in Python `redis.py`). (b) Unparseable ZRANGE member costs were silently `filter_map`d and decode errors `unwrap_or_default`ed, continuing admission with partial sums instead of Python's `except Exception` fallback to `self._memory.check(...)` *without* undoing reservations. (c) `record_tokens` matched `splitn(3, ':').nth(2)` instead of `m.split(":")[2]` (diverges for `request_id` containing `:`) and continued after per-scope ZRANGE errors where Python's outer `try/except: pass` breaks the scope loop. (d) Memory `check` created windows lazily inside the admission loop so an early refusal skipped creating later windows (`_window` materializes all before checking in Python). (e) `last_sweep` started at `0.0` while `clock::monotonic()` starts near 0, suppressing the first 5s over-cap sweep (`window_count` > 10,000).
**Fix:** All five fixed in `wiwi-ratelimit` plus `RedisRateLimiter::close()` added (mirrors `redis.py` `close()` — later Redis calls fail and fall back to local memory, wired into `AppState::shutdown`). Public limiter signatures unchanged. Regression: `wiwi-ratelimit` tests including an in-process RESP2 mock Redis server (23 passed, clippy `-D warnings` clean).

---

### 756. Rust virtual-key format, session HMAC case sensitivity and PBKDF2 `iters=0` verification diverged from `wiwi/auth`

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-auth/src/keys.rs`, `users.rs`, `service.rs`, `lib.rs`
**Trigger:** (a) Generated virtual keys were `sk-wiwi-` + 64 lowercase hex chars instead of Python `PREFIX_VIRTUAL + secrets.token_urlsafe(32)` (43 unpadded base64url chars, 51 total). (b) Session cookie signatures were hex-decoded before comparing, accepting uppercase/mixed-case hex that Python's case-sensitive `hmac.compare_digest(sig, expected_hexdigest)` rejects. (c) `iters = "0"` in a stored password hash ran `for _ in 1..iters` — i.e. 1 PBKDF2 iteration — which could verify a hash OpenSSL's `pbkdf2_hmac` rejects (`ValueError` for `iters <= 0`, `OverflowError` for `>= 2^31`), and `int(iters)`/`bytes.fromhex()` Python string syntax (whitespace, `+`, `_`, between-pair ASCII spaces) was mishandled. (d) Session `exp` and limit strings rejected Python `float()` whitespace/underscore syntax, and `str.strip()` equivalents missed Python's extra whitespace codepoints U+001C..=U+001F (`py_strip`). (e) `_sweep_cache` retained `> cutoff` (`o >= cutoff` needed) evicting `len//2 + 1` entries instead of Python's `len(self._cache) // 2`.
**Fix:** Keys now encode 32 random bytes as unpadded base64url; cookie HMAC compares `sig.as_bytes()` against lowercase hex string with `ct_eq`; password `iters` parsed with Python `int()` rules restricted to `1..=i32::MAX` and `hex_decode` skips ASCII whitespace only between byte pairs; `exp`/`coerce_limit`/lane/username parsing use Python `float()`/`str.strip()` rules (`py_strip`); `_sweep_cache` uses `>= cutoff`. Public API signatures unchanged. Regression: `wiwi-auth` tests incl. CPython reference vectors (77 passed, clippy `-D warnings` clean).

---

### 757. Rust `/auth/login`, `/auth/signup`, `/auth/logout` and `/auth/playground-key` returned wrong codes/types on edge cases

**Severity:** 🟡 Medium · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/routers/auth.rs`
**Trigger:** Non-string `login` `username` was coerced to `""` and consumed a brute-force throttle slot before returning 401 (Python returns 401 `"invalid credentials"` before throttle reservation); `password` absent vs non-string handling diverged; DB failures from `users.verify` were swallowed into `401 invalid credentials` and `create_user` DB errors into `409 already taken` (Python lets DB errors surface as 500 `api_error` while only validation/conflict errors map to 401/409/400); `master_key` branch coerced non-string config values differently and didn't use Python truthiness + `ct_eq` uniformly; anonymous `/auth/playground-key` returned `"not authenticated"` instead of the `CurrentUser` guard body `"authentication required"`; `logout` cookie clear included `HttpOnly` unlike Starlette `delete_cookie`.
**Fix:** All handlers aligned with `wiwi/server/routers/auth.py` (throttle scope sharing case-insensitively, exact cookie attributes `wiwi_session=; Max-Age=0; Path=/; SameSite=Lax` on logout and full attributes on login/signup, dropping cached playground bearer on logout). Regression: `wiwi-server/tests/auth_router_parity.rs` (4 integration tests driving `create_app` via `oneshot`, all passing).

---

### 758. Rust request guards, cookie parsing, unpriced policy and admission reserve diverged from `app.py`/`dependencies.py`

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/app.rs`
**Trigger:** `bearer_token` slicing panicked on short/non-ASCII auth headers; `session_cookie` picked the first duplicate `wiwi_session` and ignored Starlette `http.cookies` unquoting (quotes, backslash, octal escapes, latin-1); `resolve_current_user` minted master synthetic sessions without constant-time compare or when master key was unconfigured; `require_user`/`require_admin` emitted wrong messages (`"not authenticated"` vs `"authentication required"`, `"admin role required"`); over-budget 402 formatted `10.0` as `10` instead of Python `str(float)`; `unpriced_model_policy=reject` ran after the model allowlist instead of before (and `warn` lacked `x-wiwi-unpriced-model` on SSE/success); admission budget reservations were not priced from first priced deployment rates (`_admission_reserve`, 256 output-token default) and reservation-store errors produced spurious 402s instead of degrading to post-hoc settlement.
**Fix:** All ported in `app.rs` (`bearer_token`, `session_cookie` last-wins across multiple `Cookie` headers + unquote, constant-time `ct_eq`, exact guard bodies/messages, `str(float)` budget message, unpriced policy ordering and sanitized header tag, priced admission reserve + `max(1, est)` sizing, reservation-store error degrade-to-post-hoc with `spend_charge_failures` log and limiter-slot release on 402, merged-history estimate sizing, `perf_timings` `x-wiwi-timings` stage deltas, consistent `success_headers` on cache-hit/singleflight/normal paths). Regression: `tests/pipeline_parity.rs` (6 tests) and full `wiwi-server` suite green.

---

### 759. Rust request body 413 cap, `/V1` path handling, request-id/latency headers and sliding session cookie diverged

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/app.rs` (`create_app`, `json_body`, `json_response`)
**Trigger:** Python middleware enforces early `Content-Length` > `max_body_mb * MiB` 413 with dialect-correct body and `x-wiwi-request-id` (exempting `/admin/backup/import` and leaving non-digit `Content-Length` alone), and also caps streamed/chunked bodies; Rust relied on axum's default `Json` extractor rejection (422/415 or wrong body type). Python normalizes uppercase `/V1` / `/V1/...` to `/v1` before routing; Rust 404'd or served SPA HTML. Python emits `x-wiwi-request-id` (16 lowercase hex) and `x-wiwi-latency-ms` and renews `wiwi_session` cookies at half-TTL sliding windows; Rust omitted these.
**Fix:** Added outer middleware/service wrapper around the router (`/V1` rewrite runs pre-match), digit `Content-Length` cap with exact dialect 413 bodies (incl. `/v1/completions` chat envelope), bounded stream body reader in `json_body` agreeing with the cap, `Content-Length` on `json_response`, `x-wiwi-request-id` echo/generation + request-header seed (matching Anthropic `request_id`), `x-wiwi-latency-ms` (not on early 413), and half-TTL sliding `wiwi_session` cookie renewal middleware without stacking cookies. Regression: `route_parity::oversized_body_is_a_dialect_413_not_the_extractor_default` and `pipeline_parity` tests.

---

### 760. Rust admin virtual-key handlers and `PATCH /admin/users/{id}` diverged from Python schemas and `key_admin.py`

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/routers/admin.rs`
**Trigger:** `POST /admin/keys/generate` validated fields in wrong order, mis-handled blank/non-string `priority` and non-admin 403 vs 400, emitted Python-repr lane errors wrongly, coerced `rpm`/`tpm` loosely, used wrong `alias` default (`name or alias`) and omitted `note` and `custom_key` audit source. `POST /admin/keys/{id}/disable` with empty body failed instead of defaulting `disabled=true` and checked ownership before strict-bool validation. `PATCH /admin/keys/{id}` returned 400 instead of `403 "field '<f>' may only be set by an admin"` for non-admin fields, didn't `exclude_unset` project `UPDATABLE_FIELDS`, serialized `rpm`/`tpm` as ints instead of `VirtualKeyResponse` floats, and `/admin/keys` `priority_lanes` was a map instead of a list. `patch_user` lacked the `user_mutation_lock` atomic read-modify-write guard, `AuthError::Invalid` vs DB 500 split, and disable-time `expire_keys(0)` + cached playground bearer drop.
**Fix:** Ported schema-order validation and messages, strict bool handling, `integer` coercion with `MAX_INT64`/`allow_string`, Python projection, lane/role 403s, float `rpm`/`tpm` serialization, `priority_lanes` list, `user_mutation_lock` covering check+write, `disabled` strict bool (null allowed), `expire_keys(..., 0)` + `pg_bearers.drop_key` on disable. Regression: `tests/admin_rest_parity.rs` (8 tests) and `cache_wiring` (6 tests) green.

---

### 761. Rust admin pricing/provider/provider-key CRUD and Legacy default deployment helpers diverged from Python

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/routers/admin.rs` (pricing, providers, keys sub-routes, Legacy defaults)
**Trigger:** Pricing rounding helpers used non-banker's rounding (`round1/3/6/12` now use `wiwi_cost::py_round`, verified against Python `round` on 5,000 random cases with 0 mismatches); scope validation error listed account names instead of `sorted(PROVIDER_TYPES)`. Provider POST ignored `provider_create_lock`, wrong default `timeout_s=120.0`/`round_robin=true` and returned wrong status/shape. PATCH renamed providers without updating live price-scope keys and tombstones consistently or preserving `alias_id` when omitted; DELETE didn't delete `legacy_oauth:<name>` settings and left un-tombstoned deployments/price scopes. Provider keys `patch` partially mutated state before failing later validation. `export`/`import` missed secret-bearing `extra_headers` export, `?provider=` filter/audit order, whole-batch per-index validation messages and alias future-map claims. Provider `test`/`models` lacked `_parse_models_response` (Gemini `models[].name` tail handling, malformed JSON → `[]`, sorted ids), 30s/15s timeouts with 5s connect timeout, integer `latency_ms`, redacted URLs and Python error etypes/statuses. `apply_legacy_defaults` only deployed to the FIRST Legacy account, skipped DB persistence and forced `prompt_cache=true`; `delete_legacy_default` deleted bogus `-{i}` rows.
**Fix:** Full Python parity ports for pricing, provider POST/PATCH/DELETE (including `update_provider_renamed` + YAML `ConfigStoreNotFound` fallback + rename tombstones, live `router.rename_provider`, per-deployment tombstones, `detached=1` tombstone on delete, `{"deleted":true,"name":...,"detached_deployments":[...]}` response), key add/patch/delete (`upsert_key_routing` secret preservation on routing edits), `export`/`import`, `test`/`models`, and `apply_legacy_defaults` looping every Legacy account with `store.add_deployment`, `prompt_cache: false` and proper `delete_legacy_default` tombstones. Regression: `tests/admin_rest_parity.rs` and existing `backup` tests all pass.

---

### 762. Rust admin logs/stats/cache/backup HTTP parameter validation silently coerced bad inputs instead of 400

**Severity:** 🟡 Medium · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/routers/admin.rs`
**Trigger:** Non-integer `minutes`/`limit`/`hours` query params silently fell back to defaults instead of Python's 400 error body; `timeseries` checked `bucket`/`metric` after choosing the DB branch so invalid buckets queried the DB; `cache_invalidate` accepted arbitrary truthy strings for `all` instead of Pydantic's strict bool set (`true`/`false`/`1`/`0`/bool); backup import `log_days`/`log_limit` error text didn't match Python `int()` `invalid literal for int()`; import body size cap wasn't raised to `max(200, 4*max_request_body_mb)`; import applied `legacy_default_models` even when `settings` was not a selected section and left it in the result body.
**Fix:** Ported exact query/body parsing and 400 messages, `timeseries` validation order, Pydantic bool set for `all`, backup `log_days`/`log_limit` messages, import body limit `max(200, 4*max_request_body_mb)`, sorted unknown-section error message, and `legacy_default_models` pop + apply only when `settings` selected. Regression: `admin_rest_parity`, `backup` and `route_parity` tests green.

---

### 763. Rust realtime route applied `open_timeout` to the whole session and logged rows with empty `key_id`; `/public/models` missed live aliases

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/routers/realtime.rs`, `public.rs`, `v1.rs`
**Trigger:** Rust applied `open_timeout = 10.0` as a timeout over the *entire* realtime relay session rather than just `connect_async_tls_with_config` — every realtime session longer than 10s was cut off and misreported as a 502 with missing usage. Realtime session `RequestContext` never set `ctx.auth` or `ctx.group`, so log rows had empty `key_id`/`key_alias` and `pick_deployment` missed `ctx.auth`. Disabled/expired keys were refused with `"key disabled or expired"` instead of Python's `"invalid API key"`; unpriced gate didn't consult `cost.resolve(...)` row presence; `realtime_usage` didn't fall back to `response.usage` when top-level `usage` was non-object or coerce numeric strings/`int(x or 0)` defaults. `/public/models` read YAML-only `config.model_group_alias` so admin-created/changed aliases never appeared. `GET`/`DELETE /v1/responses/{id}` swallowed DB errors as 404, and playground route lacked Python's `state.auth is None` → 500 `"gateway not initialized"` guard.
**Fix:** Scoped timeout to the upstream connect only; set `ctx.auth`/`ctx.group` on realtime context; aligned disabled-key message, unpriced `cost.resolve` gate, usage extraction/fallback rules, live `effective_aliases()` in `/public/models`, `api_error` 500 on stored-response DB errors, and playground auth guard 500. Regression: `tests/v1_backup_parity.rs` (8 tests), `realtime` suite (16 tests) and `response_store_sm` (5 tests) green.

---

### 764. Rust backup export/validate/apply diverged from Python on secrets, scopes, selected sections and secret-less merge

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/backup.rs`
**Trigger:** Export leaked credential-bearing `extra_headers` (`authorization`, `x-api-key`, `cookie`, case-insensitive) even with `include_secrets=false`; emitted explicit `prompt_cache: false` (Python emits only when `true`); omitted scope-only-priced models from `prices` export; returned wrong error when DB uninitialized (Python 503 `api_error` `"no database engine is initialised"`); `read_all` OFFSET pagination stopped after page 1 whenever caller requested `id` (e.g. `audit`); validated/counted unselected sections (violating AUDIT #510); skipped Python numeric bounds (`rpm`/`tpm`/`max_tokens` ≥ 1, `timeout` > 0, rates ≥ 0) and treated `prompt_cache: null` as `false` instead of leaving target untouched. Apply replaced target `extra_headers` (losing target secret headers), applied provider alias claims order-dependently, overwrote secrets or skipped routing updates on secret-less key merges, removed+re-added deployments losing live health/inflight state, wrote 0-rate base price rows for pure scoped prices (and replaced whole scope objects instead of merging fields), failed user PK collisions instead of re-keying `bk<username>`, and returned extra/wrong response keys (`sections`, `legacy_default_models` in result map, `users` count when unselected).
**Fix:** Ported Python export redaction/shapes/pagination, selected-only validation/counts with shared `validation` bounds (`allow_string=True`, `MAX_INT64`), full `validate_aliases` checks on merged live map (`fork=true` rejection, cycles, group/provider-alias shadowing), two-pass order-independent `set_provider_alias` release/re-apply (409 `BackupError` on conflicts) with `extra_headers` merge, `apply_keys` via `upsert_key_routing` (secret-less) vs `add_key` (with secret), `apply_deployments` in-place `update_deployment_weight`/`update_deployment_limits` + `upsert_deployment` verbatim null/absent semantics, `apply_prices` merging scope fields without 0-default base rows, `apply_users` collision re-keying, and exact HTTP result map keys. Regression: `tests/backup.rs` (6 tests) and `tests/v1_backup_parity.rs` (8 tests) green.

---

### 765. Rust `HealthHealer` was absent while `healer:` settings and router probation hooks existed

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/healer.rs` (new), `src/lib.rs`, `src/main.rs`, `src/state.rs`
**Trigger:** Python `lifespan` creates `HealthHealer(state.router, state.config.healer, log_proxy=...)` and starts it (no-op unless `healer.enabled`). Rust parsed all `HealerSettings` fields and implemented router/deployment/key `probation`/`mark_recovered` hooks, but had no `HealthHealer` worker anywhere — cooling/invalid keys and cooled deployments never recovered early into probation when `healer.enabled: true`.
**Fix:** Ported full `HealthHealer` into `wiwi-server/src/healer.rs` on monotonic clock: sick-key/cooled-dep pair collection with `enabled`/status/cooldown expiry filtering, dedup, circuit `blocked` and `min_probe_interval_s` gating and `max_probes_per_sweep` blast-radius cap; concurrent group probes under `Semaphore(PROBE_CONCURRENCY=4)`; 1-token probes via `fresh_adapter` + `probe_request` (`force_stream` aware, `build_request_url` Gemini key/`build_url_for_key`, extra headers merged, 5s connect / `probe_timeout_s` per-request timeout); 200-body error-envelope detection via `probe_verdict` (incl. `UNFRAMED_STREAM_PROVIDERS`), exact verdict table for `Healthy`/`AliveThrottled`/`CredsRejected`/`CredsValidModelBad`/`Unreachable` (`MODEL_BAD_DEAD_STREAK` logs error and never marks key dead per AUDIT #537), key/dep circuit breakers, live pool mutation via `ProviderAccount::update_key`, exact `log_proxy` announcement strings. Wired into `AppState.health_healer` started in `main.rs` with `logs.log_proxy` forwarding and stopped in `shutdown`. Regression: 5 unit tests in `healer::tests` (probation restoration, circuits, 429 `Retry-After` cooling extension, blast radius, model-bad recovery after backoff) — all pass.

---

### 766. Rust SSE UTF-8 recovery, partial JSON repair, coalescing size and `merge_logprobs` diverged from Python

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-streaming/src/sse.rs`, `partial_json.rs`, `coalesce.rs`, `deltas.rs`, `validation.rs`
**Trigger:** `IncrementalUtf8::decode` emitted one `U+FFFD` per byte on truncated UTF-8 sequences at EOF (e.g. `E2 82` produced two replacements instead of one) and resynced mid-subpart, diverging from Python `codecs.getincrementaldecoder("utf-8")(errors="replace")` maximal-subpart semantics. `looks_like_payload` stripped only space/tab instead of Python `lstrip()` whitespace (`\x0b`, `\x0c`, NBSP, U+001C..=U+001F). `partial_json` used Rust `char::is_whitespace` (which excludes U+001C..=U+001F while Python `str.isspace()` includes them), missed Python's `prev_sig = ""` empty-substring membership quirk (`"" in "{[, :"` is True in Python, flagging a leading offset-0 comma malformed), and stripped BOM text unconditionally. `DeltaCoalescer` counted UTF-8 bytes toward `max_bytes` where Python `_buf_bytes` counts Unicode characters (`len(delta.text)`). `merge_logprobs` returned `None` when `acc` was empty/`None` instead of `new` and failed to overwrite explicit `null` entries in `acc`; `stream_error_type` returned `Some("")` for empty `etype` where Python `if d.etype:` is falsy. `validation.rs` formatted `missing`/expected lists with JSON syntax (`["a"]`, `null`) instead of Python `repr` (`['a']`, `None`).
**Fix:** Rewrote incremental UTF-8 decoding on `std::str::from_utf8` `valid_up_to`/`error_len` maximal-subpart boundaries holding incomplete tails; added `py_isspace` matching Python `str.isspace()` and Python whitespace trimming in `partial_json`; matched `prev_sig` empty-string membership and BOM branch `.lstrip()` behavior; coalescer buffers by Unicode character count; fixed `merge_logprobs` and `stream_error_type`; added `py_value_repr`/`py_str_repr` in `validation.rs`. No public signatures changed. Regression: `wiwi-streaming` 136 lib tests pass and clippy `--all-targets -D warnings` clean; 20,000+ differential fuzz cases against `wiwi.streaming.*` showed 0 divergences (beyond documented `serde_json` `-0`/`1e400` number representation limits).

---

### 767. Rust BAI realtime URL was `None`, IFM dropped `top_k` despite advertising support, and base `max_tokens` fallback coerced values

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-providers/src/bai_adapter.rs`, `ifm_adapter.rs`, `ifm.rs`, `openai_adapter.rs`
**Trigger:** (a) `BAIAdapter::realtime_url` returned `None` ("Chat Completions only" invented restriction), whereas Python `bai_adapter.py` inherits `OpenAIAdapter.realtime_url` (`wss://...` derived from base URL — listed in `with_realtime` in `tests/test_realtime.py:400`), so BAI `/v1/realtime` was refused. (b) `IFMAdapter::supports_top_k()` returned `true` but its inner `OpenAIAdapter` struct kept `supports_top_k = false` (checked by `inner.encode_request`), so `top_k` was dropped with a warning; `#[derive(Default)]` also bypassed `new()`. (c) `ifm.rs` `flatten_content` reported non-string truthy `type` values (e.g. `5`) as `"non-text"` instead of Python `str(ptype)` (`"5"`). (d) `OpenAIAdapter` deployment `max_tokens` fallback coerced `deployment_params["max_tokens"]` via `ir::coerce_int` and dropped non-integers, whereas Python uses `deployment_params.get("max_tokens")` verbatim when `g.max_tokens is None`.
**Fix:** `BAIAdapter::realtime_url` delegates to `self.inner.realtime_url(base_url)`; `IFMAdapter` manual `Default` calls `new()` which sets `inner.supports_top_k = true`, plus explicit `realtime_url` `None` matching Python; `flatten_content` renders truthy non-string types via Python `str` (`True`, number strings); removed dead `_keep_imports`; `openai_adapter` fallback passes raw non-null `deployment_params.get("max_tokens")` value verbatim. Regression: `wiwi-providers` 180 lib tests pass and clippy `-D warnings` clean.

---

### 768. Rust Legacy/Hermes auto-refresh and OpenCode/Legacy version refreshers diverged from Python worker logic

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-providers/src/legacy_auto_refresh.rs`, `hermes_auto_refresh.rs`, `opencode_version.rs`, `legacy_version.rs`
**Trigger:** Now that `main.rs` starts these workers (previously never started, AUDIT #752), their internal bugs mattered: (a) Legacy `do_refresh` stored the raw `expires_at` string from the refresh response verbatim when present instead of `resolve_expires_at(expires_in)` — keeping tokens expiring inside the lead window perpetually due so they re-rotated on every sweep. (b) Legacy `_owned_keys` treated `owned = Some("")` as a real fingerprint (matching no keys → rotating only `keys[0]`) instead of Python's falsy `if not owned` (all keys); empty dead error codes rendered `code: ` instead of `invalid_grant`; `start()` refused to restart after a finished task. (c) Hermes `do_refresh` accepted empty `access_token` (writing an empty bearer credential), overwrote a valid stored `refresh_token` with an empty rotated `refresh_token` instead of `result.get("refresh_token") or cred.get("refresh_token")`, and treated numeric-string `expires_at` (`"9999999999"`) as unparseable → due, causing needless single-use grant rotation. (d) `opencode_version`/`legacy_version` `is_stale(now)` ignored or mixed `Instant` elapsed with the passed `now` argument instead of Python `(now - fetched_at) >= TTL_S` with `_fetched_at` default `0.0`; `get_cached_*` returned `""` instead of the fallback version on empty cached strings; `stop()` used `notify_waiters()` (lost wakeups when the loop was mid-fetch, hanging `stop`) instead of `notify_one()` (sticky permit like `asyncio.Event`).
**Fix:** All four files aligned with Python (expiry always resolved via `resolve_expires_at`, empty-fingerprint falsy handling, non-empty `access_token` and refresh-token fallback, numeric-string `expires_at` parse, `start()` restart when finished handle, `f64` monotonic staleness timestamps honoring `now`, `or FALLBACK` on empty cached versions, `notify_one()` stop signal). Test-only `set_cached_for_tests` timestamp param changed from `Option<Instant>` to `Option<f64>` (zero external callers). Regression: `wiwi-providers` 180 lib tests pass and clippy clean.

---

### 769. Rust Legacy OAuth rotation persistence swallowed DB errors and re-enabled disabled keys; error-code/ISO helpers mismatched Python

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-providers/src/legacy_auto_refresh.rs`, `legacy_oauth.rs`, `wiwi-rust/crates/wiwi-server/src/state.rs` (`legacy_refresh_deps`)
**Trigger:** (a) `LegacyRefreshDeps::set_setting` returned `()` and its `state.rs` closure discarded `store.set_setting` `Err`, so when the DB write of a fresh rotated grant failed, `do_refresh` still wrote the pool keys, bumped the generation and cleared the circuit instead of taking Python's AUDIT #462 path: retain `_pending` in memory, leave pool keys alone (their fingerprints belong to the last durable record), return `False`, and re-persist on the next tick. `persist_pending` likewise ignored write failures. (b) `store_key_credential` in `state.rs` forced `k.enabled = true` in memory and `enabled=Some(true)` in `update_key` — a background token refresh silently re-enabled a Legacy key an admin had disabled. Python `store_access_token` only sets `k.secret`, calls `k.recover(force=True)` and calls `update_key_secret(..., weight=k.weight, enabled=k.enabled)` preserving `enabled`. (c) `legacy_oauth::extract_error_code` checked top-level `"code"` (which Python ignores) and failed on nested `{"error": {"code": ..., "type": ...}}` envelopes (Python: `err = err.get("code") or err.get("type")`, returning `str(err)` only if final `err` is a string), misclassifying Legacy refresh `invalid_grant` vs transient failures. `parse_expires_at` only accepted strict RFC 3339 (`DateTime::parse_from_rfc3339`) and dropped fractional seconds, missing Python `datetime.fromisoformat` space-separated naive dates and `+0200` offsets.
**Fix:** `LegacyRefreshDeps.set_setting` now returns `Future<Output = Result<(), String>>`; `state.rs` closure maps `store.set_setting` `Err` to `Err(String)`; `persist_pending` returns `None` (retaining `_pending` without touching pool keys/generation/circuit) on `Err` and `do_refresh` stores `Pending { record, access_token, owned }` and returns `false` on `Err` (both with Python log event names). `store_key_credential` preserves `k.enabled`/`k.weight` via `update_key_secret` (no `enabled = true`). `extract_error_code` ports exact Python truthiness/nested rules; `parse_expires_at` (and `refresh_token` `expiresAt` handling) accepts RFC 3339 plus space/T-separated naive ISO with fractional seconds (UTC) and `+HHMM` offsets with sub-second precision. Regression: new unit tests `pending_record_db_failure_keeps_grant_and_skips_pool_writes_until_retry`, `extract_error_code_matches_python_nested_rules`, `parse_expires_at_accepts_python_fromisoformat_forms` — all pass in the 180-test `wiwi-providers` run.

---

### 770. Rust Anthropic Messages wire codec diverged from `anthropic_messages.py` on null inputs, big ints, stems, signatures and JSON dumps

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-wire/src/anthropic_messages.rs`
**Trigger:** Twelve verified divergences found by differential fuzzing (~15k cases) against Python: (1) explicit `"messages": null` / `"tools": null` rejected with 400 instead of treated like absent (`is not None` check in Python); (2) tool `"type": null` dropped instead of decoded as a function tool; (3) oversized digit-string `max_tokens` overflowed `i64` and was silently dropped (uncapped request) instead of reaching `check_output_cap` and 400ing; (4) huge digit-string `thinking.budget_tokens` lost `"enabled"` mode and `"xhigh"` effort mapping (UPDATE.md Round 235 / AUDIT #692) by overflowing `i64` to `None`; (5) bare family stems (`tool_search_tool_bm25`, `tool_search_tool_regex`) not canonicalized; (6) `tool_reference`/`search_result`/`container_upload` fallback text used compact JSON instead of Python `json.dumps` (`", "`/`": "` separators, `ensure_ascii=True`, CPython float repr `1e-07`); (7) sync encode emitted `"signature": ""` when Python `if t.signature:` omits empty strings; (8) repeated builtin `tool_call` `id` dropped its second emission because suppression keyed on mutable `blocks_by_call` instead of a pre-pop snapshot of `_result_ids`; (9) empty-string `signature` on `ThinkingDelta` and pending/deferred signatures emitted `signature_delta: ""` and split thinking blocks where Python truthiness skips them; (10) `open_tool` sibling fallback for `close_block()` followed lowest numeric IR index instead of insertion order (`next(iter(self._tool_blocks))`); (11) deferred signature/text buffer cap counted UTF-8 bytes and sliced mid-codepoint instead of counting characters `len(text)`; (12) `note_unmodelled_params` `std::mem::take` wiped its dedup set update.
**Fix:** All twelve ported in `anthropic_messages.rs` (saturating `coerce_int_ladder` for `max_tokens`/`budget_tokens` digit strings, exact `is not None`/`type` rules, local `canonical_anthropic` stem matching, `py_json_dumps`/`py_float_repr` matching stdlib separators/`ensure_ascii`/float repr, truthiness checks on signatures, `_result_ids` pre-pop snapshot set, insertion-ordered `tool_order`, char-counted deferred buffer and `chars` slicing, non-destructive unmodelled-params set update). Public signatures called by `wiwi-server` unchanged. Regression: 15 new/updated unit tests in `anthropic_messages.rs` (`wiwi-wire` 230 lib tests pass, clippy `-D warnings` clean; 19k+ differential cases and 4,115 float-formatting cases matched Python).

---

### 771. Rust OpenAI Responses codec missed tool-search `pattern` fallback and hosted tool schema default; `wiwi-ir` `canonical_for` missed bare stems

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-wire/src/openai_responses.rs`, `wiwi-rust/crates/wiwi-ir/src/builtin_tools.rs`
**Trigger:** (a) Hosted tool search query extraction (`_query_from_args`/`_builtin_query` in Python, UPDATE.md Round 235 / AUDIT #691) falls back to `args["pattern"]` when `tool_search=True` and `query` is missing or non-string — in both sync `encode_response` and stream `close_tool`. Rust only read `query`, emitting wrong tool-search item queries. (b) `builtin_is_tool_search("tool_search_tool_regex")` returned `false` in Rust (emitting `web_search_call` instead of `tool_search_call`) because `wiwi-ir` `canonical_for` only checked `stem + "_"` prefixes and not Python's `wire_type == stem` exact match (`builtin_tools.py:139`), affecting ALL callers of `wiwi_ir::builtin_tools::canonical_for`. (c) Hosted tools decoded into `parameters_json_schema: {}` via `Tool::default()` where Python's `ir.Tool` default factory is `{"type": "object"}` (`wiwi/ir/types.py:219`). (d) `defer_loading` used loose boolean conversion instead of `wire_bool_opt`.
**Fix:** Ported `query_from_args`/`builtin_query_for` `pattern` fallback for `tool_search=True` in both sync and stream paths (`builtin_query` signature preserved); fixed `wiwi-ir` `canonical_for` to `wire_type == stem || wire_type.starts_with(format!("{stem}_"))` (and kept local codec guard consistent); switched hosted `Tool` decoding to `Tool::new(...)` (which defaults `parameters_json_schema` to `{"type":"object"}`) and `defer_loading` to `wire_bool_opt`. Regression: `openai_responses` unit tests + `builtin_tools::tests::canonical_roundtrip` bare-stem assertions (`wiwi-wire` 230 lib tests and `wiwi-ir` tests pass, clippy `-D warnings` clean).

---

## ✅ Fixed — Rust 100% parity gap-closure batch (2026-12-27)

**Section status:** fixed — #772–#783. Cargo test and clippy evidence noted per entry.

---

### 772. OTLP tracing was unimplemented in Rust despite `telemetry:` config fields and `ctx.span` slots

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-core/src/telemetry.rs` (new), `wiwi-rust/crates/wiwi-core/src/lib.rs`, `wiwi-rust/crates/wiwi-core/src/gateway.rs`, `wiwi-rust/crates/wiwi-server/src/app.rs`, `wiwi-rust/crates/wiwi-server/src/state.rs`,
**Trigger:** Python `wiwi/core/telemetry.py` opens OTLP spans at request (`wiwi.request`, `app.py:2384`), retrieve (`wiwi.retrieve`, `app.py:2455`), persist (`wiwi.persist`, `app.py:3218`, `:3474`), and per-attempt upstream (`wiwi.upstream`, `core/gateway.py:154-205`) seams, extracts inbound W3C `traceparent`/`tracestate`, injects `traceparent`/`tracestate` on outbound provider requests (`gateway.py:733`), emits `x-wiwi-trace-id` on success and error responses (`app.py:2300`, `:2646`), and configures/shuts down `tracer` in `lifespan` (`app.py:1564`, `:1625`). In Rust `TelemetrySettings` fields existed and `ctx.span`/`ctx.attempt_span` slots existed, but there was no `Tracer`, no span opening/closing, no header injection, and no `x-wiwi-trace-id` — setting `telemetry.enabled: true` with a collector endpoint produced zero traces.
**Fix:** Implemented `wiwi_core::telemetry` natively with no OpenTelemetry crate dependency (OTLP/HTTP `application/x-protobuf` hand-encoded wire messages for `ExportTraceServiceRequest`/`ResourceSpans`/`ScopeSpans`/`Span`/`Status`/`KeyValue`/`AnyValue`, fixed64 timestamps, `Status.message` field 2 and `code` field 3 with `ERROR=2`/`UNSET=0` and `http_<status>` message). Exports on a dedicated background thread with bounded queue and batching, `ParentBased(TraceIdRatioBased)` sampling (non-sampled spans propagate context with flags `00` and report `is_recording()==false` like OTel), strict W3C `traceparent` validation (rejects `ff`, wrong lengths, all-zero trace/span ids), `Drop` finalize fallback and idempotent `close` (guarded by `is_recording()`), and bounded `shutdown(timeout_s)` join (`telemetry_shutdown_timeout` warning on overrun). Wired `Tracer::global().configure` into `AppState::init_db` and bounded `shutdown(5.0)` into `AppState::shutdown` (`lifespan` parity). Wired `wiwi.upstream` attempt spans + `propagation_headers` last in gateway `headers` (shared span across 401-refresh retry; `PumpSpan::Inherit` avoids duplicate nested spans on `complete_via_stream`), and `wiwi.request` (`server` kind, parent from `tracer.extract`), `wiwi.retrieve` (`wiwi.previous_response_id`, `wiwi.found`), and `wiwi.persist` (`wiwi.store_id` only at Python's wrapped sites) spans in `app.rs`, plus `x-wiwi-trace-id` on non-stream 200s, SSE responses, replays, and error responses. Regression: `telemetry::tests` 4 tests (inactive no-op, W3C extract/propagate, non-sampled/idempotent close, local HTTP collector protobuf verification), `gateway.rs` 3 telemetry tests, and `tests/stream_journal_parity.rs` end-to-end OTLP request+upstream span test — all green.

---

### 773. Rust `wiwi` CLI overrode configured host/port and lacked `-c`, real `--reload`, and `PORT` env support

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/main.rs`
**Trigger:** Python `wiwi/main.py` resolves host `args.host or config.wiwi_settings.host` and port `args.port or _platform_port() or config.wiwi_settings.port` (`PORT` env parsed with Python `int()`, valid iff `0 < port < 65536`, container platforms like Railway/Render inject it), supports `-c` for `--config`, repeatable `--reload-dir` (default `["wiwi"]`, `reload_includes=["*.py"]`), and runs a real uvicorn `--reload` supervisor that restarts the server process on `.py` changes. Rust `main.rs` set `clap` `default_value = "0.0.0.0"` and `default_value_t = 4000` on `--host`/`--port`, so unset flags ALWAYS overrode `wiwi_settings.host`/`port` and ignored `PORT`; had no `-c` short flag; allowed only one `--reload-dir`; `--reload` only logged a message and never reloaded; bound via `format!("{host}:{port}")` (failing on IPv6 literals like `::1`); and exited at startup on `master_key.is_empty()` even though Python `load_config`/`main.py` allow `master_key=""` (refusing only when no session secret exists — see #774).
**Fix:** `host: Option<String>` / `port: Option<u16>` default `None` (Python `or` truthiness for empty host/0 port); precedence `flag > PORT env (_platform_port) > wiwi_settings` via `resolve_host_port`; Python `int(raw.strip())` literal parsing (sign, digit underscores, range `1..65535`) in `platform_port_from`; `#[arg(short = 'c', long)]` on `config`; repeatable `reload_dirs: Vec<PathBuf>`; real `--reload` supervisor `run_reload_supervisor` spawning `--__supervised` child process with absolute `--config` and resolved host/port, snapshotting `*.py` mtimes under `reload_dirs` (skipping `__pycache__`) every 500ms and restarting the child on changes (matching `reload_includes=["*.py"]`), printing Python's `wiwi dev mode (reload) ...` / `wiwi listening on http://...` banners; `TcpListener::bind((host.as_str(), port))` supporting IPv6 and hostnames. Removed the extra `master_key` empty exit check. Regression: unit tests `platform_port_matches_python_rules`, `host_port_precedence_flag_then_env_then_config`, `cli_accepts_short_c_repeated_reload_dirs_and_optional_host_port` in `main.rs` — pass.

---

### 774. Rust started with an empty session-cookie HMAC secret when both master key and WIWI_SESSION_SECRET were unset

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/state.rs`
**Trigger:** Python `create_app` (`wiwi/server/app.py:1703`) and `AppState.init_db` (`app.py:1180-1186`) fail closed with `RuntimeError: no session secret configured: set WIWI_MASTER_KEY (or WIWI_SESSION_SECRET). Refusing to start with a default secret, which would allow forged admin sessions.` when `os.environ.get("WIWI_SESSION_SECRET") or master_key` is empty — an empty/known HMAC key would let anyone forge a `uid == "master"` admin session cookie. Rust `AppState::new` and `AppState::init_db` happily built `UserService` with `session_secret = ""` (after #773 removed the unrelated CLI master-key exit check, the missing fail-closed guard became critical).
**Fix:** Added the exact fail-closed guard to both `AppState::new` and `AppState::init_db` (returning `Err` with Python's exact message string so the binary exits 1 with `wiwi: ...` and programmatic callers get `Err` instead of a forged-cookie-vulnerable server). Regression: `state.rs` unit tests `refuses_empty_master_key_without_session_secret` and `master_key_present_builds_state` — pass.

---

### 775. Live `/v1` stream journal replay, recording, and durable owner records were never wired into `run_chat_like`

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/app.rs`, `wiwi-rust/crates/wiwi-server/tests/stream_journal_parity.rs` (new)
**Trigger:** `JournalStore` and `StreamJournal` existed in `wiwi-streaming/src/tape_store.rs` and the TTL sweeper started at boot, but live `/v1/chat/completions` (and other surfaces' streaming) in Rust `app.rs` never opened a journal, never appended frames, never wrote `finish` done markers, never persisted the key-owner line before data (`AUDIT #320`), never abandoned journals on connect failure, and never handled `x-wiwi-stream-id` + `Last-Event-ID` replay — clients reconnecting with `Last-Event-ID` always got a fresh upstream turn. Also SSE `id:` injection (`inject_id`) jumped `seq` by `split_frames(chunk).len()` before tagging a multi-frame chunk (so frame ids skipped numbers and shared the last id instead of `1, 2, 3...` per frame), and terminal frames (`[DONE]`, `message_stop`, encoder final frames) bypassed id/journal numbering entirely, and connect-time `StreamError` was forced to 502 `api_error` (see #776).
**Fix:** Ported Python's stream journal pipeline in `app.rs` from `wiwi/server/app.py`: replay branch on `stream_journal_enabled && !replay_id.is_empty() && replay_after >= 0` (`Last-Event-ID` Python `int()`-tolerant parse, invalid → 0, negative rejected) with `replay_state` owner check (owner match, legacy ownerless without in-process intent open, master↔master; foreign owner falls through to fresh dispatch with a new journal id per `app.py:2703,2807-2812` — not 403/404), serving frames after cursor verbatim then tailing open journals via `tail_reader`/`read_next_async` every 50ms with `: keep-alive` comments, deadline `stream_journal_ttl_s`, truncation/expiry handling, `tracer.close(..., wiwi.replayed=true)` and `x-wiwi-stream-replay` header (`app.py` exact headers). Live path opens journal (`x-wiwi-stream-id` adoption on owner-matching miss per `app.py:2807-2812` else `ctx.request_id`), `_persist_journal_owner` durable owner gate before data (`_drop_journal` + `journal_disabled=true` on persist failure so no ownerless tenant data is ever written), `journal.append` per frame with frame-level `_inject_id(chunk, first_id) -> (bytes, last_id)` numbering including terminal frames (`_chunks` counting non-empty `_emit` calls like Python), `_abandon_journal` on connect failure, and `journal.finish(seq)` + `release` before spend/persist/span-close on teardown. Regression: 5 tests in `tests/stream_journal_parity.rs` (replay after cursor without upstream call, foreign-key fall-through, connect error classification, journal-enabled non-stream, tracing E2E) plus existing `pipeline_parity`/`route_parity`/`cache_wiring` suites — all pass.

---

### 776. Stream connect errors hardcoded 502 `api_error`, `Retry-After` echoed raw floats, and error responses used random request ids instead of middleware `request.state.request_id`

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/app.rs`
**Trigger:** Three Python-`app.py` divergences in Rust error response construction: (1) Python `_chat_like` stream open failure (`app.py:3025-3055`) renders `_err(e.status, e.etype, e.message, ...)` with `Retry-After` `int(max(1.0, e.retry_after))` (so a pre-stream 401/429/529 keeps its status, error type and retry window). Rust `start_stream` hardcoded `APIError::new(502, "api_error", ...)` for any `StreamError` before first item. (2) Python `enforce_rate_limit` 429 `Retry-After` uses integer seconds; Rust echoed raw `retry_after` Display. (3) Python `_err` (`app.py:2286-2308`) uses `request.state.request_id` (the middleware's 16-hex `rid`) for both `x-wiwi-request-id` header and Anthropic error body `request_id`. Rust `APIError::into_response` and `render_error` minted a brand-new random uuid, and inner `(Err(e), _)` / 429 paths set `ctx.request_id` or random headers inconsistent with `pipeline_middleware` (which skips adding `x-wiwi-request-id` when a header already exists, so responses carried two different ids between body and middleware expectations).
**Fix:** In `app.rs`, `start_stream` connect-time `StreamError` now renders with `e.status`, `e.etype` (via `stream_error_type` fallback), and `Retry-After` `int(max(1.0, r))` after `_abandon_journal`; outer `run_chat_like` computes `middleware_rid` from the middleware-seeded `x-wiwi-request-id` request header and renders every `Err(APIError)` via `render(&e, &middleware_rid)` with `x-wiwi-request-id: middleware_rid`, `Retry-After` integer formatting on 429 and upstream retryable errors, and `x-wiwi-trace-id` when tracing is active. Non-stream 429 and `(Err(e), _)` branches use the same helper. Regression: `stream_connect_error_preserves_classified_status_instead_of_502` and `pipeline_parity`/`route_parity` tests pass.

---

### 777. Rust gateway streaming pump never attempted on-demand OAuth refresh on a 401 connect response

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-core/src/gateway.rs`
**Trigger:** Python `wiwi/core/gateway.py:2126-2206` (`_pump_once`, AUDIT #91) on an initial HTTP 401 calls the gateway's on-demand refresh hook (`_refresh_for_401`), and if a fresh credential is obtained rebuilds headers from the live key, retries `client.send` stream connect once, records the initial `http_401` and retry `http_<status>`/`ok_after_refresh` attempt outcomes (reusing the same attempt span on rebuilt retry headers, whose `propagation_headers` derive from the span). Rust `pump_once` returned the initial 401 immediately without invoking the refresh hook — so an expired single-use Legacy/Hermes access token recovered for non-streaming requests failed outright on streaming requests.
**Fix:** Implemented on-demand 401 refresh + single stream-connect retry inside `pump_once` (initial and retry paths both handle body-read/transport errors per Python `aread()`), recording `http_401` then `http_<retry_status>` on failure or `ok_after_refresh` success status, rebuilding headers from live key + same attempt span `traceparent` (verified by `pump_401_refresh_records_both_attempts_and_ok_after_refresh` and `telemetry_stream_401_refresh_reuses_one_attempt_span_with_ok_after_refresh`).

---

### 778. Rust gateway stream pump dropped cooldown/health accounting, grace-drain billing usage, read-error causes and queue backpressure

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-core/src/gateway.rs`
**Trigger:** Audit of `gateway.py` stream pump branches found 9 additional divergences: (a) Adapter `StreamError` delta called `_fail_stream` equivalent with `note = false` (skipping key health, deployment cooldown, proxy warn log and `stream_failed_keys`) whereas Python passes `note=True` by default (`gateway.py:2235-2237`); only loop-detection failures use `note=False`. (b) After client disconnect (`client_gone` grace drain), Rust `continue`d on every line before parsing it, discarding the final usage frames that Python explicitly parses and prices for billing (`gateway.py:2359-2376`); failed pumps also weren't aborted after the 1s teardown grace (`gateway.py:2514` cancel). (c) HTTP 200 EOF before any line didn't record the `"no_output"` attempt (`gateway.py:2390-2400`). (d) Mid-stream watchdog always emitted `"idle >{budget}s between chunks"` even before any content, where Python emits `"upstream produced no output within {budget}s"` until first content. (e) Transport read errors lost exception-type attempt notes (`error:ReadError`/`error:ReadTimeout` pre-`started`, `gateway.py:2442-2488`) and mid-stream `_transport_message` kind (`timeout` vs `connection`). (f) `.text().await.unwrap_or_default()` on non-200 responses in both `_call_once` and `_pump_once` (and refresh retries) swallowed truncated-body transport errors into empty-body HTTP status errors instead of retryable `502 api_connection_error`/`504` timeout with `ReadError`/`ReadTimeout` notes (`gateway.py:770-777`). (g) Adapter encode failures didn't record an `encode_error` attempt (`gateway.py:1967-1975`), and a pump panicking/exiting before `ready` dropped the oneshot sender, which `spawn_pump` treated as a ready `PumpHandle` (routing traffic to a dead pump instead of retryable 502 failover). (h) `put_content_frame` used `try_send` dropping content deltas on momentarily full channel instead of Python's bounded 5s `queue.put` fallback after `put_nowait` (`gateway.py:2053-2065`). (i) Pre-connect failed pump attempts were missing from `ctx.attempts`, undercounting attempt numbers and losing failed attempt records.
**Fix:** All nine fixed in `gateway.rs` (plus `AttemptSpanGuard` RAII for `inflight` decrement, span close and `release_slot` on error/unwind/abort, `ReadyGuard` fallback send, `PumpSpan::Inherit` span sharing for `complete_via_stream`, failed-pump attempt snapshots folded back into `ctx.attempts`, and 1s teardown abort of failed pumps). Regression: 9 new tests in `gateway.rs` covering non-200 truncated body, 200 empty EOF `no_output`, 401 refresh attempts, stream failover attempt merge, grace-drain usage billing, `StreamError` `failed_key` note, and span propagation; `wiwi-core` 38 lib tests and clippy `--all-targets -D warnings` pass.

---

### 779. Retry backoff probe ignored RPM/TPM window saturation because `Deployment.admissible_at` was missing

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-router/src/deployment.rs`, `wiwi-rust/crates/wiwi-router/src/retries.rs`
**Trigger:** Python `wiwi/router/router.py:548-571` defines `Deployment.admissible_at(now, est_tokens=0)` — a strictly NON-mutating counterpart of `rate_limited`/`available_at` that computes window occupancy as of future time `now` without pruning live events — and `execute_with_retries` calls `_pickable_within(deps, delay, ctx.est_tokens)` (`router.py:1914-1916`, `:1973-1981`) checking `d.admissible_at(time.monotonic() + delay, est_tokens)` so a backoff sleep is skipped when every deployment would still be rate-limited at wake-up (AUDIT #628). Rust `Deployment` only had `available_at` and `retries.rs` `pickable_within` only checked cooldown/`available_at`, ignoring both future-window RPM/TPM counts and `est_tokens`.
**Fix:** Ported non-mutating `Deployment::admissible_at(&self, now: f64, est_tokens: i64) -> bool` (checks `available_at(now)`, sums `ts >= now - WINDOW_S` event tokens for tpm `max(0, est_tokens)` and `+1` per event for rpm under shared lock without pruning or creating windows) and wired `pickable_within` to use `admissible_at(at, est_tokens)` with `ctx.est_tokens` at the retry sleep decision. Regression: `admissible_at_is_non_mutating_and_checks_future_windows` and `pickable_within_consults_rpm_and_tpm_admissibility` — `wiwi-router` 48 tests pass.

---

### 780. Anthropic adapter diverged on extra-block JSON formatting, empty cache_control, redacted_thinking, drop_params and stream type fallback

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-providers/src/anthropic_adapter.rs`
**Trigger:** Seven divergences confirmed by reading `anthropic_adapter.py` raw and probing with Python: (1) `flatten_extra_blocks` used compact `serde_json::to_string` instead of Python `json.dumps` (`", "`/`": "`, `ensure_ascii=True`, CPython float repr), so a `tool_result` comparing `content` text against flattened extra blocks failed equality and emitted a duplicate text block alongside the native blocks; unpaired hosted tool-result fallback also used compact JSON instead of Python `json.dumps(..., ensure_ascii=False)`. (2) Empty `{}` `cache_control` treated as present (`Option::is_some`) on system/text/image/document/tool_use/tool_result blocks, `system_blocks_or_text` and breakpoint counting/existing-marker checks, where Python truthiness (`if block.get("cache_control"):`) treats `{}` as falsy (tool-definition `cache_control` intentionally keeps `is not None` per `anthropic_adapter.py:746,770`). (3) Replay rewrote `ToolUsePart.block_type` `tool_use` to `"server_tool_use"` for builtin-named tools where Python replays `p.block_type` verbatim, and `ToolResultPart` out-of-family `block_type` wasn't degraded to `"tool_result"` per `__post_init__`. (4) `redacted_thinking` `data: ""` skipped on replay (Python replays `is not None` including `""`), decode non-string/missing `data` gave `None` instead of `""`, and stream `redacted_thinking` missing vs explicit-null `data` conflated. (5) `drop_params` used `!py_truthy` with `.unwrap_or` so explicit `null`/`0`/`""` mapped to dropping extras instead of Python `not deployment_params.get("drop_params", True)` forwarding them. (6) `prompt_cache_min_tokens` accepted whole floats (`2048.0`) via `coerce_int` where Python `isinstance(min_tokens, int)` falls back to 1024, and `_prefix_token_estimate` used character count instead of UTF-8 byte length of serialized schema. (7) Stream `etype` fell back to SSE event name on explicit non-string `"type"` (`"type": null`) instead of only when key is missing (`payload.get("type", event)`).
**Fix:** All seven fixed in `anthropic_adapter.rs` (`py_json_dumps_slice` stdlib separators + `ensure_ascii` + CPython float/surrogate formatting; `truthy_cc` non-empty map check; verbatim `block_type` replay + result degrade rule; `Option`/`Value` null-preserving `data` handling; `.map(py_truthy).unwrap_or(true)` for `drop_params`; strict integer-only `min_tokens` and `.len()` byte length estimate; only `get("type")` missing-key fallback to SSE `event`). Regression: 9 new unit tests — `anthropic` 25 tests, full `wiwi-providers` lib 197 tests and `clippy --all-targets -D warnings` pass.

---

### 781. Gemini adapter diverged on falsy fields, empty tool-name fallback, functionCall args truthiness and empty usageMetadata

**Severity:** 🟠 High · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-providers/src/gemini_adapter.rs`
**Trigger:** Seven divergences verified against `gemini_adapter.py`: (1) `file_id: Some("")` on `ImagePart`/`DocumentPart` treated as present (`if p.file_id:` in Python is falsy for `""` and falls back to `b64`/`url` — Rust dropped the media part). (2) Empty `name`/`context` `""` on `DocumentPart` triggered a spurious drop warning instead of Python `if p.name or p.context:`. (3) `functionResponse.name` only fell back to `id.removeprefix("call_")` when tool id absent from map, not when mapped tool name was `""` (`tool_names.get(id) or ...` in Python). (4) `disable_parallel_tool_use: false` emitted a drop warning (Python warns only when truthy). (5) Stream `functionCall` with falsy non-dict `args` (`null`/`false`/`0`/`""`/`[]`) serialized as `"null"`/`"0"` etc. in `ToolCallArgsDelta` instead of Python `orjson.dumps(fc.get("args") or {})` → `"{}"`. (6) Empty `usageMetadata: {}` (falsy dict in Python `if u:` / `elif u ...`) emitted a spurious zero `UsageFinal` and prematurely closed a parts-less stream frame, whereas Python continues; non-block parts-carrying frames with non-empty usage still emit usage, and prompt-block handling keeps `isinstance(u, dict)` per Python. (7) Stream error `code` read via `as_u64` rejected negative codes where `as_i64` matches Python.
**Fix:** All seven fixed in `gemini_adapter.rs` with non-empty truthiness helpers and `Value` object emptiness checks. Regression: 7 new unit tests — `gemini` 19 tests and full `wiwi-providers` lib tests pass, clippy clean.

---

### 782. Rust `partial_json` healing omitted `heal_stats`/`reset_heal_stats` diagnostic counters

**Severity:** 🟡 Medium · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-streaming/src/partial_json.rs`
**Trigger:** Python `wiwi/streaming/partial_json.py` tracks process-wide `_HEAL_COUNTS` via `_record_heal(categories: set[str])` (a `Counter` updated by a SET, so each distinct heal category in one repair pass increments by 1 regardless of how many times that category occurred in the input, and `_heal_json_text` records once on either `_HealOverflow` or normal completion; `_repair_truncated_json` also records `bom` via `elif cats` when healing wasn't needed). Rust performed identical healing repairs but had no counters and no `heal_stats()`/`reset_heal_stats()` functions, so the repair-healer diagnostics API didn't exist.
**Fix:** Added `HEAL_COUNTS` (`LazyLock<Mutex<BTreeMap<String, i64>>>`), `record_heal` (set-deduped +1 per distinct category), public `heal_stats()` and `reset_heal_stats()` (auto-exported via `pub use partial_json::*`), and threaded a private `BTreeSet<String>` category accumulator through `heal_json_text_with_limit`, `consume_single_quoted` and `repair_truncated_json_with_cats` (public signatures unchanged; overflow path records once on each early return and once on normal completion; `"bom"` recorded on both heal and non-heal `elif cats` paths) without altering any emitted healing text. Regression: 2 unit tests guarded by a test mutex plus a 14-input differential comparison against Python `repair_to_object` + `heal_stats()` (all 14 exact category maps matched, including dedup `{comma: 1}` for two commas, `bom` only, and `bom+comma`); `wiwi-streaming` 138 lib tests and `clippy --all-targets -D warnings` pass.

---

### 783. Rust admin audit writes lacked `audit_admin`'s structured `admin_action` log line and safe extra fields, and mismatched 3 diff payloads

**Severity:** 🟡 Medium · **Status:** fixed
**Files:** `wiwi-rust/crates/wiwi-server/src/observability.rs` (new), `wiwi-rust/crates/wiwi-server/src/lib.rs`, `wiwi-rust/crates/wiwi-server/src/routers/admin.rs`, `wiwi-rust/crates/wiwi-server/src/routers/oauth.rs`
**Trigger:** Python `audit_admin` (`wiwi/server/observability.py`) does two things: `state.logs.log_audit(..., diff=payload)` (full diff map persisted) and a structured `admin_action` log line (`wiwi.admin` logger) with `actor`, `action`, `target`, `diff_keys=sorted(str(k) for k in payload)` (key names only — NEVER values, which can contain account emails) plus explicit safe `**fields` kwargs from each handler (`provider`, `label`, `weight`, `latency_ms`, `changed`, `include_secrets`, `duration_ms`, etc.). Rust `audit()` only wrote `log_audit`, omitting the `admin_action` log line and omitting all extra kwargs on 27 of the 38 Python call sites. Also three diff payloads diverged: `pricing.update` put `"provider"` in `diff` even for unscoped updates instead of only when scope non-empty; unscoped `pricing.delete` diff handling differed from Python `diff=None`; `hermes_oauth.disconnect` stored `key_label` and `disconnected` inside the DB `diff` where Python passes `diff=None` and puts them in the log `extra` fields (`key_label` null when empty, `disconnected` = removed count).
**Fix:** Created `observability.rs` (`request_fields` with char-sliced path, `elapsed_ms` with half-even rounding, and `audit_admin` writing `log_audit` with `diff` object/`{}` for None and emitting `tracing::info!(target: "wiwi.admin", event = "admin_action", ...)` with sorted `diff_keys` and safe `extra` JSON). Both `admin.rs` and `oauth.rs` `audit` wrappers delegate to it and an `audit_extra` helper passes exact Python `extra` kwargs on all 38 sites (including `duration_ms`/`include_secrets`/`include_bodies` on backup export, `sections`/`duration_ms` on import, model/group/provider/weight fields, `pricing` fields with nullable `provider` in extra only, and OAuth `provider`/`flow`/`key_label`/`disconnected`). Fixed the 3 diff payload mismatches. Regression: `admin_rest_parity` (8), `auth_router_parity` (4), `route_parity` (7) and `wiwi-server` lib tests pass.

---

## Archive index (fixed, newest first)

## ✅ Fixed — a typed-wrong response id, and the pool's only key charged for a deployment fault (2026-12-14)

**Section status:** fixed — #626/#627/#628 (round 217), #629 (round 218).

### 626. A non-string `previous_response_id` was bound straight into the store's SELECT and escaped as a 500

**Severity:** 🟡 Medium · **Status: fixed** — round 217 (`tests/test_fix_round217.py`)
**Files:** `wiwi/server/app.py` (`_chat_like`, the stored-Responses lookup), `wiwi/server/response_store.py` (`ResponseStore.get`)

**Trigger:** `POST /v1/responses` with `"previous_response_id": {"a": 1}` — any
truthy list or object. Found by mutating every node of a valid body on each
inbound route, streaming and non-streaming; this was the only escaped
exception in about 10,000 requests.

**Consequence:** the surface tested the field for truthiness only and handed
the raw value to `ResponseStore.get`, so the driver refused the bind
(`sqlite3.ProgrammingError: type 'list' is not supported`) and the caller got a
500. A number bound cleanly, was looked up as though it named a response, and
answered 404.

**Fix:** the surface tests the field for presence (`is not None`) rather than
truthiness and rejects a non-string with a dialect-correct 400
(`'previous_response_id' must be a string`) after authentication and before
the lookup — so falsy non-strings (`0`, `false`, `[]`, `{}`) are 400s too,
while an explicit `null` stays absent. `ResponseStore.get` answers `None` for a
non-string, so the store never depends on that gate. A well-typed unknown id —
including the empty string — is still looked up and a 404.

### 627. `any_error` cooled the pool's only key on a deployment fault, so one transient 5xx removed the credential for every model on the account

**Severity:** 🟠 High · **Status: fixed** — round 217 (`tests/test_fix_round217.py`)
**Files:** `wiwi/router/router.py` (`ProviderAccount.on_result`,
`_has_live_sibling`, `execute_with_retries`), `wiwi/config.py` (the
`failover_mode` and `num_retries: 0` notes), `wiwi/core/context.py`
(`RequestContext.stream_failed_keys`), `wiwi/core/gateway.py`
(`_attempt_resume`, `_note_stream_failure`), `docs/CONFIG.md`

**Trigger:** the default `failover_mode: any_error` with a provider that has
one live key — the most common shape. One upstream `500`/`502`, or a stream
dying mid-flight (the pump charges the pool through the same `on_result`).

**Consequence:** reproduced end-to-end against the real app:

- The request that hit the blip was not retried, although `num_retries` is 2.
  The key was cooling, so the provider read `unhealthy`, the deployment was
  filtered out, and the next attempt had nothing to pick. In `standard` mode
  the same 500 is absorbed by the retry and the caller gets a 200.
- For the cooling window (`min(retry_after or 5, 30)` s) every deployment
  sharing the key answered `503 no healthy deployment`: one 502 on `model-a`
  failed `model-b` and `model-c` immediately.
- An upstream status with no classifier of its own (404, 413, 422) is rendered
  `WiwiError(502, "api_error")`, so it cooled the only key the same way.
- The "all keys cooling, wait for a key to recover" branch of the retry loop
  was unreachable in the state it names: all-keys-cooling makes the provider
  `unhealthy`, and `pick_deployment` drops the deployment before `pick_key`
  can report it.

**Fix:** the cooling exists to move the next pick to another key. When the
failed key has no live sibling, a deployment fault
(`deployment_scoped_failure`: 408/5xx/529) is not charged to the key at all —
`Deployment.record_fail` owns it, exactly as `standard` charges it. A
credential or quota signal still cools the only key, because every model on it
would fail the same way; `test_single_key_429_cools_and_stops` and #469 are
unchanged.

The trade, measured on one provider with one key and the shipped
`num_retries: 2` / `allowed_fails: 3` / `cooldown_time: 30`:

| Upstream | Before | After |
|---|---|---|
| one blip, then healthy | `502` after 1 attempt; every model on the account `503` for ~5 s | `200` after the retry; nothing cooled |
| every attempt fails | `502` in 0.6 s after 1 attempt; key cooled ~5 s, every model `503` | `502` in 1.7 s after 3 attempts; *this* deployment cooled 30 s, the account's other models up |
| every attempt fails, `Retry-After: 7` | `502` in 5.1 s after 1 attempt | `502` in 10.2 s after 3 attempts (each wait capped at 5 s) |

A request whose every attempt fails now reaches `allowed_fails` on its own,
which is the behaviour `standard` always had. To shorten that outage, lower
`cooldown_time`; to fail faster, lower `num_retries`.

`num_retries: 0` needed one rule to keep #597's wording — "no deployment is
contacted twice on the same key". The clamp's extra attempt is now dropped
when the only pick is a key that already failed this request. Until now the
sole key's cooling enforced that in `any_error`, and nothing did in
`standard` (measured: two upstream hits).

The stream-resume path leaned on the same cooling. A mid-stream resume skipped
the deployment that dropped the stream only because the drop had cooled its
key; with the only key no longer cooled, `fallbacks: {m: [m]}` ("the same
model on another account") made the dropped deployment the *first* resume
candidate, and the resume went straight back to it — measured: three attempts
on the key that had just dropped, the other account never reached. A resume
now skips any deployment that holds no key that has not already failed this
stream (`RequestContext.stream_failed_keys`, one set shared by every resume of
the stream). A credential that failed the initial connect before any content
is recorded there as well (`execute_with_retries`), and a resume whose connect
fails records its key and feeds `on_result_locked` with the configured
`failover_mode`/`key_max_consecutive_fails`. Where a sibling key is live the
deployment is still a candidate — on that key, never the dropped one — so a
multi-key account resumes exactly as before.

### 628. The retry backoff slept even when nothing could be picked when it ended, holding a refusal for the 5 s cap

**Severity:** 🟡 Medium · **Status: fixed** — round 217 (`tests/test_fix_round217.py`)
**Files:** `wiwi/router/router.py` (`_pickable_within`, `ProviderKey.available_at`,
`ProviderAccount.healthy_at`, `Deployment.available_at`)

**Trigger:** every key cooling past the backoff — a `401`, or a quota `429`
carrying `Retry-After: 7` or longer, on a single-key provider.

**Consequence:** with no fresh deployment the loop slept
`Backoff.delay(attempt, retry_after)`, capped at 5 s, and then found nothing to
pick. Measured: `401` + `Retry-After: 7` answered in 5.1 s and `429` +
`Retry-After: 30` in 5.3 s. The sleep only delayed the error the request
already had.

**Fix:** the sleep is taken only when a deployment can be picked when it would
end (`_pickable_within`, built on the new `available_at`). A short window is
still waited out: `429` + `Retry-After: 1` is retried and succeeds.

### 629. Typed-wrong passthrough scalars rode to the upstream verbatim, and the output-token cap had no range

**Severity:** 🟡 Low · **Status: fixed** — round 218 (`tests/test_fix_round218.py`)
**Files:** `wiwi/ir/translation.py` (`drop_malformed`, the `wire_*` predicates,
`check_output_cap` / `wire_output_cap`, `MAX_OUTPUT_TOKENS`), the four codecs
in `wiwi/wire/` (`_TYPED_PASSTHROUGH` each), `UPDATE.md`

**Trigger:** the same malformed-body sweep as #626, reading the *upstream*
request instead of the client's status. A modelled sampling param is coerced
and a malformed value treated as unset (AUDIT #83), but the fields each surface
forwards without modelling escaped that and rode `Request.extras` as sent:
`user: 7`, `frequency_penalty: "zzqx"`, `logit_bias: "x"`, `store: "zzqx"`,
`metadata: 5` on Chat/Completions, `store`/`truncation`/`metadata` on
Responses, `metadata`/`service_tier` on Messages. Measured: 40 mutated bodies
across the four request routes — 23 of the 1,245 Chat bodies — carried such a
value upstream under a 200.

**Consequence:** the provider either 400'd naming a field the caller could
not connect to its own request, or a lenient OpenAI-compatible server ignored
it silently. `max_tokens: 10**18` (and `max_output_tokens`, the
`max_completion_tokens` alias) was forwarded the same way — the cap was an
integer with no range at all — and a negative one too.

**Fix:** one helper. Each codec declares, in `_TYPED_PASSTHROUGH`, the
passthrough fields it knows and the type its wire defines; `drop_malformed`
removes a value that fails its predicate, so it is treated as unset like any
modelled param. A well-typed value is carried exactly as before, and a key with
no entry is not touched. The same sweep now forwards no typed-wrong value on
any route, with the one deliberate exception below.

The types come from the providers' own request definitions (openai-python
`completion_create_params` / `response_create_params`, anthropic-sdk-python
`beta/message_create_params`), not from memory. Three remembered types were
wrong, and each would have dropped a legitimate value silently:

- `logprobs` is an integer 0–5 on the legacy Completions API and a boolean on
  Chat — the two surfaces cannot share a table.
- Anthropic's `fallbacks` takes a list of request objects *or* the literal
  `"default"`; `container` an id *or* a parameters object.
- Chat's `prediction.content` is a string *or* an array of text parts.

`tests/test_fix_round218.py` therefore pins every table entry against a real
value for that field.

What a table may hold: only fields whose *absent* form is the wire's
documented default, which is what a malformed value falls back to. A cap
(`max_tool_calls`) or an output selector (`include`) is deliberately in no
table — dropping it silently changes what the caller gets. Structured params
are typed at their outer shape only, so the four swept bodies that mutate a
field *inside* `prediction` are still forwarded.

The Anthropic codec notes its unmodelled params on the carried set *before* the
drop, so a known param with a bad value is not misreported as an unheard-of one.

The output-token cap is the one place a bad value is refused rather than
dropped: dropping a cap silently uncaps the completion. `0` through
`MAX_OUTPUT_TOKENS` (2³¹−1, the lowest common denominator across providers)
passes; negative or larger is a 400 naming the field, on every surface. `0`
stays a real cap (UPDATE.md Round 198).

Out-of-range but well-typed numbers (a penalty outside −2…2) are still the
provider's call: the gateway does not invent range limits the wire does not
define.

## ✅ Fixed — Playground minted a fresh API key on every login and exposed it (2026-11-24)

**Section status:** fixed — #606 (round 212).

### 606. `/auth/login` and `/auth/signup` minted a new playground key per call, returned its plaintext, and kept up to five live keys per user

**Severity:** 🟡 Medium · **Status: fixed** — round 212 (`tests/test_fix_round212.py`)
**Where:** `wiwi/server/app.py` — `_mint_playground_key` was called from `/auth/signup`, both `/auth/login` branches, and `/auth/playground-key`; `_MAX_PLAYGROUND_KEYS_PER_USER = 5`.

**Trigger:** sign in twice. Each login minted a fresh virtual key (`alias="playground"`), put its plaintext in the response body as `playground_key`, and cached it for the wrapper. The cap counted only *live* keys, so one account could hold five playground credentials and every login rotated one out.

**Consequence:** the owner's key list filled with unused `playground` entries, and a live plaintext credential travelled in every login/signup response — for a value no client read: the SPA posts to `/v1/playground/completions`, which authenticates the session cookie and injects the key server-side.

**Fix:** login and signup mint nothing and return no `playground_key`. `_playground_bearer` (also behind `/auth/playground-key`) reuses the cached live key and mints only when none is usable; the per-owner cap is one, so a re-mint (TTL expiry, revoke, restart) retires the previous live row instead of adding a rival. `web/src/api/client.ts` drops the now-unused response field.

## ✅ Fixed — a response written between sweeps could outlive its TTL forever (2026-11-19)

**Section status:** fixed — #605 (round 209).

### 605. The activity-gated Responses sweeper cleared its dirty flag before the just-written row's TTL elapsed, so the row was never swept

**Severity:** 🟡 Medium · **Status: fixed** — round 209
(`tests/test_fix_round209.py::test_response_sweep_forever_ticks_are_silent_while_idle`)
**Files:** `wiwi/server/response_store.py` (`_pending`, `sweep`, `put`).

**Trigger:** put a row, let one sweep tick run before that row's TTL elapses,
then leave the store idle. The row is hidden by the read-path TTL check but is
never deleted — the table grows without bound (and on a scale-to-zero database
the next non-idle query pays for the scan).

**Consequence:** #604 replaced the unconditional pass with a boolean `_dirty`
flag: `put` set it, a successful sweep cleared it. A boolean cannot represent
"written but not yet expired": the tick that fires before the TTL is due sees
`_dirty=True`, issues, clears it, and no later tick has any reason to run. The
round-209 idle-marker test failed intermittently (~3/5) with
`assert n == 0, "a put must re-arm the sweeper"`.

**Fix:** `_pending` is now a deque of wall-clock write timestamps, oldest
first, and `_next_maintenance` records the next forced pass. `sweep` runs only
when `now >= _next_maintenance` or the oldest pending write plus the current
TTL has elapsed; it then deletes rows older than `now - ttl`, drops the
satisfied timestamps, and re-arms one pass per TTL. Idle stores still issue no
SQL (#604), and every row is guaranteed to cross a due boundary after its TTL.

## ✅ Fixed — idle background sweepers kept a serverless database awake (2026-11-19)

**Section status:** fixed — #604 (round 209).

### 604. Unconditional periodic SQL from the Responses sweeper and the retention sweep prevented Neon scale-to-zero — an idle gateway billed 24/7 compute

**Severity:** 🟡 Medium · **Status: fixed** — round 209
(`tests/test_fix_round209.py`)
**Files:** `wiwi/server/response_store.py` (`sweep`, `put`),
`wiwi/logging_core/retention.py` (`_run`, `sweep`, `_sweep_lock`),
`wiwi/logging_core/db_sink.py` (`dirty` flag),
`wiwi/config.py` + `wiwi/server/app.py`
(`response_store_sweep_interval_s`).

**Trigger:** point `DATABASE_URL` at a scale-to-zero Postgres (Neon) and serve
no traffic. Neon suspends compute only after ~5 min with zero connections and
zero queries; `ResponseStore.sweep_forever` issued
`DELETE FROM stored_responses` every 300 s **even on an empty table**, so the
suspend timer reset before it ever elapsed (~720 compute-hours/month for an
idle gateway). `LogRetention` added an hourly lock INSERT/DELETE plus four
prune/cap queries even when nothing had been written since the last pass.

**Fix:** both sweepers are activity-gated. `ResponseStore` tracks a dirty flag
(set by `put`, cleared only by a successful sweep; true at startup so a
restart still drains inherited rows) and an idle tick issues no SQL at all.
`DBSink` carries the same flag for the log tables (set by
`write_requests`/`write_audit`), and `LogRetention.sweep` skips the whole pass
— lock included — when the sink is clean; every 24th tick is forced anyway so
a sibling's out-of-band writes on a shared database are still pruned. The
responses cadence is now `response_store_sweep_interval_s` (default 300,
`0` disables the loop; expiry stays enforced on read). Also fixed en route:
`_sweep_lock` ignored `acquire_sweep_lock()`'s boolean, so a process that
LOST the lock still ran the prune (the #354 double-count it exists to stop)
and released the winner's row; it now yields False without touching the
sibling's lock.

## ✅ Fixed — a spent free allowance errored the caller instead of wrapping (2026-11-16)

**Section status:** fixed — #600 (round 207).

### 600. An entitlement refusal spent the retry budget re-asking the same exhausted upstream, and the reset window was never read

**Severity:** 🟠 High · **Status: fixed** — round 207
(`tests/test_fix_round207.py`)
**Files:** `wiwi/router/router.py` (`execute_with_retries`,
`entitlement_refusal`), `wiwi/providers/base.py`
(`error_from_provider_status`, `_extract_retry_window`).

Two defects on the path a caller walks into when OpenCode's free allowance
runs out — the `429 FreeUsageLimitError` that round 183 already *classified*
correctly (AUDIT #556). The classification was never the problem; what the
refusal did to the request afterwards was.

**1. The refusal was treated as a transient fault.** The refusal is an
entitlement refusal: 402 `permission_error`, `status_for_key_pool` reports
`None`, so neither the credential nor the deployment is cooled — the
allowance resets on its own schedule, not by our cooldown. But the retry loop
does not distinguish "this will fail again in a second" from "this account has
no allowance left": `pick_deployment`'s relaxed pass
(`router.py:894-897`) re-picks the excluded deployment when nothing fresh is
left, so the exhausted upstream was asked **three** times (the whole
`num_retries` budget) and two backoff sleeps were paid before the fallback
group was even entered. With no fallback group configured the caller got the
upstream's billing state as its answer.

**Trigger** (reproduced end-to-end, one Zen deployment + one fallback group,
`num_retries: 2`): the exhausted deployment is hit **3** times, the fallback
group serves the request **1.9 s** later, and the client's own answer
depends on a YAML table the admin API cannot set.

**2. The reset window was never read.** The upstream states it in the BODY —
`{"type":"error","error":{"type":"FreeUsageLimitError","message":"…",
"retryAfterMs":32217000}}` (~9 h, measured) — and sends **no** `Retry-After`
header. `core/gateway._parse_retry_after` only ever read the header, so
`WiwiError.retry_after` stayed `None`: the caller was told its allowance was
spent with no idea when to come back, and the proxy log could not name the
window either.

**Fix:** an entitlement refusal (`permission_error` — the credential was
accepted; the *allowance*, the *model* or the *address* was refused) now ends
the retry loop for the group instead of re-asking the same upstream: the
request leaves the group and the fallback queue takes over, which is where
the operator's backup provider lives. A *credential* refusal
(`authentication_error`) is deliberately untouched — that one still fails over
to the next **key** of the same deployment (AUDIT #597), because a key can be
bad while the account is fine. The window is read out of the body
(`retryAfterMs` in ms, `retryAfter`/`retry_after` in s) by
`error_from_provider_status`, so the client gets a `Retry-After` header and
the proxy log names the window.

## ✅ Fixed — two typed-wrong values rode the wire codecs past their guards (2026-11-12)

**Section status:** fixed — #598, #599 (round 206).

### 598. The Anthropic codec's builtin-tool paths forwarded a truthy non-string name into Tool.name

**Severity:** 🟠 High · **Status: fixed** — round 206
(`tests/test_fix_round206.py`)
**Files:** `wiwi/wire/anthropic_messages.py` (the two builtin arms of
decode_request's tool loop), consumer `wiwi/providers/anthropic_adapter.py`
(_prefix_token_estimate, the tools render).

The function-tool arm of the same loop coerces its name with an isinstance
guard, and the Responses codec guards the identical builtin hazard with
_str_or_empty — but the two builtin arms read `t.get("name") or <fallback>`,
which defaults only a MISSING or falsy key. A truthy non-string name rode into
Tool.name (typed str, no __post_init__):

```
{"type": "web_search_20250305", "name": ["evil"]}  -> Tool.name == ["evil"]
{"type": "web_search_20250305", "name": 5}         -> Tool.name == 5
```

**Trigger (reproduced):** _prefix_token_estimate raised
`TypeError: object of type 'int' has no len()` inside encode_request — a
500 blaming a healthy upstream — and for a list/dict name the adapter re-emitted
the junk verbatim as `{"type": "web_search_20250305", "name": ["evil"]}`, an
upstream 400 naming no field the caller sent (the #186 class).

**Fix:** both builtin arms route the name through the existing
wire.openai_chat._str_or_empty before the or-fallback, exactly as the Responses
codec's unknown-builtin path already does. Junk degrades to the canonical name /
raw wire type; well-formed names round-trip unchanged.

### 599. The Responses codec's input_audio arm built a mime from an unguarded format

**Severity:** 🟡 Medium · **Status: fixed** — round 206
(`tests/test_fix_round206.py`)
**Files:** `wiwi/wire/openai_responses.py` (decode_request, input_audio arm).

`f"audio/{ia.get('format') or 'wav'}"` forwarded a truthy non-string format
(5, a list) as `audio/5` on AudioPart.mime and rode it upstream. The Chat
twin of the same arm (openai_chat.py, input_audio) guards the field with
isinstance(fmt, str); the Responses twin did not.

**Fix:** mirror the Chat arm — coerce to wav unless the format is a non-empty
string.

## ✅ Fixed — the retry loop gave up on a deployment after one credential hit its quota (2026-11-09)

**Section status:** fixed — #597 (round 205).

### 597. A per-key 429 ended the deployment for the whole request, so `num_retries: 0` returned a 429 for a key the pool still had

**Severity:** 🟠 High.
**Status: fixed** — round 205. Test: `tests/test_fix_round205.py`.

`wiwi/router/router.py:1724` (pre-fix) treated **every** `WiwiError` the same
way: the first thing the `except` arm did was

```python
tried_dep_ids.add(id(dep))
```

which excludes the deployment from the rest of this request. That is right for a
`5xx` and for an auth refusal, and it was right for every `429` before AUDIT
#469. #469 changed the accounting so that a `429` **with** a `Retry-After`
cools only the *key* (`ProviderAccount.on_result`, `router.py:289`) and leaves
the deployment healthy — but the retry loop still blacklisted the deployment.
The two fixes therefore cancelled each other out for the most common shape of a
rate limit: an upstream that names a window per credential.

**Trigger** (reproduced end-to-end, two-key pool, one deployment, `m` → `gpt`):

1. `k1` answers `429` with `Retry-After: 5` (quota). The key is cooled, the
   deployment stays `available`.
2. The loop's `fresh` test (`router.py:1796`) asks for a deployment that is
   available **and** not in `tried_dep_ids`. The only one is excluded, so
   `fresh` is `False`.
3. With `num_retries: 0` the range holds exactly one attempt and the loop ends;
   `first_error` is the `429`.

Measured: `429` to the caller, **one** upstream hit, `k2` — which works — never
contacted, and no fallback group configured anywhere can see it. The same request
against a pool whose first pick is `k2` succeeds, so the failure is pure
retry-loop bookkeeping: one spent credential is reported as a spent model.

**Fix:** a `429` that carries a positive `Retry-After` no longer adds the
deployment to `tried_dep_ids` (`router.py:1740-1741`). The key is already cooling,
so the next `pick_key` cannot choose it again — the retry lands on a sibling
credential of the same deployment, which is what the cooldown was for. A `429`
with **no** window stays deployment-scoped (it is #469's availability signal),
and a `5xx` or auth refusal still excludes the deployment, so the existing
fallback and cooldown behaviour is untouched.

**Second half — the attempt count.** Excluding a deployment was also the only
thing making `num_retries: 0` mean "never retry". With the backlist removed, a
second attempt of the *same* deployment on a *different* key is not an extra
try, it is the failover the setting is advertised to provide, so the loop now
always takes at least two attempts (`router.py:1562-1569`,
`max(num_retries + 1, 2)`). The documented meaning of `0` — "try once, never
retry" (`wiwi/config.py`, `_resilience_knobs_must_not_be_negative`) — still
holds for the deployment: no deployment is contacted twice on the same key, and
no sibling *group* is entered. The clamp is about credentials, not deployments.

## ✅ Fixed — implicit state machines: three were real but unenforced (2026-11-09)

**Section status:** fixed — #595 (round 204).

### 595. The delta-stream contract, the key lifecycle and the encoder turn state were implicit — now declared and checkable

**Severity:** 🟡 Medium (no single crash; each is a class of latent defect).
**Status: fixed** — round 204. Tests: `tests/test_fix_round204.py`.

`docs/CORE.md` and `wiwi/streaming/deltas.py` both state the streaming contract
as a binding rule — "adapters guarantee legality; encoders never defend" — and
three separate machines were implemented to it. None of them was *checkable*:

1. **`wiwi/streaming/deltas.py`** declared the ordering contract in prose only.
   A violation (an `ArgsDelta` naming a closed index, a `Finish` before
   `StreamStart`, content after `StreamEnd`) produced a subtly malformed client
   stream and **no log line said so**. `wiwi/core/gateway.py:1569` even carries
   a comment naming one such case "contract violation" and silently repairs it.
   Because nothing could be asserted, the guarantee was trusted for all 13
   provider types rather than tested.
2. **`wiwi/router/router.py` `ProviderKey.status`** — five states
   (`active|cooling|invalid|disabled|probation`) mutated from six call sites.
   Two of those states are both `status == "invalid"` and differ only by
   `cooldown_until` (timed retirement vs terminal dead credential), so reading
   a key's state meant knowing the interaction between four fields. Six sites
   (`server/app.py` ×2, `legacy/hermes/legacy_auto_refresh.py` ×3) reset the
   key by hand —

   ```python
   key.secret = secret
   key.status = "active"
   key.cooldown_until = 0.0
   ```

   — while `ProviderKey.recover(force=True)` does exactly this **plus** the
   `err_count`/`current_weight` reset that makes the revival survive the next
   non-200. That omission is precisely AUDIT #199, whose fix was applied to the
   admin path only; the five OAuth-grant paths kept the broken form.
3. **The four stream encoders** held the same conceptual state (open block,
   live tool calls, deferred prose, buffered usage) under three different
   private vocabularies — `_open_block`/`_tool_blocks`, `_item_open`/`_tools`,
   `_open_calls`/`_deferred`. ~52 lines of tests reach into those private names,
   so renaming a field broke unrelated assertions.

**Fix sketch:** `wiwi/streaming/machine.py` turns the prose contract into a
`DeltaStreamState` observer (`observe()` never raises; it returns the first
problem) plus `validate_stream()` for tests. It is wired into the live stream
loop in `server/app.py` as `_watch_delta`, which only ever emits a
`stream_contract_violation` warning — output is unchanged, so the observation
cannot break a response. The key lifecycle is declared once as `KEY_STATUSES` +
a transition table in `router.py`, gains `ProviderKey.explain()` (timed and
terminal `invalid` are now distinguishable in one line), and the five OAuth
sites route through `recover(force=True)`. All four encoders gain a uniform
`explain()` built on `streaming.machine.explain_encoder`, giving logs and tests
one stable vocabulary.

Two defects were found in the new validator itself while writing the tests and
are fixed: `validate_stream()` demanded a `StreamEnd` even for a `StreamError`
terminal (reporting every errored stream as truncated), and a repeated
`StreamStart` was reported as "after the stream began" when the stream had in
fact already ended.

- ✅ Fixed — round 206: two typed-wrong values rode the wire codecs (2026-11-12)
- ✅ Fixed — `wiwi/core/` sweep (2026-10-29)
- ✅ Fixed — round 180: the all-time timeseries bucketing (2026-10-29)
- ✅ Fixed — round 179: three latent IR defects found by reading the module against its consumers (2026-10-29)
- ✅ Fixed — round 175: a configured-but-broken Redis response cache failed silently (2026-10-29)
- ✅ Fixed — round 176: tape accounting let logprobs deltas grow the tape unbounded (2026-10-29)
- ✅ Fixed — round 170: four IR carriers the translation was inferring or dropping (2026-10-22)
- ✅ Fixed — log-table responsiveness at 375px, and the transparent overlays (2026-10-18)
- ✅ Fixed — Legacy/Legacy OAuth + backup/restore audit (2026-10-14)
- ✅ Fixed — multi-account Hermes + realtime follow-up (2026-10-13)
- ✅ Fixed — round 68: legacy model-id recovery corrupts slash-bearing groups (2026-09-16)
- ✅ Fixed — round 66: rate-limiter RPM refunds and the unbounded sweep (2026-09-16)
- ✅ Fixed — round 65: retroactive pricing keyed on a truncated model id (2026-09-16)
- ✅ Fixed — DB-layer audit (2026-09-15)
- ✅ Fixed — Legacy live version fingerprint
- ✅ Fixed — round 46
- ✅ Fixed — round 45
- ✅ Fixed — round 44
- ✅ Fixed — round 42
- ✅ Fixed — round 41
- ✅ Fixed
- ✅ Fixed — round 91 (2026-09-20)
- ✅ Fixed — round 92 (2026-09-21)
- ✅ Fixed — round 93 (2026-09-21)
- ✅ Fixed — round 93 (2026-09-21)
- ✅ Fixed — round 96 (2026-09-24)
- ✅ Fixed — combos editor UI (2026-09-24)
- ✅ Fixed — round 100 (2026-09-25)
- ✅ Fixed — round 97 (2026-09-25)
- ✅ Fixed — round 98 (2026-09-25)
- ✅ Fixed — playground workbench UI (2026-09-25)
- ✅ Fixed — round 101 (2026-09-26)
- ✅ Fixed — round 104 (2026-09-27)
- ✅ Fixed — round 106 (2026-09-28)
- ✅ Fixed — round 105 (2026-09-28)
- ✅ Fixed — round 107 (2026-09-29)
- ✅ Fixed — round 108 (2026-09-29)
- ✅ Fixed — round 109 (2026-09-29)
- ✅ Fixed — round 110 (2026-09-29)
- ✅ Fixed — round 111 (2026-09-29)
- ✅ Fixed — docs page touch targets (2026-09-30)
- ✅ Fixed — round 117 (2026-10-01)
- ✅ Fixed — round 119 (2026-10-05)
- ✅ Fixed — round 122 (2026-10-08) — container deployments
- ✅ Fixed — sweep 2026-10-06 (gateway, streaming, codecs, adapters, router, auth, server)
- ✅ Fixed — round 133 (2026-10-12): tool-call-only streams reported no TPS
- ✅ Fixed — /console/oauth redesign (2026-10-11)
- ✅ Fixed — round 129: whole-gateway backup / restore (2026-10-11)
- ✅ Fixed — round 127/128: Anthropic translation sweep (2026-10-11)
- ✅ Fixed — round 134: Hermes OAuth auto-refresh (2026-10-12)
- ✅ Fixed — round 136: multi-account Hermes (2026-10-13)
- ✅ Fixed — provider delete cascades its deployments (2026-10-14)
- ✅ Fixed — Zen relayed "Client metadata is not supported." for the caller's `metadata` (2026-10-15)
- ✅ Fixed — usage and stats export: the window, the file, and the picker (2026-10-15)
- ✅ Fixed — round 153: the Hermes worker cache (2026-10-15)
- ✅ Fixed — round 154: five `wiwi/wire/` defects (2026-10-16)
- ✅ Fixed — rounds 155/156: the TPS meter, and the tool-call churn behind it (2026-10-16)
- ✅ Fixed — rounds 157: an upstream 529 reached the caller as an opaque `api_error` (2026-10-18)
- ✅ Fixed — round 158: an inbound-surface audit sweep across eight divergences (2026-10-18)
- ✅ Fixed — round 159: Legacy accounts could not be created without an out-of-band auth file (2026-10-18)
- ✅ Fixed — round 160: Legacy refused every Codex / Claude Code request (2026-10-18)
- ✅ Fixed — round 161: the /console/settings Import merge (2026-10-19)
- ✅ Fixed — round 162: the delta / chunk flow (2026-10-19)
- ✅ Fixed — round 163: the replay cursor's unit (2026-10-19)
- ✅ Fixed — round 165: the SSE layer's ingest and replay (2026-10-20)
- ✅ Fixed — round 164: the translation layer's loss points (2026-10-19)
- ✅ Fixed — round 166: the README's copy-paste config did not load (2026-10-20)
- ✅ Fixed — round 167: DeepSeek's thinking-mode round-trip was missing on the OpenCode route (2026-10-21)
- ✅ Fixed — round 168: the /admin/keys routes move to a router + service + schemas (2026-10-21)
- ✅ Fixed — round 169: the /console/settings Import panel (2026-10-22)
- ✅ Fixed — the Playground empty-state scroll fought the user (2026-10-23)
- ✅ Fixed — round 170: the Playground mobile history drawer (2026-10-25)
- ✅ Fixed — round 173: journal reads off the event loop, the Gemini system register, and the aiosqlite warning leaker (2026-10-25)
- ✅ Fixed — round 180: the 2026-10-29 sweep (2026-10-29)

---

## ✅ Fixed — the Playground beam backdrop invalidated its composite every frame during scroll (2026-10-24)

**Section status:** fixed — #518 (scroll-gesture freeze + blend/mask escalation), visually confirmed 2026-12-04 in software-rendered (SwiftShader) headless Chromium at 1440×900 and 375×812.

### 518. Scrolling a Playground chat flickers/glitches because the fixed animated SVG is blend-composited over the scroll

**Severity:** 🟠 High on software-rendered displays (the flicker is visible; the
empty-chat snap of #517 is related but separate) · **Status: fixed** — scroll-gesture
freeze + `mix-blend-mode`/`mask-image` escalation applied and confirmed 2026-12-04 in
software-rasterized headless Chromium (the same no-GPU compositing class as the trigger):
computed style `mix-blend-mode: normal` and `mask-image: none` on `.pg-workbench-beams`;
SMIL clock frozen during wheel gestures and resumed after the 250 ms idle window; backdrop
frame-stable during an active gesture (mean pixel diff ≤ 0.006); `prefers-reduced-motion`
still hides the beams. Verification harness in `.verify/audit518/` (gitignored).

**Where:** `web/src/components/HeroBeamBackdrop.tsx` (SMIL `<animate
attributeName="offset">` gradients on every beam stroke) rendered by
`web/src/pages/Playground.tsx:1415` inside `.pg-atmosphere`, and the layering in
`web/src/styles.css:3547` — `.pg-workbench-beams` is `position: fixed` with
`mix-blend-mode: screen` **and** a `mask-image: linear-gradient(...)`, sitting
directly under `.pg-message-scroll` (the scrolling chat).

**Trigger.** Scroll any Playground chat — empty launcher or populated
conversation — on a display where Chromium raster-s composites (no GPU path):
this VM's X11 desktop, the dashboard Computer-tab view, or any machine without GPU accelerated
compositing. Every scroll frame re-rasterises the scrolled layer,
which forces Chromium to re-run the `screen` blend against the *entire* fixed
SVG; simultaneously the beams' SMIL gradient offsets invalidate that same fixed
layer once per frame. The scroll content and the animated backdrop re-blend
against each other in the same frames → transient partial-tile artefacts read
as flicker/glitch.

**Evidence (live Chrome 156 in this VM's headed desktop, new-chat empty state):**
- The scroll *logic* is clean: `scrollTop = 180` holds over 1 s, rAF timing
  during 6 s of trusted CDP `mouse.wheel` scrolling stays at a rock-solid
  `16.8 ms/frame` with zero frames above 40 ms (355 sampled, `-jank 0`), body is
  overflow-free, and only one scrollable element exists. So the repaint defect
  is in the compositing interplay, not the JS.
- The only continuously animating fixed element under the scroll container is
  the beam SVG; pausing its SMIL clock removes the per-frame invalidation.

**Fix.** During an active scroll gesture, freeze the SVG's SMIL animation clock
(`svg.pauseAnimations()`) and resume it (`unpauseAnimations()`) 250 ms after the
gesture goes idle — implemented around `handleScroll` in `Playground.tsx` via an
`atmosphereRef` wrapper around `.pg-atmosphere`. Zero visual change while idle;
the beam animation resumes where it left off after scroll. `prefers-reduced-
motion` still hides the beams entirely (existing CSS). If the flicker persists
on the reporting screen after this, the next escalation is dropping
`mix-blend-mode: screen`/`mask-image` from `.pg-workbench-beams` (a cheaper
layer overall), which is deliberately *not* bundled now — one mechanism at a
time.

---

## ✅ Fixed — aiosqlite workers outlived their event loop, and pytest blamed an innocent test (2026-10-17)

**Section status:** fixed — #475 (round 173).

### 475. Undisposed test-side `aiosqlite` connections raise `RuntimeError: Event loop is closed` on a worker thread, mis-attributed to the *next* test

**Severity:** ⚪ Low (test hygiene — the default gate stays green and nothing in production is affected, but the warning class cannot be escalated and its reported nodeid is not the culprit) · **Status: fixed — round 173**: the leaker was `tests/test_fix_round59.py` (15 `_engine()` calls, never disposed; localized by running the suite with `-W error::pytest.PytestUnhandledThreadExceptionWarning` — the errors land on round 59's own cache tests). Its engines now come from a tracked `engine` fixture that disposes in `finally`, and the escalated run over the affected files is clean. **Files:** `tests/test_fix_round59.py`
**Files:** the leaker is unnamed (see below); the production shutdown path is *not* it — `wiwi/server/app.py:1041` creates exactly one async engine, `:1085` hands the same object to `DBSink` (`wiwi/logging_core/db_sink.py:412` stores it as `self.engine`), and `:1252` disposes it, so the sole engine is disposed on shutdown.
**Trigger:** any full `python3 -m pytest tests/ -q` run. Result on 2026-10-17: `3383 passed, 6 skipped, 7 warnings in 217.64s`. Several of those warnings are `PytestUnhandledThreadExceptionWarning: Exception in thread Thread-NNN (_connection_worker_thread)`, each a stack of `aiosqlite/core.py:75 future.get_loop().call_soon_threadsafe(...)` → `RuntimeError: Event loop is closed`; at least four distinct thread ids appear (`Thread-464`, `-466`, `-1188`, `-1189`). An `aiosqlite` connection that is never closed outlives the loop it was bound to, and its worker thread then tries to publish a result onto a loop that is already closed. (The run's other warnings are unrelated deprecations — Starlette's `httpx`-based `TestClient` at `tests/test_fix_round139.py:49`, and SQLAlchemy's `StaticPool`-from-`mode=memory` selection at `wiwi/server/app.py:1041` — so read the 7 as a mix, and count the thread exceptions by their `_connection_worker_thread` frames rather than by the total.)
**Why the reported nodeid is useless:** `_pytest/threadexception.py:147` collects pending thread exceptions inside `pytest_runtest_call`, i.e. at the *start* of a test's call phase, so whatever thread died during the previous teardown is charged to the next test. Escalating with `-W error::pytest.PytestUnhandledThreadExceptionWarning` proves it: a stop-at-first run (`-x`) charged the very first occurrence to `tests/test_fix_round126.py::test_an_unknown_provider_type_is_rejected_by_the_registry` — a sync registry test that opens no database — while a full escalation run (`1 failed, 3381 passed, 6 skipped, 2 warnings, 1 error`) charged `tests/test_fix_round59.py::test_query_cache_keeps_live_entries` (FAILED) and `tests/test_fix_round126.py::test_forget_owner_drops_a_dropped_journals_intent` (ERROR), the latter a pure `JournalStore` test with no DB either. Three runs, three different nodeids, all innocent.
**Consequence:** `-W error::pytest.PytestUnhandledThreadExceptionWarning` cannot be used as a strict gate or a warning-free baseline until this is fixed — it turns a green suite red at an unrelated test, which reads as a regression in whatever change happens to be in flight. Distinct from #463/#464, which are real failures (an hour-boundary bucket split and the realtime connection race).
**Fix sketch:** name the leaker, then dispose it. Every `create_async_engine` in a test must be paired with `await engine.dispose()` (or the app must be driven through `LifespanManager` so `AppState.shutdown` runs) — pytest's own hint (`--tracemalloc`) or bisecting a file at a time with `-W error::…` will localise it. Keep a session-end assertion that no `aiosqlite` worker thread survives, so the class cannot come back silently.


---

## ✅ Fixed — a shared anonymous Zen key turned one model's 429 into a whole-tier 503 (2026-10-15)

**Section status:** fixed — #469 (round 180).

### 469. One upstream 429 cools the `anonymous` key and retires every free Zen deployment

**Severity:** 🟡 Medium (a single flawed upstream model becomes a whole-tier outage for the length of the key's cooldown) · **Status: fixed** — round 180 (`tests/test_fix_round180.py`)
**Files:** `wiwi/router/router.py` — `if status == 429: key.mark_cooling(retry_after if retry_after and retry_after > 0 else 30.0)` (standard mode, ~line 263); `wiwi/providers/base.py:67-68` — `status_for_key_pool()` reports 429 for any 429; `wiwi/providers/opencode_adapter.py` — the `anonymous` sentinel is one credential shared by every free deployment.
**Trigger:** any free Zen model whose upstream answers 429 while the pool declares a single `anonymous` key entry — the shape `wiwi.yaml.example` recommends. Measured live 2026-10-15 through `create_app` (one key): `step-5-preview-free` answered `429 … Upstream request failed: Endpoint is unavailable.` and the **next 16 consecutive requests** — nine other free models across all three inbound dialects — answered `503 no healthy deployment for '<group>'`. A second run lost 25 the same way after `cat-jam-free` 429'd. Declaring two `anonymous` entries cut the same blip to three requests. The sentinel is not an account, so cooling "the key" retires the single path every free deployment shares, and this 429 is an upstream-availability blip rather than a quota signal about the credential.
**Fix sketch:** decide the cooldown's scope from the error, not the status: a 429 carrying no `Retry-After` and no quota wording should cool the *deployment* (as `record_fail` already does for 5xx) and leave the key in rotation — or let an adapter declare a credential non-coolable when it is a shared anonymous marker. Regression to write: two deployments on one sentinel key, one answers 429, the other must still serve without a cold window.
**Repro + workaround:** recorded in `docs/OPENCODE.md` (the free-tier section's "one 429 can read as a whole-tier outage" paragraph). Fixed in round 180: a bare 429 now cools the deployment, not the key (`tests/test_fix_round180.py`).

---

## ✅ Fixed — full-suite flakes unrelated to any pending change (2026-10-14)

**Section status:** fixed — #463 (anchored bucket), #464 (round 156, with #414).

Both were observed failing during one full-suite run and confirmed to pass in
isolation and on the pristine committed baseline (3108 passed). Neither is
caused by the working tree; both are recorded so the next agent does not
mistake a red gate for their own regression.

### 463. `test_repeated_sweeps_merge_instead_of_overwrite` splits its bucket when the two sweeps straddle an hour boundary

**Severity:** 🟡 Medium (hourly gate flake) · **Status: fixed** — the test now
anchors its timestamps inside one hour bucket (re-verified 2026-10-19)
**File:** `tests/test_hist_percentiles.py` (`test_repeated_sweeps_merge_instead_of_overwrite`)
**Trigger:** full-suite run that happens to cross an hour boundary between the
two `rollup_and_prune` calls. Both sweeps write `now - i` for `i in range(50)`,
and the rollup bucket is an hour index, so the `assert len(rows) == 1` fails
roughly once per hour (~1.4% of runs). Reproduced once on 2026-10-14; passes
13/13 in isolation.
**Fix:** derive the timestamps from a frozen `now` captured before the first
write (or subtract a fixed span instead of a per-index second), so the two
sweeps are always in the same bucket regardless of when the test runs.

**Fix applied (2026-10-19).** The timestamps are now anchored 1800 seconds
into the current hour, so the whole 50-event run (1800 down to 1750) lands in
one bucket whatever the wall clock says:

```python
now = (int(time.time() // 3600) * 3600) + 1800
```

Verified against the boundary case the old scheme failed on — with `now` 20
seconds past an hour edge, the old timestamps produced **two** buckets and the
anchored ones produce exactly **one**.

### 464. `test_realtime` opens two relay connections under full-suite ordering — see #414

Already recorded as #414 (reproduced 2 of 2 full runs at that time). Re-observed
2026-10-14: `tests/test_realtime.py::test_a_relayed_frame_arrives_upstream_byte_identical`
failed in 1 of 2 identical runs of a 4-file subset and passed 13/13 in
isolation. Not re-counted as a new finding; #414 stands as the entry to fix.

Re-observed 2026-10-15 (full-suite run, `connections == 2`), with one new detail:
the test also fails when run as the **single node id** — 2 of 2 runs — while
`tests/test_realtime.py` as a whole passes 13/13 twice. That points away from
suite ordering and at the assertion itself: this test opens two connections to
the fake server by construction (`tests/test_realtime.py:198` connects the client
directly, `_run_relay` at `:217` opens the relay's own upstream socket), and
`FakeRealtimeServer.connections` only increments once the server's handler
coroutine is scheduled (`:44`). `assert upstream.connections == 1` therefore
races the fake server's scheduling rather than testing relay behaviour.

**Status: fixed** — round 156, with #414. The diagnosis above was right and the
fix was the assertion: the test now waits for the relay's connection to be
accepted and requires 2. 6/6 passes where it previously failed about half the
time in isolation.

---

## ✅ Fixed — Hermes integration sweep (2026-10-12)

**Section status:** fixed — #424 (round 180), #425/#426 (round 134 follow-up).

Found by reading the whole Hermes surface end to end (`hermes_adapter.py`,
`hermes_oauth.py`, the `/admin/hermes/oauth/*` routes, the connect/refresh/
disconnect handlers, and the catalog/registry wiring) and comparing each against
how Legacy and Legacy handle the same shape. Registry dispatch, the OpenAI
wire reuse, the adapter's `hermes:`-prefix stripping, the device-code connect
flow, and the round-134 auto-refresh were all verified correct; the entries
below are what the sweep found still wrong. Entries #424-#426.

### 424. Hermes OAuth sessions reuse the Legacy pending map and share its eviction, so a Legacy sweep can drop a live Hermes login

**Severity:** 🟠 Medium · **Status: fixed** — round 180 (`tests/test_fix_round180.py`)
**Files:** `wiwi/server/app.py` (`AppState.oauth_pending` + `evict_expired_pending`), the three connect flows

The Hermes device-code session used to be stashed in `state.legacy_pending[token]` with
`kind: "hermes_device_code"`, and the eviction sweep iterates every entry in
that map with a single `created_at > 600s` rule. Functionally correct today (the
10-minute window matches Nous's `expires_in`, and the `kind` discriminator keeps
the poll from cross-using a Legacy session), but it couples two unrelated OAuth
providers to one dict whose comment still says "Pending Legacy OAuth sessions."
The next provider added will land here too, and any Legacy-specific change to the
TTL or eviction silently changes Hermes's. This is the "no second convention
beside an existing one" rule applied in reverse — the shared map is the
*Legacy* convention, and Hermes is piggybacking on it.

**Fix sketch:** give Hermes its own `state.hermes_pending` dict (or a generic
`state.oauth_pending: dict[str, dict]` keyed by a `kind` field that every OAuth
provider uses), and have the sweep iterate it generically. Low urgency; a
latent-coupling bug, not a live failure.

### 425. A `poll`/`refresh` that returns no `expires_in` writes `expires_at = now`, so the round-134 sweeper immediately sees the token as due and re-refreshes on the next tick

**Severity:** 🟡 Medium · **Status: fixed** — round 134 follow-up (`tests/test_fix_round134.py`; fixed 2026-10-12)
**Files:** `wiwi/providers/hermes_oauth.py` (`compute_expires_at`), `wiwi/server/app.py` (poll + manual refresh), `wiwi/providers/hermes_auto_refresh.py:_do_refresh`

All three write `expires_at = time.time() + <expires_in>` with `0` as the
default. Nous always returns `expires_in` today, but if it ever omits it (or
returns `0`), `expires_at` lands in the past, and `expires_within_lead(past,
now)` is `True` — so the round-134 sweeper treats the token as permanently due
and re-refreshes it every 60 s, burning the single-use refresh grant until
`invalid_grant` marks the provider dead.

Fix: a shared `hermes_oauth.compute_expires_at(expires_in, now)` resolves a
missing / zero / non-numeric / bool `expires_in` to a forward window strictly
beyond the lead (`2 * REFRESH_LEAD_S`), so the next `expires_within_lead` read
is `False`. A usable value is honoured verbatim. All three sites call it.

A second defect found while testing this one and fixed in the same pass: on a
YAML-defined provider, `_do_refresh` called `_update_secret` (which raises
`ConfigStoreNotFound` — no DB key row) *before* `set_setting`, so the exception
aborted the rotation before the fresh `expires_at` was ever persisted; the
record stayed in the past and the sweeper spun anyway. The order is now
persist-record-first, then rotate the pool key, with the `set_setting` failure
contained and logged rather than aborting the live-token update.

### 426. `hermes_oauth_refresh` and `poll` call the synchronous `refresh_access_token`/`poll_token` on the event loop, stalling every concurrent request for the portal round-trip

**Severity:** 🟡 Medium · **Status: fixed** — round 134 follow-up (`tests/test_fix_round134.py`; fixed 2026-10-12)
**Files:** `wiwi/server/app.py:6013` (poll), `:6058` (refresh)

The admin endpoints called `hermes_oauth`'s functions directly, and those use a
synchronous `httpx.Client` (they are shared with the CLI-facing connect flow).
The round-134 auto-refresh runs them via `asyncio.to_thread`, but these two
handlers did not. A `POST /admin/hermes/oauth/refresh` blocked the uvicorn event
loop for the full Nous round-trip (up to `_TIMEOUT_S = 30s`), stalling every
in-flight completion and stream on the same worker.

Fix: both calls are wrapped in `await asyncio.to_thread(...)`, matching
`hermes_auto_refresh._do_refresh`. Covered by the existing round-134 admin/flow
tests, which now exercise the threaded path.

---

## ✅ Fixed — sweep 2026-10-11 (upstream SSE reading path)

**Section status:** fixed — #419 (float case 2026-10-19, typed-wrong half round 186), #420 (round 162).

Found by executing the real `LineSSEParser` + `Gateway.stream` pump against
malformed-but-plausible upstream wire data (Anthropic inbound `/v1/messages`,
mocked Anthropic/OpenAI upstreams). Entries #419-#420. The parsing layer itself
held up under chunk-splitting, CRLF, multi-line `data:`, non-dict JSON and
600 KB frames — both findings below are in what the pump does with a frame that
*parsed* cleanly.

### 419. A float `content_block_delta.index` is coerced to `0`, silently dropping or misrouting a tool-call args fragment

**Severity:** 🟠 high · **Status: fixed** — float case 2026-10-19; the
typed-wrong half closed in round 186 (`tests/test_fix_round186.py`)

The float case is normalized, not coerced: `_block_index` returns `int(idx)`
for a numerically whole float, so `1.0` reaches the SAME block as `1` instead
of being rewritten to `0` (a different tool call's index).
**Files:** `wiwi/providers/anthropic_adapter.py:825-876` (`_block_index`),
`:1043-1062` (`input_json_delta` arm), `:968-1000` (`content_block_start`
tool arms), `:1063-1081` (`content_block_stop`), landing in
`wiwi/wire/anthropic_messages.py:1042-1049` (`_tool_blocks.get(d.index)`)

**Round 186 closed the remaining half.** A typed-wrong value (list/dict/str/
bool/non-integral float) used to fall back to `0` *and keep the frame*; when a
call was live on block 0 that appended the fragment to a **different** call's
arguments, and the stream still terminated cleanly, so nothing downstream could
detect the corruption (the gateway folds by index; every wire encoder trusts
the decoder's Open -> ArgsDelta* -> Close contract). `_block_index` now returns
`None` for an unrecoverable index, `input_json_delta` also gates on
`idx in self._tool_indices`, and the start/result arms drop the frame. A
`content_block_stop` with an unreadable index still closes the single open call
when there is exactly one (the only block it can refer to) and is otherwise
dropped, so a tool block is never orphaned by a malformed stop.
**Fix:** reject rather than coerce — in the `input_json_delta` arm, gate on
`idx in self._tool_indices` exactly as the `content_block_stop` arm does, and
have `_block_index` return `None` (frame dropped) instead of `0` for a
typed-wrong index.

**Why not #384/#416:** those were *crashes* (`TypeError` escaping the decoder) and
are fixed. The `_block_index` guard added in `3adf761` **converted the crash into
silent corruption**: a non-int index no longer raises, it is quietly rewritten to
`0`, which is a *different tool call's* index. Same for `openai_adapter.py:615`
and `nim_adapter.py:427` (`idx = i`).

```python
706:  idx = payload.get("index", 0)
707:  if not isinstance(idx, int) or isinstance(idx, bool):
708:      return 0          # <- lossy: 1.0 becomes block 0
...
821:  index=self._block_index(payload),   # no `idx in self._tool_indices` gate
```

JSON has no int/float distinction and `json.dumps(1.0)` emits `1.0`, so a
re-serializing proxy or any upstream that computes the index as a float hits
this. Note `hash(1) == hash(1.0)` is `True`, so a set/dict membership test alone
would *not* catch it — the value must be rejected by type before it is used as a key.

**Probe** (executed, `fresh_adapter("anthropic")`, block 1 opened, delta with `"index": 1.0`):

```
index=1 opened; delta with index=1.0 -> [ToolCallArgsDelta(index=0, args_fragment='X')]
tool_indices={1}
```

**Consequence, executed end-to-end** (real app, `POST /v1/messages`, respx upstream,
raw wire frames dumped). HTTP **200**, a clean `message_stop`, and **no error frame
at all** in either shape:

*Single tool at upstream index 1, no block 0 — fragment silently DROPPED:*
```
CONTROL  index=1   -> wire block 0 name='beta' args='{"city":"SF"}'   VALID
TEST     index=1.0 -> wire block 0 name='beta' args='{"city":}'       *** INVALID JSON ***
```
The client is handed a truncated `input_json_delta` run and a normally-terminated
stream, so it executes the tool with unparseable arguments.

*Two tools at index 0 and 1 — fragment MISROUTED into the other tool call:*
```
CONTROL  index=1   -> alpha='{"who":"a"}'          beta='{"x":"LEAK"1}'  (attributed to beta)
TEST     index=1.0 -> alpha='{"who":"a"}"LEAK"'   beta='{"x":1}'        (fragment went to alpha)
```
The raw wire dump shows `content_block_delta` for block **0** emitted *after* block 1
was opened — the strictly-sequential block violation the comment at
`anthropic_messages.py:925-933` says Claude Code rejects outright. Both tool
argument streams are wrong.

The OpenAI-wire family is louder: `openai_adapter.py:615` emits
`ToolCallClose(index=0)` followed by a second `ToolCallOpen(index=0)`, splitting
one provider tool call into two blocks.

---

### 420. `[DONE]` on an `anthropic`-typed upstream is dropped, producing a mid-stream `error` frame and cooling a healthy deployment

**Severity:** 🟠 high · **Status: fixed** — round 162 (`tests/test_fix_round162.py`)

The Anthropic decoder now has the terminator arm its OpenAI-wire siblings
already had: on `data == "[DONE]"` it flushes the still-open tool calls
(`ToolCallClose` per index), emits `Finish("tool_call")` when a call was
delivered, and terminates with `StreamEnd`. The body now ends cleanly instead
of being mistaken for a truncation.
**Files:** `wiwi/providers/anthropic_adapter.py:711-715` (`orjson.JSONDecodeError ->
return []` swallows the sentinel), consumed by `wiwi/core/gateway.py:2083-2093`
(`if finish is None and not saw_terminal:` → `_fail_stream(..., price=False)`) and
`:2245-2247` (`health_status == 502` → `dep.record_fail`)
**Fix:** give the Anthropic decoder the terminator arm its OpenAI-wire siblings
already have (`openai_adapter.py:514`, `nim_adapter.py:302`, `openrouter_adapter.py:320`,
`opencode_adapter.py:514`) — on `data == "[DONE]"` flush open tool state and emit
`Finish("stop") + StreamEnd` — so a `[DONE]`-terminated body ends cleanly instead of
being mistaken for a truncation.

**Why not #76:** #76 is the identical consequence shape (decoder returns `[]` for
the terminal frame → `StreamError("upstream stream ended without completion")` plus
`record_fail`) but for a **Gemini** candidate missing `finishReason`. This is the
Anthropic decoder and a different frame class. `anthropic_adapter.py` has **no**
`data == "[DONE]"` arm at all — grep confirms 0 occurrences, versus 1 each in the
four OpenAI-wire decoders.

**Probe** (executed, real app + respx, `message_start` + a text block + `"hi there"`,
then the tail varies):

```
T1. normal: message_delta + message_stop -> error frames: 0
T2. [DONE] INSTEAD of message_stop       -> error frames: 1
     data: {"type":"error","error":{"type":"api_error",
          "message":"upstream stream ended without completion"}}
T3. message_delta only (no message_stop) -> error frames: 0   (message_delta carries the finish)
T4. [DONE] appended AFTER a proper tail  -> error frames: 0
```

T2 is a byte-for-byte match for what Claude Code renders as **"API Error: Server
error mid-response. The response above may be incomplete."** — an Anthropic `error`
frame arriving *after* content was already delivered.

**Trigger:** a provider entry typed `provider: anthropic` whose upstream emits
OpenAI-shaped SSE — the common self-hosted-relay case (newapi/one-api/LiteLLM-style
proxies that normalise every upstream to OpenAI shape, and append `[DONE]`
universally). This is a config-shape mismatch, not a hypothetical.

**Consequence, executed with a spy on `Deployment.record_fail`:**
```
CONTROL  proper anthropic tail : client_saw_error=False  record_fail calls=[]
TEST     [DONE] instead of tail: client_saw_error=True   record_fail calls=[('claude-sonnet-4-5', 1)]
```
Every such response costs the deployment a fail; past `allowed_fails` the
deployment is cooled and a perfectly healthy credential is retired, so a
misconfigured relay produces a self-sustaining outage rather than one bad turn.

---

## ✅ Fixed — sweep 2026-10-09 (config, adapters)

**Section status:** fixed — #382-#386 (rounds 128, 162, 180; #385 re-verified 2026-10-13).

New findings from a fresh eight-subsystem sweep. Every one below was confirmed by
**executing code** against the real adapters/`load_config_from_string`, not by reading
alone. Findings #382-#386.

### 382. `router_settings` retry/failover knobs have no positivity validator; `num_retries: -1` makes every request a 503

**Severity:** 🔴 critical (single-typo total outage) · **Status: fixed** — round 162 (`tests/test_fix_round162.py`)

The validator now rejects a NEGATIVE value for all five knobs. **Zero is not
rejected**, and that distinction is load-bearing: these knobs are COUNTS of
attempts and failures, not LIMITS. `num_retries: 0` means "try once, never
retry" (the loop's `range(0 + 1)` is exactly one attempt) and is the common
test configuration; `stream_loop_limit: 0` disables loop detection by the
detector's own documented contract. The sibling validators on
`DeploymentParams`/`KeyDef` reject zero because those knobs are LIMITS, where
zero silently means "no cap" (AUDIT #101) — the opposite rule.
**Files:** `wiwi/config.py:236-243` (`RouterSettings`, no `field_validator`), consumed at
`wiwi/router/router.py:1384` (`for attempt in range(router.settings.num_retries + 1)`)
**Fix:** a `_positive`-style validator on `num_retries`, `allowed_fails`,
`key_max_consecutive_fails`, `stream_resume_max_retries`, `stream_loop_limit`, mirroring
`config.py:185-197` (`_limits_must_be_positive`) and `:198-212` (`_weight_positive`).

`DeploymentParams` validates `weight`, `rpm`, `tpm`, `max_inflight` positive
(`config.py:185-197`), and `KeyDef.weight` too (`:198-212`) — but the `RouterSettings`
resilience knobs that feed the *same* retry/cooldown control loop have no validator at
all. This config loads cleanly (verified with `load_config_from_string`):

```
ACCEPTED: num_retries=-5 allowed_fails=0 key_max_fails=-1 cycle=-3 resume=-2 loop_limit=0
range(num_retries+1) = []
```

**Probe** (executed): the config above parses with no error; `list(range(num_retries+1))`
is `[]`.

**Consequence chain, per knob:**
- `num_retries: -1` → the retry loop at `router.py:1384` iterates **zero** times, so no
  request is ever attempted and every request falls through to
  `raise first_error or WiwiError(503, ...)` (`router.py:1626`). One typo turns the
  gateway into a permanent 503 for every model. This is strictly worse than the `rpm: 0`
  case the code explicitly guards against (`config.py:190-193`, "a zero slipped through as
  an unlimited deployment"): zero *attempts* is a total outage, not a silent no-op.
- `allowed_fails: 0` → `if len(recent) >= allowed_fails` (`router.py:608`) is true on the
  *first* failure, so every deployment cools on a single transient 500.
- `key_max_consecutive_fails: -1` → any key with ≥1 failure is retired on the first error.
- `stream_loop_limit: 0` → loop detection fires on chunk zero.
- `stream_resume_max_retries: -2` → mid-stream resume never runs.

`cycle_every_n` and `cooldown_time` happen to be defended at their use sites
(`max(0, ...)` at `router.py:1348`, `max(cooldown_time, 1.0)` at `router.py:605`) — the
exact pattern that makes the missing validation easy to miss: two siblings are defended
at the call site, five are not defended anywhere.

**Why not a known finding:** AUDIT #306 is `KeyDef`/`DeploymentParams` `weight`; #101 is
deployment `rpm`. Neither covers `RouterSettings`.

### 383. Healer settings that gate real provider spend are unvalidated; `tick_s: 0` makes the probe loop a busy-spin

**Severity:** 🟠 High (unbounded real-money probe spend) · **Status: fixed** — round 180 (`tests/test_fix_round180.py`)
**Files:** `wiwi/config.py:408-436` (`HealerSettings` — only `probation_weight` is
validated), consumers `wiwi/core/recovery.py:330-342`, `:356`, `:392`, `:456`

`HealerSettings` has exactly one validator, on `probation_weight` (`config.py:429-436`),
with a comment arguing for clamping because "at `0` the key … can never be picked". Every
field that controls **how much money the healer spends** is unvalidated. Verified — all
accepted with no error:

```
tick_s=0.0 max_probes=1000000 min_interval=0.0 backoff_base=0.0 probes_to_restore=0
```

**Consequences:**
- `tick_s: 0` → `await asyncio.wait_for(self._stop.wait(), timeout=self._s.tick_s)`
  (`recovery.py:339-340`) returns immediately every iteration, so the sweep becomes a
  **tight busy-loop** that saturates a core and hammers every cooling deployment with
  1-token completions (real provider money). The initial `asyncio.sleep(self._s.tick_s)`
  (`recovery.py:332`) also becomes a no-op, so probes start the instant the process boots.
- `max_probes_per_sweep: 1000000` removes the documented per-tick blast-radius cap.
- `min_probe_interval_s: 0` + `probe_backoff_base_s: 0` → `CircuitBreaker.trip`'s
  `window = min(cap, base * 2 ** (streak-1))` = 0 (`recovery.py:78`) and `ok()`'s interval
  check (`recovery.py:392`) always passes, so both independent circuit brakes are disabled
  and every target is re-probed every tick.
- `probes_to_restore: 0` → `if dst.streak >= self._s.probes_to_restore`
  (`recovery.py:456`) is true after the first healthy probe, restoring an intermittently-
  401'd key into rotation on a single lucky probe — the premature-restore the streak
  exists to prevent.

`healer.enabled` is off by default, which protects a default deployment but not an
operator who turns it on and typos `tick_s`.

**Why not a known finding:** #238 covers only `probation_weight`; #97 covers premature
restore via the `CREDS_VALID_MODEL_BAD` verdict, not a zero `probes_to_restore`.

### 384. Anthropic streaming decoder never guards `content_block_*.index`; unhashable value crashes the pump

**Severity:** 🟠 High · **Status: fixed** — round 128 (`tests/test_fix_round128.py`; found
2026-10-10, fixed 2026-10-11). The four cited reads now route through a new
`AnthropicAdapter._block_index(payload)` helper carrying the same rule as the
openai/nim/openrouter decoders, including rejecting `bool` (`isinstance(True, int)`
is True, so `True` would collide with `1` as a set member). See #416 for the
second instance of the same class, at a site this entry did not cover.
**Files:** `wiwi/providers/anthropic_adapter.py:729, 741, 789, 794-795`
**Fix:** lift the OpenAI-base/OpenRouter guard verbatim — `if not isinstance(idx, int) or
isinstance(idx, bool): idx = 0` — before `self._tool_indices.add(idx)` at `:741` and the
read at `:789`.

```python
729:  idx = payload.get("index", 0)
...
741:  self._tool_indices.add(idx)
...
789:  index=payload.get("index", 0),
```

`payload.get("index", 0)` defaults only a *missing* key. An Anthropic frame whose `index`
is a list/dict (a re-serializing proxy, or a malformed upstream) reaches
`self._tool_indices.add(idx)` at `:741` and raises `TypeError: unhashable type`.

**Probe** (executed, `fresh_adapter("anthropic")`, `decode_stream_event("content_block_start", …)`):

```
start index=list -> TypeError: unhashable type: 'list'
start index=dict -> TypeError: unhashable type: 'dict'
start index="0"  -> OK, _tool_indices={'0'}
start index=null -> OK, _tool_indices={None}
```

**Consequence:** the `TypeError` escapes `decode_stream_event` into the pump's mid-stream
handler, which converts it to a `StreamError`, bills the partial, fires
`dep.record_fail`, and moves a healthy key to `cooling` — a frame with zero semantics
penalizes a healthy credential and cools a healthy deployment.

**Why not a known finding:** this is the exact class #366 fixed in `openai_adapter.py` and
`nim_adapter.py` (both now carry `if not isinstance(idx, int) or isinstance(idx, bool):
idx = i`), and the OpenRouter twin inherited the base guard. Anthropic is now the sole
unguarded streaming decoder. #153's crash sweep of this adapter added dict guards at
`:715, :727, :774, :800` but not `index`.

**Disproved sub-claim (recorded so it is not re-filed):** a `null` index does **not**
split one call in two. `content_block_start` stores `None`, `content_block_stop` reads
`payload.get("index", 0)` → `0`, but the `in` test at `:795` is `0 in {None}` → False…
**yet the executed probe shows `ToolCallClose` IS still emitted** (the `None` default and
the stored `None` agree when the key is present-but-null on both frames). Verified:
`start(index=null)` then `stop(index=null)` → `['ToolCallClose']`. The split only occurs
on a *missing* key at open vs present-`null` at close, which no observed provider emits.
Only the unhashable crash is a live defect.

### 385. `openai_adapter` / `nim_adapter` do not coerce a JSON `null` tool-call `name`, emitting `ToolCallOpen(name="")`

**Severity:** 🟡 Medium · **Status: fixed** — re-verified 2026-10-13 (sweep).
Both adapters now read the name through the existing `as_str` boundary guard
(`openai_adapter.py:~622`, `nim_adapter.py:~435`), whose comments cite this
entry: a JSON `null` / list / dict name collapses or coerces instead of
poisoning `_tool_names` or emitting a non-str `ToolCallOpen.name`. Body
preserved unchanged.
**Files:** `wiwi/providers/openai_adapter.py:612`, `wiwi/providers/nim_adapter.py:430`
**Fix:** `name_fragment = as_str(fn.get("name"))` — exactly the OpenRouter sibling
(`openrouter_adapter.py:450`).

```python
612:  name_fragment = fn.get("name", "")     # openai + nvidia-nim
450:  name_fragment = as_str(fn.get("name")) # openrouter — guarded
```

`fn.get("name", "")` defaults only a *missing* key, so an explicit `null` name flows
through as `None`, then into `self._tool_names[idx] = name_fragment or ""` and the
deferred open `self._pending_opens[idx] = (tc["id"], "")` → `ToolCallOpen(name="")`. The
client receives a `tool_use` block with an empty name it cannot dispatch.

**Probe** (executed, a single `finish_reason` chunk carrying one tool call):

```
openai     name=null -> [('ToolCallOpen', ''), ('ToolCallArgsDelta', None), ('ToolCallClose', None), ('Finish', None)]
nvidia-nim name=null -> [('ToolCallOpen', ''), ...]
openai     name=str  -> [('ToolCallOpen', 'get_weather'), ...]
```

**Why not a known finding:** #232 fixed exactly this shape for Gemini and Anthropic
(`as_str` guards) and states "and 10 similar `.get(k, "")` sites across the adapters", but
the OpenRouter `as_str` fix was the only one applied to the OpenAI family. The divergence
is now direct: OpenRouter guards, its two siblings do not.

### 386. `gemini_adapter.py:470` re-implements the dict gate as `(cand.get("content") or {}).get("parts")`, which a truthy non-dict turns into an `AttributeError`

**Severity:** 🟡 Medium · **Status: fixed** — round 162 (`tests/test_fix_round162.py`)

The gate now reads the field through `as_dict` (the same helper the sync twin
and the sibling `usageMetadata` arm already use), so a truthy non-dict yields
`{}` instead of raising. A corrupt frame is additionally dropped WHOLE, so it
cannot terminate the stream on the usage-without-finishReason arm.
**Files:** `wiwi/providers/gemini_adapter.py:470`
**Fix:** `not as_dict(cand.get("content")).get("parts")` — the sync twin at `:302`
already uses `as_dict(cand.get("content"))`, and `:419` uses `if not isinstance(u, dict):
u = None` for the sibling `usageMetadata` in the same method.

```python
470:  elif u and not self._saw_tail and not (cand.get("content") or {}).get("parts"):
```

The `or {}` default fires only on a *falsy* `content`. A truthy non-dict (`5`, `true`,
`"x"`, `[]`) passes straight into `.get("parts")`.

**Probe** (executed, `fresh_adapter("gemini")`):

```
content=int   -> AttributeError: 'int' object has no attribute 'get'
content=bool  -> AttributeError: 'bool' object has no attribute 'get'
content=str   -> AttributeError: 'str' object has no attribute 'get'
content=list  -> OK      (falsy-when-empty, hits the `or {}` default)
content=null  -> OK      (falsy, hits the default)
content=dict  -> OK, deltas=['StreamStart','TextDelta']   (control)
```

**Consequence:** escapes `decode_stream_event` → pump cooldown + key penalty on a frame
carrying no semantics.

**Why not a known finding:** #247 established `as_dict` for nested reads and the same
file already applies it correctly one line above (`:419`, citing #154 for "a truthy
non-dict `usageMetadata` must not reach `u.get`"); `:302` is the sync twin. #194/#195
covered usage counters, not this container gate.

---

## ✅ Fixed — sweep 2026-10-10 (ir)

**Section status:** fixed — #387, #388 (round 124).

Two findings from a sweep of `wiwi/ir/` (`types.py`, `translation.py`, `builtin_tools.py`),
both confirmed by **executing code** against the real adapters rather than reading alone.
Findings #387-#388.

### 387. `is_builtin_name` is not total — a non-str `ToolUsePart.name` raises `TypeError` on replay

**Severity:** 🟠 High · **Status: fixed** — round 124
(`tests/test_fix_round124.py`; found 2026-10-10, fixed same day)
**Files:** `wiwi/ir/builtin_tools.py:136-138` (`is_builtin_name`), reached from
`wiwi/providers/anthropic_adapter.py:373`

> **HTTP-reachable sibling: see #390.** Verifying this fix end to end over the real
> request path found that a *fragmented* container name raises earlier, in the
> adapter's name-accumulating branch. #387 is the downstream read; #390 is the one a
> client can actually trigger.
**Fix:** `return isinstance(name, str) and name in BUILTIN_TOOL_TYPES` — the guard the
sibling `canonical_for` already carries (`builtin_tools.py:104-105`) and that #126 asks for.

```python
136:  def is_builtin_name(name: str) -> bool:
137:      """True when a tool-call name (ToolUsePart.name) names a canonical builtin."""
138:      return name in BUILTIN_TOOL_TYPES
```

`name in <dict>` hashes the key, so a `list`/`dict` name raises `TypeError`. Every other
entry point in this module is total (`canonical_for` guards its input, and the `wire/`
callers pre-guard `ttype`); this is the one unguarded read.

**Probe** (executed against the real adapter; reachable through the unguarded
`name_fragment = fn.get("name", "")` at `openai_adapter.py:612` / `nim_adapter.py:430`
that open #385 records — a JSON `null` is the *weakest* case of that missing coercion,
and a list/dict name is the one that crashes):

```
openai     name=['web_search']  -> chunk holds _pending_opens={0: ('c1', ['web_search'])}
openai     name=['web_search']  -> [DONE]: ToolCallOpen(name=['web_search']), ToolCallClose, Finish, StreamEnd
anthropic  block_type='tool_use' -> OK, upstream body carries {"type":"tool_use","name":["web_search"]}
anthropic  block_type='' / None  -> RAISE TypeError: unhashable type: 'list'
```

**Consequence chain.** The gateway folds the delta into `ir.ToolUsePart`
(`core/gateway.py:812`, `streaming/resume.py:170`), whose `__post_init__` coerces the
*id* but not the *name*. So a list name reaches the Anthropic adapter's replay path
verbatim and is emitted upstream as `{"type":"tool_use","name":["web_search"]}`, which
Anthropic 400s. When `block_type` is falsy — an IR part built without it, the fallback
#156 documents — the `bt.is_builtin_name(p.name)` call at `anthropic_adapter.py:373`
raises `TypeError` instead, which the pump turns into a `StreamError`: the request fails
and a healthy deployment is cooled.

**Why not a known finding:** #126 and #154 fix `canonical_for`'s guard and the `wire/`
callers; #232/#385 cover name *coercion* in the adapters. None covers `is_builtin_name`
itself, which is the read that turns a bad name into a 500 instead of a clean 400.

### 388. `thinking_budget_to_effort` is not total — a non-int budget raises `TypeError`

**Severity:** 🟡 Medium · **Status: fixed** — round 124
(`tests/test_fix_round124.py`; found 2026-10-10, fixed same day)
**Files:** `wiwi/ir/types.py:328-349` (`thinking_budget_to_effort`), consumed by
`GenParams.effective_reasoning_effort` (`:251`)
**Fix:** return `"none"` for a non-numeric budget, mirroring the guard #351 added to
`effort_to_thinking_budget` directly above it.

```python
328:  def thinking_budget_to_effort(budget: int) -> str:
...
341:      if budget <= 0:      # str/None/list -> TypeError
```

**Probe** (executed):

```
thinking_budget_to_effort('8000')  -> RAISE TypeError: '<=' not supported between 'str' and 'int'
thinking_budget_to_effort(None)    -> RAISE TypeError
thinking_budget_to_effort([8000])  -> RAISE TypeError
thinking_budget_to_effort(8000.0)  -> 'medium'   (float accepted, so the type is loose by design)
GenParams(thinking_budget='8000').effective_reasoning_effort() -> RAISE TypeError
```

`effort_to_thinking_budget` (`:288`) was made total by #351 with the reasoning "The type
is not enforced at the IR boundary … so the guard belongs here", and its docstring says
so. The inverse function below never got the mirror guard, so the class #351 closed is
only half closed.

**Reachability (recorded so the severity is not over-rated).** No current wire decoder
reaches this: `anthropic_messages.py:415-427` coerces `budget_tokens` to `int` (verified —
a digit-string `"8000"` decodes to `8000`, and all four adapters then encode cleanly), and
the other three surfaces never set `thinking_budget`. It is reachable from any adapter or
admin path that sets the field without coercion. Medium rather than high because the live
entry point is guarded, not because the helper is safe.

**Consequence when reached:** `effective_reasoning_effort()` runs inside `encode_request`
on six adapters (`openai`, `bai`, `nim`, `opencode`, `openrouter`, `legacy`), so the
`TypeError` surfaces as a 500 before any upstream call.

**Why not a known finding:** #351 covers only the forward direction; #83/#187 cover
`coerce_int` at the wire boundary.

### 389. `effective_thinking_budget` forwarded the raw field, so fixing #388's helper was not enough

**Severity:** 🟠 High · **Status: fixed** — round 124
(`tests/test_fix_round124.py::test_broken_thinking_budget_never_raises_in_any_adapter`)
**Files:** `wiwi/ir/types.py` (`GenParams.effective_thinking_budget`),
`wiwi/providers/openrouter_adapter.py:179` (`max(g.thinking_budget, 1024)`)

Found while verifying the #388 fix end to end, not in the original sweep: with only
`thinking_budget_to_effort` guarded, three of the eleven provider types still raised
`TypeError` inside `encode_request` on a non-numeric budget.

**Probe** (executed, post-#388-fix, pre-#389-fix):

```
budget='8000'  -> openai:ok bai:ok nvidia-nim:ok opencode:ok
                  openrouter:TypeError legacy:ok anthropic:TypeError gemini:ok
```

Two independent reads of the same unvalidated field:

```
ir/types.py  effective_thinking_budget:  if self.thinking_budget is not None:
                                             return self.thinking_budget     # raw
openrouter   179:  budget = max(g.thinking_budget, 1024)                      # raw
anthropic    530:  budget = max(budget, MIN_THINKING_BUDGET)                  # via accessor
```

`effective_thinking_budget` was typed `int | None` but returned the field verbatim, so
`coerce_int` never ran on it — the exact "second convention beside an existing one"
shape `AGENTS.md` prohibits, since `coerce_int` already existed for this job and its
sibling accessor used it. OpenRouter additionally bypassed the accessor entirely and
read the raw field, so it would have raised even with the accessor fixed.

**Fix:** `effective_thinking_budget` routes the field through the existing
`ir.coerce_int` and returns `None` for an unusable value — the value every caller
already handles as "no resolvable budget, leave thinking OFF", so a malformed budget
degrades exactly like an unknown effort instead of 500ing. A float still passes through
(`coerce_int` accepts an integral one, and the callers only compare and add), and `0`
still passes through as the documented thinking-off signal.

**Near-miss while fixing, recorded because it bit.** Routing OpenRouter's read through
`effective_thinking_budget` broke two existing tests (`test_openrouter_adapter.py::test_reasoning_effort_maps_to_reasoning_effort`

## 🟠 Fixed — sweep 2026-11-09 (chat stream encoder emitted text mid-tool-call)

One finding from driving a real Anthropic SSE stream through
`AnthropicAdapter.decode_stream_event` into `ChatStreamEncoder`: the Chat surface
was the only one of the three that did not defer prose while a tool call was open.
The sibling encoders have deferred since #156 (Anthropic) and #367 (Responses);
the Chat wire had no tool-open tracking at all.

### 594. `ChatStreamEncoder` emitted text between two `tool_calls` fragments

**Severity:** 🟠 High · **Status: fixed** — round 203
(`tests/test_fix_round203.py`)
**Files:** `wiwi/wire/openai_chat.py` (`ChatStreamEncoder`: `_open_calls`,
`_deferred`/`_defer`/`_flush_deferred`, the `TextDelta`/`ThinkingDelta`/
`ToolCallClose` feed arms, `final_frame`)

**Trigger:** the Anthropic upstream can interleave prose with a *still-open*
parallel tool call — index 0 opens, index 1 opens and closes, the model writes
text under index 0, then index 0's `content_block_stop` arrives. The decoder
forwards exactly `ToolCallOpen(0)`, `ToolCallOpen(1)`, `ToolCallClose(1)`,
`TextDelta`, `ToolCallArgsDelta(0)`, `ToolCallClose(0)`. Because
`ChatStreamEncoder` tracked no open call, the text went out as a `content`
chunk **between** two `tool_calls` fragments of the same turn.

**Consequence:** an OpenAI client reads a `content` chunk arriving after a
`tool_calls` fragment as prose from a turn that has not finished, and several
agent loops treat any `content` on a tool turn as the end of the assistant's
tool phase — so a parallel call still streaming its arguments is submitted
half-parsed or dropped entirely. Reproduced pre-fix:

```
TEXT REACHED CLIENT BEFORE ALPHA CLOSED: True
  data: {...,"delta":{"content":"Let me also check X."},"finish_reason":null}
```

**Fix:** track the set of client-visible open calls (`_open_calls`; a suppressed
builtin never enters it, since no client-side call exists to hold text back).
Text and thinking buffer into `_deferred` while that set is non-empty and flush
on the close of the **last** sibling. The buffer is capped at
`MAX_DEFERRED_CHARS` (256 KiB) with the sibling encoders' evict-from-the-front
policy, and `final_frame` drains it before the finish chunk — a turn that ends
with a call still open would otherwise lose the model's own words.

---

## 🟠 Fixed — sweep 2026-11-19 (credential-less provider keys: routed as live, and the backup could not round-trip them)

### 601. A key with an empty secret counted as `available`, so the model fetch answered a bogus 502 and real traffic could be routed to a credential that cannot build a header

**Severity:** 🟠 High · **Status: fixed** — round 208
(`tests/test_fix_round208.py`)
**Files:** `wiwi/router/router.py` (`ProviderKey.available`),
`wiwi/server/app.py` (`GET /admin/providers/{name}/models`,
`GET /admin/legacy/models`, `_key_view`)

**Trigger:** a pool whose only keys have an empty `secret` — the placeholder
shape a secret-less backup import creates — and an admin clicking the
provider's model browser. Reproduced from this checkout's own `wiwi.db`:
`openrouter` carried 16 such rows, `NIM` 5.

**Consequence:** `ProviderKey.available` ignored the credential, so the route
selected one and built `Authorization: Bearer `. httpx refuses to send that
header at all (`LocalProtocolError`, raised *before* connect), and
`except httpx.HTTPError` turned it into `502 api_connection_error —
could not reach 'openrouter'`: no upstream was contacted and the message named
the wrong cause. The same selection feeds the chat path, so a request routed to
a placeholder could not succeed either.

**Fix:** `available` is false for an empty/whitespace secret, so every rotation
site (`pick_key`, the healer probe, the admin fetches) skips such a key. The
route now answers `409` naming the counts (`16 without a secret …; 2 disabled`)
instead of a 502, and the transport branch includes the httpx exception class
(never its message — it can quote the credential). `_key_view` gained
`has_secret`, so the console can distinguish "no secret" from a masked one.

### 602. `?include_secrets=1` exported `"secret": ""`, which the import validator rejected — a gateway could not round-trip its own backup — and a secret-less merge created those placeholders *enabled*

**Severity:** 🟠 High · **Status: fixed** — round 208
(`tests/test_fix_round208.py`)
**Files:** `wiwi/server/backup.py` (`_export_keys`, `_validate_keys`,
`_apply_keys`, `apply_backup`), `wiwi/server/config_store.py`
(`update_key`), `wiwi/server/app.py` (`PATCH /admin/providers/{name}/keys/{label}`)

**Trigger:** export the whole gateway with `include_secrets=1` from any state
that contains a credential-less key, then import that file (verified against
the live 32-key pool: 24 empty secrets).

**Consequence:** the export emitted `"secret": ""` for every placeholder, and
`_as_str(..., required=True)` rejected it: `400 keys[0].secret is required`.
The backup produced by the same server could not be restored, and the operator
saw only a schema error. Separately, merging a *secret-less* file created the
placeholders **enabled** (round 161 made it persist them so a pool member was
not lost), so the restored gateway looked fully configured while every fetch
answered `no available key` with no reason.

**Fix:** the export omits the `secret` field when the key has none (absent =
unknown, the format's existing contract), and the validator accepts an empty
value as absent, so older documents import too. A placeholder created from a
secret-less entry is written *disabled* — it has no credential, so it must not
be presented as a live pool member — and every key still without a secret is
named in the merge response (`keys_without_secret`) and in the console's
import summary. `update_key` now writes `secret` on an existing row and
`PATCH …/keys/{label}` accepts a non-empty `secret`, which is the repair path
for keys already in this state (the console exposes it as "Set key" /
"Replace key" on the provider page).

---
### 603. A secret-less backup merge erased a credential that was still in the database

**Severity:** 🔴 Critical · **Status: fixed** — round 208
(`tests/test_fix_round208.py::test_secretless_merge_does_not_erase_a_stored_credential`)
**Files:** `wiwi/server/backup.py` (`_apply_keys`), `wiwi/server/config_store.py`
(`get_key_secret`, `upsert_key_routing`)

**Trigger:** merge a backup exported without secrets on a gateway where a key
exists durably but is **not in the live pool** — a tombstoned row, or a
provider rebuilt without it — then restart. Reproduced against a file-backed
store: row `secret = sk-live-credential-123456`, memory cleared, merge a
secret-less document → `secret = ""`, `enabled = 0`.

**Consequence:** `_apply_keys` decided "the target does not have this key"
from `acct.get_key` alone, then persisted with `add_key`, whose upsert writes
`secret=EXCLUDED.secret`. The document's empty value therefore overwrote the
stored credential — the one failure mode that turns a working gateway into a
credential-less one. The live database shows the shape: `openrouter`'s 16 keys
served 1,538 successful requests through 2026-10-22 and are now all empty,
which is why 17 model groups are unreachable and why
`GET /admin/providers/openrouter/models` answered 502.

**Fix:** before persisting a missing key, `_apply_keys` now asks the store for
the row's secret (`get_key_secret`) and restores a durable credential into the
pool instead of writing `""`. With no credential in either place the row is
written through `upsert_key_routing`, which preserves the stored secret and
now also clears a `detached` tombstone for a key the merge names (leaving it
set made the key present in memory but gone after the next restart). The
console marks such keys `no secret` in both provider views and the pool's
"active" count excludes them.

---

## ✅ Fixed — round 215 sweep 2026-11-26 (partial-JSON parser was quadratic)

**Section status:** fixed — round 215. Tests: `tests/test_fix_round215.py`.

### 620. Streaming tool arguments cost O(n²) CPU on the event loop — 1.3 s for a 4.5 KB call

**Severity:** 🟠 Medium · **Status: fixed** — round 215
(`test_large_tool_call_streams_in_linear_time`, `test_resumed_scan_matches_full_scan_at_every_cut`)
**Files:** `wiwi/streaming/partial_json.py`

**Trigger:** any streamed tool call with a long string argument (a file write). Every
`PartialJSONParser.feed` re-ran unanchored `[...]+$` tail regexes, which retry from every
position of a long run, and rescanned the whole buffer — ~4.6 ms per 16-byte fragment at
4.5 KB, blocking every other request on the loop. **Fix:** tail regexes replaced by linear
backward scans (`_tail_run`, `_dangling_number_start`, `_tail_u_escape`,
`_trailing_string_start`); the scanner resumes from the last feed (`_ScanState`, reset on a
head-trim); the mid-key drop no longer rescans. 4.5 KB: 1303 ms → 2 ms. Differential-tested
against the previous implementation on 63k prefixes and 4k streamed docs: identical output.
Remaining cost is the per-feed `json.loads` of the buffer (~100 ms total at 55 KB).

## ✅ Fixed — round 214 sweep 2026-11-26 (IR gaps: refusal slot, tool_result spelling)

**Section status:** fixed — round 214. Tests: `tests/test_fix_round214.py`.

### 618. An upstream refusal was folded into the answer text, so no client could tell it from an answer

**Severity:** 🟠 Medium · **Status: fixed** — round 214
(`test_chat_encoder_emits_refusal_slot_not_content`, `test_responses_encoder_emits_refusal_content_part`)
**Files:** `wiwi/ir/types.py` (`AssistantTurn.refusal`, new), `wiwi/providers/openai_adapter.py`
(`decode_response`), `wiwi/wire/openai_chat.py` / `openai_responses.py` (`encode_response`)

**Trigger:** an OpenAI upstream answering `{"content": null, "refusal": "..."}`. The adapter
surfaced the refusal as `text` and the IR had no other carrier, so Chat clients got it in
`content` and Responses clients as `output_text`. **Fix:** `AssistantTurn.refusal` carries it;
the adapter still mirrors it into `text` for refusal-less dialects, and the Chat/Responses sync
encoders emit `message.refusal` / a `refusal` content part instead. Streaming refusal deltas are
not yet split out (follow-up).

### 619. `ToolResultPart.block_type` forwarded any junk spelling verbatim

**Severity:** ⚪ Low · **Status: fixed** — round 214 (`test_tool_result_block_type_degrades`)
**Files:** `wiwi/ir/types.py` (`ToolResultPart.__post_init__`)

**Trigger:** a non-string or non-`*_tool_result` block type reaching the IR. **Fix:** degrade to
`tool_result` outside the open `*_tool_result` family, the same rule `ToolUsePart` applies.

## 🟠 Fixed — round 213 sweep 2026-11-26 (wire/IR audit: eleven decode/fold defects)

Full detail per fix: `tests/test_fix_round213.py` (57 tests). Translation notes:
UPDATE.md "Round 213".

### 607. An Anthropic `document` block attached by Files-API `file_id` was dropped whole

**Severity:** 🔴 High · **Status: fixed** — round 213
(`tests/test_fix_round213.py::test_anthropic_document_file_id_decodes_to_a_document_part`)
**Files:** `wiwi/wire/anthropic_messages.py` (`decode_request`, document arm)

**Trigger:** `{"type": "document", "source": {"type": "file", "file_id": "file-abc"}}`
in a Messages request. The base64 and url arms decoded; the `file` arm did not, so
the PDF, its title and its cache breakpoint vanished with no warning and the model
answered without it. The IR (`DocumentPart.file_id`) and the adapter's native
re-emit already existed; round 198 fixed the same arm on the Responses surface.
A source with no usable id is dropped — re-rendering it would have emitted a
base64 document with `"data": null` (the bogus block AUDIT #168's image arm drops).

### 608. A signature did not end a thinking block — the Anthropic encoder fused consecutive signed blocks

**Severity:** 🔴 High · **Status: fixed** — round 213
(`test_two_signed_thinking_blocks_stay_two_blocks`, and the deferred/live twins)
**Files:** `wiwi/wire/anthropic_messages.py` (`AnthropicStreamEncoder`)

**Trigger:** two consecutive signed blocks from a thinking-enabled upstream
(OpenRouter emits per-part signatures; Anthropic signs at block end). The encoder
treated an open thinking block as continuing until some other delta type arrived,
so the second block's text was appended to the first and the second signature
stamped over the first — a shape Anthropic rejects on replay. **Fix:** a signature
closes the open block (`_signed_open_think`); further thinking text opens a new
one, live, in the deferred flush (a thinking run splits at each signature), and a
signature-only delta arriving behind an open tool block now defers with the run
instead of riding `_pending_sig` into the wrong block. `_defer` keeps
signature-only entries (they are a run boundary, not empties).

### 609. The resume tape and the force-stream turn fused thinking blocks the same way

**Severity:** 🔴 High · **Status: fixed** — round 213
(`test_tape_folds_a_thinking_run_at_each_signature`, `test_force_stream_fold_keeps_thinking_blocks_separate`)
**Files:** `wiwi/streaming/resume.py` (`fold_thinking_parts`, new —
`StreamTape.replay_thinking_parts` delegates), `wiwi/core/gateway.py`
(`_complete_via_stream`)

**Trigger:** any continuation or `force_stream` non-streaming call whose stream
carried two signed thinking blocks. Both folds recorded the signature without
ending the run: the tape produced one part whose signature was the second one's,
and the gateway's `_complete_via_stream` joined every block into a single
unsigned `ThinkingPart`. A redacted blob survived the tape but not the gateway.
**Fix:** one shared fold (`fold_thinking_parts`) — signature ends the run,
redacted is its own opaque block, other content deltas are boundaries — used by
both sites so they cannot drift.

### 610. `redacted_thinking` closed an open tool block mid-arguments

**Severity:** 🟠 Medium · **Status: fixed** — round 213
(`test_redacted_thinking_does_not_close_an_open_tool_block`)
**Files:** `wiwi/wire/anthropic_messages.py` (`AnthropicStreamEncoder`)

**Trigger:** a redacted block between two `input_json_delta` fragments of one
tool call. The redacted arm closed the open tool block unconditionally, so the
remaining fragments landed on no block at all and the client rendered the tool
with truncated arguments. **Fix:** behind an open tool group the blob defers like
interleaved text and the flush emits it as its own self-contained block in
arrival order.

### 611. Responses streamed logprobs kept only the last frame

**Severity:** 🟠 Medium · **Status: fixed** — round 213
(`test_responses_stream_merges_logprobs_across_frames`)
**Files:** `wiwi/wire/openai_responses.py` (`ResponsesStreamEncoder`),
`wiwi/streaming/deltas.py` (`merge_logprobs`, moved from
`wiwi/core/gateway.py`)

**Trigger:** any stream with more than one `LogprobsDelta` (one arrives per
token). The encoder stashed each frame with `=`, so the terminal
`response.completed` carried logprobs for the final token only, and
`rebuild_stored_payload` with it. **Fix:** the gateway's merge (list members
concatenate, scalars keep first) moved to `deltas.merge_logprobs` and both
reassembly arms call it — one implementation, no drift.

### 612. A reasoning-only Responses turn emitted an empty `message` item

**Severity:** 🟠 Medium · **Status: fixed** — round 213
(`test_responses_sync_reasoning_only_turn_emits_no_empty_message`)
**Files:** `wiwi/wire/openai_responses.py` (`encode_response`)

**Trigger:** an Anthropic thinking turn served to a Responses client with no
text. The sync arm appended a message whenever the turn had no tool calls, so
the output carried a `""` content item the stream arm never emits — and a
replay round-trip fed it back as history. **Fix:** a message rides along when
there is text, or when the turn is empty (the client needs some output);
reasoning-only and tool-only turns carry their real items only.

### 613. `stream` / `include_usage` accepted truthy junk

**Severity:** 🟠 Medium · **Status: fixed** — round 213
(`test_stream_flag_ignores_a_string_false_on_every_surface`)
**Files:** `wiwi/wire/openai_chat.py`, `openai_completions.py`,
`openai_responses.py`, `anthropic_messages.py`; `wiwi/ir/translation.py`
(`wire_bool`, new)

**Trigger:** `"stream": "false"` (or `"true"`, `[1]`) on any of the four
surfaces — `bool(...)` turned the string into a live SSE stream the caller did
not ask for. Same for `stream_options.include_usage` on the two OpenAI
surfaces. **Fix:** `tr.wire_bool` honours only the two spellings the wire
defines, `true` and `1`.

### 614. Legacy `functions` / `function_call` rode `extras` to the upstream a second time

**Severity:** 🔴 High · **Status: fixed** — round 213
(`test_legacy_functions_do_not_ride_extras`)
**Files:** `wiwi/wire/openai_chat.py` (`_KNOWN_KEYS`)

**Trigger:** a legacy Chat client sending `functions` (or `function_call`).
Both were decoded into `tools`/`tool_choice` **and** forwarded verbatim through
extras, so an OpenAI upstream received two conflicting tool declarations.
**Fix:** both keys are known — decoded, not forwarded.

### 615. A replayed Chat refusal was dropped, emptying the turn

**Severity:** 🔴 High · **Status: fixed** — round 213
(`test_chat_assistant_refusal_field_decodes_as_text`)
**Files:** `wiwi/wire/openai_chat.py` (`decode_request`)

**Trigger:** a client echoing an OpenAI content-filter turn back
(`"content": null, "refusal": "I can't help with that"`). The decoder ignored
both the message-level `refusal` and the `{"type": "refusal"}` content item, so
the assistant turn reached the model empty. **Fix:** both spellings decode to
a `TextPart` — the same place the adapters already put an upstream refusal —
assistant-role only, appended after content and before tool calls. Typed-wrong
refusals are ignored; a `refusal` on a user message is not history.

### 616. `strict` forwarded malformed values verbatim

**Severity:** 🟠 Medium · **Status: fixed** — round 213
(`test_strict_typed_wrong_is_dropped_on_every_surface`)
**Files:** all four wire codecs (tool + response_format sites);
`wiwi/ir/translation.py` (`wire_bool_opt`, new)

**Trigger:** `"strict": "yes"` on a tool or a json_schema response format on
any surface — the value rode to the upstream body, which 400s naming nothing
the caller sent. **Fix:** `tr.wire_bool_opt` normalises: `None` when absent or
malformed, real booleans and `0`/`1` forwarded as-is, at all six decode sites.

### 617. An unknown usage convention was re-based anyway

**Severity:** 🟠 Medium · **Status: fixed** — round 213
(`test_unknown_usage_convention_is_emitted_verbatim`)
**Files:** all four wire codecs, sync + stream (nine sites);
`wiwi/ir/translation.py` (`inclusive_prompt`/`exclusive_prompt`, new)

**Trigger:** `cached_in_prompt=None` — the decoder recorded no convention, and
the codec has no deployment to infer from. The add-direction sites treated
`None` as `False` and added the cached count to the prompt (120+100=220), an
invented re-base that billed cache reads into the prompt. **Fix:** the
convention pair moved to `translation.py` with an explicit `None` → verbatim
rule; the subtract-direction sites migrate to the same helpers so the
convention has one implementation.

---

### 618. Usage page: the Export CSV button was clipped off-screen at 375px

**Severity:** 🟡 Low · **Status: fixed** — round 214
**Files:** `web/src/pages/Usage.tsx` (PageHeader `right` slot)

**Trigger:** open `/console/usage` at 375px. The header controls row
(`LiveBadge` + refresh + range `Select` + `Export CSV` + import) is a
non-wrapping flex row; the document reported `scrollWidth == clientWidth`
because the row's container clipped rather than scrolled, so the Export
button's right edge sat at 437px — 62px unreachable, an invisible control.
**Fix:** the row wraps (`flex-wrap`), so the buttons that do not fit drop to
a second line. Violated the binding rule that every UI change works at 375px.

### 619. Request Logs: metric-card labels truncated at desktop widths

**Severity:** 🟡 Low · **Status: fixed** — round 214
**Files:** `web/src/pages/RequestLogs.tsx` (summary band)

**Trigger:** the six-tile metric band went 6-up at `xl` (1280px), which at
the common 1365px laptop viewport left ~146px per tile — enough for
"REQUESTS" and "TOKENS", but "P95 LATENCY" and "THROUGHPUT" rendered as
"P95 LATEN…" / "THROUGHP…". **Fix:** six-up now starts at `2xl` (1536px+);
`sm`–`xl` stay 3-up, where every label fits.
---

### 620. Rust backend: every query failed on Postgres (`INT8` decode of `INT4`)

**Severity:** 🔴 High · **Status: fixed**
**Files:** `wiwi-rust/crates/wiwi-auth/src/lib.rs` (`DbRow::opt_int` / `opt_num` /
`opt_real`), `wiwi-rust/crates/wiwi-logging/src/db_sink.rs` (`LogRow::opt_num`),
`wiwi-rust/crates/wiwi-server/src/state.rs` (`open_db`)

**Trigger:** point the Rust backend (`WIWI_BACKEND=rust`, any `DATABASE_URL`) at
Postgres. Reads fail with `error occurred while decoding column 8: mismatched
types; Rust type core::option::Option<i64> (as SQL type INT8) is not compatible
with SQL type INT4`. The shipped DDL declares `SERIAL`/`INTEGER`, which Postgres
reports as INT4, while the readers asked for `i64` (INT8). Both test suites run
on SQLite, where every integer is 8 bytes, so the Postgres arm was never
exercised and the mismatch could not surface in CI.
**Fix:** the row readers walk INT8 → INT4 → INT2 and widen (FLOAT8 → FLOAT4 on
the numeric path, so a `REAL` column predating `widen_pg_floats` still reads),
and a failed decode now names the column's real SQL type. `open_db` normalizes
every URL spelling, trims pasted whitespace, sets `application_name`, and
disables sqlx's statement cache for PgBouncer endpoints so Neon's `-pooler`
hosts work; TLS follows `sslmode`. Regression coverage is opt-in against a live
server (`WIWI_TEST_PG_URL=… cargo test -p wiwi-auth -p wiwi-logging --test
pg_int_widths`) and asserts the old strict INT8 decode still fails, so the
regression stays pinned.

---

### 621. Rust backend: a streamed Responses turn was stored with an empty `output`

**Severity:** 🟠 Medium · **Status: fixed**
**Files:** `wiwi-rust/crates/wiwi-server/src/app.rs` (`start_stream`)

**Trigger:** `POST /v1/responses` with `stream: true`, then a follow-up carrying
`previous_response_id`. The stored copy was built from a default
`AssistantTurn` holding only usage and a stop reason, so its `output` array was
empty and the continuation replayed none of the assistant's answer (text, tool
calls, encrypted reasoning). Non-streaming turns were stored correctly.
**Fix:** the pump captures the turn's IR deltas and rebuilds the payload through
`ResponsesStreamEncoder::rebuild_stored_payload`, the same rebuild the Python
performs, so the stored object matches the terminal object the client saw.

---

### 622. Rust backend: a connect-time stream failure leaked its reservations

**Severity:** 🟠 Medium · **Status: fixed**
**Files:** `wiwi-rust/crates/wiwi-server/src/app.rs` (`start_stream`)

**Trigger:** a streaming request whose first delta is a `StreamError` (upstream
down, refused before output). The context returned by the pump was dropped, so
the request was never logged and the budget reserved at admission stayed held
against the key until restart.
**Fix:** the pump is joined, the context marked 502 and logged, and the budget
reservation released, mirroring the non-streaming refusal path. Regression:
`connect_time_stream_failure_is_a_json_502`.

---

### 623. Rust backend: `Retry-After` was dropped on upstream errors

**Severity:** 🟡 Low · **Status: fixed**
**Files:** `wiwi-rust/crates/wiwi-server/src/app.rs` (`run_chat_like`)

**Trigger:** an upstream refusal stating a retry window (429, 529, a spent
quota). The Python sends `Retry-After: int(max(1.0, retry_after))`; the Rust
read the value and discarded it, so clients backed off on their own schedule.
**Fix:** the header is set from the same rounding.

---

### 624. Rust backend: request bodies were capped at axum's 2 MiB default

**Severity:** 🟡 Low · **Status: fixed**
**Files:** `wiwi-rust/crates/wiwi-server/src/app.rs` (`create_app`, `json_body`)

**Trigger:** a request body over 2 MiB. `max_request_body_mb` defaults to 50,
but bodies arrived through axum's `Bytes` extractor, whose own 2 MiB limit sat
in front of `json_body`: a larger configured cap had no effect, and an
oversized body got axum's plain-text rejection instead of a 413 in the caller's
dialect.
**Fix:** the extractor default is disabled; `json_body` is the single enforcement
point. Regression: `oversized_body_is_a_dialect_413_not_the_extractor_default`.

---

### 625. Rust backend: the test gate was red and unenforced

**Severity:** 🟡 Low · **Status: fixed**
**Files:** `wiwi-rust/crates/wiwi-server/src/route_inventory.rs`,
`wiwi-rust/crates/wiwi-providers/src/{legacy_version,opencode_version}.rs`,
`.github/workflows/ci.yml`

**Trigger:** `cargo test --workspace` failed two tests. The route tripwire
asserted 54 `/admin` routes while Python, the inventory and the app all served
55 (`/admin/stats/keys-usage`). `legacy_version`'s tests seeded and reset one
process-wide cache concurrently, failing only in a full-crate run. No cargo job
existed in CI, so neither could be caught.
**Fix:** the tripwire and README carry 55 (71 routes); the cache tests in both
version modules run under a module test lock; CI runs `cargo fmt --check`,
`cargo clippy --workspace --all-targets -- -D warnings` and the test suite. The
workspace is now formatted, clippy-clean (162 warning lines before), carries no
unused dependency, and the std lock-poison `unwrap()`s are gone (those files use
`parking_lot`).

---

### 626. Singleflight callers crossed response ids by mutating a shared payload dict

**Severity:** 🔴 High · **Status: fixed**
**Files:** `wiwi/server/app.py` (singleflight waiter branch), `wiwi/cache/hit_rebase.py`

**Trigger:** two or more concurrent identical non-streaming Responses requests
coalesced by `singleflight`. Leader and every waiter received the *same*
`FlightResult.payload` dict in memory; each waiter ran in-place
`rebase_cached_body(result.payload, ctx.request_id)` and then awaited
`response_store.put(...)` before `ORJSONResponse(served)` serialized it. Across
that await another waiter (or a later woken waiter racing the leader's own
`cache.set` / `response_store.put` awaits before `ORJSONResponse(payload)`)
re-overwrote `id`, handing a caller someone else's `resp_...` id — a dangling
or wrong-owner handle for `GET /v1/responses/{id}` and `previous_response_id`.
**Fix:** the singleflight waiter path passes `dict(result.payload)` (a fresh
shallow copy; rebase only rewrites top-level `id`/`created`/`created_at`), so
`result.payload` itself is never mutated after publication. Regression:
`tests/test_fix_round236.py::test_singleflight_callers_get_their_own_response_ids`.

---

### 627. Cache-bypass header still joined singleflight

**Severity:** 🟡 Low · **Status: fixed**
**Files:** `wiwi/server/app.py` (`flight_key` admission)

**Trigger:** a request carrying `cache_settings.bypass_header` (`x-wiwi-no-cache`)
skipped the response-cache read, but `flight_key` was still computed, so it
joined an in-flight flight (or led one for a concurrent non-bypassing caller)
instead of making its own upstream call.
**Fix:** `and not cache_bypass` added to the `flight_key` condition. Regression:
`tests/test_fix_round236.py::test_cache_bypass_header_also_bypasses_singleflight`.

---

### 628. Singleflight logged "Future exception was never retrieved" on unjoined failures

**Severity:** 🟢 Trivial · **Status: fixed**
**Files:** `wiwi/cache/singleflight.py` (`SingleFlight.run` leader error branch)

**Trigger:** a singleflight leader raised an upstream error with zero current
waiters. The leader called `fut.set_exception(e)` and re-raised `e` directly
(never awaiting `fut`), leaving the future's exception unretrieved for asyncio's
GC callback.
**Fix:** `fut.set_exception(e)` runs only when `self._waiters.get(key, 0) > 0`
(no task switch between the check and `set_exception`). Regression:
`tests/test_fix_round236.py::test_leader_failure_without_waiters_sets_no_unretrieved_exception`.

---

### 629. Memory response cache TTL used wall-clock time

**Severity:** 🟢 Trivial · **Status: fixed**
**Files:** `wiwi/cache/response_cache.py` (`MemoryResponseCache`)

**Trigger:** a backward system clock step (`NTP` correction or `settimeofday`)
made `time.time() - entry.stored_at > ttl_s` stay false indefinitely, keeping
expired cache entries alive past their TTL.
**Fix:** expiry is tracked as a per-key `time.monotonic()` deadline computed at
`set()` time from `ttl_s` minus any already-elapsed age from `entry.stored_at`
(preserving backdated-`stored_at` insertion semantics); deadlines are removed
on every eviction/delete/clear path. Regression:
`tests/test_fix_round236.py::test_memory_cache_ttl_survives_backward_wall_clock_jump`.
