//! Port of `Backoff` — exponential delay with jitter; honors upstream
//! `retry_after`.

/// Port of `Backoff` — exponential delay with jitter; honors upstream
/// `retry_after`.
///
/// `delay` reproduces the router's historical inline math exactly:
/// `min(cap_s, max(retry_after or 0, base_s * 2^attempt)) + uniform(0, jitter_s)`
/// — retry_after competes with the exponential floor and is capped.
#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub base_s: f64,
    pub cap_s: f64,
    pub jitter_s: f64,
}

impl Backoff {
    pub fn new(base_s: f64, cap_s: f64) -> Self {
        Backoff {
            base_s,
            cap_s,
            jitter_s: 0.0,
        }
    }

    pub fn with_jitter(base_s: f64, cap_s: f64, jitter_s: f64) -> Self {
        Backoff {
            base_s,
            cap_s,
            jitter_s,
        }
    }

    pub fn delay(&self, attempt: i64, retry_after: Option<f64>) -> f64 {
        let exp = self.base_s * 2f64.powi(attempt.max(0) as i32);
        let ra = retry_after.filter(|ra| *ra > 0.0).unwrap_or(0.0);
        let mut d = self.cap_s.min(ra.max(exp));
        if self.jitter_s > 0.0 {
            d += rand::random::<f64>() * self.jitter_s;
        }
        d
    }
}

#[cfg(test)]
mod tests;
