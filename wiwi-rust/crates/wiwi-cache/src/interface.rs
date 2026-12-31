//! Port of `wiwi/cache/interface.py` — the `CacheBackend` trait + entry
//! types (docs/CORE.md §6 interface seam).
//!
//! A Redis (or semantic) backend plugs in here without touching the request
//! path: implement the trait and register an instance where the response
//! cache is constructed in the app factory.

use std::collections::HashMap;

use async_trait::async_trait;
use serde_json::Value;

/// Port of `CacheEntry`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CacheEntry {
    /// orjson/serde-serialized response body (raw bytes, not yet base64-armored).
    pub payload: Vec<u8>,
    /// Response headers to replay for media payloads (e.g. `Content-Type`).
    pub media_headers: HashMap<String, String>,
    /// unix epoch seconds
    pub stored_at: f64,
    /// The request id the entry was encoded for (hit rebase provenance).
    pub request_id: String,
    /// Model label for admin cache introspection.
    pub model: String,
    /// Optional labels used by admin tag invalidation (e.g. `model:gpt-4o`).
    pub tags: Vec<String>,
}

/// Port of the `CacheBackend` protocol.
#[async_trait]
pub trait CacheBackend: Send + Sync {
    async fn get(&self, key: &str) -> Option<CacheEntry>;

    async fn set(&self, key: &str, entry: CacheEntry);

    async fn delete(&self, key: &str);

    /// Freshness-aware lookup: returns `(entry, "fresh" | "stale" | "miss")`.
    /// `stale_grace_s: None` uses the backend's configured grace (the memory
    /// backend has none, so it is 0 there — matching Python).
    async fn get_for_freshness(
        &self,
        key: &str,
        stale_grace_s: Option<f64>,
    ) -> (Option<CacheEntry>, &'static str);

    /// Drop every entry carrying *tag*; returns the number removed.
    async fn delete_by_tag(&self, tag: &str) -> usize;

    /// Drop every cached entry; returns the number removed.
    async fn clear(&self) -> usize;

    /// `/admin/cache/stats` backend snapshot (`CacheStats.snapshot()` plus
    /// backend-specific fields).
    fn stats_snapshot(&self) -> Value;

    /// Record one upstream fill latency (seconds) for XFetch.
    fn record_fill(&self, seconds: f64);

    async fn aclose(&self);

    /// Backend identifier for `/admin` introspection (`memory` / `redis`).
    fn kind(&self) -> &'static str;
}

/// `time.time()` — unix epoch seconds as f64.
pub fn now_epoch_s() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Seconds since a lazily initialised process-local monotonic clock.
///
/// Used for deadlines that must not move when the wall clock steps.
pub(crate) fn monotonic_s() -> f64 {
    use std::sync::LazyLock;
    use std::time::Instant;
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_secs_f64()
}
