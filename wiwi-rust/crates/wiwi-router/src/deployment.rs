//! Port of the deployment half of `wiwi/router/router.py`: `_DepEvent`,
//! `_DepWindow`, `Deployment` (per-deployment rpm/tpm sliding windows,
//! cooldown/failure streak, concurrency accounting, latency window).

use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{Map, Value};
use wiwi_config::models::{RouterSettings, StringMap};

use crate::clock::monotonic;
use crate::key::ProviderAccount;

/// Per-deployment rpm/tpm windows are 60s sliding windows, matching the
/// virtual-key limiter so both caps describe the same "per minute" interval.
pub const WINDOW_S: f64 = 60.0;

/// Source of deployment identities. Python keys its affinity maps and WRR
/// cursors by `id(deployment)`; a stable monotonic id is the faithful
/// equivalent (and, unlike a recycled pointer, can never be inherited).
static NEXT_DEP_ID: AtomicU64 = AtomicU64::new(1);

fn next_dep_id() -> u64 {
    NEXT_DEP_ID.fetch_add(1, Ordering::Relaxed)
}

/// Port of `_DepEvent` — one reservation inside a deployment's window.
#[derive(Debug, Clone)]
pub struct DepEvent {
    pub ts: f64,
    pub tokens: i64,
    pub estimated: bool,
    pub request_id: String,
}

/// Port of `_DepWindow` — a 60s sliding window with an O(1) running total.
#[derive(Debug, Default)]
pub struct DepWindow {
    pub events: VecDeque<DepEvent>,
    pub total: i64,
}

impl DepWindow {
    pub fn prune(&mut self, now: f64) {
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

    pub fn add(&mut self, event: DepEvent) {
        self.total += event.tokens;
        self.events.push_back(event);
    }

    /// Newest *estimated* reservation — the fallback for id-less callers.
    ///
    /// Deliberately takes no request id: reaching for another live request's
    /// estimate is exactly the AUDIT #190 defect. Callers that carry an id must
    /// use [`DepWindow::find_event`] and, when that misses, *append*.
    pub fn newest_estimated(&mut self) -> Option<&mut DepEvent> {
        self.events.iter_mut().rev().find(|e| e.estimated)
    }

    /// Newest event for `request_id`, estimated or already settled.
    pub fn find_event(&mut self, request_id: &str) -> Option<&mut DepEvent> {
        if request_id.is_empty() {
            return None;
        }
        self.events
            .iter_mut()
            .rev()
            .find(|e| e.request_id == request_id)
    }

    /// Remove this request's reservation. Strict on identity; `estimated_only`
    /// additionally refuses to refund confirmed usage.
    pub fn drop_matching(&mut self, request_id: &str, estimated_only: bool) -> bool {
        if !request_id.is_empty() {
            if let Some(pos) = self
                .events
                .iter()
                .rposition(|e| e.request_id == request_id && (e.estimated || !estimated_only))
            {
                let removed = self
                    .events
                    .remove(pos)
                    .expect("rposition() just returned Some");
                self.total = (self.total - removed.tokens).max(0);
                return true;
            }
            return false;
        }
        if let Some(pos) = self
            .events
            .iter()
            .rposition(|e| e.estimated || !estimated_only)
        {
            let removed = self.events.remove(pos).unwrap();
            self.total = (self.total - removed.tokens).max(0);
            return true;
        }
        false
    }
}

#[derive(Debug, Default)]
struct DepState {
    fails: Vec<f64>,
    cooldown_until: f64,
    inflight: i64,
    probation: bool,
    latencies: VecDeque<f64>,
    rpm_window: Option<DepWindow>,
    tpm_window: Option<DepWindow>,
}

/// Port of `Deployment`.
pub struct Deployment {
    pub id: u64,
    pub group: String,
    pub provider: Arc<ProviderAccount>,
    pub model_id: String,
    pub weight: i64,
    pub rpm: Option<i64>,
    pub tpm: Option<i64>,
    pub timeout: Option<f64>,
    pub max_tokens: Option<i64>,
    pub extra_headers: StringMap,
    pub extra_body: Map<String, Value>,
    pub prompt_cache: bool,
    pub prompt_cache_min_tokens: Option<i64>,
    pub opencode_free_tier_cloak: bool,
    pub max_inflight: Option<i64>,
    state: Arc<Mutex<DepState>>,
}

impl std::fmt::Debug for Deployment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Deployment")
            .field("id", &self.id)
            .field("group", &self.group)
            .field("provider", &self.provider.name)
            .field("model_id", &self.model_id)
            .field("weight", &self.weight)
            .finish()
    }
}

