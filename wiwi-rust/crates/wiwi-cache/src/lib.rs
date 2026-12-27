//! Port of `wiwi/cache` — the response cache subsystem (docs/CORE.md §6):
//! keygen + backend + entry + freshness policy + stats.
//!
//! `hit_rebase` is imported by module path (`crate::hit_rebase`) from the hit
//! branch in the gateway, like the other single-consumer helpers here
//! (`keygen`), so it is deliberately not re-exported below.

pub mod hit_rebase;
mod interface;
pub mod keygen;
pub mod policy;
pub mod prefix_index;
mod redis_cache;
mod response_cache;
mod semantic;
mod singleflight;
pub mod stats;

pub use interface::{now_epoch_s, CacheBackend, CacheEntry};
pub use keygen::{is_cacheable_request, response_cache_key};
pub use policy::{classify_entry_age, should_xfetch_recompute};
pub use prefix_index::{prefix_hashes, PrefixAffinityIndex};
pub use redis_cache::RedisResponseCache;
pub use response_cache::MemoryResponseCache;
pub use semantic::{
    build_semantic_cache, semantic_prompt_text, Embedder, OpenAIEmbedder, SemanticCache,
    SemanticLookup,
};
pub use singleflight::{FlightResult, SingleFlight};
pub use stats::CacheStats;

use std::sync::Arc;

use wiwi_config::models::CacheSettings;

/// Port of `build_response_cache` — pick the response-cache backend from
/// config.
///
/// Redis is used when *redis_url* is set; otherwise memory. A configured
/// Redis backend that cannot connect degrades to "always miss" (see
/// [`RedisResponseCache`]): a cache must never stop the gateway from starting
/// or fail a request.
pub fn build_response_cache(settings: &CacheSettings, redis_url: &str) -> Arc<dyn CacheBackend> {
    if settings.ttl_s <= 0.0 {
        // Both backends treat a non-positive TTL as "disabled: never serve,
        // never store". Say so once at startup: a cache the operator enabled
        // but that can never hit is the same silent-cost trap as an
        // unreachable Redis, one config field over. Checked before backend
        // selection so it fires for Redis too.
        tracing::warn!(ttl_s = settings.ttl_s, "response_cache_disabled_by_ttl");
    }
    if !redis_url.is_empty() {
        return Arc::new(RedisResponseCache::new(
            redis_url,
            settings.ttl_s,
            None,
            settings.stale_grace_s,
            settings.compress_min_bytes,
        ));
    }
    Arc::new(MemoryResponseCache::new(
        settings.ttl_s,
        settings.max_entries,
        settings.max_bytes,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_picks_memory_without_redis_and_redis_with_it() {
        let cs = CacheSettings {
            enabled: true,
            ..Default::default()
        };
        assert_eq!(build_response_cache(&cs, "").kind(), "memory");
        assert_eq!(build_response_cache(&cs, "redis://x").kind(), "redis");
    }
}
