//! Port of `wiwi/cache/response_cache.py` — exact-match response cache:
//! memory LRU + TTL backend (docs/CORE.md §6).
//!
//! Non-streaming requests only. The app registers one shared instance; the
//! request path calls `get` before dispatching upstream and `set` after the
//! encoded response exists. Eviction: lazy TTL check on read, LRU cap on
//! write, plus optional `max_bytes` payload budget (0 = unbounded bytes).
//! Supports monotonic fresh/stale deadlines for stale-while-revalidate and
//! tag-indexed invalidation.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::Value;

use crate::interface::{now_epoch_s, CacheBackend, CacheEntry};
use crate::policy::classify_entry_age;
use crate::stats::CacheStats;

struct Inner {
    /// Insertion order = recency order (front = least recently used); the
    /// Python uses an `OrderedDict` with `move_to_end`/`popitem(last=False)`.
    entries: IndexMap<String, CacheEntry>,
    /// key -> (insert_monotonic, age_at_insert). Deadlines use monotonic time
    /// so a wall-clock step cannot extend or shrink TTLs, while age_at_insert
    /// still honours a backdated `stored_at`.
    meta: HashMap<String, (Instant, f64)>,
    tag_index: HashMap<String, HashSet<String>>,
    bytes: usize,
}

pub struct MemoryResponseCache {
    ttl_s: f64,
    max_entries: usize,
    max_bytes: usize,
    inner: Mutex<Inner>,
    stats: CacheStats,
}

/// Python `_drop` — remove one key from every index; returns whether it was
/// present.
fn drop_key(inner: &mut Inner, key: &str) -> bool {
    let Some(entry) = inner.entries.shift_remove(key) else {
        inner.meta.remove(key);
        return false;
    };
    inner.bytes -= entry.payload.len();
    inner.meta.remove(key);
    for tag in &entry.tags {
        if let Some(members) = inner.tag_index.get_mut(tag) {
            members.remove(key);
            if members.is_empty() {
                inner.tag_index.remove(tag);
            }
        }
    }
    true
}

impl MemoryResponseCache {
    pub fn new(ttl_s: f64, max_entries: i64, max_bytes: i64) -> Self {
        MemoryResponseCache {
            ttl_s,
            max_entries: max_entries.max(1) as usize,
            max_bytes: max_bytes.max(0) as usize,
            inner: Mutex::new(Inner {
                entries: IndexMap::new(),
                meta: HashMap::new(),
                tag_index: HashMap::new(),
                bytes: 0,
            }),
            stats: CacheStats::new(),
        }
    }

    /// Python `__len__` — current entry count (test/observability surface;
    /// not part of the backend protocol).
    pub fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    /// True when the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.inner.lock().entries.is_empty()
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }
}

#[async_trait]
impl CacheBackend for MemoryResponseCache {
    async fn get(&self, key: &str) -> Option<CacheEntry> {
        self.get_for_freshness(key, Some(0.0)).await.0
    }

    async fn get_for_freshness(
        &self,
        key: &str,
        stale_grace_s: Option<f64>,
    ) -> (Option<CacheEntry>, &'static str) {
        let mut inner = self.inner.lock();
        let Some(entry) = inner.entries.get(key).cloned() else {
            self.stats.record_miss();
            return (None, "miss");
        };
        let Some((insert_mono, age_at_insert)) = inner.meta.get(key).copied() else {
            // Defensive: entries without metadata are treated as expired.
            drop_key(&mut inner, key);
            self.stats.record_miss();
            return (None, "miss");
        };
        let grace = stale_grace_s.unwrap_or(0.0);
        let age = age_at_insert + insert_mono.elapsed().as_secs_f64();
        let state = classify_entry_age(age, self.ttl_s, grace);
        if state == "miss" {
            drop_key(&mut inner, key);
            self.stats.record_miss();
            return (None, "miss");
        }
        // move_to_end: LRU touch
        if let Some(e) = inner.entries.shift_remove(key) {
            inner.entries.insert(key.to_string(), e);
        }
        if state == "stale" {
            self.stats.record_stale_hit();
        } else {
            self.stats.record_hit();
        }
        (Some(entry), state)
    }

