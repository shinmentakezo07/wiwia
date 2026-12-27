//! Port of `wiwi/providers/hermes_oauth.py` — Nous Portal OAuth
//! (device-code login, polling, refresh) and the `hermes:` credential blob.

use serde_json::{Map, Value};

use crate::token_expiry;

pub const PORTAL_BASE: &str = "https://portal.nousresearch.com";
pub const CLIENT_ID: &str = "hermes-cli";
pub const SCOPE: &str = "inference:invoke";
pub const DEVICE_CODE_URL: &str = "https://portal.nousresearch.com/api/oauth/device/code";
pub const TOKEN_URL: &str = "https://portal.nousresearch.com/api/oauth/token";
pub const GRANT_TYPE_DEVICE_CODE: &str = "urn:ietf:params:oauth:grant-type:device_code";
pub const REFRESH_LEAD_S: i64 = 120;
const TIMEOUT_S: f64 = 30.0;
const TERMINAL_CODES: &[&str] = &["invalid_grant", "invalid_token", "refresh_token_reused"];

/// Port of `HermesAuthError`.
#[derive(Debug, Clone)]
pub struct HermesAuthError {
    pub message: String,
    pub code: Option<String>,
    pub relogin_required: bool,
}

impl HermesAuthError {
    pub fn new(message: impl Into<String>) -> Self {
        HermesAuthError {
            message: message.into(),
            code: None,
            relogin_required: false,
        }
    }

    pub fn with_code(
        message: impl Into<String>,
        code: Option<String>,
        relogin_required: bool,
    ) -> Self {
        HermesAuthError {
            message: message.into(),
            code,
            relogin_required,
        }
    }
}

impl std::fmt::Display for HermesAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for HermesAuthError {}

fn client() -> Result<reqwest::Client, HermesAuthError> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs_f64(TIMEOUT_S))
        .build()
        .map_err(|e| HermesAuthError::new(e.to_string()))
}

