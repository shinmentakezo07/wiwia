//! Port of `wiwi/providers/token_expiry.py` — resolve an OAuth token
//! response's expiry into an absolute `expires_at`.
//!
//! Every OAuth provider wiwi supports (Cline, WorkBuddy, Hermes) hits the
//! same trap: the wire contract for an access-token lifetime is *not*
//! guaranteed. A response that omits `expires_in` — or returns `0` / a
//! non-number — must never be recorded as *already expired* (AUDIT #425 and
//! its siblings): `time.time() + 0` lands in the past and the sweeper
//! re-presents the **single-use** refresh grant on every tick until the
//! upstream finally answers `invalid_grant` and the provider is marked dead.
//!
//! A missing or unusable value falls back to a forward window strictly
//! beyond the lead (`2 * lead_s`), so the very next due-check returns false:
//! one absent field cannot become a refresh storm.

use serde_json::Value;

/// Port of `compute_expires_at` — resolve `expires_in` (whatever the
/// upstream sent) into absolute epoch seconds. `lead_s` is the calling
/// provider's refresh lead; the fallback window is `2 * lead_s` unless
/// overridden, and must be strictly greater than `lead_s` or the token is
/// due again immediately.
pub fn compute_expires_at(
    expires_in: &Value,
    now: Option<f64>,
    fallback_window: Option<f64>,
    lead_s: f64,
) -> f64 {
    let now = now.unwrap_or_else(wiwi_recovery::wall_clock);
    let fallback_window = fallback_window.unwrap_or(2.0 * lead_s);
    // `isinstance(expires_in, bool)` → unusable (a bool is a portal bug, not
    // "1 second").
    let seconds = match expires_in {
        Value::Bool(_) => return now + fallback_window,
        Value::Number(n) => match n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)) {
            Some(s) => s,
            None => return now + fallback_window,
        },
        Value::String(s) => match s.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => return now + fallback_window,
        },
        _ => return now + fallback_window,
    };
    // A value no larger than the lead is as useless as a missing one: the
    // token is inside its own refresh window the instant it is recorded, so
    // the next due-check fires immediately and the single-use grant gets
    // burned on a schedule the operator never asked for.
    if seconds as f64 <= lead_s {
        return now + fallback_window;
    }
    now + seconds as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn usable_values_honoured() {
        assert_eq!(
            compute_expires_at(&json!(3600), Some(100.0), None, 30.0),
            3700.0
        );
    }

    #[test]
    fn unusable_values_fall_forward() {
        let f = |v: Value| compute_expires_at(&v, Some(100.0), None, 30.0);
        // Missing / null.
        assert_eq!(f(json!(null)), 160.0);
        // Zero and short values (<= lead) are unusable.
        assert_eq!(f(json!(0)), 160.0);
        assert_eq!(f(json!(30)), 160.0);
        // Bools are not numbers.
        assert_eq!(f(json!(true)), 160.0);
        // Non-numbers.
        assert_eq!(f(json!("soon")), 160.0);
        assert_eq!(f(json!({"a": 1})), 160.0);
        // Numeric strings parse (int(expires_in) accepts them).
        assert_eq!(f(json!("3600")), 3700.0);
        // An explicit fallback window.
        assert_eq!(
            compute_expires_at(&json!(null), Some(100.0), Some(500.0), 30.0),
            600.0
        );
    }
}