    async fn set(&self, key: &str, entry: CacheEntry) {
        let payload_size = entry.payload.len();
        let now_mono = Instant::now();
        let age = if entry.stored_at > 0.0 {
            (now_epoch_s() - entry.stored_at).max(0.0)
        } else {
            0.0
        };
        let tags = entry.tags.clone();
        let mut inner = self.inner.lock();
        drop_key(&mut inner, key);
        if self.max_bytes > 0 && payload_size > self.max_bytes {
            // Never let one oversized response consume the whole budget (and
            // evict every smaller entry on the way out).
            self.stats.record_store_skipped();
            return;
        }
        inner.entries.insert(key.to_string(), entry);
        inner.meta.insert(key.to_string(), (now_mono, age));
        inner.bytes += payload_size;
        for tag in &tags {
            inner
                .tag_index
                .entry(tag.clone())
                .or_default()
                .insert(key.to_string());
        }
        while !inner.entries.is_empty()
            && (inner.entries.len() > self.max_entries
                || (self.max_bytes > 0 && inner.bytes > self.max_bytes))
        {
            // popitem(last=False): evict the least-recently-used end
            let Some(oldest) = inner.entries.keys().next().cloned() else {
                break;
            };
            drop_key(&mut inner, &oldest);
        }
        self.stats.record_store();
    }

    async fn delete(&self, key: &str) {
        // Used to drop an entry the request path could not decode: leaving
        // it in place would re-pay the failure on every identical request
        // for the rest of the TTL.
        let mut inner = self.inner.lock();
        if drop_key(&mut inner, key) {
            self.stats.record_delete();
        }
    }

    async fn delete_by_tag(&self, tag: &str) -> usize {
        let mut inner = self.inner.lock();
        let keys: Vec<String> = inner
            .tag_index
            .get(tag)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        let removed = keys.iter().filter(|k| drop_key(&mut inner, k)).count();
        inner.tag_index.remove(tag);
        self.stats.record_invalidations(removed as u64);
        removed
    }

    async fn clear(&self) -> usize {
        let mut inner = self.inner.lock();
        let count = inner.entries.len();
        inner.entries.clear();
        inner.meta.clear();
        inner.tag_index.clear();
        inner.bytes = 0;
        self.stats.record_invalidations(count as u64);
        count
    }

    fn stats_snapshot(&self) -> Value {
        let inner = self.inner.lock();
        let mut snap = self.stats.snapshot();
        snap.insert("entries".into(), Value::from(inner.entries.len()));
        snap.insert("bytes".into(), Value::from(inner.bytes));
        snap.insert("max_entries".into(), Value::from(self.max_entries));
        snap.insert("max_bytes".into(), Value::from(self.max_bytes));
        snap.insert("backend".into(), Value::from("memory"));
        Value::Object(snap)
    }

    fn record_fill(&self, seconds: f64) {
        self.stats.record_fill(seconds);
    }

