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
//! ordinary JSON document. Payloads >= `compress_min_bytes` are zlib-compressed
//! before base64 and marked `"comp": "zlib"`; plain uncompressed docs (and
//! entries written by older versions) decode unchanged. Every Redis call is
//! wrapped: a cache must never fail a request, so an unreachable Redis degrades
//! to "always miss" rather than raising into the request path.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::interface::{now_epoch_s, CacheBackend, CacheEntry};
use crate::policy::classify_entry_age;
use crate::stats::CacheStats;

const DEFAULT_PREFIX: &str = "wiwi:rsp";
/// Bound the first-connect attempt so a configured-but-down Redis degrades to
/// "always miss" promptly instead of holding a request behind the connection
/// manager's default retry schedule. Same policy as the rate limiter.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(1);
/// After a connect failure, skip Redis attempts for this long.
const FAILURE_COOLDOWN: Duration = Duration::from_secs(2);

fn zlib_compress(data: &[u8]) -> Option<Vec<u8>> {
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(6));
    enc.write_all(data).ok()?;
    enc.finish().ok()
}

fn zlib_decompress(data: &[u8]) -> Option<Vec<u8>> {
    let mut dec = flate2::read::ZlibDecoder::new(data);
    let mut out = Vec::new();
    dec.read_to_end(&mut out).ok()?;
    Some(out)
}

pub struct RedisResponseCache {
    url: String,
    ttl_s: f64,
    prefix: String,
    /// `ttl_s <= 0` makes this backend a permanent miss, mirroring
    /// `MemoryResponseCache` (a disabled-by-TTL cache). Short-circuits below
    /// keep the meaning explicit instead of relying on SETEX's clamp.
    disabled: bool,
    stale_grace_s: f64,
    compress_min_bytes: usize,
    client: tokio::sync::Mutex<Option<redis::aio::ConnectionManager>>,
    /// Observability for the swallow-everything policy. A backend that is
    /// *configured* but never reachable makes every request a miss while the
    /// operator believes a shared, restart-durable cache is serving traffic.
    /// `degraded` latches the current state so the warning is emitted on the
    /// healthy→broken edge only: one line per outage, not one per request on
    /// the hot path. `errors` is the lifetime count.
    degraded: AtomicBool,
    errors: AtomicU64,
    stats: CacheStats,
    /// Best-effort record of tag names written so `clear` can also drop
    /// their set keys even if SCAN is unavailable.
    known_tags: Mutex<HashSet<String>>,
    /// Time of the last failed connect attempt, for a short circuit-breaker
    /// that keeps the degraded path fast when Redis is down.
    last_failure: Mutex<Option<Instant>>,
}

impl RedisResponseCache {
    pub fn new(
        url: &str,
        ttl_s: f64,
        prefix: Option<&str>,
        stale_grace_s: f64,
        compress_min_bytes: i64,
    ) -> Self {
        RedisResponseCache {
            url: url.to_string(),
            ttl_s,
            prefix: prefix.unwrap_or(DEFAULT_PREFIX).to_string(),
            disabled: ttl_s <= 0.0,
            stale_grace_s: stale_grace_s.max(0.0),
            compress_min_bytes: compress_min_bytes.max(0) as usize,
            client: tokio::sync::Mutex::new(None),
            degraded: AtomicBool::new(false),
            errors: AtomicU64::new(0),
            stats: CacheStats::new(),
            known_tags: Mutex::new(HashSet::new()),
            last_failure: Mutex::new(None),
        }
    }

    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    pub fn stale_grace_s(&self) -> f64 {
        self.stale_grace_s
    }

    pub fn compress_min_bytes(&self) -> usize {
        self.compress_min_bytes
    }

