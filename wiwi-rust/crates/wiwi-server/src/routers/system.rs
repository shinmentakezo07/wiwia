//! Port of `wiwi/server/routers/system.py` — `/health` and the configured
//! Prometheus path (always registered; 404 with an explanation when the
//! exporter is off, AUDIT #349).

use std::sync::atomic::Ordering;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde_json::json;

use crate::app::{json_response, require_admin, SharedState};

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/health", get(health))
        .route("/metrics", get(metrics))
}

async fn health(State(state): State<SharedState>) -> Response {
    let router = &state.router;
    let groups = router.group_names().len();
    let providers = router.provider_names().len();
    let available_groups = router
        .groups_snapshot()
        .iter()
        .filter(|(_, deps)| deps.iter().any(|d| d.available()))
        .count();
    let logs = &state.logs;
    json_response(
        200,
        json!({
            "status": if providers > 0 && available_groups > 0 { "ok" } else { "degraded" },
            "groups": groups,
            "providers": providers,
            "available_groups": available_groups,
            "dropped_request_logs": logs.dropped_request_logs.load(Ordering::Relaxed),
            "failed_request_log_writes": logs.failed_request_log_writes.load(Ordering::Relaxed),
            "dropped_proxy_logs": logs.dropped_proxy_logs.load(Ordering::Relaxed),
            "failed_audit_log_writes": logs.failed_audit_log_writes.load(Ordering::Relaxed),
            "dropped_log_events": logs.dropped_log_events(),
            "spend_charge_failures": state.spend_charge_failures.load(Ordering::Relaxed),
            "spend_flush_failures": 0,
            "realtime_usage_missing": crate::routers::realtime::REALTIME_USAGE_MISSING
                .load(Ordering::Relaxed),
        }),
        &[],
    )
}

async fn metrics(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Err(e) = require_admin(&state, &headers).await {
        return e.into_response();
    }
    if !state.config.read().await.router_settings.prometheus_enabled {
        return Response::builder()
            .status(404)
            .header("content-type", "text/plain; charset=utf-8")
            .body(axum::body::Body::from(
                "Prometheus metrics are disabled. Set router_settings.prometheus_enabled: true \
                 to enable this endpoint.\n",
            ))
            .unwrap_or_else(|_| Response::new(axum::body::Body::empty()));
    }
    let events: Vec<wiwi_logging::events::LogEvent> = state
        .logs
        .sse
        .replay(wiwi_logging::events::LogStream::Request, 0)
        .await
        .into_iter()
        .map(|(_, e)| e)
        .collect();
    let text = crate::metrics::render_metrics(
        &events,
        state.logs.dropped_request_logs.load(Ordering::Relaxed),
        &state.logs.totals.lock().clone(),
        state.logs.failed_request_log_writes.load(Ordering::Relaxed),
        state.logs.dropped_proxy_logs.load(Ordering::Relaxed),
        state.logs.failed_audit_log_writes.load(Ordering::Relaxed),
        state.spend_charge_failures.load(Ordering::Relaxed),
        crate::routers::realtime::REALTIME_USAGE_MISSING.load(Ordering::Relaxed),
    );
    Response::builder()
        .status(200)
        .header("content-type", "text/plain; version=0.0.4")
        .body(axum::body::Body::from(text))
        .unwrap_or_else(|_| Response::new(axum::body::Body::empty()))
}
