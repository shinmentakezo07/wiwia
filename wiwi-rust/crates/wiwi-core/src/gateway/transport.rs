//! reqwest error mapping, header/decode helpers, and retry classification.

use super::*;

pub(crate) fn tool_schemas(ctx: &RequestContext) -> HashMap<String, Map<String, Value>> {
    ctx.ir_req
        .tools
        .iter()
        .filter(|t| t.builtin.is_none())
        .map(|t| (t.name.clone(), t.parameters_json_schema.clone()))
        .collect()
}

pub(crate) fn failover_mode_of(router: &Router) -> FailoverMode {
    match router.settings.failover_mode {
        wiwi_config::models::FailoverMode::AnyError => FailoverMode::AnyError,
        wiwi_config::models::FailoverMode::Standard => FailoverMode::Standard,
    }
}

/// httpx exception class name approximation for a `reqwest::Error`, so
/// `AttemptRecord.status` matches Python's `type(e).__name__` (`ConnectTimeout`,
/// `ReadTimeout`, `ConnectError`, `ReadError`).
pub(crate) fn transport_exc_name(e: &reqwest::Error, during_body: bool) -> &'static str {
    if e.is_timeout() {
        if !during_body && e.is_connect() {
            "ConnectTimeout"
        } else {
            "ReadTimeout"
        }
    } else if e.is_connect() && !during_body {
        "ConnectError"
    } else {
        "ReadError"
    }
}

pub(crate) fn transport_error(e: &reqwest::Error) -> WiwiError {
    if e.is_timeout() {
        WiwiError::retryable(504, "timeout", transport_message(e))
    } else {
        WiwiError::retryable(502, "api_connection_error", transport_message(e))
    }
}

pub(crate) fn resp_retry_after(resp: &reqwest::Response) -> Option<f64> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_retry_after(Some(v)))
}

pub(crate) fn to_header_map(headers: &HashMap<String, String>) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        let name = match HeaderName::from_bytes(k.as_bytes()) {
            Ok(n) => n,
            Err(_) => continue,
        };
        let value = match HeaderValue::from_str(v) {
            Ok(v) => v,
            Err(_) => continue,
        };
        map.insert(name, value);
    }
    map
}

/// Port of `_decode_response_guarded`.
pub(crate) fn decode_guarded(
    adapter: &mut dyn ProviderAdapter,
    status: u16,
    body: &[u8],
    provider_name: &str,
) -> Result<ir::AssistantTurn, WiwiError> {
    let undecodable = |exc: &str| {
        WiwiError::retryable(
            502,
            "api_error",
            format!("upstream {provider_name} returned an undecodable 200 response: {exc}"),
        )
    };
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        // orjson raises JSONDecodeError on non-JSON bodies; adapters then
        // raise AttributeError when `.get` is called on a non-dict JSON value.
        Err(_) => return Err(undecodable("JSONDecodeError")),
    };
    if !parsed.is_object() {
        return Err(undecodable("AttributeError"));
    }
    Ok(adapter.decode_response(status, body))
}

/// Python `_put_frame` for non-terminal deltas: `put_nowait`, falling back to
/// a bounded 5s put before dropping content (never dropping on transient full).
pub(crate) async fn put_content_frame(q: &mpsc::Sender<dl::IRStreamDelta>, d: dl::IRStreamDelta) {
    if let Err(mpsc::error::TrySendError::Full(d)) = q.try_send(d) {
        let _ = tokio::time::timeout(Duration::from_secs(5), q.send(d)).await;
    }
}

pub(crate) async fn sleep_opt(seconds: Option<f64>) {
    match seconds {
        Some(s) if s > 0.0 => tokio::time::sleep(Duration::from_secs_f64(s)).await,
        Some(_) => tokio::task::yield_now().await,
        None => futures::future::pending::<()>().await,
    }
}

/// Port of `_retry_failure_error` (shared by the non-streaming arms).
#[allow(dead_code)]
pub(crate) fn retry_failure_error(
    status: u16,
    body: &str,
    retry_after: Option<f64>,
    dep: &Deployment,
) -> WiwiError {
    let mut err = error_from_provider_status(status, body, &dep.provider.name);
    if retry_after.is_some() {
        err.retry_after = retry_after;
    }
    err
}