    /// Lazily create the client so construction never touches the network —
    /// and a disabled-by-TTL cache never connects at all.
    async fn redis(&self) -> Result<redis::aio::ConnectionManager, redis::RedisError> {
        let mut guard = self.client.lock().await;
        if let Some(c) = guard.as_ref() {
            return Ok(c.clone());
        }
        if self
            .last_failure
            .lock()
            .is_some_and(|t| t.elapsed() < FAILURE_COOLDOWN)
        {
            return Err(redis::RedisError::from((
                redis::ErrorKind::IoError,
                "redis connect cooldown",
            )));
        }
        let client = redis::Client::open(self.url.as_str())?;
        let config = redis::aio::ConnectionManagerConfig::new()
            .set_connection_timeout(CONNECT_TIMEOUT)
            .set_response_timeout(RESPONSE_TIMEOUT)
            .set_number_of_retries(1)
            .set_factor(50)
            .set_max_delay(100);
        match client.get_connection_manager_with_config(config).await {
            Ok(mgr) => {
                *self.last_failure.lock() = None;
                *guard = Some(mgr.clone());
                Ok(mgr)
            }
            Err(e) => {
                *self.last_failure.lock() = Some(Instant::now());
                Err(e)
            }
        }
    }

    /// Get a connection, recording the failure for observability.
    async fn connection(&self, op: &str) -> Option<redis::aio::ConnectionManager> {
        match self.redis().await {
            Ok(c) => Some(c),
            Err(e) => {
                self.failed(op, &e);
                None
            }
        }
    }

    fn key(&self, key: &str) -> String {
        format!("{}:{}", self.prefix, key)
    }

    fn tag_key(&self, tag: &str) -> String {
        format!("{}:tag:{}", self.prefix, tag)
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
    // Payloads >= compress_min_bytes are zlib-compressed before base64 and
    // marked "comp": "zlib" (below the threshold, or when compression fails,
    // the raw payload is stored and `comp` is absent).

    fn encode(entry: &CacheEntry, compress_min_bytes: usize) -> Vec<u8> {
        let mut compressed = None;
        let mut comp = "";
        if compress_min_bytes > 0 && entry.payload.len() >= compress_min_bytes {
            if let Some(c) = zlib_compress(&entry.payload) {
                compressed = Some(c);
                comp = "zlib";
            }
        }
        let raw = compressed.as_deref().unwrap_or(&entry.payload);
        let mut doc = serde_json::Map::new();
        doc.insert(
            "payload".into(),
            Value::String(base64::engine::general_purpose::STANDARD.encode(raw)),
        );
        doc.insert("media_headers".into(), json!(entry.media_headers));
        doc.insert("stored_at".into(), json!(entry.stored_at));
        doc.insert("request_id".into(), json!(entry.request_id));
        doc.insert("model".into(), json!(entry.model));
        if !comp.is_empty() {
            doc.insert("comp".into(), Value::String(comp.to_string()));
        }
        if !entry.tags.is_empty() {
            doc.insert("tags".into(), json!(entry.tags));
        }
        serde_json::to_vec(&Value::Object(doc)).unwrap_or_default()
    }

    /// Classify a loaded entry. Redis TTL is authoritative for legacy entries
    /// without `stored_at`; when a stale-extended expiry is configured, a
    /// fresh-only lookup must still reject an entry past its logical TTL.
    fn classify_stored(
        &self,
        stored_at: f64,
        stale_grace_s: Option<f64>,
        now: f64,
    ) -> &'static str {
        if stored_at <= 0.0 {
            return "fresh";
        }
        let grace = stale_grace_s.unwrap_or(self.stale_grace_s);
        if grace > 0.0 {
            classify_entry_age(now - stored_at, self.ttl_s, grace)
        } else if self.stale_grace_s > 0.0 {
            classify_entry_age(now - stored_at, self.ttl_s, 0.0)
        } else {
            "fresh"
        }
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
            #[serde(default)]
            comp: Option<String>,
            #[serde(default)]
            tags: Vec<String>,
        }
        // A corrupt entry is just a miss.
        let doc: Doc = serde_json::from_slice(raw).ok()?;
        let mut payload = base64::engine::general_purpose::STANDARD
            .decode(doc.payload.as_bytes())
            .ok()?;
        if doc.comp.as_deref() == Some("zlib") {
            payload = zlib_decompress(&payload)?;
        }
        Some(CacheEntry {
            payload,
            media_headers: doc.media_headers,
            stored_at: doc.stored_at,
            request_id: doc.request_id,
            model: doc.model,
            tags: doc.tags,
        })
    }
}

