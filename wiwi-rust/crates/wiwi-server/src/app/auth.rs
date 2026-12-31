//! Auth guards and identity helpers: bearer extraction, session cookies,
//! client-IP trust, `require_user` / `require_admin`, and `authenticate`.

use super::*;

/// Port of `bearer_token`.
pub fn bearer_token(headers: &HeaderMap) -> String {
    if let Some(authz) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if authz
            .as_bytes()
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"bearer "))
        {
            return authz[7..].trim().to_string();
        }
    }
    headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Port of `master_actor`.
pub fn master_actor() -> UserInfo {
    UserInfo {
        id: SYNTHETIC_MASTER_ID.to_string(),
        username: SYNTHETIC_MASTER_ID.to_string(),
        role: "admin".to_string(),
        disabled: false,
    }
}

/// Port of `key_owner_id`.
pub fn key_owner_id(actor: &UserInfo) -> Option<String> {
    if actor.id == SYNTHETIC_MASTER_ID {
        None
    } else {
        Some(actor.id.clone())
    }
}

/// Starlette's `http.cookies._unquote`: unwrap surrounding double quotes and
/// decode `\"`, `\\` and three-digit octal escapes.
fn unquote_cookie_value(val: &str) -> String {
    if val.len() < 2 || !val.starts_with('"') || !val.ends_with('"') {
        return val.to_string();
    }
    let inner = &val[1..val.len() - 1];
    let chars: Vec<char> = inner.chars().collect();
    let mut out = String::with_capacity(inner.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '\\' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        if i + 1 >= chars.len() || chars[i + 1] == '\n' {
            out.push('\\');
            i += 1;
            continue;
        }
        if i + 3 < chars.len()
            && matches!(chars[i + 1], '0'..='3')
            && matches!(chars[i + 2], '0'..='7')
            && matches!(chars[i + 3], '0'..='7')
        {
            let code = ((chars[i + 1] as u32 - '0' as u32) << 6)
                | ((chars[i + 2] as u32 - '0' as u32) << 3)
                | (chars[i + 3] as u32 - '0' as u32);
            if let Some(c) = char::from_u32(code) {
                out.push(c);
            }
            i += 4;
        } else {
            out.push(chars[i + 1]);
            i += 2;
        }
    }
    out
}

/// Starlette `Request.cookies.get`: later pairs (and later Cookie headers)
/// win, including an explicitly empty value (`wiwi_session=` overwrites an
/// earlier non-empty value). Header bytes are decoded latin-1 as on ASGI.
fn starlette_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut found: Option<String> = None;
    for value in headers.get_all(header::COOKIE) {
        let raw: String = value.as_bytes().iter().map(|&b| b as char).collect();
        for chunk in raw.split(';') {
            let (key, val) = match chunk.split_once('=') {
                Some((k, v)) => (k, v),
                None => ("", chunk),
            };
            let key = key.trim();
            let val = val.trim();
            if (key.is_empty() && val.is_empty()) || key != name {
                continue;
            }
            found = Some(unquote_cookie_value(val));
        }
    }
    found
}

/// Port of `_parse_session_cookie`: the last `wiwi_session=` pair's raw
/// (unquoted) value, used by sliding session renewal.
pub(super) fn raw_session_cookie(headers: &HeaderMap) -> String {
    let mut out = String::new();
    for value in headers.get_all(header::COOKIE) {
        let raw: String = value.as_bytes().iter().map(|&b| b as char).collect();
        for part in raw.split(';') {
            let part = part.trim();
            if let Some(rest) = part.strip_prefix("wiwi_session=") {
                out = rest.trim().to_string();
            }
        }
    }
    out
}

/// Port of `request.cookies.get("wiwi_session")`.
pub fn session_cookie(headers: &HeaderMap) -> String {
    starlette_cookie(headers, "wiwi_session").unwrap_or_default()
}

