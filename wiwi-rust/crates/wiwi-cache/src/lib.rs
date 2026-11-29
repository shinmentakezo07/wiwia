//! Port of `wiwi/cache` — the response cache subsystem (docs/CORE.md §6):
//! keygen + backend + entry.
//!
//! `hit_rebase` is imported by module path (`crate::hit_rebase`) from the hit
//! branch in the gateway, like the other single-consumer helpers here
//! (`keygen`), so it is deliberately not re-exported below.

pub mod hit_rebase;
mod interface;
mod keygen;
mod redis_cache;
mod response_cache;
mod singleflight;

pub use interface::{now_epoch_s, CacheBackend, CacheEntry};
pub use keygen::{is_cacheable_request, response_cache_key};
pub use redis_cache::RedisResponseCache;
pub use response_cache::MemoryResponseCache;
pub use singleflight::{FlightResult, SingleFlight};

use std::sync::Arc;

/// Port of `build_response_cache` — pick the response-cache backend from
/// config.
///
/// Redis is used when *redis_url* is set; otherwise memory. A configured
/// Redis backend that cannot connect degrades to "always miss" (see
/// [`RedisResponseCache`]): a cache must never stop the gateway from starting
/// or fail a request.
pub fn build_response_cache(
    ttl_s: f64,
    max_entries: i64,
    redis_url: &str,
) -> Arc<dyn CacheBackend> {
    if ttl_s <= 0.0 {
        // Both backends treat a non-positive TTL as "disabled: never serve,
        // never store". Say so once at startup: a cache the operator enabled
        // but that can never hit is the same silent-cost trap as an
        // unreachable Redis, one config field over. Checked before backend
        // selection so it fires for Redis too.
        tracing::warn!(ttl_s, "response_cache_disabled_by_ttl");
    }
    if !redis_url.is_empty() {
        return Arc::new(RedisResponseCache::new(redis_url, ttl_s, None));
    }
    Arc::new(MemoryResponseCache::new(ttl_s, max_entries))
}
