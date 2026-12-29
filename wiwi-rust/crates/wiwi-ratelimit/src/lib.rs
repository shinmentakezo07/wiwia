//! Port of `wiwi/ratelimit/memory.py` — sliding-window rpm/tpm counters with
//! global + per-key scopes.
//!
//! Python serializes per-key operations through sharded `asyncio.Lock`s and
//! a global lock. One `std::sync::Mutex` over the window map is
//! behaviorally identical (every operation below is synchronous, so no lock
//! is held across an await) and cannot deadlock: the shard-then-global
//! acquisition order the Python documents exists only to order two locks.

use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};

use crate::clock::monotonic;

pub mod clock;
pub mod redis;

/// Minimum seconds between full sweep passes of the window map.
const SWEEP_INTERVAL_S: f64 = 5.0;
const WINDOW_S: f64 = 60.0;
const MAX_WINDOWS: usize = 10_000;

/// Port of `_Event`.
#[derive(Debug, Clone)]
pub struct Event {
    pub ts: f64,
    /// 1 for rpm events.
    pub tokens: i64,
    /// True until `record_tokens` confirms actual usage.
    pub estimated: bool,
    /// Tags the reservation so `record_tokens` can match it.
    pub request_id: String,
}

/// Port of `_Window`.
#[derive(Debug, Default)]
pub struct Window {
    pub events: VecDeque<Event>,
    pub is_token: bool,
    /// Running token total, kept in sync by append/prune so `count` is O(1).
    pub total: i64,
}

impl Window {
    pub fn count(&self) -> i64 {
        self.total
    }

    fn prune(&mut self, now: f64) {
        let cutoff = now - WINDOW_S;
        while let Some(front) = self.events.front() {
            if front.ts < cutoff {
                let removed = self.events.pop_front().expect("front() just returned Some");
                self.total -= removed.tokens;
            } else {
                break;
            }
        }
    }

    fn find_refund(&mut self, request_id: &str) -> Option<usize> {
        if request_id.is_empty() {
            return self.events.iter().rposition(|e| e.estimated);
        }
        self.events
            .iter()
            .rposition(|e| e.request_id == request_id && e.estimated)
    }

    fn drop_at(&mut self, index: usize) {
        if let Some(removed) = self.events.remove(index) {
            self.total = (self.total - removed.tokens).max(0);
        }
    }
}

#[derive(Debug)]
struct Inner {
    windows: HashMap<String, Window>,
    last_sweep: f64,
}

impl Default for Inner {
    fn default() -> Self {
        Inner {
            windows: HashMap::new(),
            // Python sets `_last_sweep = 0.0` against `time.monotonic()` (system
            // uptime, > 5 s on any booted host). `clock::monotonic` starts near
            // 0.0 at process start, so a 0.0 seed would suppress the first
            // over-cap sweep for 5 s.
            last_sweep: f64::NEG_INFINITY,
        }
    }
}

/// Port of `RateLimiter`.
#[derive(Debug)]
pub struct RateLimiter {
    pub global_rpm: Option<i64>,
    pub global_tpm: Option<i64>,
    inner: Mutex<Inner>,
}

impl RateLimiter {
    pub fn new(global_rpm: Option<i64>, global_tpm: Option<i64>) -> Self {
        RateLimiter {
            global_rpm,
            global_tpm,
            inner: Mutex::new(Inner::default()),
        }
    }

    fn sweep(inner: &mut Inner, now: f64) {
        if inner.windows.len() < MAX_WINDOWS {
            return;
        }
        if now - inner.last_sweep < SWEEP_INTERVAL_S {
            return;
        }
        inner.last_sweep = now;
        let stale: Vec<String> = inner
            .windows
            .iter_mut()
            .filter_map(|(scope, w)| {
                w.prune(now);
                if w.events.is_empty() {
                    Some(scope.clone())
                } else {
                    None
                }
            })
            .collect();
        for scope in stale {
            inner.windows.remove(&scope);
        }
    }

