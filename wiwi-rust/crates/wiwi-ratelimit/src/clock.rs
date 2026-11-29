//! Monotonic clock origin shared by the limiter's windows.

use std::sync::OnceLock;
use std::time::Instant;

pub fn monotonic() -> f64 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_secs_f64()
}
