//! Port of `wiwi/server/stats.py` — admin stats rollups over the request-event
//! ring (the DB sink answers the same shapes from `request_logs`).

use serde_json::{json, Value};
use wiwi_logging::events::{LogEvent, LogStream};
use wiwi_logging::stats::round_to;

/// Port of `BUCKET_SECONDS` (the only accepted bucket family).
pub fn valid_buckets() -> &'static [&'static str] {
    &["minute"]
}
pub const VALID_METRICS: &[&str] = &["tokens", "tps"];

/// Port of `bucket_size_for`.
pub fn bucket_size_for(minutes: i64) -> i64 {
    if minutes == 0 {
        86400
    } else if minutes <= 1440 {
        60
    } else if minutes <= 10080 {
        3600
    } else if minutes <= 43200 {
        21600
    } else {
        86400
    }
}

/// Port of `percentile_sorted` — nearest-rank over an already-sorted list.
pub fn percentile_sorted(sorted_vals: &[f64], p: f64) -> f64 {
    if sorted_vals.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_vals.len() as f64 * p).ceil() as i64 - 1).max(0);
    sorted_vals[(idx as usize).min(sorted_vals.len() - 1)]
}

/// Port of `percentile`.
pub fn percentile(values: &[f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut v = values.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    percentile_sorted(&v, p)
}

/// Port of `sample_ratio`.
pub fn sample_ratio(samples: i64, requests: i64) -> f64 {
    if requests == 0 {
        0.0
    } else {
        round_to(samples as f64 / requests as f64, 4)
    }
}

fn p95(values: &[f64]) -> f64 {
    percentile(values, 0.95)
}

/// Port of `window_events`: `minutes == 0` is all-time (no cutoff).
pub fn window_events(events: &[LogEvent], minutes: i64, now: f64) -> Vec<&LogEvent> {
    let cutoff = if minutes > 0 {
        Some(now - minutes as f64 * 60.0)
    } else {
        None
    };
    events
        .iter()
        .filter(|e| {
            e.stream == LogStream::Request && e.ts <= now && cutoff.is_none_or(|c| e.ts >= c)
        })
        .collect()
}

/// Port of `overview`.
pub fn overview(events: &[LogEvent], minutes: i64, now: f64) -> Value {
    let win = window_events(events, minutes, now);
    let requests = win.len() as i64;
    let errors = win
        .iter()
        .filter(|e| e.status >= 400 || !e.error_code.is_empty())
        .count() as i64;
    let cache_hits = win
        .iter()
        .filter(|e| e.cache_hit || e.tok_cached > 0)
        .count() as i64;
    let tps_values: Vec<f64> = win.iter().filter(|e| e.tps > 0.0).map(|e| e.tps).collect();
    let ttft_values: Vec<f64> = win
        .iter()
        .filter(|e| e.ttft_ms > 0.0)
        .map(|e| e.ttft_ms)
        .collect();
    let latency: Vec<f64> = win
        .iter()
        .filter(|e| e.latency_ms > 0.0)
        .map(|e| e.latency_ms)
        .collect();
    json!({
        "window_minutes": minutes,
        "generated_at": now,
        "requests": requests,
        "errors": errors,
        "error_rate": if requests > 0 { round_to(errors as f64 / requests as f64, 4) } else { 0.0 },
        "requests_per_minute": if minutes > 0 { round_to(requests as f64 / minutes as f64, 2) } else { 0.0 },
        "tok_in": win.iter().map(|e| e.tok_in).sum::<i64>(),
        "tok_cached": win.iter().map(|e| e.tok_cached).sum::<i64>(),
        "tok_cache_creation": win.iter().map(|e| e.tok_cache_creation).sum::<i64>(),
        "tok_reasoning": win.iter().map(|e| e.tok_reasoning).sum::<i64>(),
        "tok_out": win.iter().map(|e| e.tok_out).sum::<i64>(),
        "estimated_requests": win.iter().filter(|e| e.usage_estimated).count() as i64,
        "cache_hits": cache_hits,
        "cache_hit_rate": if requests > 0 { round_to(cache_hits as f64 / requests as f64, 4) } else { 0.0 },
        "tps_avg": if tps_values.is_empty() { 0.0 } else { round_to(tps_values.iter().sum::<f64>() / tps_values.len() as f64, 2) },
        "tps_p95": round_to(p95(&tps_values), 2),
        "tps_sample_ratio": sample_ratio(tps_values.len() as i64, requests),
        "ttft_p95_ms": round_to(p95(&ttft_values), 1),
        "ttft_sample_ratio": sample_ratio(ttft_values.len() as i64, requests),
        "latency_p95_ms": round_to(p95(&latency), 1),
        "cost": round_to(win.iter().map(|e| e.cost).sum::<f64>(), 6),
        "cache_savings": round_to(win.iter().map(|e| e.cache_savings).sum::<f64>(), 6),
    })
}

/// Port of `timeseries`.
pub fn timeseries(
    events: &[LogEvent],
    bucket: &str,
    metric: &str,
    minutes: i64,
    now: f64,
) -> Result<Value, String> {
    if !valid_buckets().contains(&bucket) {
        return Err(format!("unsupported bucket '{bucket}'"));
    }
    if !VALID_METRICS.contains(&metric) {
        return Err(format!("unsupported metric '{metric}'"));
    }
    let size = bucket_size_for(minutes);
    let win = window_events(events, minutes, now);
    let floor_bucket = |ts: f64| ((ts / size as f64).floor() as i64) * size;
    let (n_buckets, first_t) = if minutes > 0 {
        let n = (minutes * 60 / size).max(1);
        ((n as usize), floor_bucket(now) - (n - 1) * size)
    } else {
        let mut starts: Vec<i64> = win.iter().map(|e| floor_bucket(e.ts)).collect();
        starts.sort_unstable();
        starts.dedup();
        match (starts.first(), starts.last()) {
            (Some(a), Some(b)) => (((b - a) / size + 1) as usize, *a),
            _ => (0, floor_bucket(now)),
        }
    };
    let mut token_buckets = vec![[0i64; 5]; n_buckets];
    let mut tps_buckets: Vec<Vec<f64>> = vec![Vec::new(); n_buckets];
    let mut req_buckets = vec![0i64; n_buckets];
    for e in &win {
        // Python `int((e.ts - first_t) // size)` — floor of float quotient,
        // not integer division after truncating `e.ts`.
        let mut idx = ((e.ts - first_t as f64) / size as f64).floor() as i64;
        if n_buckets == 0 {
            continue;
        }
        if idx < 0 {
            idx = 0;
        } else if idx as usize >= n_buckets {
            idx = n_buckets as i64 - 1;
        }
        let i = idx as usize;
        let b = &mut token_buckets[i];
        b[0] += e.tok_in;
        b[1] += e.tok_cached;
        b[2] += e.tok_cache_creation;
        b[3] += e.tok_reasoning;
        b[4] += e.tok_out;
        req_buckets[i] += 1;
        if e.tps > 0.0 {
            tps_buckets[i].push(e.tps);
        }
    }
    let buckets: Vec<Value> = if metric == "tokens" {
        token_buckets
            .iter()
            .enumerate()
            .map(|(i, b)| {
                json!({
                    "t": first_t + i as i64 * size,
                    "tok_in": b[0], "tok_cached": b[1],
                    "tok_cache_creation": b[2], "tok_reasoning": b[3], "tok_out": b[4],
                })
            })
            .collect()
    } else {
        tps_buckets
            .iter()
            .enumerate()
            .map(|(i, v)| {
                json!({
                    "t": first_t + i as i64 * size,
                    "tps_avg": if v.is_empty() { 0.0 } else { round_to(v.iter().sum::<f64>() / v.len() as f64, 2) },
                    "tps_p95": round_to(p95(v), 2),
                    "tps_sample_ratio": sample_ratio(v.len() as i64, req_buckets[i]),
                })
            })
            .collect()
    };
    Ok(json!({"bucket_seconds": size, "metric": metric, "buckets": buckets}))
}
#[cfg(test)]
mod tests {
    use super::*;

    fn event_at(ts: f64, tok_in: i64) -> LogEvent {
        LogEvent {
            stream: LogStream::Request,
            ts,
            tok_in,
            ..LogEvent::default()
        }
    }

    #[test]
    fn all_time_bucket_start_uses_float_floor_for_fractional_ts() {
        // size = 86400 for minutes == 0: Python int(-0.5 // 86400) * 86400 = -86400,
        // whereas truncating ts first gave 0.
        let events = vec![event_at(-0.5, 10)];
        let out = timeseries(&events, "minute", "tokens", 0, 100.0).unwrap();
        let buckets = out["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0]["t"], -86400);
        assert_eq!(buckets[0]["tok_in"], 10);
    }

    #[test]
    fn fractional_timestamps_on_bucket_edges_stay_in_their_bucket() {
        // now = 1019.0, minutes = 5 -> size = 60, first_t = 960 - 240 = 720.
        let events = vec![event_at(779.999, 1), event_at(780.0, 2)];
        let out = timeseries(&events, "minute", "tokens", 5, 1019.0).unwrap();
        let buckets = out["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 5);
        assert_eq!(buckets[0]["tok_in"], 1);
        assert_eq!(buckets[1]["tok_in"], 2);
    }
}
