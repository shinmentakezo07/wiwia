//! Port of `wiwi/logging_core/hist.py` — compact log-scale histograms for
//! percentile rollups.
//!
//! Why this exists: `request_rollups` aggregates pruned `request_logs` rows,
//! so the raw samples behind a percentile are gone. Storing one p95 float per
//! bucket cannot be merged with raw samples: a weighted mean of two p95s is
//! not the p95 of the union (a window half fast and half slow was measured
//! reporting 547 where the true value was 1000 — a 45% under-report).
//!
//! A histogram keeps the *distribution* at fixed, small size, so raw samples
//! and rolled-up buckets merge by adding bin counts, and the percentile is
//! computed from the combined counts — exact up to the bin width.
//!
//! Encoding: bins are log-scale over a fixed range, stored as a JSON object
//! mapping a bin index to a count (`{"0": 3, "7": 1}`). The bin edge for
//! index `i` is `exp(i / BINS_PER_DECADE)`; values are clamped into
//! `[0, MAX_BIN]`. Resolution is a constant *ratio* (~1.10 at 10
//! bins/decade), so an individual sample is located to within ~±5%; the
//! percentile *rank* is exact.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde_json::{Map, Value};

/// 10 bins per e-fold gives ~10.5% steps. Measured against four
/// distributions (uniform tps, uniform latency, bimodal, heavy-tailed) the
/// p95 error stays under ~4%. Coarser (5/decade) was up to 15% off on
/// latency; finer (20/decade) overflows float precision in the bin search.
pub const BINS_PER_DECADE: i32 = 10;
/// Highest bin index. e^(160/10) = e^16 ≈ 8.9e6, covering ms and tok/s with
/// headroom while keeping the JSON payload small.
pub const MAX_BIN: i32 = 160;
const HIST_VERSION: i64 = 1;

/// Port of `dict[int, int]` — bin index → count. A `BTreeMap` because the
/// Python code sorts explicitly everywhere it iterates (encode, percentile).
pub type Hist = BTreeMap<i32, i64>;

fn exp_table() -> &'static [f64] {
    static TABLE: OnceLock<Vec<f64>> = OnceLock::new();
    TABLE.get_or_init(|| {
        (0..=MAX_BIN)
            .map(|i| (i as f64 / BINS_PER_DECADE as f64).exp())
            .collect()
    })
}

/// Port of `bin_index` — bin index for `value` (>= 0). 0 means the value is
/// absent/zero. Zero and negatives are "no sample": every percentile consumer
/// in this codebase already excludes `<= 0` values (a 0 tok/s row is not a
/// fast row, it is a row with no timing). NaN is treated the same way here
/// (SQLite stores it as NULL, so a NaN never reaches this through the DB).
pub fn bin_index(value: f64) -> i32 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    let exp = exp_table();
    if value >= exp[MAX_BIN as usize] {
        return MAX_BIN;
    }
    // Binary-search-free: the table is short and this runs during rollup only.
    let (mut lo, mut hi) = (1i32, MAX_BIN);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if exp[mid as usize] <= value {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo.clamp(1, MAX_BIN)
}

/// Port of `bin_edge` — representative value of bin `index`: its geometric
/// midpoint. The midpoint (rather than the upper edge) halves the worst-case
/// error for a unimodal distribution.
pub fn bin_edge(index: i32) -> f64 {
    if index <= 0 {
        return 0.0;
    }
    let idx = index.min(MAX_BIN);
    let exp = exp_table();
    if idx == 1 {
        return exp[1];
    }
    (exp[(idx - 1) as usize] * exp[idx as usize]).sqrt()
}

/// Port of `add_value` — accumulate one sample into `hist` in place.
pub fn add_value(hist: &mut Hist, value: f64) {
    let idx = bin_index(value);
    if idx != 0 {
        *hist.entry(idx).or_insert(0) += 1;
    }
}

/// Port of `encode` — serialize `hist` to the JSON text stored in the rollup
/// row: compact `{"v":1,"b":{"3":2,...}}` with the bins in ascending key
/// order (matches Python's `sorted(hist.items())`).
pub fn encode(hist: &Hist) -> String {
    if hist.is_empty() {
        return String::new();
    }
    let mut b = Map::new();
    for (idx, cnt) in hist {
        b.insert(idx.to_string(), Value::from(*cnt));
    }
    let mut out = Map::new();
    out.insert("v".to_string(), Value::from(HIST_VERSION));
    out.insert("b".to_string(), Value::Object(b));
    // serde_json's compact form matches json.dumps(separators=(",", ":")).
    serde_json::to_string(&Value::Object(out)).expect("histogram map is serializable")
}

