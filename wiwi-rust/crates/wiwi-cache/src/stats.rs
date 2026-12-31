//! Port of `wiwi/cache/stats.py` — process-lifetime response-cache statistics
//! (backend-local, monotonic).
//!
//! Kept on each backend instance rather than derived from the request-log ring
//! buffer (whose values shrink on eviction, AUDIT #180). Counters are atomics so
//! every backend method takes `&self`; the EWMA of fill latency is a f64 stored
//! as bits behind an atomic, updated only on the (rare) miss-fill path.

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value};

pub struct CacheStats {
    hits: AtomicU64,
    stale_hits: AtomicU64,
    misses: AtomicU64,
    stores: AtomicU64,
    store_skipped: AtomicU64,
    deletes: AtomicU64,
    invalidations: AtomicU64,
    fills_recorded: AtomicU64,
    /// Exponentially weighted moving average of upstream fill latency
    /// (seconds), used by XFetch to estimate how early to recompute.
    avg_fill_bits: AtomicU64,
}

impl Default for CacheStats {
    fn default() -> Self {
        Self::new()
    }
}

impl CacheStats {
    pub fn new() -> Self {
        CacheStats {
            hits: AtomicU64::new(0),
            stale_hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            stores: AtomicU64::new(0),
            store_skipped: AtomicU64::new(0),
            deletes: AtomicU64::new(0),
            invalidations: AtomicU64::new(0),
            fills_recorded: AtomicU64::new(0),
            avg_fill_bits: AtomicU64::new(1.0f64.to_bits()),
        }
    }

    pub fn record_hit(&self) {
        self.hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_stale_hit(&self) {
        self.stale_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_store(&self) {
        self.stores.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_store_skipped(&self) {
        self.store_skipped.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_delete(&self) {
        self.deletes.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_invalidations(&self, n: u64) {
        if n > 0 {
            self.invalidations.fetch_add(n, Ordering::Relaxed);
        }
    }

    pub fn record_fill(&self, seconds: f64) {
        if seconds <= 0.0 || seconds.is_nan() {
            return;
        }
        self.fills_recorded.fetch_add(1, Ordering::Relaxed);
        // Smooth over ~5 observations: responsive to model changes, not noisy.
        let cur = f64::from_bits(self.avg_fill_bits.load(Ordering::Relaxed));
        let next = 0.8 * cur + 0.2 * seconds.min(600.0);
        self.avg_fill_bits.store(next.to_bits(), Ordering::Relaxed);
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn stale_hits(&self) -> u64 {
        self.stale_hits.load(Ordering::Relaxed)
    }

    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    pub fn stores(&self) -> u64 {
        self.stores.load(Ordering::Relaxed)
    }

    pub fn store_skipped(&self) -> u64 {
        self.store_skipped.load(Ordering::Relaxed)
    }

    pub fn deletes(&self) -> u64 {
        self.deletes.load(Ordering::Relaxed)
    }

    pub fn invalidations(&self) -> u64 {
        self.invalidations.load(Ordering::Relaxed)
    }

    pub fn fills_recorded(&self) -> u64 {
        self.fills_recorded.load(Ordering::Relaxed)
    }

    pub fn avg_fill_s(&self) -> f64 {
        f64::from_bits(self.avg_fill_bits.load(Ordering::Relaxed))
    }

    /// Account one lookup outcome (`"fresh"`, `"stale"` or `"miss"`) from
    /// [`crate::policy::classify_entry_age`].
    pub(crate) fn record_lookup(&self, state: &str) {
        match state {
            "stale" => self.record_stale_hit(),
            "miss" => self.record_miss(),
            _ => self.record_hit(),
        }
    }

    /// Python `CacheStats.snapshot()`. Backends overwrite `errors`, `degraded`,
    /// `entries` and `bytes` with their own values.
    pub fn snapshot(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("hits".into(), Value::from(self.hits()));
        m.insert("stale_hits".into(), Value::from(self.stale_hits()));
        m.insert("misses".into(), Value::from(self.misses()));
        m.insert("stores".into(), Value::from(self.stores()));
        m.insert("store_skipped".into(), Value::from(self.store_skipped()));
        m.insert("deletes".into(), Value::from(self.deletes()));
        m.insert("invalidations".into(), Value::from(self.invalidations()));
        m.insert("errors".into(), Value::from(0));
        m.insert("degraded".into(), Value::from(false));
        m.insert("entries".into(), Value::from(0));
        m.insert("bytes".into(), Value::from(0));
        let avg = self.avg_fill_s();
        m.insert(
            "avg_fill_s".into(),
            Value::from((avg * 10_000.0).round() / 10_000.0),
        );
        m.insert("fills_recorded".into(), Value::from(self.fills_recorded()));
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_snapshot_matches_the_python_shape() {
        let s = CacheStats::new();
        s.record_hit();
        s.record_stale_hit();
        s.record_miss();
        s.record_store();
        s.record_store_skipped();
        s.record_delete();
        s.record_invalidations(3);
        let snap = s.snapshot();
        assert_eq!(snap["hits"], 1);
        assert_eq!(snap["stale_hits"], 1);
        assert_eq!(snap["misses"], 1);
        assert_eq!(snap["stores"], 1);
        assert_eq!(snap["store_skipped"], 1);
        assert_eq!(snap["deletes"], 1);
        assert_eq!(snap["invalidations"], 3);
        assert_eq!(snap["errors"], 0);
        assert_eq!(snap["degraded"], false);
        assert_eq!(snap["entries"], 0);
        assert_eq!(snap["bytes"], 0);
        assert_eq!(snap["avg_fill_s"], 1.0);
        assert_eq!(snap["fills_recorded"], 0);
    }

    #[test]
    fn record_fill_is_an_ewma_clamped_at_600s_and_ignores_non_positive() {
        let s = CacheStats::new();
        s.record_fill(0.0);
        s.record_fill(-1.0);
        assert_eq!(s.fills_recorded(), 0);
        assert_eq!(s.avg_fill_s(), 1.0);
        // 0.8 * 1.0 + 0.2 * 10.0 = 2.8
        s.record_fill(10.0);
        assert!((s.avg_fill_s() - 2.8).abs() < 1e-9);
        assert_eq!(s.fills_recorded(), 1);
        // Clamped at 600 s: 0.8 * 2.8 + 0.2 * 600 = 122.24
        s.record_fill(1000.0);
        assert!((s.avg_fill_s() - 122.24).abs() < 1e-9);
        s.record_fill(0.01);
        assert_eq!(s.snapshot()["avg_fill_s"], Value::from(97.794));
    }
}
