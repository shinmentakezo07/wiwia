//! Port of `wiwi/providers/cline_oauth.py` — the offline-decode half of
//! Cline's WorkOS-backed OAuth: building the login URL and exchanging a
//! pasted/redirected auth code for tokens.
//!
//! Cline's auth code embeds a base64-encoded JSON blob
//! (`accessToken`/`refreshToken`/`email`/`expiresAt`) followed by a binary
//! signature, so "exchanging" the code is a pure offline decode — no
//! network call. See the Python module's docstring for the full rationale;
//! this file keeps the same two failure modes: a non-decodable blob, and a
//! Google-OAuth code truncated by the signature eating the closing quote of
//! `accessToken` (and everything after it).

use std::sync::LazyLock;

use regex::bytes::Regex;
use serde_json::{Map, Value};

use crate::token_expiry;

pub const CLINE_API_BASE: &str = "https://api.cline.bot/api/v1";

/// Refresh lead window (seconds): Cline refresh tokens rotate on every use,
/// so a refresh is only attempted inside this window before expiry.
pub const REFRESH_LEAD_S: i64 = 5 * 60;

/// Login entry point: a browser redirect to Cline's hosted login that
/// returns to `callback_url` with the token blob in `?code=`.
pub fn build_auth_url(callback_url: &str) -> String {
    let q = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("callback_url", callback_url)
        .append_pair("redirect_uri", callback_url)
        .append_pair("client_type", "extension")
        .finish();
    format!("{CLINE_API_BASE}/auth/authorize?{q}")
}

/// Pull the base64 token blob out of whatever the caller handed in: a bare
/// blob, a URL-encoded blob (what a browser address bar shows for `?code=`),
/// or a full callback URL containing `?code=...`.
fn extract_code(raw: &str) -> String {
    let stripped = raw.trim();
    let mut candidate = stripped.to_string();
    if stripped.contains('?') || stripped.contains('#') {
        if let Some(q_idx) = stripped.find('?') {
            let query = &stripped[q_idx + 1..];
            let query = query.split('#').next().unwrap_or(query);
            for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
                if k == "code" {
                    candidate = v.into_owned();
                    break;
                }
            }
        }
    }
    if candidate.contains('%') {
        if let Ok(decoded) = percent_decode(&candidate) {
            candidate = decoded;
        }
    }
    candidate
}

fn percent_decode(s: &str) -> Result<String, std::str::Utf8Error> {
    let bytes = percent_encoding::percent_decode_str(s).collect::<Vec<u8>>();
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Decode base64 (standard or URL-safe alphabet), tolerant of missing
/// padding and of a trailing signature that makes the length `1 mod 4`
/// (invalid for any base64 alphabet — Cline's signature produces this, so
/// trailing characters are dropped until the length is valid).
fn b64_decode(raw: &str) -> Result<Vec<u8>, String> {
    use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
    use base64::engine::DecodePaddingMode;

    let mut candidate = raw.trim().to_string();
    while candidate.len() % 4 == 1 {
        if candidate.pop().is_none() {
            break;
        }
    }
    let pad = candidate.len() % 4;
    if pad != 0 {
        candidate.push_str(&"=".repeat(4 - pad));
    }
    if !candidate.is_ascii() {
        return Err("not a base64 token blob".to_string());
    }

    let config = GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical)
        .with_decode_allow_trailing_bits(true);
    let engine = GeneralPurpose::new(&base64::alphabet::STANDARD, config);
    for url_safe in [false, true] {
        let mut filtered = Vec::with_capacity(candidate.len());
        for b in candidate.bytes() {
            let b = if url_safe {
                match b {
                    b'-' => b'+',
                    b'_' => b'/',
                    other => other,
                }
            } else {
                b
            };
            if b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=' {
                filtered.push(b);
            }
        }
        if let Some(out) = decode_binascii_relaxed(&engine, &filtered) {
            return Ok(out);
        }
    }
    Err("not a base64 token blob".to_string())
}