/// Start a device-code authorization. Returns the raw device-code payload.
pub async fn request_device_code(
    client_id: Option<&str>,
    scope: Option<&str>,
) -> Result<Map<String, Value>, HermesAuthError> {
    let client_id = client_id.unwrap_or(CLIENT_ID);
    let scope = scope.unwrap_or(SCOPE);
    let resp = client()?
        .post(DEVICE_CODE_URL)
        .header("Accept", "application/json")
        .form(&[("client_id", client_id), ("scope", scope)])
        .send()
        .await
        .map_err(|e| HermesAuthError::new(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(HermesAuthError::new(format!(
            "device code request failed: HTTP {}",
            resp.status().as_u16()
        )));
    }
    let data: Map<String, Value> = resp
        .json()
        .await
        .map_err(|e| HermesAuthError::new(e.to_string()))?;
    for field in [
        "device_code",
        "user_code",
        "verification_uri",
        "verification_uri_complete",
        "expires_in",
        "interval",
    ] {
        if !data.contains_key(field) {
            return Err(HermesAuthError::new(format!(
                "device code response missing '{field}'"
            )));
        }
    }
    Ok(data)
}

/// Poll the token endpoint until the user approves or the code expires.
/// `single_poll` makes exactly one request and returns None on
/// `authorization_pending`, `slow_down` and transient 408/429/5xx responses.
pub async fn poll_token(
    device_code: &str,
    client_id: Option<&str>,
    poll_interval: i64,
    expires_in: i64,
    single_poll: bool,
) -> Result<Option<Map<String, Value>>, HermesAuthError> {
    poll_token_at(
        TOKEN_URL,
        device_code,
        client_id,
        poll_interval,
        expires_in,
        single_poll,
    )
    .await
}

async fn poll_token_at(
    token_url: &str,
    device_code: &str,
    client_id: Option<&str>,
    poll_interval: i64,
    expires_in: i64,
    single_poll: bool,
) -> Result<Option<Map<String, Value>>, HermesAuthError> {
    let client_id = client_id.unwrap_or(CLIENT_ID);
    let mut interval = poll_interval.clamp(1, 5);
    let http = client()?;
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(expires_in.max(1) as u64);
    loop {
        if !single_poll && std::time::Instant::now() >= deadline {
            break;
        }
        let resp = http
            .post(token_url)
            .header("Accept", "application/json")
            .form(&[
                ("grant_type", GRANT_TYPE_DEVICE_CODE),
                ("client_id", client_id),
                ("device_code", device_code),
            ])
            .send()
            .await
            .map_err(|e| HermesAuthError::new(e.to_string()))?;
        let status = resp.status().as_u16();
        if status == 200 {
            let payload: Map<String, Value> = resp
                .json()
                .await
                .map_err(|e| HermesAuthError::new(e.to_string()))?;
            if !payload.contains_key("access_token") {
                return Err(HermesAuthError::new("token response missing access_token"));
            }
            return Ok(Some(payload));
        }
        let err: Map<String, Value> = resp.json().await.unwrap_or_default();
        let code = err.get("error").map(value_str).unwrap_or_default();
        if code == "authorization_pending" {
            if single_poll {
                return Ok(None);
            }
            tokio::time::sleep(std::time::Duration::from_secs(interval as u64)).await;
            continue;
        }
        if code == "slow_down" {
            if single_poll {
                return Ok(None);
            }
            interval = (interval + 1).min(30);
            tokio::time::sleep(std::time::Duration::from_secs(interval as u64)).await;
            continue;
        }
        if status >= 500 || status == 408 || status == 429 {
            if single_poll {
                return Ok(None);
            }
            tokio::time::sleep(std::time::Duration::from_secs((interval * 2).min(30) as u64)).await;
            continue;
        }
        let desc = err
            .get("error_description")
            .map(value_str)
            .unwrap_or_default();
        let detail = if !desc.is_empty() {
            desc
        } else if !code.is_empty() {
            code.clone()
        } else {
            "authentication failed".to_string()
        };
        return Err(HermesAuthError::with_code(
            format!("Nous Portal rejected the device code: {detail}"),
            Some(if code.is_empty() {
                "access_denied".to_string()
            } else {
                code
            }),
            false,
        ));
    }
    Err(HermesAuthError::with_code(
        "Timed out waiting for device-code approval.",
        Some("expired".to_string()),
        false,
    ))
}

/// Exchange a refresh token for a new access token. Nous sends the refresh
/// token in the `x-nous-refresh-token` header.
pub async fn refresh_access_token(
    refresh_token: &str,
    client_id: Option<&str>,
) -> Result<Map<String, Value>, HermesAuthError> {
    let client_id = client_id.unwrap_or(CLIENT_ID);
    let resp = client()?
        .post(TOKEN_URL)
        .header("Accept", "application/json")
        .header("x-nous-refresh-token", refresh_token)
        .form(&[("grant_type", "refresh_token"), ("client_id", client_id)])
        .send()
        .await
        .map_err(|e| HermesAuthError::new(e.to_string()))?;
    let status = resp.status().as_u16();
    if status == 200 {
        let payload: Map<String, Value> = resp
            .json()
            .await
            .map_err(|e| HermesAuthError::new(e.to_string()))?;
        if !payload.contains_key("access_token") {
            return Err(HermesAuthError::with_code(
                "refresh response missing access_token",
                Some("invalid_token".to_string()),
                true,
            ));
        }
        return Ok(payload);
    }
    if status >= 500 {
        return Err(HermesAuthError::with_code(
            format!("Nous Portal is temporarily unavailable (HTTP {status})."),
            Some("temporarily_unavailable".to_string()),
            false,
        ));
    }
    let err: Map<String, Value> = resp.json().await.unwrap_or_default();
    let mut code = err.get("error").map(value_str).filter(|c| !c.is_empty());
    if code.is_none() && (status == 401 || status == 403) {
        code = Some("invalid_grant".to_string());
    }
    let desc = err
        .get("error_description")
        .map(value_str)
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "refresh token exchange failed".to_string());
    let relogin = code
        .as_ref()
        .map(|c| TERMINAL_CODES.contains(&c.as_str()))
        .unwrap_or(false);
    Err(HermesAuthError::with_code(
        format!("Nous Portal token refresh failed: {desc}"),
        code,
        relogin,
    ))
}

fn value_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// True when the token is expired, expiring within `lead` seconds, or has an
/// unknown expiry.
pub fn expires_within_lead(expires_at: Option<f64>, now: f64, lead: i64) -> bool {
    match expires_at {
        Some(e) => e - now <= lead as f64,
        None => true,
    }
}

/// Port of `compute_expires_at`.
pub fn compute_expires_at(expires_in: &Value, now_f: Option<f64>) -> f64 {
    token_expiry::compute_expires_at(
        expires_in,
        now_f,
        Some(2.0 * REFRESH_LEAD_S as f64),
        REFRESH_LEAD_S as f64,
    )
}

