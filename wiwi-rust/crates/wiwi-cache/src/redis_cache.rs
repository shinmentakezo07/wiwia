//! Port of `wiwi/cache/redis_cache.py` — Redis-backed response cache
//! (docs/CORE.md §6 `CacheBackend` seam).
//!
//! Selected when `general_settings.redis_url` is set. Compared with
//! [`MemoryResponseCache`](crate::MemoryResponseCache) it trades ~0.3-1ms of
//! latency per lookup for three properties the memory backend cannot offer:
//!
//! - entries survive a restart, so a deploy does not cold-start the cache
//! - every replica shares one cache instead of warming N independent copies
//! - capacity is bounded by Redis, not by `cache_settings.max_entries`
//!
//! The payload is binary, so it is base64-armored inside an otherwise
//! ordinary JSON document. Every Redis call is wrapped: a cache must never
//! fail a request, so an unreachable Redis degrades to "always miss" rather
//! than raising into the request path.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use base64::Engine as _;
use serde::Deserialize;

use crate::interface::{now_epoch_s, CacheBackend, CacheEntry};

const DEFAULT_PREFIX: &str = "wiwi:rsp";

pub struct RedisResponseCache {
    url: String,
    ttl_s: f64,
    prefix: String,
    /// `ttl_s <= 0` makes this backend a permanent miss, mirroring
    /// `MemoryResponseCache` (a disabled-by-TTL cache). Short-circuits below
    /// keep the meaning explicit instead of relying on SETEX's clamp.
    disabled: bool,
    client: tokio::sync::Mutex<Option<redis::aio::ConnectionManager>>,
    /// Observability for the swallow-everything policy. A backend that is
    /// *configured* but never reachable makes every request a miss while the
    /// operator believes a shared, restart-durable cache is serving traffic.
    /// `degraded` latches the current state so the warning is emitted on the
    /// healthy→broken edge only: one line per outage, not one per request on
    /// the hot path. `errors` is the lifetime count.
    degraded: AtomicBool,
    errors: AtomicU64,
}

impl RedisResponseCache {
    pub fn new(url: &str, ttl_s: f64, prefix: Option<&str>) -> Self {
        RedisResponseCache {
            url: url.to_string(),
            ttl_s,
            prefix: prefix.unwrap_or(DEFAULT_PREFIX).to_string(),
            disabled: ttl_s <= 0.0,
            client: tokio::sync::Mutex::new(None),
            degraded: AtomicBool::new(false),
            errors: AtomicU64::new(0),
        }
    }

    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    /// Lazily create the client so construction never touches the network —
    /// and a disabled-by-TTL cache never connects at all.
    async fn redis(&self) -> Result<redis::aio::ConnectionManager, redis::RedisError> {
        let mut guard = self.client.lock().await;
        if let Some(c) = guard.as_ref() {
            return Ok(c.clone());
        }
        let client = redis::Client::open(self.url.as_str())?;
        let mgr = client.get_connection_manager().await?;
        *guard = Some(mgr.clone());
        Ok(mgr)
    }

    fn key(&self, key: &str) -> String {
        format!("{}:{}", self.prefix, key)
    }

    /// Record a swallowed Redis failure; warn once per outage.
    fn failed(&self, op: &str, e: &dyn std::fmt::Display) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        if !self.degraded.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                op = op,
                url = %self.url,
                detail = %e,
                note = "response cache is serving nothing; every request misses \
                        until Redis is reachable again",
                "redis_cache_error"
            );
        }
    }

    fn succeeded(&self) {
        self.degraded.store(false, Ordering::Relaxed);
    }

    // -- serialization ------------------------------------------------------
    // The payload is bytes and JSON refuses to serialize bytes, so the
    // payload is base64-armored inside an otherwise-ordinary JSON document.

    fn encode(entry: &CacheEntry) -> Vec<u8> {
        let doc = serde_json::json!({
            "payload": base64::engine::general_purpose::STANDARD.encode(&entry.payload),
            "media_headers": entry.media_headers,
            "stored_at": entry.stored_at,
            "request_id": entry.request_id,
            "model": entry.model,
        });
        serde_json::to_vec(&doc).unwrap_or_default()
    }

    fn decode(raw: &[u8]) -> Option<CacheEntry> {
        #[derive(Deserialize)]
        struct Doc {
            payload: String,
            #[serde(default)]
            media_headers: HashMap<String, String>,
            #[serde(default)]
            stored_at: f64,
            #[serde(default)]
            request_id: String,
            #[serde(default)]
            model: String,
        }
        // A corrupt entry is just a miss.
        let doc: Doc = serde_json::from_slice(raw).ok()?;
        let payload = base64::engine::general_purpose::STANDARD
            .decode(doc.payload.as_bytes())
            .ok()?;
        Some(CacheEntry {
            payload,
            media_headers: doc.media_headers,
            stored_at: doc.stored_at,
            request_id: doc.request_id,
            model: doc.model,
        })
    }
}