/// Equivalent of non-strict `binascii.a2b_base64` on translated alphabet:
/// decode complete quanta, stop once a padded quantum closes, and reject an
/// unfinished unpadded tail (CPython ignores trailing characters after `=`).
fn decode_binascii_relaxed(
    engine: &base64::engine::general_purpose::GeneralPurpose,
    filtered: &[u8],
) -> Option<Vec<u8>> {
    use base64::Engine;
    let mut out = Vec::with_capacity(filtered.len() / 4 * 3);
    let mut pos = 0;
    while pos + 4 <= filtered.len() {
        let quad = &filtered[pos..pos + 4];
        if quad == b"====" {
            return Some(out);
        }
        if quad.contains(&b'=') {
            return engine.decode(quad).ok().map(|mut tail| {
                out.append(&mut tail);
                out
            });
        }
        out.extend(engine.decode(quad).ok()?);
        pos += 4;
    }
    if pos == filtered.len() || filtered[pos..].iter().all(|&b| b == b'=') {
        Some(out)
    } else {
        None
    }
}

static FIELD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?s)"(accessToken|refreshToken|email|expiresAt|firstName|lastName|name)"\s*:\s*"((?:[^"\\]|\\.)*)""#,
    )
    .unwrap()
});
static EXPIRES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""expiresAt"\s*:\s*"([0-9T:\.\-]+Z)"#).unwrap());
static TRUNCATED_ACCESS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)"accessToken"\s*:\s*"(.+)$"#).unwrap());

/// Decode the payload (middle segment) of a JWT without verifying. Empty map
/// when the token isn't a well-formed JWT.
fn jwt_claims(token: &str) -> Map<String, Value> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() < 2 {
        return Map::new();
    }
    use base64::Engine;
    let mut payload = parts[1].to_string();
    let pad = payload.len() % 4;
    if pad != 0 {
        payload.push_str(&"=".repeat(4 - pad));
    }
    let Ok(decoded) = base64::engine::general_purpose::URL_SAFE.decode(&payload) else {
        return Map::new();
    };
    match serde_json::from_slice::<Value>(&decoded) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// Extract token fields from decoded Cline code bytes. Tries a clean JSON
/// parse first, then falls back to field-by-field regex extraction when a
/// trailing signature corrupts the JSON boundary — including the truncated
/// case where the signature eats the closing quote of `accessToken` and
/// everything after it (refreshToken/email/expiresAt are then derived from
/// the access token's own JWT claims).
fn extract_fields(decoded: &[u8]) -> Map<String, Value> {
    if let Some(last_brace) = decoded.iter().rposition(|&b| b == b'}') {
        if let Ok(Value::Object(data)) = serde_json::from_slice::<Value>(&decoded[..=last_brace]) {
            if data
                .get("accessToken")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                return data;
            }
        }
    }

    let mut fields: Map<String, Value> = Map::new();
    for cap in FIELD_RE.captures_iter(decoded) {
        let key = String::from_utf8_lossy(&cap[1]).into_owned();
        let val = String::from_utf8_lossy(&cap[2]).into_owned();
        fields.insert(key, Value::String(val));
    }

    if !fields.contains_key("accessToken") {
        if let Some(cap) = TRUNCATED_ACCESS_RE.captures(decoded) {
            let access = String::from_utf8_lossy(&cap[1])
                .trim_end_matches('"')
                .to_string();
            if !access.is_empty() {
                let claims = jwt_claims(&access);
                fields.insert("accessToken".to_string(), Value::String(access));
                if !fields.contains_key("email") {
                    if let Some(email) = claims.get("email").and_then(Value::as_str) {
                        fields.insert("email".to_string(), Value::String(email.to_string()));
                    }
                }
                if !fields.contains_key("expiresAt") {
                    if let Some(exp) = claims.get("exp").and_then(Value::as_f64) {
                        let dt =
                            chrono::DateTime::from_timestamp(exp as i64, 0).unwrap_or_default();
                        fields.insert(
                            "expiresAt".to_string(),
                            Value::String(dt.format("%Y-%m-%dT%H:%M:%S.000Z").to_string()),
                        );
                    }
                }
            }
        }
    }

    // expiresAt is the field nearest the corruption; its closing quote is
    // frequently clobbered. Try the looser pattern and repair a 5-digit year
    // (22026) -> 4-digit (2026) left by the stray signature byte.
    if !fields.contains_key("expiresAt") {
        if let Some(cap) = EXPIRES_RE.captures(decoded) {
            let mut val = String::from_utf8_lossy(&cap[1]).into_owned();
            if val.len() > 24 && val.starts_with('2') && val.as_bytes().get(1) == Some(&b'2') {
                val = val[1..].to_string();
            }
            fields.insert("expiresAt".to_string(), Value::String(val));
        }
    }

    fields
}