pub const OAUTH_PREFIX: &str = "hermes:";
pub const HERMES_PLACEHOLDER_SECRET: &str = "hermes:pending";

/// True when the secret is the un-bootstrapped placeholder.
pub fn is_placeholder(secret: &str) -> bool {
    secret == HERMES_PLACEHOLDER_SECRET
}

/// Serialize one Nous account's credential into a `hermes:` pool-key blob.
pub fn encode_credential(
    access_token: &str,
    refresh_token: Option<&str>,
    expires_at: Option<f64>,
    label: Option<&str>,
) -> String {
    let mut blob = Map::new();
    blob.insert(
        "access_token".to_string(),
        Value::String(access_token.to_string()),
    );
    blob.insert(
        "refresh_token".to_string(),
        refresh_token
            .map(|r| Value::String(r.to_string()))
            .unwrap_or(Value::Null),
    );
    blob.insert(
        "expires_at".to_string(),
        expires_at
            .and_then(|e| serde_json::Number::from_f64(e).map(Value::Number))
            .unwrap_or(Value::Null),
    );
    if let Some(label) = label.filter(|l| !l.is_empty()) {
        blob.insert("label".to_string(), Value::String(label.to_string()));
    }
    format!(
        "{OAUTH_PREFIX}{}",
        serde_json::to_string(&Value::Object(blob)).unwrap_or_default()
    )
}

/// Parse a `hermes:` pool-key secret into its credential dict. None for a
/// bare `hermes:<token>`.
pub fn decode_credential(secret: &str) -> Option<Map<String, Value>> {
    let body = secret.strip_prefix(OAUTH_PREFIX)?;
    if !body.starts_with('{') {
        return None;
    }
    let parsed: Value = serde_json::from_str(body).ok()?;
    let obj = parsed.as_object()?;
    obj.get("access_token").and_then(Value::as_str)?;
    Some(obj.clone())
}

/// The inference bearer carried by a `hermes:` pool-key secret.
pub fn credential_bearer(secret: &str) -> String {
    if let Some(cred) = decode_credential(secret) {
        return cred
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
    }
    match secret.strip_prefix(OAUTH_PREFIX) {
        Some(rest) => rest.to_string(),
        None => secret.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn credential_blob_round_trips() {
        let secret = encode_credential("at", Some("rt"), Some(100.0), Some("acct"));
        let cred = decode_credential(&secret).unwrap();
        assert_eq!(cred["access_token"], json!("at"));
        assert_eq!(cred["refresh_token"], json!("rt"));
        assert_eq!(cred["label"], json!("acct"));
        assert_eq!(credential_bearer(&secret), "at");
    }

    #[test]
    fn bare_token_falls_through_to_the_raw_value() {
        assert!(decode_credential("hermes:pending").is_none());
        assert_eq!(credential_bearer("hermes:pending"), "pending");
        assert_eq!(credential_bearer("hermes:abc"), "abc");
        assert_eq!(credential_bearer("plain-key"), "plain-key");
    }

    #[test]
    fn placeholder_is_recognised() {
        assert!(is_placeholder(HERMES_PLACEHOLDER_SECRET));
        assert!(!is_placeholder("hermes:abc"));
    }

    #[test]
    fn expiry_lead_rules() {
        assert!(expires_within_lead(None, 100.0, 120));
        assert!(expires_within_lead(Some(150.0), 100.0, 120));
        assert!(!expires_within_lead(Some(1000.0), 100.0, 120));
        // A missing expires_in falls forward, never into the past (AUDIT #425).
        assert_eq!(compute_expires_at(&json!(null), Some(100.0)), 340.0);
        assert_eq!(compute_expires_at(&json!(3600), Some(100.0)), 3700.0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn single_poll_returns_none_immediately_on_slow_down_and_503() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for body in [
            r#"{"error":"slow_down"}"#.to_string(),
            r#"{"error":"server_error"}"#.to_string(),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let b = body.clone();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    b.len(),
                    b
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            });
            let url = format!("http://{addr}/token");
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                poll_token_at(&url, "dc", None, 5, 600, true),
            )
            .await
            .expect("single_poll must not sleep on slow_down/5xx")
            .unwrap();
            assert!(out.is_none(), "body {body}");
            srv.await.unwrap();
        }
    }
}
