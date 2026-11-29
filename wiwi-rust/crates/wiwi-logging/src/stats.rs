//! Locally-defined ports of two symbols that live in `wiwi/server/stats.py`
//! in the Python tree.
//!
//! `db_sink.py` imports `VALID_METRICS` and `tps_sample_ratio` from
//! `wiwi.server.stats`, but the Rust crate graph forbids wiwi-logging from
//! depending on wiwi-server (wiwi-server depends on wiwi-logging for its
//! sinks — the edge would be a cycle). The bodies below are ported verbatim;
//! wiwi-server re-exports them from here rather than duplicating the logic.

/// Port of `stats.VALID_METRICS` — the metrics `DBSink::read_timeseries`
/// accepts. Python: `("tokens", "tps")`.
pub const VALID_METRICS: &[&str] = &["tokens", "tps"];

/// Port of `stats.tps_sample_ratio` — share of requests that carry a
/// measurable TPS sample.
///
/// TPS is generation-phase throughput, so only streaming requests with a
/// measurable generation window produce one. Reporting the coverage alongside
/// the aggregate keeps an operator from reading a p50 computed over a tenth of
/// their traffic as if it described all of it.
pub fn tps_sample_ratio(samples: i64, requests: i64) -> f64 {
    // Python: `round(samples / requests, 4) if requests else 0.0` — any
    // non-zero requests is truthy there, including negatives.
    if requests != 0 {
        round_to(samples as f64 / requests as f64, 4)
    } else {
        0.0
    }
}

/// Port of the Python builtin `round(value, places)` — round-half-to-even
/// (banker's rounding), not Rust's round-half-away-from-zero.
///
/// The dashboards compare against Python-computed numbers (`round(x, 2)` in
/// `read_overview`, `round(x, 8)` in the repricer), so the tie rule matters.
/// Python's `round` is decimal-correct over binary floats; the scaled
/// approach below agrees with it everywhere except exact binary ties, which
/// essentially never occur for the measured values flowing through here.
pub fn round_to(value: f64, places: i32) -> f64 {
    if !value.is_finite() {
        return value;
    }
    // Rust's float formatting emits the correctly-rounded decimal expansion
    // of the exact binary value, ties-to-even — precisely Python's `round`
    // semantics. The scaled multiply/floor approach cannot match it: the
    // double nearest 2.675 is 2.67499…, so Python rounds it DOWN to 2.67
    // while multiplying by 100 lands exactly on the .5 tie.
    let p = places.max(0) as usize;
    match format!("{:.*}", p, value).parse::<f64>() {
        Ok(v) => v,
        Err(_) => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_metrics_membership() {
        assert!(VALID_METRICS.contains(&"tokens"));
        assert!(VALID_METRICS.contains(&"tps"));
        assert_eq!(VALID_METRICS.len(), 2);
    }

    #[test]
    fn tps_ratio_matches_python_rounding() {
        assert_eq!(tps_sample_ratio(0, 0), 0.0);
        assert_eq!(tps_sample_ratio(1, 2), 0.5);
        assert_eq!(tps_sample_ratio(1, 3), 0.3333);
        assert_eq!(tps_sample_ratio(7, 8), 0.875);
        assert_eq!(tps_sample_ratio(5, 0), 0.0);
    }

    #[test]
    fn round_to_is_ties_to_even_like_python() {
        assert_eq!(round_to(0.5, 0), 0.0);
        assert_eq!(round_to(1.5, 0), 2.0);
        assert_eq!(round_to(2.5, 0), 2.0);
        assert_eq!(round_to(-1.5, 0), -2.0);
        assert_eq!(round_to(2.675, 2), 2.67); // binary float is 2.67499…
        assert_eq!(round_to(1.0 / 3.0, 4), 0.3333);
        assert_eq!(round_to(2.0 / 3.0, 4), 0.6667);
        assert_eq!(round_to(1.23456e-3, 6), 0.001235);
    }
}