/// Port of `peer_is_trusted` — true when the direct peer falls inside any
/// trusted-proxy CIDR / address.
pub fn peer_is_trusted(peer: Option<std::net::SocketAddr>, trusted: &[String]) -> bool {
    let Some(peer) = peer else {
        return false;
    };
    let ip = peer.ip();
    trusted.iter().any(|entry| {
        let entry = entry.trim();
        if entry.is_empty() {
            return false;
        }
        if let Ok(net) = entry.parse::<ipnet::IpNet>() {
            net.contains(&ip)
        } else if let Ok(addr) = entry.parse::<std::net::IpAddr>() {
            addr == ip
        } else {
            false
        }
    })
}

/// Port of `client_ip` — the peer address, honouring `X-Forwarded-For` only
/// when the direct peer is in *trusted* (AUDIT #73): an unconditional trust
/// lets any client mint a fresh throttle bucket by rotating the header.
pub fn client_ip(
    headers: &HeaderMap,
    peer: Option<std::net::SocketAddr>,
    trusted: &[String],
) -> String {
    if peer_is_trusted(peer, trusted) {
        if let Some(fwd) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            if let Some(first) = fwd.split(',').next() {
                let first = first.trim();
                if !first.is_empty() {
                    return first.to_string();
                }
            }
        }
    }
    peer.map(|p| p.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Port of `request_is_https` — `X-Forwarded-Proto` is believed only when
/// the direct peer is in *trusted*, matching Python's peer gate (AUDIT #73).
pub fn request_is_https(
    headers: &HeaderMap,
    peer: Option<std::net::SocketAddr>,
    trusted: &[String],
) -> bool {
    if !peer_is_trusted(peer, trusted) {
        return false;
    }
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|fwd| fwd.split(',').next())
        .map(str::trim)
        .is_some_and(|proto| proto.eq_ignore_ascii_case("https"))
}

/// Port of `resolve_current_user` — master bearer first, then the signed
/// session cookie, then anonymous.
pub async fn resolve_current_user(state: &AppState, headers: &HeaderMap) -> Option<UserInfo> {
    let master_key = state
        .config
        .read()
        .await
        .general_settings
        .master_key
        .clone();
    let token = bearer_token(headers);
    if !master_key.is_empty()
        && !token.is_empty()
        && wiwi_auth::ct_eq(token.as_bytes(), master_key.as_bytes())
    {
        return Some(master_actor());
    }
    let cookie = session_cookie(headers);
    if cookie.is_empty() {
        return None;
    }
    let users = state.users.read().await.clone()?;
    let parsed = verify_session(users.session_secret(), &cookie)?;
    let (uid, _role, _exp) = parsed;
    if uid == SYNTHETIC_MASTER_ID {
        if master_key.is_empty() {
            return None;
        }
        return Some(master_actor());
    }
    let info = users.get(&uid).await.ok().flatten()?;
    if info.disabled {
        return None;
    }
    Some(info)
}

/// Port of `require_user` — 401 when anonymous.
pub async fn require_user(state: &AppState, headers: &HeaderMap) -> Result<UserInfo, APIError> {
    resolve_current_user(state, headers).await.ok_or_else(|| {
        APIError::new(
            401,
            "authentication_error",
            "authentication required",
            Surface::Chat,
        )
    })
}

/// Port of `require_admin` — 401 when anonymous, 403 when not an admin.
pub async fn require_admin(state: &AppState, headers: &HeaderMap) -> Result<UserInfo, APIError> {
    let actor = require_user(state, headers).await?;
    if actor.role != "admin" {
        return Err(APIError::new(
            403,
            "permission_error",
            "admin role required",
            Surface::Chat,
        ));
    }
    Ok(actor)
}