    fn window<'a>(inner: &'a mut Inner, scope: &str, is_token: bool) -> &'a mut Window {
        inner
            .windows
            .entry(scope.to_string())
            .or_insert_with(|| Window {
                is_token,
                ..Default::default()
            })
    }

    /// Returns `(allowed, retry_after_seconds)`.
    ///
    /// Atomic against itself and against [`RateLimiter::record_tokens`], so two
    /// concurrent callers cannot both pass when only one slot is free.
    pub fn check(
        &self,
        key_id: &str,
        key_rpm: Option<i64>,
        key_tpm: Option<i64>,
        est_tokens: i64,
        request_id: &str,
    ) -> (bool, i64) {
        self.check_at(
            monotonic(),
            key_id,
            key_rpm,
            key_tpm,
            est_tokens,
            request_id,
        )
    }

    fn check_at(
        &self,
        now: f64,
        key_id: &str,
        key_rpm: Option<i64>,
        key_tpm: Option<i64>,
        est_tokens: i64,
        request_id: &str,
    ) -> (bool, i64) {
        let mut inner = self.inner.lock();
        Self::sweep(&mut inner, now);
        // (scope, limit, is_token)
        let mut checks: Vec<(String, i64, bool)> = Vec::new();
        // Global scopes keep the truthy test: 0 has always meant "cap off"
        // (`memory.py` `if self.global_rpm:` — negative values are truthy and
        // then fail the `limit <= 0` guard below).
        if let Some(rpm) = self.global_rpm.filter(|v| *v != 0) {
            checks.push(("global:rpm".to_string(), rpm, false));
        }
        if let Some(tpm) = self.global_tpm.filter(|v| *v != 0) {
            checks.push(("global:tpm".to_string(), tpm, true));
        }
        // Key-scoped limits are tested with `is not None`, not for truthiness:
        // a stored `rpm: 0` must fail closed (AUDIT #163).
        if let Some(rpm) = key_rpm {
            checks.push((format!("{key_id}:rpm"), rpm, false));
        }
        if let Some(tpm) = key_tpm {
            checks.push((format!("{key_id}:tpm"), tpm, true));
        }
        // Python `memory.py` resolves every `self._window(...)` into `checks`
        // BEFORE the admission loop, so even a request refused by the first
        // scope still materialises the remaining (empty) windows.
        for (scope, _, is_token) in &checks {
            Self::window(&mut inner, scope, *is_token);
        }
        for (scope, limit, is_token) in &checks {
            let w = Self::window(&mut inner, scope, *is_token);
            if *limit <= 0 {
                return (false, 60);
            }
            w.prune(now);
            let cost = if *is_token { est_tokens } else { 1 };
            if w.count() + cost > *limit {
                let retry_after = match w.events.front() {
                    Some(front) => (60.0 - (now - front.ts)).max(1.0) as i64 + 1,
                    // Empty window after pruning: the request itself exceeds
                    // the limit, so nothing ages out sooner.
                    None => 60,
                };
                return (false, retry_after.min(60));
            }
        }
        // Reserve: one event per rpm scope; an estimated-cost event per tpm
        // scope.
        for (scope, _limit, is_token) in &checks {
            let w = Self::window(&mut inner, scope, *is_token);
            let tokens = if w.is_token { est_tokens.max(0) } else { 1 };
            w.events.push_back(Event {
                ts: now,
                tokens,
                estimated: true,
                request_id: request_id.to_string(),
            });
            w.total += tokens;
        }
        (true, 0)
    }

    /// Post-request confirmation: replace the matching estimated reservation
    /// with the actual usage, or append it when the reservation has aged out.
    pub fn record_tokens(&self, key_id: &str, tokens: i64, request_id: &str) {
        self.record_tokens_at(monotonic(), key_id, tokens, request_id);
    }

    fn record_tokens_at(&self, now: f64, key_id: &str, tokens: i64, request_id: &str) {
        let actual = tokens.max(0);
        let mut inner = self.inner.lock();
        for scope in ["global:tpm", &format!("{key_id}:tpm")] {
            let Some(w) = inner.windows.get_mut(scope) else {
                continue;
            };
            if !w.is_token {
                continue;
            }
            w.prune(now);
            // With an id: match *only* that id (AUDIT #32); otherwise append
            // rather than adopt another request's estimate.
            let pos = if request_id.is_empty() {
                w.events.iter().rposition(|e| e.estimated)
            } else {
                w.events.iter().rposition(|e| e.request_id == request_id)
            };
            match pos {
                Some(pos) => {
                    let old = w.events[pos].tokens;
                    w.total += actual - old;
                    w.events[pos].tokens = actual;
                    w.events[pos].estimated = false;
                }
                None => {
                    w.events.push_back(Event {
                        ts: now,
                        tokens: actual,
                        estimated: false,
                        request_id: request_id.to_string(),
                    });
                    w.total += actual;
                }
            }
        }
    }

    /// Refund a reservation whose upstream call never consumed tokens.
    pub fn release(&self, key_id: &str, request_id: &str) {
        self.release_at(monotonic(), key_id, request_id);
    }

    fn release_at(&self, now: f64, key_id: &str, request_id: &str) {
        let mut inner = self.inner.lock();
        let key_tpm = if key_id.is_empty() {
            None
        } else {
            Some(format!("{key_id}:tpm"))
        };
        let key_rpm = if key_id.is_empty() {
            None
        } else {
            Some(format!("{key_id}:rpm"))
        };
        for scope in [Some("global:tpm".to_string()), key_tpm]
            .into_iter()
            .flatten()
        {
            if let Some(w) = inner.windows.get_mut(&scope) {
                if !w.is_token {
                    continue;
                }
                w.prune(now);
                if let Some(pos) = w.find_refund(request_id) {
                    w.drop_at(pos);
                }
            }
        }
        for scope in [key_rpm, Some("global:rpm".to_string())]
            .into_iter()
            .flatten()
        {
            if let Some(w) = inner.windows.get_mut(&scope) {
                w.prune(now);
                if let Some(pos) = w.find_refund(request_id) {
                    w.drop_at(pos);
                }
            }
        }
    }

    /// Test/admin view of one scope's running total.
    pub fn scope_total(&self, scope: &str) -> i64 {
        self.inner
            .lock()
            .windows
            .get(scope)
            .map(|w| w.total)
            .unwrap_or(0)
    }

    pub fn window_count(&self) -> usize {
        self.inner.lock().windows.len()
    }
}