#[async_trait]
impl CacheBackend for RedisResponseCache {
    async fn get(&self, key: &str) -> Option<CacheEntry> {
        self.get_for_freshness(key, Some(0.0)).await.0
    }

    async fn get_for_freshness(
        &self,
        key: &str,
        stale_grace_s: Option<f64>,
    ) -> (Option<CacheEntry>, &'static str) {
        if self.disabled {
            self.stats.record_miss();
            return (None, "miss");
        }
        let mut conn = match self.connection("get").await {
            Some(c) => c,
            None => {
                self.stats.record_miss();
                return (None, "miss");
            }
        };
        let raw: Option<Vec<u8>> = match redis::AsyncCommands::get(&mut conn, self.key(key)).await {
            Ok(v) => v,
            Err(e) => {
                self.failed("get", &e);
                self.stats.record_miss();
                return (None, "miss");
            }
        };
        self.succeeded();
        let Some(raw) = raw else {
            self.stats.record_miss();
            return (None, "miss");
        };
        let Some(entry) = Self::decode(&raw) else {
            self.stats.record_miss();
            return (None, "miss");
        };
        let state = self.classify_stored(entry.stored_at, stale_grace_s, now_epoch_s());
        if state == "miss" {
            self.stats.record_lookup("miss");
            return (None, "miss");
        }
        self.stats.record_lookup(state);
        (Some(entry), state)
    }

    async fn set(&self, key: &str, entry: CacheEntry) {
        // TTL <= 0 is a disabled cache: storing would leave an entry SETEX
        // could only clamp to 1s, so a later get could briefly serve
        // something the operator's config said was off.
        if self.disabled {
            return;
        }
        // SETEX rejects a non-positive expiry, and int(0.9) == 0 would raise
        // mid-request for a sub-second TTL. Clamp instead. Fold the stale
        // grace into the Redis expiry so get_for_freshness can classify it.
        let expiry_s = self.ttl_s + self.stale_grace_s;
        let ttl = std::cmp::max(1i64, expiry_s as i64) as u64;
        let stored_at = if entry.stored_at == 0.0 {
            now_epoch_s()
        } else {
            entry.stored_at
        };
        let entry = CacheEntry { stored_at, ..entry };
        let tags = entry.tags.clone();
        let payload = Self::encode(&entry, self.compress_min_bytes);
        let Some(mut conn) = self.connection("set").await else {
            return;
        };
        let res: redis::RedisResult<()> =
            redis::AsyncCommands::set_ex(&mut conn, self.key(key), payload, ttl).await;
        match res {
            Ok(()) => {
                self.succeeded();
                self.stats.record_store();
            }
            Err(e) => {
                self.failed("set", &e);
                return;
            }
        }
        if !tags.is_empty() {
            // Tag index bookkeeping is strictly best-effort: a failed tag
            // write must never fail the cache write itself.
            for tag in tags {
                let tkey = self.tag_key(&tag);
                let sadd: redis::RedisResult<i64> = redis::cmd("SADD")
                    .arg(&tkey)
                    .arg(key)
                    .query_async(&mut conn)
                    .await;
                let expire: redis::RedisResult<i64> = redis::cmd("EXPIRE")
                    .arg(&tkey)
                    .arg(ttl)
                    .query_async(&mut conn)
                    .await;
                if sadd.is_ok() && expire.is_ok() {
                    self.known_tags.lock().insert(tag);
                }
            }
        }
    }

