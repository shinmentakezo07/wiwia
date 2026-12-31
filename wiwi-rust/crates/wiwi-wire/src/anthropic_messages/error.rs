//! Error rendering for the Anthropic Messages dialect.

use serde_json::{json, Map, Value};

use wiwi_streaming::deltas as dl;

// ---------------------------------------------------------------------------
// error rendering
// ---------------------------------------------------------------------------

/// Port of `_stream_error_type` — Anthropic error type for a mid-stream
/// failure.
///
/// Claude Code's retry/backoff branch keys on this. Reporting every
/// mid-stream failure as `api_error` presented an overloaded or rate-limited
/// upstream as an opaque error the client would not back off from, even
/// though the IR carried the real classification in
/// `StreamError.kind`/`etype` (AUDIT #156).
///
/// The classification itself lives in one place for every dialect
/// (`dl::stream_error_type`); only the spelling differs here, because
/// Anthropic names a timeout `timeout_error` where wiwi's own vocabulary
/// calls it `timeout` (AUDIT #478).
pub fn stream_error_type(d: &dl::StreamError) -> String {
    let etype = dl::stream_error_type(d);
    if let Some(mapped) = anthropic_error_type(&etype) {
        return mapped.to_string();
    }
    // Unknown vendor etype: with an observed status, render it exactly as the
    // sync error_body does (status vocabulary); without one, preserve the
    // vendor's own type rather than flattening it to api_error.
    if let Some(status) = d.status {
        return anthropic_type_by_status(status).to_string();
    }
    etype
}

/// wiwi's / Anthropic's vocabulary -> Anthropic's canonical spelling. Shared
/// by `error_body` and `stream_error_type` so the two surfaces cannot
/// disagree about the same failure.
fn anthropic_error_type(etype: &str) -> Option<&'static str> {
    Some(match etype {
        "authentication_error" => "authentication_error",
        "permission_error" => "permission_error",
        "rate_limit_error" => "rate_limit_error",
        "invalid_request_error" => "invalid_request_error",
        "not_found_error" => "not_found_error",
        "api_error" => "api_error",
        "service_unavailable" => "overloaded_error",
        "overloaded_error" => "overloaded_error",
        // Anthropic's own vocabulary, all of which Claude Code switches on.
        "billing_error" => "billing_error",
        "invalid_tool_use" => "invalid_tool_use",
        "request_too_large" => "request_too_large",
        "timeout_error" => "timeout_error",
        "api_connection_error" => "api_error",
        // wiwi's own vocabulary spells a timeout `timeout`
        // (`providers/base.py` returns `WiwiError(504, "timeout", …)`);
        // Anthropic spells the same failure `timeout_error`.
        "timeout" => "timeout_error",
        "budget_exceeded" => "permission_error",
        "context_window_exceeded" => "invalid_request_error",
        "content_policy_violation" => "invalid_request_error",
        _ => return None,
    })
}

/// Port of `_ANTHROPIC_TYPE_BY_STATUS` — fallback when the etype is one the
/// [`error_body`] table has never seen. Anthropic's own vocabulary is
/// recoverable from the status alone, which is what lets a vendor type wiwi
/// has not enumerated still render as something the client can act on. 529 is
/// Anthropic's overload signal and must NOT collapse into api_error: Claude
/// Code branches on it to back off (AUDIT #476).
fn anthropic_type_by_status(status: i64) -> &'static str {
    match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        // A timeout with no etype of its own — or one this table has never
        // seen — must still reach Claude Code as `timeout_error`. The status
        // is the only signal left, and `api_error` is not a failure the
        // client retries any differently from a broken deployment. The
        // streaming twin already reads 504 as a timeout
        // (`dl::stream_error_type`); this arm must agree (AUDIT #484).
        504 => "timeout_error",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

/// Port of `error_body` — an Anthropic-shaped error body.
///
/// `status` used to be accepted and never read, so the whole rendering
/// decision hung off a static `etype` table. That is what made an upstream
/// 529 unreportable: even once the classifier stopped collapsing it, the
/// encoder had no way to reach `overloaded_error` for an `etype` it did not
/// already know (AUDIT #476).
///
/// Precedence is deliberate: an etype the table recognises WINS over the
/// status, because the table carries wiwi's own vocabulary (`timeout`,
/// `budget_exceeded`, `context_window_exceeded`, …) which has no
/// one-status-one-answer mapping — a `budget_exceeded` arrives as a 402 and
/// must stay `permission_error`. The status arm is the fallback for
/// everything else, so a vendor type we have never seen still renders as the
/// most specific thing the status can tell us rather than a flat `api_error`.
///
/// This mirrors [`stream_error_type`], which classified the same failures
/// correctly on the streaming path — the two surfaces must not disagree
/// about what went wrong.
pub fn error_body(status: i64, etype: &str, message: &str, request_id: &str) -> Map<String, Value> {
    let mapped: &str =
        anthropic_error_type(etype).unwrap_or_else(|| anthropic_type_by_status(status));
    let mut err = Map::new();
    err.insert("type".to_string(), json!(mapped));
    err.insert("message".to_string(), json!(message));
    let mut body = Map::new();
    body.insert("type".to_string(), json!("error"));
    body.insert("error".to_string(), Value::Object(err));
    // The real API always echoes the request id in an error body, and Claude
    // Code surfaces it in bug reports; without it a user-reported failure
    // could not be tied to a wiwi request-log row (AUDIT #156).
    if !request_id.is_empty() {
        body.insert("request_id".to_string(), json!(request_id));
    }
    body
}