/// Port of `compute_retry_after_seconds` (the Redis backend's shared helper;
/// kept for API parity).
pub fn compute_retry_after_seconds(oldest_ts: Option<f64>, now: f64) -> i64 {
    match oldest_ts {
        // Python: max(1, min(window_s, int(seconds_until_free) + 1)).
        Some(ts) => ((60.0 - (now - ts)) as i64 + 1).clamp(1, 60),
        None => 60,
    }
}

/// Port of `RedisRateLimiter` (`wiwi/ratelimit/redis.py`): sorted-set
/// sliding windows with per-scope reservation hashes, degrading to the
/// in-memory backend whenever Redis is unusable.
pub use crate::redis::RedisRateLimiter;

/// Either backend, as the app holds it. The methods are async because the
/// Redis backend talks to the network; the memory backend completes without
/// ever yielding.
pub enum Limiter {
    Memory(RateLimiter),
    Redis(Box<RedisRateLimiter>),
}

impl Limiter {
    pub async fn check(
        &self,
        key_id: &str,
        key_rpm: Option<i64>,
        key_tpm: Option<i64>,
        est_tokens: i64,
        request_id: &str,
    ) -> (bool, i64) {
        match self {
            Limiter::Memory(l) => l.check(key_id, key_rpm, key_tpm, est_tokens, request_id),
            Limiter::Redis(l) => {
                l.check(key_id, key_rpm, key_tpm, est_tokens, request_id)
                    .await
            }
        }
    }

    pub async fn record_tokens(&self, key_id: &str, tokens: i64, request_id: &str) {
        match self {
            Limiter::Memory(l) => l.record_tokens(key_id, tokens, request_id),
            Limiter::Redis(l) => l.record_tokens(key_id, tokens, request_id).await,
        }
    }

