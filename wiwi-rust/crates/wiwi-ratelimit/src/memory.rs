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

#[cfg(test)]
mod tests;
