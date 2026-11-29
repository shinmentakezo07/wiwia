//! Port of `wiwi/ratelimit/memory.py` — sliding-window rpm/tpm counters with
//! global + per-key scopes.
//!
//! Python serializes per-key operations through sharded `asyncio.Lock`s and
//! a global lock. One `std::sync::Mutex` over the window map is
//! behaviorally identical (every operation below is synchronous, so no lock
//! is held across an await) and cannot deadlock: the shard-then-global
//! acquisition order the Python documents exists only to order two locks.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use crate::clock::monotonic;

pub mod clock;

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
                let removed = self.events.pop_front().unwrap();
                self.total -= removed.tokens;
            } else {
                break;
            }
        }
    }

    fn find_event(&mut self, request_id: &str) -> Option<&mut Event> {
        self.events
            .iter_mut()
            .rev()
            .find(|e| e.request_id == request_id)
    }

    fn newest_estimated(&mut self) -> Option<&mut Event> {
        self.events.iter_mut().rev().find(|e| e.estimated)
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

#[derive(Debug, Default)]
struct Inner {
    windows: HashMap<String, Window>,
    last_sweep: f64,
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
        let now = monotonic();
        let mut inner = self.inner.lock().unwrap();
        Self::sweep(&mut inner, now);
        // (scope, limit, is_token)
        let mut checks: Vec<(String, i64, bool)> = Vec::new();
        // Global scopes keep the truthy test: 0 has always meant "cap off".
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
        let now = monotonic();
        let actual = tokens.max(0);
        let mut inner = self.inner.lock().unwrap();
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
        let now = monotonic();
        let mut inner = self.inner.lock().unwrap();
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
        for scope in [Some("global:tpm".to_string()), key_tpm].into_iter().flatten() {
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
            .unwrap()
            .windows
            .get(scope)
            .map(|w| w.total)
            .unwrap_or(0)
    }

    pub fn window_count(&self) -> usize {
        self.inner.lock().unwrap().windows.len()
    }
}

/// Port of `compute_retry_after_seconds` (the Redis backend's shared helper;
/// kept for API parity).
pub fn compute_retry_after_seconds(oldest_ts: Option<f64>, now: f64) -> i64 {
    match oldest_ts {
        Some(ts) => ((60.0 - (now - ts)).max(1.0) as i64 + 1).min(60),
        None => 60,
    }
}

/// Port of `RedisRateLimiter`'s degraded mode: when Redis is configured but
/// unreachable the Python falls back to in-memory caps rather than refusing
/// traffic. This port has no Redis client wired yet, so it always takes the
/// local path (documented in the crate README).
pub struct RedisRateLimiter {
    local: RateLimiter,
}

impl RedisRateLimiter {
    pub fn new(_redis_url: &str, global_rpm: Option<i64>, global_tpm: Option<i64>) -> Self {
        tracing::warn!(
            "redis rate limiting is not wired in this build; using per-process windows"
        );
        RedisRateLimiter { local: RateLimiter::new(global_rpm, global_tpm) }
    }

    pub fn check(
        &self,
        key_id: &str,
        key_rpm: Option<i64>,
        key_tpm: Option<i64>,
        est_tokens: i64,
        request_id: &str,
    ) -> (bool, i64) {
        self.local.check(key_id, key_rpm, key_tpm, est_tokens, request_id)
    }

    pub fn record_tokens(&self, key_id: &str, tokens: i64, request_id: &str) {
        self.local.record_tokens(key_id, tokens, request_id);
    }

    pub fn release(&self, key_id: &str, request_id: &str) {
        self.local.release(key_id, request_id);
    }
}

/// Either backend, as the app holds it.
pub enum Limiter {
    Memory(RateLimiter),
    Redis(RedisRateLimiter),
}

impl Limiter {
    pub fn check(
        &self,
        key_id: &str,
        key_rpm: Option<i64>,
        key_tpm: Option<i64>,
        est_tokens: i64,
        request_id: &str,
    ) -> (bool, i64) {
        match self {
            Limiter::Memory(l) => l.check(key_id, key_rpm, key_tpm, est_tokens, request_id),
            Limiter::Redis(l) => l.check(key_id, key_rpm, key_tpm, est_tokens, request_id),
        }
    }

    pub fn record_tokens(&self, key_id: &str, tokens: i64, request_id: &str) {
        match self {
            Limiter::Memory(l) => l.record_tokens(key_id, tokens, request_id),
            Limiter::Redis(l) => l.record_tokens(key_id, tokens, request_id),
        }
    }

    pub fn release(&self, key_id: &str, request_id: &str) {
        match self {
            Limiter::Memory(l) => l.release(key_id, request_id),
            Limiter::Redis(l) => l.release(key_id, request_id),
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
}
