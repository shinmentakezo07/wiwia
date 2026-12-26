//! Clocks shared by the limiter backends: a monotonic origin for the
//! in-memory windows and a wall clock for the Redis ones (sorted-set
//! members and scores must be comparable across processes, which a
//! monotonic per-process clock never is).

use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub fn monotonic() -> f64 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// Epoch seconds, mirroring Python's `time.time()` for Redis scores.
pub fn wall() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}
