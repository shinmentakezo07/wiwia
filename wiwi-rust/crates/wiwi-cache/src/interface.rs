//! Port of `wiwi/cache/interface.py` — the `CacheBackend` trait + entry
//! types (docs/CORE.md §6 interface seam).
//!
//! A Redis (or semantic) backend plugs in here without touching the request
//! path: implement `get`/`set` and register an instance where the response
//! cache is constructed in the app factory.

use std::collections::HashMap;

use async_trait::async_trait;

/// Port of `CacheEntry`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CacheEntry {
    /// orjson-serialized response body (raw bytes, not yet base64-armored).
    pub payload: Vec<u8>,
    /// Response headers to replay for media payloads (e.g. `Content-Type`).
    pub media_headers: HashMap<String, String>,
    /// unix epoch seconds
    pub stored_at: f64,
    /// The request id the entry was encoded for (hit rebase provenance).
    pub request_id: String,
    /// Model label for admin cache introspection.
    pub model: String,
}

/// Port of the `CacheBackend` protocol.
#[async_trait]
pub trait CacheBackend: Send + Sync {
    async fn get(&self, key: &str) -> Option<CacheEntry>;

    async fn set(&self, key: &str, entry: CacheEntry);

    async fn delete(&self, key: &str);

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