/// Tokens extracted from a Cline auth code.
#[derive(Debug, Clone)]
pub struct ClineTokens {
    pub access_token: String,
    /// `None` when the code was truncated (Google OAuth) — the record this
    /// feeds must NOT overwrite a previously stored refresh_token with this.
    pub refresh_token: Option<String>,
    pub expires_at: Option<String>,
    pub email: Option<String>,
}

/// Exchange a pasted/redirected Cline auth code for tokens (offline).
///
/// Accepts a bare base64 blob, a URL-encoded blob, or a full callback URL
/// with `?code=...`. Returns `Err` when the code isn't decodable or is
/// missing `accessToken`.
pub fn exchange_code(code: &str) -> Result<ClineTokens, String> {
    let raw = extract_code(code);
    let decoded = b64_decode(&raw).map_err(|_| "code is not a base64 token blob".to_string())?;
    let data = extract_fields(&decoded);
    let access = data
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "code payload missing accessToken".to_string())?
        .to_string();
    let refresh = data
        .get("refreshToken")
        .and_then(Value::as_str)
        .map(str::to_string);
    let expires_at = data
        .get("expiresAt")
        .and_then(Value::as_str)
        .map(str::to_string);
    let email = data
        .get("email")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(ClineTokens {
        access_token: access,
        refresh_token: refresh,
        expires_at,
        email,
    })
}

/// Claims of a pool key's JWT, for accounts provisioned by credential paste.
/// Empty map when the secret is not a decodable JWT; never panics.
pub fn jwt_credential_claims(access_token: &str) -> Map<String, Value> {
    jwt_claims(access_token)
}

/// Unrecoverable Cline refresh error codes: the grant is permanently dead,
/// a human must re-login. Port of `_UNRECOVERABLE_CODES`.
const UNRECOVERABLE_CODES: &[&str] = &["invalid_grant", "invalid_request"];

/// Outcome of a refresh attempt against Cline's `/auth/refresh` endpoint.
/// Port of `refresh_token`'s three-way return (dict / unrecoverable-dict /
/// None), made explicit as an enum since Rust has no dynamic dict return.
#[derive(Debug, Clone)]
pub enum RefreshOutcome {
    /// Rotated successfully.
    Ok {
        access_token: String,
        refresh_token: String,
        /// Present only when Cline's response included a parseable `expiresAt`.
        expires_in: Option<i64>,
        expires_at: Option<String>,
    },
    /// The refresh grant is permanently dead (`invalid_grant` /
    /// `invalid_request`); stop retrying, a human must re-login.
    Unrecoverable { code: String },
    /// Transient failure (network, 5xx, malformed body) — retry later.
    Transient,
}

fn cline_http_client() -> Result<reqwest::Client, ()> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|_| ())
}

/// Extract Cline's error `code` field from a non-200 response body.
/// Port of `_extract_error_code` — tolerant of a non-JSON or shapeless body.
fn extract_error_code(body_text: &str) -> Option<String> {
    // Python `_extract_error_code` (cline_oauth.py:303-311):
    // `err = data.get("error")`; if dict `err = err.get("code") or err.get("type")`;
    // return `str(err)` only when final `err` is a string (top-level `"code"` ignored).
    let data: Value = serde_json::from_str(body_text).ok()?;
    let obj = data.as_object()?;
    let mut err = obj.get("error")?.clone();
    if let Value::Object(err_obj) = &err {
        let code = err_obj.get("code").cloned().unwrap_or(Value::Null);
        let is_truthy = match &code {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64() != Some(0.0),
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
        };
        err = if is_truthy {
            code
        } else {
            err_obj.get("type").cloned().unwrap_or(Value::Null)
        };
    }
    err.as_str().map(str::to_string)
}