#[async_trait]
impl CacheBackend for RedisResponseCache {
    async fn get(&self, key: &str) -> Option<CacheEntry> {
        if self.disabled {
            return None;
        }
        let conn = match self.redis().await {
            Ok(c) => c,
            Err(e) => {
                self.failed("get", &e);
                return None;
            }
        };
        let mut conn = conn;
        let raw: Option<Vec<u8>> = match redis::AsyncCommands::get(&mut conn, self.key(key)).await {
            Ok(v) => v,
            Err(e) => {
                self.failed("get", &e);
                return None;
            }
        };
        self.succeeded();
        let raw = raw?;
        Self::decode(&raw)
    }

    async fn set(&self, key: &str, entry: CacheEntry) {
        // TTL <= 0 is a disabled cache: storing would leave an entry SETEX
        // could only clamp to 1s, so a later get could briefly serve
        // something the operator's config said was off.
        if self.disabled {
            return;
        }
        // SETEX rejects a non-positive expiry, and int(0.9) == 0 would raise
        // mid-request for a sub-second TTL. Clamp instead.
        let ttl = std::cmp::max(1i64, self.ttl_s as i64) as u64;
        let entry = if entry.stored_at == 0.0 {
            CacheEntry {
                stored_at: now_epoch_s(),
                ..entry
            }
        } else {
            entry
        };
        let payload = Self::encode(&entry);
        let conn = match self.redis().await {
            Ok(c) => c,
            Err(e) => {
                self.failed("set", &e);
                return;
            }
        };
        let mut conn = conn;
        let res: redis::RedisResult<()> =
            redis::AsyncCommands::set_ex(&mut conn, self.key(key), payload, ttl).await;
        match res {
            Ok(()) => self.succeeded(),
            Err(e) => self.failed("set", &e),
        }
    }

    async fn delete(&self, key: &str) {
        let conn = match self.redis().await {
            Ok(c) => c,
            Err(e) => {
                self.failed("delete", &e);
                return;
            }
        };
        let mut conn = conn;
        let res: redis::RedisResult<i64> =
            redis::AsyncCommands::del(&mut conn, self.key(key)).await;
        if let Err(e) = res {
            self.failed("delete", &e);
        }
    }

    async fn aclose(&self) {
        // The cache is the sole owner of its client: dropping the manager
        // closes it.
        let mut guard = self.client.lock().await;
        *guard = None;
    }

    fn kind(&self) -> &'static str {
        "redis"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip() {
        let entry = CacheEntry {
            payload: vec![0, 159, 146, 150],
            media_headers: HashMap::from([("content-type".to_string(), "image/png".to_string())]),
            stored_at: 12.5,
            request_id: "req-1".into(),
            model: "m".into(),
        };
        let raw = RedisResponseCache::encode(&entry);
        let back = RedisResponseCache::decode(&raw).expect("decodes");
        assert_eq!(back, entry);
    }

    #[test]
    fn corrupt_or_bad_payload_entries_are_misses() {
        assert!(RedisResponseCache::decode(b"not json").is_none());
        assert!(RedisResponseCache::decode(br#"{"payload": "!!!"}"#).is_none());
        assert!(RedisResponseCache::decode(br#"{"payload": "aGk="}"#).is_some());
    }

    #[test]
    fn keys_are_prefixed() {
        let c = RedisResponseCache::new("redis://x", 30.0, None);
        assert_eq!(c.key("abc"), "wiwi:rsp:abc");
        let c = RedisResponseCache::new("redis://x", 30.0, Some("p"));
        assert_eq!(c.key("abc"), "p:abc");
    }

    #[test]
    fn non_positive_ttl_disables_without_raising() {
        assert!(RedisResponseCache::new("", 0.0, None).is_disabled());
        assert!(RedisResponseCache::new("", -1.0, None).is_disabled());
        assert!(!RedisResponseCache::new("", 1.0, None).is_disabled());
    }
}
