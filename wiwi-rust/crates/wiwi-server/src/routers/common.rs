//! Shared helpers for the HTTP routers: admin-dialect error rendering and
//! admin audit records.

use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

use crate::app::SharedState;
use crate::errors::APIError;

/// Render an admin-surface `APIError` (the `/admin` routes use the Chat
/// dialect's error body).
pub(super) fn err(status: u16, etype: &str, msg: impl Into<String>) -> Response {
    APIError::new(status, etype, msg, wiwi_context::Surface::Chat).into_response()
}

/// Record an admin audit entry without a separate extra map.
pub(super) async fn audit(
    state: &SharedState,
    actor: &str,
    action: &str,
    target: &str,
    diff: Value,
) {
    crate::observability::audit_admin(state, actor, action, target, diff, Map::new()).await;
}

/// Record an admin audit entry with an extra map.
pub(super) async fn audit_extra(
    state: &SharedState,
    actor: &str,
    action: &str,
    target: &str,
    diff: Value,
    extra: Map<String, Value>,
) {
    crate::observability::audit_admin(state, actor, action, target, diff, extra).await;
}

pub(super) fn extra_map(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}
