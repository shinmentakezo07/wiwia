//! The backend union the app holds: the in-memory limiter for the default
//! single-instance deployment, or the Redis limiter when `redis_url` is set.
//!
//! Rust-only dispatch (the Python twin picks a backend at construction); the
//! async surface exists because the Redis backend talks to the network.

use crate::memory::RateLimiter;
use crate::redis::RedisRateLimiter;

/// Either backend, as the app holds it. The methods are async because the
/// Redis backend talks to the network; the memory backend completes without
/// ever yielding.
pub enum Limiter {
    Memory(RateLimiter),
    Redis(Box<RedisRateLimiter>),
}

impl Limiter {
    pub async fn check(
        &self,
        key_id: &str,
        key_rpm: Option<i64>,
        key_tpm: Option<i64>,
        est_tokens: i64,
        request_id: &str,
    ) -> (bool, i64) {
        match self {
            Limiter::Memory(l) => l.check(key_id, key_rpm, key_tpm, est_tokens, request_id),
            Limiter::Redis(l) => {
                l.check(key_id, key_rpm, key_tpm, est_tokens, request_id)
                    .await
            }
        }
    }

    pub async fn record_tokens(&self, key_id: &str, tokens: i64, request_id: &str) {
        match self {
            Limiter::Memory(l) => l.record_tokens(key_id, tokens, request_id),
            Limiter::Redis(l) => l.record_tokens(key_id, tokens, request_id).await,
        }
    }

    pub async fn release(&self, key_id: &str, request_id: &str) {
        match self {
            Limiter::Memory(l) => l.release(key_id, request_id),
            Limiter::Redis(l) => l.release(key_id, request_id).await,
        }
    }
}
