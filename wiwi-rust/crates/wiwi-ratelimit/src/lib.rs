//! Port of `wiwi/ratelimit/` — sliding-window rpm/tpm counters: an in-memory
//! backend with global + per-key scopes for the default single-process
//! deployment, and a Redis backend for shared caps across workers.
//!
//! [`Limiter`] is the backend union the app holds; [`RateLimiter`] and
//! [`RedisRateLimiter`] are the two implementations, and the Redis backend
//! degrades to the in-memory one whenever Redis is unusable.
//!
//! The crate is split across focused submodules mirroring the Python package
//! (`memory` ↔ `memory.py`, `redis` ↔ `redis.py`; `limiter` is the Rust-only
//! dispatch the app holds); this module is the facade that re-exports the
//! public surface, so `wiwi_ratelimit::*` paths are unchanged.

pub mod clock;
pub mod limiter;
pub mod memory;
pub mod redis;

pub use limiter::Limiter;
pub use memory::{Event, RateLimiter, Window};
pub use redis::{compute_retry_after_seconds, RedisRateLimiter};
