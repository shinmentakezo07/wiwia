//! Port of `wiwi/cache/response_cache.py` — exact-match response cache:
//! memory LRU + TTL backend (docs/CORE.md §6).
//!
//! Non-streaming requests only. The app registers one shared instance; the
//! request path calls `get` before dispatching upstream and `set` after
//! the encoded response exists. Eviction: lazy TTL check on read, LRU cap
//! on write.

use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::Mutex;

use crate::interface::{CacheBackend, CacheEntry};
use crate::now_epoch_s;

pub struct MemoryResponseCache {
    ttl_s: f64,
    max_entries: usize,
    /// Insertion order = recency order (front = least recently used); the
    /// Python uses an `OrderedDict` with `move_to_end`/`popitem(last=False)`.
    entries: Mutex<IndexMap<String, CacheEntry>>,
}

impl MemoryResponseCache {
    pub fn new(ttl_s: f64, max_entries: i64) -> Self {
        MemoryResponseCache {
            ttl_s,
            max_entries: max_entries.max(1) as usize,
            entries: Mutex::new(IndexMap::new()),
        }
    }

    /// Python `__len__` — current entry count (test/observability surface;
    /// not part of the backend protocol).
    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    /// True when the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }
}

#[async_trait]
impl CacheBackend for MemoryResponseCache {
    async fn get(&self, key: &str) -> Option<CacheEntry> {
        let mut m = self.entries.lock();
        // Lazy TTL check on read. Both backends treat a non-positive TTL as
        // `disabled`: with ttl_s <= 0 this comparison is always true, so
        // every entry is expired — never serve, never keep.
        let expired = m
            .get(key)
            .is_some_and(|e| now_epoch_s() - e.stored_at > self.ttl_s);
        if expired {
            m.shift_remove(key);
            return None;
        }
        let entry = m.shift_remove(key)?;
        // move_to_end: LRU touch
        m.insert(key.to_string(), entry.clone());
        Some(entry)
    }

    async fn set(&self, key: &str, entry: CacheEntry) {
        let mut m = self.entries.lock();
        m.shift_remove(key);
        m.insert(key.to_string(), entry);
        while m.len() > self.max_entries {
            // popitem(last=False): evict the least-recently-used end
            m.shift_remove_index(0);
        }
    }

    async fn delete(&self, key: &str) {
        // Used to drop an entry the request path could not decode: leaving
        // it in place would re-pay the failure on every identical request
        // for the rest of the TTL.
        self.entries.lock().shift_remove(key);
    }

    async fn aclose(&self) {
        self.entries.lock().clear();
    }

    fn kind(&self) -> &'static str {
        "memory"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn entry(stored_at: f64) -> CacheEntry {
        CacheEntry {
            payload: vec![1, 2, 3],
            media_headers: HashMap::new(),
            stored_at,
            request_id: "r".into(),
            model: "m".into(),
        }
    }

    #[tokio::test]
    async fn set_get_roundtrip() {
        let c = MemoryResponseCache::new(3600.0, 256);
        c.set("k", entry(crate::now_epoch_s())).await;
        let got = c.get("k").await.unwrap();
        assert_eq!(got.payload, vec![1, 2, 3]);
        assert_eq!(got.request_id, "r");
        assert_eq!(c.len(), 1);
    }

    #[tokio::test]
    async fn expired_entries_miss_and_are_evicted() {
        let c = MemoryResponseCache::new(50.0, 256);
        c.set("k", entry(now_epoch_s() - 100.0)).await;
        assert!(c.get("k").await.is_none());
        assert_eq!(c.len(), 0, "an expired entry is dropped on read");
    }

    #[tokio::test]
    async fn non_positive_ttl_disables_serving() {
        let c = MemoryResponseCache::new(0.0, 256);
        c.set("k", entry(now_epoch_s())).await;
        assert!(c.get("k").await.is_none(), "disabled by TTL: never serve");
    }

    #[tokio::test]
    async fn lru_cap_evicts_the_least_recently_touched() {
        let c = MemoryResponseCache::new(3600.0, 2);
        c.set("a", entry(now_epoch_s())).await;
        c.set("b", entry(now_epoch_s())).await;
        // touch "a" so "b" becomes the LRU end
        c.get("a").await.unwrap();
        c.set("c", entry(now_epoch_s())).await; // evicts "b"
        assert!(
            c.get("b").await.is_none(),
            "the untouched entry was evicted"
        );
        assert!(c.get("a").await.is_some());
        assert!(c.get("c").await.is_some());
    }

    #[tokio::test]
    async fn delete_drops_the_entry() {
        let c = MemoryResponseCache::new(3600.0, 256);
        c.set("k", entry(now_epoch_s())).await;
        c.delete("k").await;
        assert!(c.get("k").await.is_none());
    }

    #[tokio::test]
    async fn aclose_clears() {
        let c = MemoryResponseCache::new(3600.0, 256);
        c.set("k", entry(now_epoch_s())).await;
        c.aclose().await;
        assert_eq!(c.len(), 0);
    }
}
