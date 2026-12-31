//! Port of `parse_retry_after` — an upstream `Retry-After` header in either
//! delta-seconds or HTTP-date form.

/// Port of `parse_retry_after` — parse an HTTP `Retry-After` header:
/// delta-seconds or an HTTP-date (RFC 7231). Returns seconds from now
/// (>= 0), or None when absent/garbage.
pub fn parse_retry_after(value: Option<&str>) -> Option<f64> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(secs) = value.parse::<f64>() {
        // Python: `max(0.0, seconds) if math.isfinite(seconds) else None` —
        // non-finite values return None WITHOUT falling through to date parsing.
        return if secs.is_finite() {
            Some(secs.max(0.0))
        } else {
            None
        };
    }
    // RFC 7231 also allows an HTTP-date (e.g. "Wed, 21 Oct 2026 07:28:00
    // GMT"): parse it and compute seconds from now; clamp to >= 0. Python's
    // `email.utils.parsedate_to_datetime` ignores the weekday and also accepts
    // RFC 850 / asctime / numeric-offset forms, whereas chrono's rfc2822 parser
    // rejects a mismatched weekday.
    let mut s = value;
    let b = value.as_bytes();
    let asctime_prefix =
        b.len() > 4 && b[3] == b' ' && b[..3].iter().all(|c| c.is_ascii_alphabetic());
    if let Some((wd, rest)) = s.split_once(", ") {
        if wd.len() >= 3 && wd.bytes().all(|b| b.is_ascii_alphabetic()) {
            s = rest.trim_start();
        }
    } else if asctime_prefix {
        s = s[4..].trim_start();
    }
    if let Ok(dt) = chrono::DateTime::parse_from_str(s, "%d %b %Y %H:%M:%S %z") {
        let ts = dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) / 1e9;
        return Some((ts - crate::clock::wall_clock()).max(0.0));
    }
    for fmt in [
        "%d %b %Y %H:%M:%S %Z",
        "%d-%b-%y %H:%M:%S %Z",
        "%b %e %H:%M:%S %Y",
    ] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            let ts = naive.and_utc().timestamp() as f64;
            return Some((ts - crate::clock::wall_clock()).max(0.0));
        }
    }
    None
}

#[cfg(test)]
mod tests;
