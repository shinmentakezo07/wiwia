//! Port of `wiwi/cache/policy.py` — pure cache-freshness policies: SWR age
//! classification + XFetch early refresh.
//!
//! Both backends call these instead of carrying their own age arithmetic, so
//! the memory and Redis implementations cannot drift on what "fresh", "stale"
//! or "miss" means (AUDIT #729).

/// Classify a cached entry's age as `"fresh"`, `"stale"` or `"miss"`.
///
/// - `ttl_s <= 0` → always `"miss"` (non-positive TTL disables caching).
/// - `age_s <= ttl_s` → `"fresh"` (matches the `age > ttl` = expired rule).
/// - otherwise `age_s <= ttl_s + stale_grace_s` (when grace > 0) → `"stale"`.
/// - otherwise `"miss"`.
pub fn classify_entry_age(age_s: f64, ttl_s: f64, stale_grace_s: f64) -> &'static str {
    if ttl_s <= 0.0 {
        return "miss";
    }
    if age_s <= ttl_s {
        return "fresh";
    }
    if stale_grace_s > 0.0 && age_s <= ttl_s + stale_grace_s {
        return "stale";
    }
    "miss"
}

/// XFetch (probabilistic early expiration) decision.
///
/// Recompute early with probability increasing as `remaining_ttl` shrinks,
/// using `remaining - beta * avg_fill * (-ln(u)) <= 0` for uniform `u` in
/// (0, 1]. Once `remaining_ttl <= 0` this returns true deterministically.
/// Returns false when disabled by `beta <= 0`.
///
/// `rand` is the caller's uniform sample in [0, 1); `None` draws one.
pub fn should_xfetch_recompute(
    remaining_ttl_s: f64,
    avg_fill_s: f64,
    beta: f64,
    rand: Option<f64>,
) -> bool {
    if beta <= 0.0 {
        return false;
    }
    if remaining_ttl_s <= 0.0 {
        return true;
    }
    let sample = rand.unwrap_or_else(rand::random::<f64>);
    // Keep ln finite when a caller supplies an out-of-range or NaN sample.
    let u = if sample.is_finite() {
        sample.clamp(1e-12, 1.0 - 1e-12)
    } else {
        0.5
    };
    let window = beta * avg_fill_s.max(0.0) * (-u.ln());
    remaining_ttl_s <= window
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_entry_age_matches_the_python_matrix() {
        // ttl_s <= 0 disabled
        assert_eq!(classify_entry_age(0.0, 0.0, 10.0), "miss");
        assert_eq!(classify_entry_age(0.0, -5.0, 10.0), "miss");
        // fresh boundary is inclusive
        assert_eq!(classify_entry_age(100.0, 100.0, 0.0), "fresh");
        assert_eq!(classify_entry_age(0.0, 100.0, 0.0), "fresh");
        // past ttl with no grace is a miss
        assert_eq!(classify_entry_age(100.001, 100.0, 0.0), "miss");
        // stale window when grace > 0, inclusive at ttl + grace
        assert_eq!(classify_entry_age(105.0, 100.0, 10.0), "stale");
        assert_eq!(classify_entry_age(110.0, 100.0, 10.0), "stale");
        assert_eq!(classify_entry_age(110.001, 100.0, 10.0), "miss");
        // grace <= 0 never yields stale
        assert_eq!(classify_entry_age(101.0, 100.0, 0.0), "miss");
    }

    #[test]
    fn xfetch_disabled_when_beta_non_positive_or_expired() {
        assert!(!should_xfetch_recompute(0.5, 1.0, 0.0, Some(0.5)));
        assert!(!should_xfetch_recompute(0.5, 1.0, -1.0, Some(0.5)));
        // remaining <= 0 is deterministic, regardless of beta > 0
        assert!(should_xfetch_recompute(0.0, 1.0, 1.0, Some(1.0)));
        assert!(should_xfetch_recompute(-3.0, 1.0, 1.0, Some(0.0)));
    }

    #[test]
    fn xfetch_recomputes_inside_the_probabilistic_window() {
        // avg_fill 10, beta 1, rand 0.5 -> window = 10 * ln(2) ≈ 6.93
        assert!(should_xfetch_recompute(5.0, 10.0, 1.0, Some(0.5)));
        assert!(!should_xfetch_recompute(8.0, 10.0, 1.0, Some(0.5)));
        // rand is clamped into (1e-12, 1 - 1e-12)
        assert!(should_xfetch_recompute(0.01, 1.0, 1.0, Some(-5.0)));
        assert!(!should_xfetch_recompute(30.0, 1.0, 1.0, Some(2.0)));
        // zero avg fill never triggers early
        assert!(!should_xfetch_recompute(1.0, 0.0, 1.0, Some(0.5)));
        // default draw stays in range and only ever returns a bool
        let _ = should_xfetch_recompute(0.5, 1.0, 1.0, None);
    }
}