    pub async fn release(&self, key_id: &str, request_id: &str) {
        match self {
            Limiter::Memory(l) => l.release(key_id, request_id),
            Limiter::Redis(l) => l.release(key_id, request_id).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpm_cap_rejects_and_reports_a_horizon() {
        let l = RateLimiter::new(None, None);
        assert_eq!(l.check("k", Some(2), None, 0, "r1"), (true, 0));
        assert_eq!(l.check("k", Some(2), None, 0, "r2"), (true, 0));
        let (ok, retry) = l.check("k", Some(2), None, 0, "r3");
        assert!(!ok);
        assert!((1..=60).contains(&retry), "{retry}");
    }

    #[test]
    fn record_tokens_replaces_the_estimate() {
        let l = RateLimiter::new(None, Some(100));
        assert!(l.check("k", None, Some(100), 60, "r1").0);
        l.record_tokens("k", 40, "r1");
        assert_eq!(l.scope_total("k:tpm"), 40);
        assert_eq!(l.scope_total("global:tpm"), 40);
        // A second settle adjusts rather than appends.
        l.record_tokens("k", 45, "r1");
        assert_eq!(l.scope_total("k:tpm"), 45);
    }

    #[test]
    fn release_refunds_only_estimated_events() {
        let l = RateLimiter::new(None, Some(100));
        assert!(l.check("k", None, Some(100), 50, "r1").0);
        l.record_tokens("k", 50, "r1");
        l.release("k", "r1");
        // Confirmed usage is not refundable (AUDIT #48).
        assert_eq!(l.scope_total("k:tpm"), 50);

        assert!(l.check("k", None, Some(100), 30, "r2").0);
        l.release("k", "r2");
        assert_eq!(l.scope_total("k:tpm"), 50);
    }

    #[test]
    fn a_stale_id_never_refunds_another_requests_slot() {
        let l = RateLimiter::new(None, None);
        assert!(l.check("k", Some(10), None, 0, "r2").0);
        // r1's own event is gone (or was never admitted): refunding must not
        // pop r2's live reservation.
        l.release("k", "r1");
        assert_eq!(l.scope_total("k:rpm"), 1);
    }

    #[test]
    fn a_zero_limit_fails_closed() {
        let l = RateLimiter::new(None, None);
        let (ok, retry) = l.check("k", Some(0), None, 0, "r1");
        assert!(!ok);
        assert_eq!(retry, 60);
    }

    #[test]
    fn global_scope_counts_every_key() {
        let l = RateLimiter::new(Some(2), None);
        assert!(l.check("a", None, None, 0, "r1").0);
        assert!(l.check("b", None, None, 0, "r2").0);
        assert!(!l.check("c", None, None, 0, "r3").0);
        assert_eq!(l.scope_total("global:rpm"), 2);
    }

    #[test]
    fn redis_retry_after_matches_python_truncation() {
        // Remaining < 1 s truncates to 0 then adds 1 (not the memory
        // backend's max(1.0)-before-cast schedule).
        assert_eq!(compute_retry_after_seconds(Some(100.5), 160.0), 1);
        assert_eq!(compute_retry_after_seconds(Some(100.0), 160.0), 1);
        assert_eq!(compute_retry_after_seconds(Some(100.0), 130.0), 31);
        assert_eq!(compute_retry_after_seconds(Some(100.0), 200.0), 1);
        assert_eq!(compute_retry_after_seconds(None, 160.0), 60);
    }

    #[test]
    fn memory_retry_after_truncation_and_exact_sixty_second_boundary() {
        // memory.py: `int(max(1.0, 60.0 - (now - w.events[0].ts))) + 1`,
        // then `min(retry_after, 60)`; prune removes only `ts < now - 60`.
        let l = RateLimiter::new(None, None);
        assert_eq!(l.check_at(1000.0, "k", Some(2), None, 0, "r1"), (true, 0));
        assert_eq!(l.check_at(1000.0, "k", Some(2), None, 0, "r2"), (true, 0));

        assert_eq!(l.check_at(1029.5, "k", Some(2), None, 0, "r3"), (false, 31));
        // Exact 30.0 s remaining still gets `+ 1`.
        assert_eq!(l.check_at(1030.0, "k", Some(2), None, 0, "r3"), (false, 31));
        assert_eq!(l.check_at(1030.1, "k", Some(2), None, 0, "r3"), (false, 30));
        // Sub-second remainder clamps to 1.0 BEFORE int() + 1, so a non-empty
        // memory window's minimum horizon is 2 (never 1).
        assert_eq!(l.check_at(1059.5, "k", Some(2), None, 0, "r3"), (false, 2));
        // ts == now - 60 is still live (`ts < cutoff` is strict).
        assert_eq!(l.check_at(1060.0, "k", Some(2), None, 0, "r3"), (false, 2));
        // Refusals never reserve an RPM event.
        assert_eq!(l.scope_total("k:rpm"), 2);

        assert_eq!(l.check_at(1060.001, "k", Some(2), None, 0, "r3"), (true, 0));
        assert_eq!(l.scope_total("k:rpm"), 1);
    }

    #[test]
    fn rejected_tpm_check_does_not_consume_rpm_or_other_scope_tokens() {
        let l = RateLimiter::new(Some(10), Some(100));
        assert_eq!(
            l.check_at(1000.0, "k", Some(5), Some(100), 80, "r1"),
            (true, 0)
        );
        // 80 + 50 > global_tpm (100): refused at global:tpm before any reserve.
        let (ok, retry) = l.check_at(1001.0, "k", Some(5), Some(100), 50, "r2");
        assert!(!ok);
        assert!((1..=60).contains(&retry));
        assert_eq!(l.scope_total("global:rpm"), 1);
        assert_eq!(l.scope_total("k:rpm"), 1);
        assert_eq!(l.scope_total("global:tpm"), 80);
        assert_eq!(l.scope_total("k:tpm"), 80);

        // A request that fits after the reconciliation is admitted normally.
        l.record_tokens_at(1002.0, "k", 20, "r1");
        assert_eq!(
            l.check_at(1002.0, "k", Some(5), Some(100), 50, "r3"),
            (true, 0)
        );
        assert_eq!(l.scope_total("k:rpm"), 2);
        assert_eq!(l.scope_total("global:rpm"), 2);
    }

    #[test]
    fn key_zero_negative_and_global_truthiness_rules() {
        let l = RateLimiter::new(None, None);
        assert_eq!(l.check_at(0.0, "k", Some(0), None, 0, "r"), (false, 60));
        assert_eq!(l.check_at(0.0, "k", Some(-3), None, 0, "r"), (false, 60));
        assert_eq!(l.check_at(0.0, "k", None, Some(0), 0, "r"), (false, 60));

        // Oversized est_tokens on an empty window returns the full 60 s window.
        assert_eq!(
            l.check_at(0.0, "k", None, Some(100), 500, "big"),
            (false, 60)
        );
        assert_eq!(l.scope_total("k:tpm"), 0);

        // Python `cost = est_tokens` in the budget check is NOT clamped, while
        // the reserved event stores `max(0, est_tokens)`.
        assert_eq!(
            l.check_at(0.0, "k2", Some(1), Some(100), -50, "neg"),
            (true, 0)
        );
        assert_eq!(l.scope_total("k2:tpm"), 0);
        assert_eq!(l.scope_total("k2:rpm"), 1);

        // Global 0 means cap off (truthy check); global negative is truthy and
        // fails closed via `limit <= 0`.
        let off = RateLimiter::new(Some(0), Some(0));
        for i in 0..5 {
            assert!(
                off.check_at(0.0, "k", None, None, 10_000, &format!("r{i}"))
                    .0
            );
        }
        assert_eq!(off.window_count(), 0);

        let neg_global = RateLimiter::new(Some(-1), None);
        assert_eq!(
            neg_global.check_at(0.0, "k", None, None, 0, "r"),
            (false, 60)
        );
    }

    #[test]
    fn rejected_first_scope_still_materialises_all_checked_windows() {
        // memory.py builds `checks` with `self._window(...)` before the loop.
        let l = RateLimiter::new(Some(1), Some(50));
        assert!(l.check_at(0.0, "first", None, None, 0, "a").0);
        assert_eq!(
            l.check_at(1.0, "k", Some(5), Some(100), 10, "b"),
            (false, 60)
        );
        let inner = l.inner.lock();
        for scope in ["global:rpm", "global:tpm", "k:rpm", "k:tpm"] {
            assert!(inner.windows.contains_key(scope), "missing {scope}");
        }
        assert_eq!(inner.windows["global:tpm"].total, 0);
        assert_eq!(inner.windows["k:tpm"].total, 0);
        assert_eq!(inner.windows["k:rpm"].total, 0);
    }

    #[test]
    fn record_tokens_strict_id_match_append_fallback_and_idless_estimate() {
        let l = RateLimiter::new(Some(10), Some(1000));
        assert!(l.check_at(0.0, "k", Some(10), Some(1000), 50, "r1").0);
        assert!(l.check_at(1.0, "k", Some(10), Some(1000), 40, "r2").0);

        // Unknown id must NOT adopt another request's estimate (AUDIT #32):
        // append a confirmed event instead.
        l.record_tokens_at(2.0, "k", 30, "missing");
        assert_eq!(l.scope_total("k:tpm"), 120);
        assert_eq!(l.scope_total("global:tpm"), 120);

        // Matching id adjusts the live estimate and confirms it.
        l.record_tokens_at(3.0, "k", 35, "r2");
        assert_eq!(l.scope_total("k:tpm"), 115);

        // Reconciling again with the same id adjusts in place (no duplicate).
        l.record_tokens_at(3.5, "k", 25, "r2");
        assert_eq!(l.scope_total("k:tpm"), 105);
        assert_eq!(l.scope_total("global:tpm"), 105);

        // `release` never refunds confirmed TPM usage, but RPM events stay
        // estimated and ARE refunded for that request id (AUDIT #48).
        l.release_at(4.0, "k", "r2");
        assert_eq!(l.scope_total("k:tpm"), 105);
        assert_eq!(l.scope_total("k:rpm"), 1);
        assert_eq!(l.scope_total("global:rpm"), 1);

        // Id-less reconcile replaces only the newest *estimated* event (r1:
        // 50 -> 10); once none remain it appends a confirmed event.
        l.record_tokens_at(5.0, "k", 10, "");
        assert_eq!(l.scope_total("k:tpm"), 65);
        l.record_tokens_at(6.0, "k", 10, "");
        assert_eq!(l.scope_total("k:tpm"), 75);
    }

    #[test]
    fn record_tokens_after_reservation_aged_out_appends_actual_usage() {
        let l = RateLimiter::new(None, None);
        assert_eq!(l.check_at(0.0, "k", None, Some(100), 80, "r1"), (true, 0));
        l.record_tokens_at(60.01, "k", 25, "r1");
        assert_eq!(l.scope_total("k:tpm"), 25);
        l.release_at(60.02, "k", "r1");
        assert_eq!(l.scope_total("k:tpm"), 25);
    }

    #[test]
    fn release_with_empty_key_id_refunds_only_global_scopes() {
        // memory.py `release("")` skips key-scoped scopes (`":tpm"`/`":rpm"`)
        // but still refunds the global windows that `check("")` reserved in.
        let l = RateLimiter::new(Some(5), Some(100));
        assert_eq!(l.check_at(0.0, "", None, Some(80), 80, "r1"), (true, 0));
        assert_eq!(l.scope_total(":tpm"), 80);
        l.release_at(1.0, "", "r1");
        assert_eq!(l.scope_total("global:rpm"), 0);
        assert_eq!(l.scope_total("global:tpm"), 0);
        assert_eq!(l.scope_total(":tpm"), 80);
    }

    #[test]
    fn sweep_is_throttled_and_reclaims_only_empty_windows() {
        let l = RateLimiter::new(None, None);
        for i in 0..MAX_WINDOWS {
            assert!(
                l.check_at(100.0, &format!("k{i}"), Some(10), None, 0, "r")
                    .0
            );
        }
        // 10_000th insertion ran one sweep; a fresh empty window right after
        // is NOT swept because of the 5 s throttle (`_SWEEP_INTERVAL_S`).
        assert_eq!(
            l.check_at(100.0, "parked", Some(0), None, 0, "x"),
            (false, 60)
        );
        assert_eq!(l.window_count(), MAX_WINDOWS + 1);

        // Once the interval elapses and the windows have aged out, one pass
        // reclaims every empty window; the new admission itself stays.
        assert_eq!(l.check_at(200.0, "fresh", Some(5), None, 0, "r"), (true, 0));
        assert_eq!(l.window_count(), 1);
        assert_eq!(l.scope_total("fresh:rpm"), 1);
    }
}