    async fn delete(&self, key: &str) {
        let Some(mut conn) = self.connection("delete").await else {
            return;
        };
        let res: redis::RedisResult<i64> =
            redis::AsyncCommands::del(&mut conn, self.key(key)).await;
        match res {
            Ok(_) => self.stats.record_delete(),
            Err(e) => self.failed("delete", &e),
        }
    }

    async fn delete_by_tag(&self, tag: &str) -> usize {
        if self.disabled {
            return 0;
        }
        let Some(mut conn) = self.connection("delete_by_tag").await else {
            return 0;
        };
        let res: redis::RedisResult<Vec<String>> = redis::cmd("SMEMBERS")
            .arg(self.tag_key(tag))
            .query_async(&mut conn)
            .await;
        let members = match res {
            Ok(m) => m,
            Err(e) => {
                self.failed("delete_by_tag", &e);
                return 0;
            }
        };
        let mut removed = 0usize;
        for m in members {
            let r: redis::RedisResult<i64> =
                redis::AsyncCommands::del(&mut conn, self.key(&m)).await;
            match r {
                Ok(n) => removed += n.max(0) as usize,
                Err(e) => {
                    self.failed("delete_by_tag", &e);
                    return removed;
                }
            }
        }
        let _: redis::RedisResult<i64> =
            redis::AsyncCommands::del(&mut conn, self.tag_key(tag)).await;
        self.stats.record_invalidations(removed as u64);
        removed
    }