/// Port of `decode` — parse a stored histogram. A blank/legacy/garbled value
/// decodes to `{}`, so a row written before the histogram existed degrades to
/// "no distribution" and the caller falls back to the legacy `*_p95` column
/// instead of erroring.
///
/// The `Option` mirrors the Python `str | None` signature (a NULL column).
pub fn decode(text: Option<&str>) -> Hist {
    let mut out = Hist::new();
    let Some(text) = text else { return out };
    if text.is_empty() {
        return out;
    }
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(text) else {
        return out;
    };
    if obj.get("v").and_then(Value::as_i64) != Some(HIST_VERSION) {
        return out;
    }
    let Some(Value::Object(bins)) = obj.get("b") else {
        return out;
    };
    for (k, v) in bins {
        // Python's int(k)/int(v) skip unparseable entries.
        let Some(idx) = k.parse::<i32>().ok() else {
            continue;
        };
        let Some(cnt) = as_int(v) else { continue };
        if idx > 0 && idx <= MAX_BIN && cnt > 0 {
            *out.entry(idx).or_insert(0) += cnt;
        }
    }
    out
}

/// Python `int(v)` over a JSON value: ints and floats truncate; numeric
/// strings parse; anything else is an error (the entry is skipped).
fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Port of `merge` — sum bin counts across histograms (raw samples +
/// rolled-up buckets).
pub fn merge(hists: &[Hist]) -> Hist {
    let mut out = Hist::new();
    for h in hists {
        for (idx, cnt) in h {
            if *cnt != 0 {
                *out.entry(*idx).or_insert(0) += cnt;
            }
        }
    }
    out
}

/// Port of `percentile_with_samples` — nearest-rank percentile over raw
/// `samples` PLUS rolled-up `hist` counts.
///
/// The raw samples keep their exact values; only the rolled-up portion is
/// approximated by its bin midpoints. That matters when the raw side is the
/// whole window (the common case for a recent range), where the answer is
/// then exact — a two-sample p95 of `[40, 80]` reports 80, not the 77.5 its
/// bin midpoint alone would give.
pub fn percentile_with_samples(samples: &[f64], hist: Option<&Hist>) -> f64 {
    if samples.is_empty() && hist.is_none_or(|h| h.is_empty()) {
        return 0.0;
    }
    let mut merged: Vec<f64> = samples.to_vec();
    if let Some(h) = hist {
        for (idx, cnt) in h {
            let edge = bin_edge(*idx);
            merged.extend(std::iter::repeat_n(edge, *cnt as usize));
        }
    }
    // Raw samples must be sorted even without a histogram; never panic on NaN.
    merged.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = merged.len();
    let target = 1usize.max((n as f64 * 0.95).ceil() as usize).min(n);
    merged[target - 1]
}

/// Port of `percentile` — nearest-rank percentile over the merged histogram.
///
/// Mirrors `wiwi.server.stats.percentile`'s nearest-rank definition so the
/// DB and ring backends agree: rank `ceil(n * p)`, clamped into range, then
/// the bin edge holding that rank.
pub fn percentile(hist: &Hist, p: f64) -> f64 {
    let total: i64 = hist.values().sum();
    if total <= 0 {
        return 0.0;
    }
    let target = if p <= 0.0 {
        1
    } else {
        1.max((total as f64 * p).ceil() as i64).min(total)
    };
    let mut seen: i64 = 0;
    for (idx, cnt) in hist {
        seen += cnt;
        if seen >= target {
            return bin_edge(*idx);
        }
    }
    bin_edge(*hist.keys().max().expect("non-empty"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic LCG — the Python tests seed `random`; a fixed sequence
    /// keeps the same statistical properties without a dependency.
    struct Lcg(u64);
    impl Lcg {
        fn next_f64(&mut self, lo: f64, hi: f64) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let unit = ((self.0 >> 33) as f64) / ((1u64 << 31) as f64);
            lo + unit * (hi - lo)
        }
    }

    fn true_p95(values: &[f64]) -> f64 {
        // Nearest-rank, the definition every consumer here uses.
        let mut s = values.to_vec();
        s.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let target = 1usize
            .max((s.len() as f64 * 0.95).ceil() as usize)
            .min(s.len());
        s[target - 1]
    }

    #[test]
    fn merge_is_exact_and_roundtrips() {
        // Port of test_histogram_merge_is_exact_and_roundtrips: adding bin
        // counts == binning the union; encode/decode is lossless.
        let mut rng = Lcg(42);
        let pop: Vec<f64> = (0..1000).map(|_| rng.next_f64(1.0, 1000.0)).collect();
        let mut all = Hist::new();
        for v in &pop {
            add_value(&mut all, *v);
        }
        let mut left = Hist::new();
        let mut right = Hist::new();
        for (i, v) in pop.iter().enumerate() {
            add_value(if i < 400 { &mut left } else { &mut right }, *v);
        }
        assert_eq!(merge(&[left, right]), all);
        assert_eq!(decode(Some(&encode(&all))), all);
    }

    #[test]
    fn percentile_is_accurate_on_realistic_shapes() {
        // Port of test_histogram_percentile_is_accurate_on_realistic_shapes:
        // the p95 error stays small across the distributions a gateway sees.
        let mut rng = Lcg(7);
        let cases: Vec<(&str, Vec<f64>)> = vec![
            (
                "uniform tps",
                (0..500).map(|_| rng.next_f64(10.0, 100.0)).collect(),
            ),
            (
                "uniform latency",
                (0..500).map(|_| rng.next_f64(5.0, 5000.0)).collect(),
            ),
            (
                "bimodal",
                // one closure over the index — two chained closures would
                // both borrow rng mutably; the draw order is unchanged.
                (0..800)
                    .map(|i| {
                        if i < 400 {
                            rng.next_f64(1.0, 10.0)
                        } else {
                            rng.next_f64(900.0, 1100.0)
                        }
                    })
                    .collect(),
            ),
            (
                "heavy tail",
                // Pareto(1.5)-ish: u^-2 has the same tail.
                (0..500)
                    .map(|_| {
                        let u = (rng.next_f64(0.0, 1.0) + 1e-9).max(1e-9);
                        u.powf(-2.0) * 10.0
                    })
                    .collect(),
            ),
        ];
        for (label, pop) in &cases {
            let mut h = Hist::new();
            for v in pop {
                add_value(&mut h, *v);
            }
            let got = percentile(&h, 0.95);
            let truth = true_p95(pop);
            let err = (got - truth).abs() / truth;
            assert!(
                err < 0.08,
                "{label}: p95 off by {err:.1}% ({got} vs {truth})"
            );
        }
    }

    #[test]
    fn ignores_zero_and_negative_samples() {
        // A 0-relevance row is "no sample", matching every other consumer.
        let mut h = Hist::new();
        for v in [0.0, -1.0] {
            add_value(&mut h, v);
        }
        assert!(h.is_empty());
        assert_eq!(percentile(&h, 0.95), 0.0);
    }

    #[test]
    fn decode_tolerates_junk() {
        // Port of test_histogram_decode_tolerates_junk — blank/legacy/garbled
        // decodes to {}, never raises.
        assert!(decode(None).is_empty());
        assert!(decode(Some("")).is_empty());
        assert!(decode(Some("not json")).is_empty());
        assert!(decode(Some(r#"{"v": 99, "b": {"1": 1}}"#)).is_empty()); // wrong version
        assert!(decode(Some(r#"{"v": 1, "b": "nope"}"#)).is_empty());
        assert!(decode(Some(r#"{"v": 1, "b": {"x": 1}}"#)).is_empty()); // bad bin key
                                                                        // Out-of-range / non-positive bins are dropped on decode.
        let h = decode(Some(r#"{"v": 1, "b": {"200": 1, "0": 1, "-3": 1}}"#));
        assert!(h.is_empty());
    }

    #[test]
    fn encode_is_compact_and_versioned() {
        let mut h = Hist::new();
        add_value(&mut h, 5.0);
        add_value(&mut h, 5.0);
        add_value(&mut h, 100.0);
        let enc = encode(&h);
        assert!(enc.starts_with(r#"{"v":1,"b":{"#));
        assert!(!enc.contains(' '));
        let round = decode(Some(&enc));
        assert_eq!(round, h);
    }

    #[test]
    fn percentile_with_samples_is_exact_when_all_raw() {
        // Two samples: p95 is the larger, not a binned approximation.
        let got = percentile_with_samples(&[40.0, 80.0], None);
        assert_eq!(got, 80.0);
        // An empty hist contributes nothing.
        let empty = Hist::new();
        assert_eq!(percentile_with_samples(&[40.0, 80.0], Some(&empty)), 80.0);
        assert_eq!(percentile_with_samples(&[], None), 0.0);
    }

    #[test]
    fn percentile_with_unsorted_raw_samples_and_no_hist() {
        assert_eq!(
            percentile_with_samples(&[100.0, 10.0, 40.0, 80.0, 20.0], None),
            100.0
        );
        let unsorted: Vec<f64> = (1..=20).rev().map(|v| v as f64).collect();
        assert_eq!(percentile_with_samples(&unsorted, None), 19.0);
        // NaN in samples must not panic the sort.
        let nan_sorted = percentile_with_samples(&[f64::NAN, 50.0], None);
        assert!(nan_sorted.is_nan() || nan_sorted == 50.0);
    }

    #[test]
    fn bin_edges_cover_the_range() {
        assert_eq!(bin_edge(0), 0.0);
        assert_eq!(bin_edge(-1), 0.0);
        assert!(bin_edge(1) > 1.0 && bin_edge(1) < 1.2);
        // Clamped at the top; the top edge is the geometric mean of the last
        // two bin starts, e^(159/10) · e^16 → ~8.45e6 (Python measure).
        let top = bin_edge(999);
        assert!(top > 8.4e6 && top < 8.5e6, "top edge {top}");
        assert_eq!(bin_index(0.0), 0);
        assert_eq!(bin_index(-5.0), 0);
        assert_eq!(bin_index(1e18), MAX_BIN);
        assert_eq!(bin_index(1.0), 1);
    }
}