/// POST the refresh token to Cline's refresh endpoint.
///
/// Port of `wiwi.providers.cline_oauth.refresh_token`. Returns `Ok` with the
/// rotated tokens on success, `Unrecoverable` when the grant is permanently
/// dead (re-login required), or `Transient` on a network/parse error or any
/// other non-200 (retry later via the circuit breaker).
pub async fn refresh_token(refresh_token_value: &str) -> RefreshOutcome {
    let Ok(client) = cline_http_client() else {
        return RefreshOutcome::Transient;
    };
    let resp = client
        .post(format!("{CLINE_API_BASE}/auth/refresh"))
        .json(&serde_json::json!({
            "refreshToken": refresh_token_value,
            "grantType": "refresh_token",
            "clientType": "extension",
        }))
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(_) => return RefreshOutcome::Transient,
    };
    let status = resp.status().as_u16();
    if status != 200 {
        let body_text = resp.text().await.unwrap_or_default();
        if let Some(code) = extract_error_code(&body_text) {
            if UNRECOVERABLE_CODES.contains(&code.as_str()) {
                return RefreshOutcome::Unrecoverable { code };
            }
        }
        return RefreshOutcome::Transient;
    }
    let payload: Value = match resp.json().await {
        Ok(p) => p,
        Err(_) => return RefreshOutcome::Transient,
    };
    let data = payload
        .get("data")
        .filter(|d| d.is_object())
        .unwrap_or(&payload);
    let Some(access) = data
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return RefreshOutcome::Transient;
    };
    let refresh = data
        .get("refreshToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(refresh_token_value)
        .to_string();
    let mut expires_in = None;
    let mut expires_at = None;
    if let Some(exp_str) = data.get("expiresAt").and_then(Value::as_str) {
        if let Some(epoch) = parse_expires_at(Some(exp_str)) {
            let now = wiwi_recovery::wall_clock();
            let secs = (epoch - now) as i64;
            expires_in = Some(secs.max(1));
            expires_at = Some(exp_str.to_string());
        }
    }
    RefreshOutcome::Ok {
        access_token: access.to_string(),
        refresh_token: refresh,
        expires_in,
        expires_at,
    }
}

/// Stable, non-reversible id of the access token an OAuth record issued —
/// used to tell which pool keys a rotation may overwrite (see the Python
/// docstring for the full ownership rationale).
pub fn access_fingerprint(access_token: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(access_token.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// True when the access token is inside the refresh lead window.
pub fn expires_within_lead(expires_at_epoch: f64, now: Option<f64>) -> bool {
    let current = now.unwrap_or_else(wiwi_recovery::wall_clock);
    expires_at_epoch - current <= REFRESH_LEAD_S as f64
}

/// ISO-8601 Cline `expiresAt` -> epoch seconds; `None` when absent/unparseable.
pub fn parse_expires_at(expires_at: Option<&str>) -> Option<f64> {
    let expires_at = expires_at?;
    if expires_at.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(expires_at) {
        return Some(dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) / 1e9);
    }
    // Python `datetime.fromisoformat` also accepts space-separated dates and
    // offsets without a colon (`+0000`) plus fractional seconds; naive values
    // are treated as UTC (deployment containers run UTC).
    let s = expires_at;
    let b = s.as_bytes();
    if b.len() > 5 {
        let tz = &b[b.len() - 5..];
        if (tz[0] == b'+' || tz[0] == b'-')
            && tz[3] != b':'
            && tz[1..].iter().all(|c| c.is_ascii_digit())
            && s.len() >= 10
        {
            let mut norm = String::with_capacity(s.len() + 1);
            norm.push_str(&s[..s.len() - 2]);
            norm.push(':');
            norm.push_str(&s[s.len() - 2..]);
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&norm) {
                return Some(dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) / 1e9);
            }
        }
    }
    for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            let dt = naive.and_utc();
            return Some(dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) / 1e9);
        }
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%.f%z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
    ] {
        if let Ok(dt) = chrono::DateTime::parse_from_str(s, fmt) {
            return Some(dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) / 1e9);
        }
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        if let Some(naive) = date.and_hms_opt(0, 0, 0) {
            let dt = naive.and_utc();
            return Some(dt.timestamp() as f64);
        }
    }
    None
}

