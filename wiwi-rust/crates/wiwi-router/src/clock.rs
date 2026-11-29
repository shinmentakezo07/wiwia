//! Process-wide monotonic clock and small async helpers.
//!
//! Python compares `time.monotonic()` floats everywhere in the router (key
//! cooldowns, window timestamps, affinity TTLs, failure streaks). A single
//! origin-relative `f64` reproduces those comparisons exactly and keeps the
//! ports' arithmetic (e.g. `cooldown_until - now` in `explain`) intact.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

fn base() -> Instant {
    static BASE: OnceLock<Instant> = OnceLock::new();
    *BASE.get_or_init(Instant::now)
}

/// Offset that keeps the returned value comfortably above zero.
///
/// `ProviderKey::available` reads `cooldown_until > 0.0` as the "timed, not
/// terminal" marker, so an origin-relative clock makes a *genuinely expired*
/// cooldown look terminal while uptime is under a second (`now - 0.001`
/// goes negative). Python's `time.monotonic()` is seconds since boot, i.e.
/// always large, and every comparison here is a difference or an absolute
/// deadline worked out from the same function, so a constant offset changes
/// nothing else.
const CLOCK_EPOCH_S: f64 = 100_000.0;

/// Seconds on the process-wide monotonic scale (`time.monotonic()` parity).
pub fn monotonic() -> f64 {
    CLOCK_EPOCH_S + base().elapsed().as_secs_f64()
}

/// `asyncio.sleep(seconds)`.
pub async fn sleep_seconds(seconds: f64) {
    if seconds <= 0.0 {
        tokio::task::yield_now().await;
        return;
    }
    tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
}

/// Sleep for a whole number of milliseconds.
pub async fn sleep_ms(ms: u64) {
    if ms == 0 {
        tokio::task::yield_now().await;
        return;
    }
    tokio::time::sleep(Duration::from_millis(ms)).await;
}