impl Deployment {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        group: impl Into<String>,
        provider: Arc<ProviderAccount>,
        model_id: impl Into<String>,
        weight: i64,
        rpm: Option<i64>,
        tpm: Option<i64>,
        timeout: Option<f64>,
        max_tokens: Option<i64>,
        extra_headers: StringMap,
        extra_body: Map<String, Value>,
        prompt_cache: bool,
        prompt_cache_min_tokens: Option<i64>,
        opencode_free_tier_cloak: bool,
        max_inflight: Option<i64>,
    ) -> Self {
        Deployment {
            id: next_dep_id(),
            group: group.into(),
            provider,
            model_id: model_id.into(),
            weight,
            rpm,
            tpm,
            timeout,
            max_tokens,
            extra_headers,
            extra_body,
            prompt_cache,
            prompt_cache_min_tokens,
            opencode_free_tier_cloak,
            max_inflight,
            state: Arc::new(Mutex::new(DepState {
                latencies: VecDeque::new(),
                ..Default::default()
            })),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_with(
        &self,
        provider: Arc<ProviderAccount>,
        weight: i64,
        rpm: Option<i64>,
        tpm: Option<i64>,
        timeout: Option<f64>,
        max_tokens: Option<i64>,
        prompt_cache: bool,
    ) -> Arc<Deployment> {
        Arc::new(Deployment {
            id: self.id,
            group: self.group.clone(),
            provider,
            model_id: self.model_id.clone(),
            weight,
            rpm,
            tpm,
            timeout,
            max_tokens,
            extra_headers: self.extra_headers.clone(),
            extra_body: self.extra_body.clone(),
            prompt_cache,
            prompt_cache_min_tokens: self.prompt_cache_min_tokens,
            opencode_free_tier_cloak: self.opencode_free_tier_cloak,
            max_inflight: self.max_inflight,
            state: self.state.clone(),
        })
    }

    /// Same deployment identity and shared mutable state, bound to a new
    /// provider account instance (e.g. after a provider edit replaces the Arc).
    pub fn with_provider(&self, provider: Arc<ProviderAccount>) -> Arc<Deployment> {
        self.copy_with(
            provider,
            self.weight,
            self.rpm,
            self.tpm,
            self.timeout,
            self.max_tokens,
            self.prompt_cache,
        )
    }

    /// Same deployment identity and shared mutable state, with a new weight.
    pub fn with_weight(&self, weight: i64) -> Arc<Deployment> {
        self.copy_with(
            self.provider.clone(),
            weight,
            self.rpm,
            self.tpm,
            self.timeout,
            self.max_tokens,
            self.prompt_cache,
        )
    }

    /// Same deployment identity and shared mutable state, with updated limits.
    pub fn with_limits(
        &self,
        rpm: Option<i64>,
        tpm: Option<i64>,
        timeout: Option<f64>,
        max_tokens: Option<i64>,
        prompt_cache: bool,
    ) -> Arc<Deployment> {
        self.copy_with(
            self.provider.clone(),
            self.weight,
            rpm,
            tpm,
            timeout,
            max_tokens,
            prompt_cache,
        )
    }

    /// Whether this deployment declares any per-deployment cap.
    pub fn limited(&self) -> bool {
        self.rpm.unwrap_or(0) != 0 || self.tpm.unwrap_or(0) != 0
    }

    /// Resolve this deployment's concurrency ceiling. The model's own
    /// `max_inflight` wins over the router-wide default; `None` is uncapped.
    pub fn effective_max_inflight(&self, settings: &RouterSettings) -> Option<i64> {
        self.max_inflight.or(settings.max_inflight)
    }

    fn with_window<R>(&self, is_token: bool, f: impl FnOnce(&mut DepWindow) -> R) -> R {
        let mut st = self.state.lock();
        if is_token {
            let w = st.tpm_window.get_or_insert_with(DepWindow::default);
            f(w)
        } else {
            let w = st.rpm_window.get_or_insert_with(DepWindow::default);
            f(w)
        }
    }

    /// Whether admitting `est_tokens` would cross an rpm/tpm cap.
    pub fn rate_limited(&self, now: Option<f64>, est_tokens: i64) -> bool {
        if !self.limited() {
            return false;
        }
        let now = now.unwrap_or_else(monotonic);
        if let Some(rpm) = self.rpm.filter(|r| *r != 0) {
            let over = self.with_window(false, |w| {
                w.prune(now);
                w.total + 1 > rpm
            });
            if over {
                return true;
            }
        }
        if let Some(tpm) = self.tpm.filter(|t| *t != 0) {
            let over = self.with_window(true, |w| {
                w.prune(now);
                w.total + est_tokens.max(0) > tpm
            });
            if over {
                return true;
            }
        }
        false
    }

    /// Take this deployment's rpm/tpm slot for an admitted request. Both events
    /// start `estimated`.
    pub fn reserve_slot(&self, request_id: &str, est_tokens: i64) {
        if !self.limited() {
            return;
        }
        let now = monotonic();
        if self.rpm.filter(|r| *r != 0).is_some() {
            self.with_window(false, |w| {
                w.add(DepEvent {
                    ts: now,
                    tokens: 1,
                    estimated: true,
                    request_id: request_id.to_string(),
                })
            });
        }
        if self.tpm.filter(|t| *t != 0).is_some() {
            self.with_window(true, |w| {
                w.add(DepEvent {
                    ts: now,
                    tokens: est_tokens.max(0),
                    estimated: true,
                    request_id: request_id.to_string(),
                })
            });
        }
    }

    /// Mark this request complete: replace the tpm estimate with actual usage
    /// and stop either slot from being refundable.
    ///
    /// Resolved strictly by identity — id → any event carrying that id →
    /// **append** — so a request whose own reservation aged out writes its real
    /// usage as a new event instead of adopting another in-flight request's
    /// estimate (AUDIT #190). Idempotent for repeated settles: an existing
    /// event is *adjusted* to the new value.
    pub fn settle_tokens(&self, request_id: &str, tokens: i64) {
        if !self.limited() {
            return;
        }
        let now = monotonic();
        let tokens = tokens.max(0);
        if self.tpm.filter(|t| *t != 0).is_some() {
            self.with_window(true, |w| {
                w.prune(now);
                let pos = if request_id.is_empty() {
                    None
                } else {
                    w.events.iter().rposition(|e| e.request_id == request_id)
                };
                match pos {
                    Some(pos) => {
                        let old = w.events[pos].tokens;
                        w.total += tokens - old;
                        w.events[pos].tokens = tokens;
                        w.events[pos].estimated = false;
                    }
                    None => w.add(DepEvent {
                        ts: now,
                        tokens,
                        estimated: false,
                        request_id: request_id.to_string(),
                    }),
                }
            });
        }
        if self.rpm.filter(|r| *r != 0).is_some() {
            self.with_window(false, |w| {
                w.prune(now);
                for e in w.events.iter_mut().rev() {
                    if e.request_id == request_id {
                        e.estimated = false;
                        break;
                    }
                }
            });
        }
    }

    /// Refund an admitted-but-unpriced request's rpm/tpm slots. Only
    /// *estimated* events are refunded.
    pub fn release_slot(&self, request_id: &str) {
        if !self.limited() {
            return;
        }
        let now = monotonic();
        if self.tpm.filter(|t| *t != 0).is_some() {
            self.with_window(true, |w| {
                w.prune(now);
                w.drop_matching(request_id, true);
            });
        }
        if self.rpm.filter(|r| *r != 0).is_some() {
            self.with_window(false, |w| {
                w.prune(now);
                w.drop_matching(request_id, true);
            });
        }
    }

    /// Seconds until admission can succeed again, clamped to 1..60.
    ///
    /// Only a *saturated* window constrains the horizon, and admission needs
    /// every limited window to have room — so the answer is the latest of the
    /// saturated windows' clears (AUDIT #303).
    pub fn retry_after_s(&self, now: Option<f64>) -> i64 {
        let now = now.unwrap_or_else(monotonic);
        let mut st = self.state.lock();
        let mut horizon = 0.0f64;
        let mut saturated = false;
        for (is_token, limit) in [(true, self.tpm), (false, self.rpm)] {
            let Some(limit) = limit.filter(|l| *l != 0) else {
                continue;
            };
            let w = if is_token {
                st.tpm_window.get_or_insert_with(DepWindow::default)
            } else {
                st.rpm_window.get_or_insert_with(DepWindow::default)
            };
            w.prune(now);
            if w.total < limit {
                continue;
            }
            saturated = true;
            match w.events.front() {
                Some(front) => horizon = horizon.max(WINDOW_S - (now - front.ts)),
                None => horizon = horizon.max(WINDOW_S),
            }
        }
        drop(st);
        if !saturated {
            return 1;
        }
        (horizon as i64 + 1).clamp(1, 60)
    }

    /// `provider.healthy() and now >= cooldown_until`.
    pub fn available(&self) -> bool {
        self.available_at(monotonic())
    }

    /// `available` as of the monotonic time *now* — used by the retry loop to
    /// decide whether a backoff would end with anything pickable (AUDIT
    /// #628; port of `Deployment.available_at`).
    pub fn available_at(&self, now: f64) -> bool {
        if !self.provider.healthy_at(now) {
            return false;
        }
        let cooldown = self.state.lock().cooldown_until;
        now >= cooldown
    }

    /// Would admission accept a request for `est_tokens` at `now`?
    ///
    /// Non-mutating counterpart of `rate_limited` / `available_at` (port of
    /// `Deployment.admissible_at`): asks the windows as they would be at
    /// `now` (events older than the 60s window drop out of the sum) WITHOUT
    /// pruning them or creating windows, so a negative answer leaves the
    /// live state untouched.
    pub fn admissible_at(&self, now: f64, est_tokens: i64) -> bool {
        if !self.available_at(now) {
            return false;
        }
        if self.limited() {
            let cutoff = now - WINDOW_S;
            let st = self.state.lock();
            if let Some(rpm) = self.rpm.filter(|r| *r != 0) {
                let lived: i64 = st
                    .rpm_window
                    .as_ref()
                    .map(|w| {
                        w.events
                            .iter()
                            .filter(|e| e.ts >= cutoff)
                            .map(|e| e.tokens)
                            .sum()
                    })
                    .unwrap_or(0);
                if lived + 1 > rpm {
                    return false;
                }
            }
            if let Some(tpm) = self.tpm.filter(|t| *t != 0) {
                let lived: i64 = st
                    .tpm_window
                    .as_ref()
                    .map(|w| {
                        w.events
                            .iter()
                            .filter(|e| e.ts >= cutoff)
                            .map(|e| e.tokens)
                            .sum()
                    })
                    .unwrap_or(0);
                if lived + est_tokens.max(0) > tpm {
                    return false;
                }
            }
        }
        true
    }

    /// Port of `record_fail`.
    pub fn record_fail(&self, allowed_fails: i64, cooldown_time: f64) {
        let now = monotonic();
        let mut st = self.state.lock();
        st.probation = false; // demoted: the cooldown path re-arms from here
        st.fails.push(now);
        // The window must outlast the interval at which a chronically failing
        // deployment fails, otherwise each failure is pruned before the next
        // arrives and `allowed_fails` is never reached.
        let window = (6.0 * cooldown_time.max(1.0)).clamp(300.0, 3600.0);
        st.fails.retain(|t| now - t < window);
        if st.fails.len() as i64 >= allowed_fails {
            st.cooldown_until = now + cooldown_time;
            st.fails.clear();
        }
    }

    /// Decay the failure streak after a clean completion (AUDIT #93).
    pub fn record_success(&self) {
        let mut st = self.state.lock();
        if !st.fails.is_empty() {
            st.fails.remove(0);
        }
    }

    /// Nearest-rank p95 of the latency window; 0.0 while cold.
    pub fn p95_latency(&self) -> f64 {
        let st = self.state.lock();
        if st.latencies.is_empty() {
            return 0.0;
        }
        let mut vals: Vec<f64> = st.latencies.iter().copied().collect();
        vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        percentile_sorted(&vals)
    }

    /// Record one latency sample (stored in a 50-entry deque).
    pub fn record_latency(&self, seconds: f64) {
        let mut st = self.state.lock();
        st.latencies.push_back(seconds);
        while st.latencies.len() > 50 {
            st.latencies.pop_front();
        }
    }

    /// Healer restore: clear the cooldown and enter probation.
    pub fn mark_recovered(&self) {
        let mut st = self.state.lock();
        st.probation = true;
        st.cooldown_until = 0.0;
        st.fails.clear();
    }

    pub fn probation(&self) -> bool {
        self.state.lock().probation
    }

    pub fn set_probation(&self, value: bool) {
        self.state.lock().probation = value;
    }

    pub fn inflight(&self) -> i64 {
        self.state.lock().inflight
    }

    pub fn increment_inflight(&self) -> i64 {
        let mut st = self.state.lock();
        st.inflight += 1;
        st.inflight
    }

    pub fn decrement_inflight(&self) -> i64 {
        let mut st = self.state.lock();
        st.inflight = (st.inflight - 1).max(0);
        st.inflight
    }

    pub fn cooldown_until(&self) -> f64 {
        self.state.lock().cooldown_until
    }

    pub fn fail_count(&self) -> usize {
        self.state.lock().fails.len()
    }
}

/// Port of `percentile_sorted` — nearest-rank percentile of an already-sorted
/// slice; 0.0 when empty.
pub fn percentile_sorted(sorted_vals: &[f64]) -> f64 {
    if sorted_vals.is_empty() {
        return 0.0;
    }
    let n = sorted_vals.len();
    let idx = ((n as f64 * 0.95).ceil() as usize).clamp(1, n) - 1;
    sorted_vals[idx]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::{ProviderAccount, ProviderKey};

    fn account() -> Arc<ProviderAccount> {
        Arc::new(ProviderAccount::new(
            "p",
            "openai",
            "https://x/v1",
            120.0,
            Default::default(),
            true,
            true,
            vec![ProviderKey::new("k", "sk", 1, true)],
            None,
        ))
    }

    fn dep(rpm: Option<i64>, tpm: Option<i64>) -> Deployment {
        Deployment::new(
            "g",
            account(),
            "m",
            1,
            rpm,
            tpm,
            None,
            None,
            Default::default(),
            Map::new(),
            false,
            None,
            true,
            None,
        )
    }

    #[test]
    fn rpm_cap_refuses_then_expires() {
        let d = dep(Some(2), None);
        assert!(!d.rate_limited(None, 0));
        d.reserve_slot("a", 0);
        d.reserve_slot("b", 0);
        assert!(d.rate_limited(None, 0));
        // Refunding an estimated admission reopens the window.
        d.release_slot("b");
        assert!(!d.rate_limited(None, 0));
    }

    #[test]
    fn settled_usage_is_not_refundable() {
        let d = dep(None, Some(100));
        d.reserve_slot("a", 60);
        d.settle_tokens("a", 70);
        // A late refund cannot reclaim a completed request's slot.
        d.release_slot("a");
        assert!(d.rate_limited(None, 31));
        assert!(!d.rate_limited(None, 30));
    }

    #[test]
    fn settle_is_idempotent_and_appends_when_aged_out() {
        let d = dep(None, Some(100));
        d.reserve_slot("a", 10);
        d.settle_tokens("a", 20);
        d.settle_tokens("a", 25);
        assert!(!d.rate_limited(None, 75));
        assert!(d.rate_limited(None, 76));
        // An id with no reservation appends its real usage.
        d.settle_tokens("ghost", 30);
        assert!(d.rate_limited(None, 46));
    }

    #[test]
    fn retry_after_reports_the_saturated_window() {
        let d = dep(Some(1), None);
        let now = monotonic();
        d.reserve_slot("a", 0);
        let ra = d.retry_after_s(Some(now));
        assert!((1..=60).contains(&ra), "{ra}");
        // An uncapped deployment never gates admission.
        assert_eq!(dep(None, None).retry_after_s(None), 1);
    }

    #[test]
    fn admissible_at_is_non_mutating_and_checks_future_windows() {
        let d = dep(Some(2), Some(100));
        let now = monotonic();
        d.reserve_slot("a", 40);
        d.reserve_slot("b", 40);
        // Saturated rpm: not admissible now, admissible once the window ages.
        assert!(!d.admissible_at(now, 0));
        assert!(d.admissible_at(now + WINDOW_S + 0.5, 0));
        // Non-mutating: live events and totals were NOT pruned by the future probe.
        {
            let st = d.state.lock();
            let rw = st.rpm_window.as_ref().unwrap();
            assert_eq!(rw.events.len(), 2);
            assert_eq!(rw.total, 2);
            let tw = st.tpm_window.as_ref().unwrap();
            assert_eq!(tw.events.len(), 2);
            assert_eq!(tw.total, 80);
        }
        assert!(d.rate_limited(Some(now), 0));
        // Drop one slot so rpm has room; tpm lived drops to 40 (limit 100).
        d.release_slot("b");
        assert!(d.admissible_at(now, 60));
        assert!(!d.admissible_at(now, 61));
        // Negative est_tokens clamp to 0, and an uncapped dep is always admissible.
        assert!(d.admissible_at(now, -50));
        let uncapped = dep(None, None);
        assert!(uncapped.admissible_at(now, i64::MAX));
        // A future probe never creates missing windows on an uncapped dep.
        assert!(uncapped.state.lock().rpm_window.is_none());

        // Cooldown gating also uses the probed `now`, without clearing it.
        let cd = dep(None, None);
        cd.record_fail(1, 30.0);
        assert!(!cd.admissible_at(monotonic(), 0));
        assert!(cd.admissible_at(monotonic() + 31.0, 0));
        assert!(!cd.available());
    }

    #[test]
    fn failures_cool_the_deployment_after_the_threshold() {
        let d = dep(None, None);
        d.record_fail(3, 30.0);
        assert!(d.available());
        d.record_fail(3, 30.0);
        assert!(d.available());
        d.record_fail(3, 30.0);
        assert!(!d.available());
        // A success decays one failure timestamp.
        let d2 = dep(None, None);
        d2.record_fail(3, 30.0);
        d2.record_fail(3, 30.0);
        d2.record_success();
        assert_eq!(d2.fail_count(), 1);
    }

    #[test]
    fn p95_is_nearest_rank() {
        let d = dep(None, None);
        assert_eq!(d.p95_latency(), 0.0);
        for v in [0.01, 0.02, 0.03, 0.04, 0.05] {
            d.record_latency(v);
        }
        assert_eq!(d.p95_latency(), 0.05);
        // The latency window is capped at 50 samples.
        for i in 0..60 {
            d.record_latency(1.0 + i as f64);
        }
        assert_eq!(d.p95_latency(), 58.0);
    }

    #[test]
    fn healer_restore_enters_probation() {
        let d = dep(None, None);
        d.record_fail(1, 30.0);
        assert!(!d.available());
        d.mark_recovered();
        assert!(d.available());
        assert!(d.probation());
    }
}
