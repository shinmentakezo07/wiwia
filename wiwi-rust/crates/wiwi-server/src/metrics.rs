//! Port of `wiwi/server/metrics.py` — the Prometheus text exposition.

use std::collections::BTreeMap;

use wiwi_logging::events::LogEvent;
use wiwi_logging::subsystem::RequestTotals;

use crate::stats::{percentile_sorted, sample_ratio};

const HEADER: &str = r#"# HELP wiwi_requests_total Total number of requests.
# TYPE wiwi_requests_total counter
# HELP wiwi_tokens_total Token usage by kind (input/output/cached/cache_creation/reasoning).
# TYPE wiwi_tokens_total counter
# HELP wiwi_prompt_cache_hits_total Requests served with a provider prompt-cache hit.
# TYPE wiwi_prompt_cache_hits_total counter
# HELP wiwi_prompt_cache_hit_rate Fraction of requests in the current window with a prompt-cache hit.
# TYPE wiwi_prompt_cache_hit_rate gauge
# HELP wiwi_response_cache_hits_total Requests served from wiwi's exact-match response cache.
# TYPE wiwi_response_cache_hits_total counter
# HELP wiwi_usage_estimated_requests_total Requests whose token counts were estimated locally because upstream omitted usage.
# TYPE wiwi_usage_estimated_requests_total counter
# HELP wiwi_cost_total Total cost in USD.
# TYPE wiwi_cost_total counter
# HELP wiwi_stream_errors_total Mid-stream failures.
# TYPE wiwi_stream_errors_total counter
# HELP wiwi_requests_by_status Requests by HTTP status code in the current window.
# TYPE wiwi_requests_by_status gauge
# HELP wiwi_requests_by_provider Requests by serving provider account in the current window.
# TYPE wiwi_requests_by_provider gauge
# HELP wiwi_request_logs_dropped_total Request-log events dropped because the logging queue was full.
# TYPE wiwi_request_logs_dropped_total counter
# HELP wiwi_request_logs_failed_total Request-log rows lost to a failed database write.
# TYPE wiwi_request_logs_failed_total counter
# HELP wiwi_proxy_logs_dropped_total Proxy-log events dropped because the logging queue was full.
# TYPE wiwi_proxy_logs_dropped_total counter
# HELP wiwi_audit_logs_failed_total Audit rows lost to a failed database write.
# TYPE wiwi_audit_logs_failed_total counter
# HELP wiwi_log_events_dropped_total Log events lost on any stream, by any loss mode.
# TYPE wiwi_log_events_dropped_total counter
# HELP wiwi_spend_charge_failures_total Spend charges that failed to persist (the budget cap was not enforced).
# TYPE wiwi_spend_charge_failures_total counter
# HELP wiwi_realtime_usage_missing_total Realtime sessions that ended without a usage event (served but not priced).
# TYPE wiwi_realtime_usage_missing_total counter
# HELP wiwi_request_duration_ms Request latency in milliseconds (scrape-time quantiles).
# TYPE wiwi_request_duration_ms summary
# HELP wiwi_ttft_ms Time to first token in milliseconds (scrape-time quantiles).
# TYPE wiwi_ttft_ms summary
# HELP wiwi_tps Output generation speed in tokens per second (scrape-time quantiles; streaming requests only).
# TYPE wiwi_tps summary
# HELP wiwi_tps_sample_ratio Share of window requests that carry a measurable TPS sample.
# TYPE wiwi_tps_sample_ratio gauge
# HELP wiwi_ttft_sample_ratio Share of window requests that carry a measurable TTFT sample.
# TYPE wiwi_ttft_sample_ratio gauge
"#;

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Port of `render_metrics`.
#[allow(clippy::too_many_arguments)]
pub fn render_metrics(
    events: &[LogEvent],
    dropped_request_logs: i64,
    totals: &RequestTotals,
    failed_request_log_writes: i64,
    dropped_proxy_logs: i64,
    failed_audit_log_writes: i64,
    spend_charge_failures: i64,
    realtime_usage_missing: i64,
) -> String {
    let total = events.len();
    let lost = dropped_request_logs
        + failed_request_log_writes
        + dropped_proxy_logs
        + failed_audit_log_writes;
    let mut lines: Vec<String> = vec![
        HEADER.to_string(),
        format!("wiwi_request_logs_dropped_total {dropped_request_logs}"),
        format!("wiwi_request_logs_failed_total {failed_request_log_writes}"),
        format!("wiwi_proxy_logs_dropped_total {dropped_proxy_logs}"),
        format!("wiwi_audit_logs_failed_total {failed_audit_log_writes}"),
        format!("wiwi_log_events_dropped_total {lost}"),
        format!("wiwi_spend_charge_failures_total {spend_charge_failures}"),
        format!("wiwi_realtime_usage_missing_total {realtime_usage_missing}"),
    ];
    if total == 0 && totals.requests == 0 {
        lines.push("# wiwi no requests in window".to_string());
        return lines.join("\n") + "\n";
    }
    let mut durations: Vec<f64> = events
        .iter()
        .filter(|e| e.latency_ms > 0.0)
        .map(|e| e.latency_ms)
        .collect();
    let mut ttfts: Vec<f64> = events
        .iter()
        .filter(|e| e.ttft_ms > 0.0)
        .map(|e| e.ttft_ms)
        .collect();
    let mut tps_values: Vec<f64> = events
        .iter()
        .filter(|e| e.tps > 0.0)
        .map(|e| e.tps)
        .collect();
    let mut status_counts: BTreeMap<i64, i64> = BTreeMap::new();
    for e in events {
        *status_counts.entry(e.status).or_insert(0) += 1;
    }
    let mut provider_counts: BTreeMap<String, i64> = BTreeMap::new();
    for e in events.iter().filter(|e| !e.provider.is_empty()) {
        *provider_counts.entry(e.provider.clone()).or_insert(0) += 1;
    }
    lines.push(format!("wiwi_requests_total {}", totals.requests));
    lines.push(format!(
        "wiwi_tokens_total{{kind=\"input\"}} {}",
        totals.tok_in
    ));
    lines.push(format!(
        "wiwi_tokens_total{{kind=\"output\"}} {}",
        totals.tok_out
    ));
    lines.push(format!(
        "wiwi_tokens_total{{kind=\"cached\"}} {}",
        totals.tok_cached
    ));
    lines.push(format!(
        "wiwi_tokens_total{{kind=\"cache_creation\"}} {}",
        totals.tok_cache_creation
    ));
    lines.push(format!(
        "wiwi_tokens_total{{kind=\"reasoning\"}} {}",
        totals.tok_reasoning
    ));
    lines.push(format!(
        "wiwi_prompt_cache_hits_total {}",
        totals.cache_hits
    ));
    lines.push(format!(
        "wiwi_response_cache_hits_total {}",
        totals.response_cache_hits
    ));
    lines.push(format!(
        "wiwi_usage_estimated_requests_total {}",
        totals.usage_estimated
    ));
    lines.push(format!("wiwi_cost_total {:.6}", totals.cost));
    lines.push(format!("wiwi_stream_errors_total {}", totals.stream_errors));
    let window_cache_hits = events
        .iter()
        .filter(|e| e.cache_hit || e.tok_cached > 0)
        .count();
    let rate = if total > 0 {
        (window_cache_hits as f64 / total as f64 * 10000.0).round() / 10000.0
    } else {
        0.0
    };
    lines.push(format!("wiwi_prompt_cache_hit_rate {rate}"));
    for (status, count) in &status_counts {
        lines.push(format!(
            "wiwi_requests_by_status{{status=\"{}\"}} {}",
            escape_label(&status.to_string()),
            count
        ));
    }
    for (provider, count) in &provider_counts {
        lines.push(format!(
            "wiwi_requests_by_provider{{provider=\"{}\"}} {}",
            escape_label(provider),
            count
        ));
    }
    durations.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    ttfts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    tps_values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    for q in [0.5, 0.95, 0.99] {
        if !durations.is_empty() {
            lines.push(format!(
                "wiwi_request_duration_ms{{quantile=\"{}\"}} {:.1}",
                q,
                percentile_sorted(&durations, q)
            ));
        }
        if !ttfts.is_empty() {
            lines.push(format!(
                "wiwi_ttft_ms{{quantile=\"{}\"}} {:.1}",
                q,
                percentile_sorted(&ttfts, q)
            ));
        }
        if !tps_values.is_empty() {
            lines.push(format!(
                "wiwi_tps{{quantile=\"{}\"}} {:.2}",
                q,
                percentile_sorted(&tps_values, q)
            ));
        }
    }
    lines.push(format!(
        "wiwi_tps_sample_ratio {}",
        sample_ratio(tps_values.len() as i64, total as i64)
    ));
    lines.push(format!(
        "wiwi_ttft_sample_ratio {}",
        sample_ratio(ttfts.len() as i64, total as i64)
    ));
    lines.push(format!("# ts {}", wiwi_recovery::wall_clock()));
    lines.join("\n") + "\n"
}
