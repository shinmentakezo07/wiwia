//! Wall-clock seconds — the twin of the Python's default `time.time` clock,
//! injectable wherever a test needs a fake (see [`crate::CircuitBreaker`]).

/// Wall-clock seconds (the Python's default `time.time` clock).
pub fn wall_clock() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}