/// Absolute ISO-8601 `expires_at` for an access token, resolving a missing
/// `expires_in` to a forward window strictly beyond `REFRESH_LEAD_S`
/// (mirrors `wiwi.providers.cline_oauth.resolve_expires_at` — see its
/// docstring for why a missing value must never be left stale).
pub fn resolve_expires_at(expires_in: &Value, now: Option<f64>) -> String {
    let epoch = token_expiry::compute_expires_at(expires_in, now, None, REFRESH_LEAD_S as f64);
    let dt = chrono::DateTime::from_timestamp(epoch as i64, 0).unwrap_or_default();
    dt.format("%Y-%m-%dT%H:%M:%S.000Z").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    fn encode_blob(json: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(json.as_bytes())
    }

    #[test]
    fn exchanges_a_clean_code() {
        let blob = encode_blob(
            r#"{"accessToken":"at1","refreshToken":"rt1","email":"a@b.com","expiresAt":"2026-01-01T00:00:00.000Z"}"#,
        );
        let tokens = exchange_code(&blob).unwrap();
        assert_eq!(tokens.access_token, "at1");
        assert_eq!(tokens.refresh_token, Some("rt1".to_string()));
        assert_eq!(tokens.email, Some("a@b.com".to_string()));
    }

    #[test]
    fn exchanges_a_url_wrapped_code() {
        let blob = encode_blob(r#"{"accessToken":"at2","refreshToken":"rt2"}"#);
        let url = format!("https://app.cline.bot/callback?code={blob}&state=xyz");
        let tokens = exchange_code(&url).unwrap();
        assert_eq!(tokens.access_token, "at2");
    }

    #[test]
    fn rejects_non_base64() {
        assert!(exchange_code("not-base64!!").is_err());
    }

    #[test]
    fn rejects_missing_access_token() {
        let blob = encode_blob(r#"{"refreshToken":"rt1"}"#);
        assert!(exchange_code(&blob).is_err());
    }

    #[test]
    fn fingerprint_is_stable_sha256() {
        let fp1 = access_fingerprint("token-a");
        let fp2 = access_fingerprint("token-a");
        let fp3 = access_fingerprint("token-b");
        assert_eq!(fp1, fp2);
        assert_ne!(fp1, fp3);
        assert_eq!(fp1.len(), 64);
    }

    #[test]
    fn resolves_missing_expiry_forward() {
        let s = resolve_expires_at(&Value::Null, Some(100.0));
        assert!(s.ends_with(".000Z"));
    }

    #[test]
    fn extract_error_code_matches_python_nested_rules() {
        assert_eq!(
            extract_error_code(r#"{"error": "invalid_grant"}"#).as_deref(),
            Some("invalid_grant")
        );
        assert_eq!(
            extract_error_code(r#"{"error": {"code": "invalid_client", "type": "x"}}"#).as_deref(),
            Some("invalid_client")
        );
        assert_eq!(
            extract_error_code(r#"{"error": {"code": "", "type": "invalid_request_error"}}"#)
                .as_deref(),
            Some("invalid_request_error")
        );
        assert_eq!(
            extract_error_code(r#"{"error": {"code": 123, "type": "x"}}"#),
            None
        );
        assert_eq!(extract_error_code(r#"{"code": "invalid_grant"}"#), None);
        assert_eq!(extract_error_code("not json"), None);
    }

    #[test]
    fn b64_decode_matches_python_non_strict_alphabets_and_padding() {
        let blob = "eyJhY2Nlc3NUb2tlbiI6ImF0MSIsInJlZnJlc2hUb2tlbiI6InJ0MSJ9";
        let wrapped = format!("{} \n{}\n{}", &blob[..10], &blob[10..20], &blob[20..]);
        assert_eq!(
            b64_decode(&wrapped).unwrap(),
            br#"{"accessToken":"at1","refreshToken":"rt1"}"#.to_vec()
        );
        // Standard pass strips '-' and '_' as non-alphabet chars before decode.
        assert_eq!(b64_decode("ab-_cd==").unwrap(), vec![0x69, 0xb7, 0x1d]);
        assert_eq!(b64_decode("YR==").unwrap(), b"a".to_vec());
        assert_eq!(b64_decode("YQ").unwrap(), b"a".to_vec());
        assert_eq!(b64_decode("a").unwrap(), b"".to_vec());
    }

    #[test]
    fn parse_expires_at_accepts_python_fromisoformat_forms() {
        let rfc = parse_expires_at(Some("2026-01-01T00:00:00.000Z")).unwrap();
        let space = parse_expires_at(Some("2026-01-01 00:00:00")).unwrap();
        assert!((rfc - space).abs() < 1e-6);
        let off = parse_expires_at(Some("2026-01-01T02:00:00+0200")).unwrap();
        assert!((rfc - off).abs() < 1e-6);
        let date_only = parse_expires_at(Some("2026-01-01")).unwrap();
        assert!((date_only - rfc).abs() < 1e-6);
        let colon_off = parse_expires_at(Some("2026-01-01 02:00:00+02:00")).unwrap();
        assert!((colon_off - rfc).abs() < 1e-6);
        assert_eq!(parse_expires_at(Some("")), None);
        assert_eq!(parse_expires_at(Some("not-a-date")), None);
    }
}