/// Port of `authenticate` (the execution-path credential check). Does NOT
/// reserve rate-limit slots.
pub async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
    model: &str,
    surface: Surface,
    bearer_override: Option<&str>,
) -> Result<AuthInfo, APIError> {
    let auth = state.auth.read().await.clone();
    let Some(auth) = auth else {
        return Err(APIError::new(
            500,
            "api_error",
            "gateway not initialized",
            Surface::Chat,
        ));
    };
    let token = match bearer_override {
        Some(t) => t.to_string(),
        None => bearer_token(headers),
    };
    if token.is_empty() {
        return Err(APIError::new(
            401,
            "authentication_error",
            "missing API key",
            surface,
        ));
    }
    let info = auth
        .authenticate(&token)
        .await
        .map_err(|e| APIError::new(500, "api_error", e.to_string(), surface))?;
    let Some(info) = info else {
        return Err(APIError::new(
            401,
            "authentication_error",
            "invalid API key",
            surface,
        ));
    };
    let now = wiwi_recovery::wall_clock();
    if info.disabled || info.expires_at.is_some_and(|e| e != 0.0 && now > e) {
        return Err(APIError::new(
            401,
            "authentication_error",
            "key disabled or expired",
            surface,
        ));
    }
    if info.over_budget() {
        return Err(APIError::new(
            402,
            "budget_exceeded",
            format!(
                "budget exhausted ({:.4}/{})",
                info.spend_to_date,
                py_float_str(info.max_budget.unwrap_or(0.0))
            ),
            surface,
        ));
    }
    // Fail closed on unpriced models when the operator asked for it
    // (AUDIT #323): checked before the model allowlist, matching Python.
    if !model.is_empty()
        && model != "*"
        && info.max_budget.is_some()
        && matches!(
            state
                .config
                .read()
                .await
                .general_settings
                .unpriced_model_policy,
            wiwi_config::models::UnpricedModelPolicy::Reject
        )
        && model_group_is_unpriced(state, model)
    {
        return Err(APIError::new(
            503,
            "unpriced_model_error",
            format!(
                "model '{model}' has no pricing entry; budget-capped keys are refused until an admin prices it (general_settings.unpriced_model_policy=reject)"
            ),
            surface,
        ));
    }
    if !info.models.is_empty()
        && !model.is_empty()
        && model != "*"
        && !info.models.iter().any(|m| m == model)
    {
        return Err(APIError::new(
            403,
            "permission_error",
            format!("key not allowed for model '{model}'"),
            surface,
        ));
    }
    Ok(info)
}

#[cfg(test)]
mod proxy_tests {
    use super::{client_ip, peer_is_trusted, request_is_https};
    use axum::http::{HeaderMap, HeaderValue};
    use std::net::SocketAddr;

    fn peer(addr: &str) -> Option<SocketAddr> {
        Some(addr.parse().unwrap())
    }

    fn headers(name: &'static str, value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(name, HeaderValue::from_str(value).unwrap());
        h
    }

    #[test]
    fn trusted_peer_parses_cidrs_and_exact_ips() {
        let trusted = vec!["127.0.0.1/32".to_string(), "10.0.0.0/8".to_string()];
        assert!(peer_is_trusted(peer("10.1.2.3:1234"), &trusted));
        assert!(peer_is_trusted(peer("127.0.0.1:1234"), &trusted));
        assert!(!peer_is_trusted(peer("192.168.0.1:1234"), &trusted));
        assert!(!peer_is_trusted(None, &trusted));
        assert!(!peer_is_trusted(peer("10.0.0.1:1"), &[]));
    }

    #[test]
    fn forwarded_headers_are_ignored_from_untrusted_peers() {
        let trusted = vec!["10.0.0.0/8".to_string()];
        let h = headers("x-forwarded-for", "203.0.113.9, 10.0.0.2");
        assert_eq!(
            client_ip(&h, peer("198.51.100.4:1"), &trusted),
            "198.51.100.4"
        );
        assert_eq!(client_ip(&h, peer("10.0.0.2:1"), &trusted), "203.0.113.9");

        let proto = headers("x-forwarded-proto", "https, http");
        assert!(!request_is_https(&proto, peer("198.51.100.4:1"), &trusted));
        assert!(request_is_https(&proto, peer("10.0.0.2:1"), &trusted));
        assert!(!request_is_https(&proto, peer("10.0.0.2:1"), &[]));
    }
}