    async fn clear(&self) -> usize {
        if self.disabled {
            return 0;
        }
        let Some(mut conn) = self.connection("clear").await else {
            return 0;
        };
        let mut removed = 0usize;
        let pattern = format!("{}:*", self.prefix);
        let mut cursor: u64 = 0;
        let mut scan_failed = false;
        loop {
            let res: redis::RedisResult<(u64, Vec<String>)> = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&pattern)
                .arg("COUNT")
                .arg(200)
                .query_async(&mut conn)
                .await;
            let (next, keys) = match res {
                Ok(v) => v,
                Err(e) => {
                    self.failed("clear", &e);
                    scan_failed = true;
                    break;
                }
            };
            for k in keys {
                let r: redis::RedisResult<i64> = redis::AsyncCommands::del(&mut conn, &k).await;
                match r {
                    Ok(n) => removed += n.max(0) as usize,
                    Err(e) => {
                        self.failed("clear", &e);
                        scan_failed = true;
                        break;
                    }
                }
            }
            if scan_failed {
                break;
            }
            cursor = next;
            if cursor == 0 {
                break;
            }
        }
        // Fall back to the tags this process wrote when SCAN could not
        // enumerate the prefix (the `prefix:*` pattern normally catches them).
        let known: Vec<String> = self
            .known_tags
            .lock()
            .drain()
            .map(|tag| self.tag_key(&tag))
            .collect();
        if scan_failed {
            for key in known {
                let r: redis::RedisResult<i64> = redis::AsyncCommands::del(&mut conn, &key).await;
                match r {
                    Ok(n) => removed += n.max(0) as usize,
                    Err(e) => {
                        self.failed("clear", &e);
                        break;
                    }
                }
            }
        }
        self.stats.record_invalidations(removed as u64);
        removed
    }

    fn stats_snapshot(&self) -> Value {
        let mut snap = self.stats.snapshot();
        snap.insert("backend".into(), Value::from("redis"));
        snap.insert(
            "degraded".into(),
            Value::from(self.degraded.load(Ordering::Relaxed)),
        );
        snap.insert("errors".into(), Value::from(self.errors()));
        snap.insert(
            "compress_min_bytes".into(),
            Value::from(self.compress_min_bytes as i64),
        );
        snap.insert("stale_grace_s".into(), Value::from(self.stale_grace_s));
        Value::Object(snap)
    }

    fn record_fill(&self, seconds: f64) {
        self.stats.record_fill(seconds);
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

    fn sample_entry() -> CacheEntry {
        CacheEntry {
            payload: vec![0, 159, 146, 150],
            media_headers: HashMap::from([("content-type".to_string(), "image/png".to_string())]),
            stored_at: 12.5,
            request_id: "req-1".into(),
            model: "m".into(),
            tags: vec!["model:m".into()],
        }
    }

    #[test]
    fn encode_decode_roundtrip() {
        let entry = sample_entry();
        let raw = RedisResponseCache::encode(&entry, 1024);
        let back = RedisResponseCache::decode(&raw).expect("decodes");
        assert_eq!(back, entry);
    }

    #[test]
    fn corrupt_or_bad_payload_entries_are_misses() {
        assert!(RedisResponseCache::decode(b"not json").is_none());
        assert!(RedisResponseCache::decode(br#"{"payload": "!!!"}"#).is_none());
        assert!(RedisResponseCache::decode(br#"{"payload": "aGk="}"#).is_some());
        // A payload marked zlib that is not zlib is a miss, not garbage bytes.
        assert!(
            RedisResponseCache::decode(br#"{"payload": "aGk=", "comp": "zlib"}"#).is_none(),
            "corrupt compressed payload must decode as a miss"
        );
    }

    #[test]
    fn large_payloads_are_zlib_compressed_and_plain_ones_are_not() {
        let big = CacheEntry {
            payload: vec![b'a'; 4096],
            ..sample_entry()
        };
        let raw = RedisResponseCache::encode(&big, 1024);
        let doc: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(doc["comp"], "zlib");
        assert!(
            raw.len() < 4096,
            "compressed encoding ({} bytes) must be smaller than the payload",
            raw.len()
        );
        assert_eq!(RedisResponseCache::decode(&raw).unwrap(), big);

        // Below the threshold: no comp marker, raw payload.
        let small = CacheEntry {
            payload: vec![b'a'; 16],
            ..sample_entry()
        };
        let raw = RedisResponseCache::encode(&small, 1024);
        let doc: Value = serde_json::from_slice(&raw).unwrap();
        assert!(doc.get("comp").is_none());
        assert_eq!(RedisResponseCache::decode(&raw).unwrap(), small);

        // compress_min_bytes = 0 disables compression entirely.
        let raw = RedisResponseCache::encode(&big, 0);
        let doc: Value = serde_json::from_slice(&raw).unwrap();
        assert!(doc.get("comp").is_none());
        assert_eq!(RedisResponseCache::decode(&raw).unwrap(), big);
    }

    #[test]
    fn tags_roundtrip_and_empty_tags_are_omitted() {
        let with_tags = sample_entry();
        let raw = RedisResponseCache::encode(&with_tags, 1024);
        let doc: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(doc["tags"], json!(["model:m"]));
        assert_eq!(RedisResponseCache::decode(&raw).unwrap().tags, ["model:m"]);

        let untagged = CacheEntry {
            tags: Vec::new(),
            ..sample_entry()
        };
        let raw = RedisResponseCache::encode(&untagged, 1024);
        let doc: Value = serde_json::from_slice(&raw).unwrap();
        assert!(doc.get("tags").is_none());
        assert!(RedisResponseCache::decode(&raw).unwrap().tags.is_empty());
    }

    #[test]
    fn classify_stored_matches_fresh_stale_and_legacy_rules() {
        let fresh_only = RedisResponseCache::new("redis://x", 100.0, None, 0.0, 1024);
        let with_grace = RedisResponseCache::new("redis://x", 100.0, None, 30.0, 1024);
        let now = 1_000.0;
        // Fresh-only backend trusts Redis TTL for stored entries.
        assert_eq!(
            fresh_only.classify_stored(900.0, None, now),
            "fresh",
            "without grace the Redis expiry is authoritative"
        );
        // Stale-extended backend must still reject an entry past its logical
        // TTL on a plain (fresh-only) lookup.
        assert_eq!(with_grace.classify_stored(950.0, Some(0.0), now), "fresh");
        assert_eq!(with_grace.classify_stored(880.0, Some(0.0), now), "miss");
        // Freshness-aware lookups classify within the grace window.
        assert_eq!(with_grace.classify_stored(950.0, Some(30.0), now), "fresh");
        assert_eq!(with_grace.classify_stored(880.0, Some(30.0), now), "stale");
        assert_eq!(with_grace.classify_stored(850.0, Some(30.0), now), "miss");
        // Legacy entries without stored_at stay fresh under Redis TTL.
        assert_eq!(with_grace.classify_stored(0.0, Some(30.0), now), "fresh");
        assert_eq!(with_grace.classify_stored(0.0, Some(0.0), now), "fresh");
    }

    #[test]
    fn keys_are_prefixed() {
        let c = RedisResponseCache::new("redis://x", 30.0, None, 0.0, 1024);
        assert_eq!(c.key("abc"), "wiwi:rsp:abc");
        assert_eq!(c.tag_key("t"), "wiwi:rsp:tag:t");
        let c = RedisResponseCache::new("redis://x", 30.0, Some("p"), 0.0, 1024);
        assert_eq!(c.key("abc"), "p:abc");
    }

    #[test]
    fn non_positive_ttl_disables_without_raising() {
        assert!(RedisResponseCache::new("", 0.0, None, 0.0, 1024).is_disabled());
        assert!(RedisResponseCache::new("", -1.0, None, 0.0, 1024).is_disabled());
        assert!(!RedisResponseCache::new("", 1.0, None, 0.0, 1024).is_disabled());
    }

    #[tokio::test]
    async fn disabled_backend_is_a_permanent_miss_without_connecting() {
        let c = RedisResponseCache::new("redis://127.0.0.1:1", 0.0, None, 0.0, 1024);
        let (entry, state) = c.get_for_freshness("k", Some(0.0)).await;
        assert!(entry.is_none());
        assert_eq!(state, "miss");
        c.set("k", sample_entry()).await;
        assert_eq!(c.stats_snapshot()["misses"], 1);
        assert_eq!(c.stats_snapshot()["stores"], 0);
        assert_eq!(c.errors(), 0);
        assert_eq!(c.delete_by_tag("t").await, 0);
        assert_eq!(c.clear().await, 0);
    }

    #[tokio::test]
    async fn unreachable_redis_degrades_to_miss_and_counts_errors() {
        let c = RedisResponseCache::new("redis://127.0.0.1:1", 30.0, None, 0.0, 1024);
        let (entry, state) = c.get_for_freshness("k", Some(0.0)).await;
        assert!(entry.is_none());
        assert_eq!(state, "miss");
        let snap = c.stats_snapshot();
        assert!(c.errors() >= 1);
        assert_eq!(snap["degraded"], true);
        assert_eq!(snap["backend"], "redis");
    }
    #[tokio::test]
    async fn every_op_type_counts_as_a_separate_error_during_an_outage() {
        // Round 175 parity: `errors` counts every failed operation, not
        // just the first one per outage -- the warn-once latch (`degraded`,
        // flipped in `failed()`) must not suppress the error tally itself.
        let c = RedisResponseCache::new("redis://127.0.0.1:1", 30.0, None, 0.0, 1024);
        assert_eq!(c.errors(), 0);
        let _ = c.get_for_freshness("k", Some(0.0)).await;
        assert_eq!(c.errors(), 1);
        c.set("k", sample_entry()).await;
        assert_eq!(c.errors(), 2);
        c.delete("k").await;
        assert_eq!(c.errors(), 3, "every failed operation must be counted");
        // The latch itself stays set across repeated failures (it only
        // flips on the healthy<->broken edge, not per call).
        assert_eq!(c.stats_snapshot()["degraded"], true);
        let _ = c.delete_by_tag("t").await;
        let _ = c.clear().await;
        assert_eq!(c.errors(), 5);
    }
}