    async fn aclose(&self) {
        let mut inner = self.inner.lock();
        inner.entries.clear();
        inner.meta.clear();
        inner.tag_index.clear();
        inner.bytes = 0;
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
            tags: Vec::new(),
        }
    }

    fn tagged(stored_at: f64, tags: &[&str]) -> CacheEntry {
        CacheEntry {
            tags: tags.iter().map(|t| t.to_string()).collect(),
            ..entry(stored_at)
        }
    }

    #[tokio::test]
    async fn set_get_roundtrip() {
        let c = MemoryResponseCache::new(3600.0, 256, 0);
        c.set("k", entry(crate::now_epoch_s())).await;
        let got = c.get("k").await.unwrap();
        assert_eq!(got.payload, vec![1, 2, 3]);
        assert_eq!(got.request_id, "r");
        assert_eq!(c.len(), 1);
    }

    #[tokio::test]
    async fn expired_entries_miss_and_are_evicted() {
        let c = MemoryResponseCache::new(50.0, 256, 0);
        c.set("k", entry(now_epoch_s() - 100.0)).await;
        assert!(c.get("k").await.is_none());
        assert_eq!(c.len(), 0, "an expired entry is dropped on read");
    }

    #[tokio::test]
    async fn non_positive_ttl_disables_serving() {
        let c = MemoryResponseCache::new(0.0, 256, 0);
        c.set("k", entry(now_epoch_s())).await;
        assert!(c.get("k").await.is_none(), "disabled by TTL: never serve");
    }

    #[tokio::test]
    async fn lru_cap_evicts_the_least_recently_touched() {
        let c = MemoryResponseCache::new(3600.0, 2, 0);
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
        let c = MemoryResponseCache::new(3600.0, 256, 0);
        c.set("k", entry(now_epoch_s())).await;
        c.delete("k").await;
        assert!(c.get("k").await.is_none());
        assert_eq!(c.stats_snapshot()["deletes"], 1);
    }

    #[tokio::test]
    async fn aclose_clears() {
        let c = MemoryResponseCache::new(3600.0, 256, 0);
        c.set("k", entry(now_epoch_s())).await;
        c.aclose().await;
        assert_eq!(c.len(), 0);
    }

    #[tokio::test]
    async fn oversized_entries_are_skipped_and_smaller_ones_evicted_by_bytes() {
        let set_entry = |payload: Vec<u8>| CacheEntry {
            payload,
            ..entry(now_epoch_s())
        };
        let c = MemoryResponseCache::new(3600.0, 256, 10);
        // 11 bytes > max_bytes: not stored, and the existing entry survives
        c.set("small", set_entry(vec![0u8; 6])).await;
        c.set("big", set_entry(vec![0u8; 11])).await;
        assert!(c.get("big").await.is_none());
        assert!(c.get("small").await.is_some());
        assert_eq!(c.stats_snapshot()["store_skipped"], 1);
        // second 6-byte entry pushes bytes to 12 > 10: oldest is evicted
        c.set("small2", set_entry(vec![0u8; 6])).await;
        assert!(c.get("small").await.is_none());
        assert!(c.get("small2").await.is_some());
        assert_eq!(c.stats_snapshot()["bytes"], 6);
    }

    #[tokio::test]
    async fn stale_entries_are_served_only_inside_the_grace_window() {
        let c = MemoryResponseCache::new(50.0, 256, 0);
        c.set("k", entry(now_epoch_s() - 60.0)).await;
        let (got, state) = c.get_for_freshness("k", Some(30.0)).await;
        assert!(got.is_some());
        assert_eq!(state, "stale");
        assert_eq!(c.stats_snapshot()["stale_hits"], 1);
        // plain get() never serves stale
        assert!(c.get("k").await.is_none());
        // beyond ttl + grace is a miss and drops the entry
        c.set("k2", entry(now_epoch_s() - 100.0)).await;
        let (got, state) = c.get_for_freshness("k2", Some(30.0)).await;
        assert!(got.is_none());
        assert_eq!(state, "miss");
        assert_eq!(c.len(), 0);
    }

    #[tokio::test]
    async fn tag_invalidation_removes_every_member() {
        let c = MemoryResponseCache::new(3600.0, 256, 0);
        c.set("a", tagged(now_epoch_s(), &["model:gpt-4o", "group:g"]))
            .await;
        c.set("b", tagged(now_epoch_s(), &["model:gpt-4o"])).await;
        c.set("c", tagged(now_epoch_s(), &["model:other"])).await;
        assert_eq!(c.delete_by_tag("model:gpt-4o").await, 2);
        assert!(c.get("a").await.is_none());
        assert!(c.get("b").await.is_none());
        assert!(c.get("c").await.is_some());
        assert_eq!(c.stats_snapshot()["invalidations"], 2);
        assert_eq!(c.len(), 1);
        assert_eq!(c.delete_by_tag("group:g").await, 0);
    }

    #[tokio::test]
    async fn clear_returns_the_removed_count_and_stats_track_hits() {
        let c = MemoryResponseCache::new(3600.0, 256, 0);
        c.set("a", entry(now_epoch_s())).await;
        c.set("b", entry(now_epoch_s())).await;
        let _ = c.get("a").await;
        let _ = c.get("missing").await;
        assert_eq!(c.clear().await, 2);
        assert_eq!(c.len(), 0);
        let snap = c.stats_snapshot();
        assert_eq!(snap["hits"], 1);
        assert_eq!(snap["misses"], 1);
        assert_eq!(snap["invalidations"], 2);
        assert_eq!(snap["backend"], "memory");
        assert_eq!(snap["entries"], 0);
    }
}
