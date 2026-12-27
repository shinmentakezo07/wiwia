//! Port of `wiwi/core/recovery.py` — shared recovery primitives: backoff,
//! circuit breakers, probe verdicts.
//!
//! Used by the router retry loop, the Cline/Hermes auto-refresh services, and
//! the HealthHealer. Contracts only — no dialect or provider branching.
//!
//! Porting note (crate-graph): in Python this module also imports
//! `providers.base`/`providers.registry` (for `build_url` and the
//! `HealthHealer`), while the provider adapters import `CircuitBreaker` from
//! here — a runtime-resolved cycle. In Rust the cycle is broken by layering:
//! this crate holds the pure primitives only; `build_url` and `HealthHealer`
//! (which need the adapter/registry seams) live in `wiwi-core`, where the
//! gateway — their other consumer — lives anyway.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use serde_json::Value;
use wiwi_streaming::{LineSSEParser, SSEEvent};

/// Port of `Backoff` — exponential delay with jitter; honors upstream
/// `retry_after`.
///
/// `delay` reproduces the router's historical inline math exactly:
/// `min(cap_s, max(retry_after or 0, base_s * 2^attempt)) + uniform(0, jitter_s)`
/// — retry_after competes with the exponential floor and is capped.
#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub base_s: f64,
    pub cap_s: f64,
    pub jitter_s: f64,
}

impl Backoff {
    pub fn new(base_s: f64, cap_s: f64) -> Self {
        Backoff {
            base_s,
            cap_s,
            jitter_s: 0.0,
        }
    }

    pub fn with_jitter(base_s: f64, cap_s: f64, jitter_s: f64) -> Self {
        Backoff {
            base_s,
            cap_s,
            jitter_s,
        }
    }

    pub fn delay(&self, attempt: i64, retry_after: Option<f64>) -> f64 {
        let exp = self.base_s * 2f64.powi(attempt.max(0) as i32);
        let ra = retry_after.filter(|ra| *ra > 0.0).unwrap_or(0.0);
        let mut d = self.cap_s.min(ra.max(exp));
        if self.jitter_s > 0.0 {
            d += rand::random::<f64>() * self.jitter_s;
        }
        d
    }
}

/// Port of `CircuitBreaker` — per-target failure streak with exponential
/// backoff and a permanent-dead state. After a backoff window elapses the
/// target is unblocked but its streak persists, so the next trip waits
/// longer.
pub struct CircuitBreaker {
    base: f64,
    cap: f64,
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
    streaks: HashMap<String, i64>,
    until: HashMap<String, f64>,
    dead: HashSet<String>,
}

impl CircuitBreaker {
    pub fn new(base_s: f64, cap_s: f64) -> Self {
        Self::with_clock(base_s, cap_s, Box::new(crate::wall_clock))
    }

    /// `clock` mirrors the Python's injectable clock (tests use a fake).
    pub fn with_clock(base_s: f64, cap_s: f64, clock: Box<dyn Fn() -> f64 + Send + Sync>) -> Self {
        CircuitBreaker {
            base: base_s,
            cap: cap_s,
            clock,
            streaks: HashMap::new(),
            until: HashMap::new(),
            dead: HashSet::new(),
        }
    }

    pub fn trip(&mut self, target: impl Into<String>) {
        let target = target.into();
        let streak = self.streaks.get(&target).copied().unwrap_or(0) + 1;
        self.streaks.insert(target.clone(), streak);
        let window = self.cap.min(self.base * 2f64.powi((streak - 1) as i32));
        let until = (self.clock)() + window;
        self.until.insert(target, until);
    }

    pub fn clear(&mut self, target: &str) {
        self.streaks.remove(target);
        self.until.remove(target);
        self.dead.remove(target);
    }

    pub fn blocked(&self, target: &str) -> bool {
        if self.dead.contains(target) {
            return true;
        }
        (self.clock)() < self.until.get(target).copied().unwrap_or(0.0)
    }

    pub fn dead(&self, target: &str) -> bool {
        self.dead.contains(target)
    }

    pub fn mark_dead(&mut self, target: impl Into<String>) {
        self.dead.insert(target.into());
    }

    pub fn streak(&self, target: &str) -> i64 {
        self.streaks.get(target).copied().unwrap_or(0)
    }
}

/// Wall-clock seconds (the Python's default `time.time` clock).
pub fn wall_clock() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Port of `ProbeVerdict` — classification of a HealthHealer probe outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ProbeVerdict {
    #[serde(rename = "healthy")]
    Healthy,
    #[serde(rename = "alive_throttled")]
    AliveThrottled,
    #[serde(rename = "creds_valid_model_bad")]
    CredsValidModelBad,
    #[serde(rename = "creds_rejected")]
    CredsRejected,
    #[serde(rename = "unreachable")]
    Unreachable,
}

/// Port of `probe_verdict` — classify a probe HTTP outcome; `status=None`
/// means transport failure.
///
/// A 200 is only HEALTHY when its body is a real completion. An envelope
/// provider may ride business errors on HTTP 200 as a `{"code": N, "msg":
/// …}` envelope — a dead session would otherwise be declared healthy and
/// restored into rotation (AUDIT #96). `allow_unframed` gates the lenient
/// SSE parser used for envelope providers (Cline): every other provider gets
/// the strict parser (round 194).
pub fn probe_verdict(
    status: Option<u16>,
    body: Option<&[u8]>,
    allow_unframed: bool,
) -> ProbeVerdict {
    match status {
        Some(200) => {
            if body_is_error_envelope(body, allow_unframed) {
                ProbeVerdict::Unreachable
            } else {
                ProbeVerdict::Healthy
            }
        }
        Some(429) => ProbeVerdict::AliveThrottled,
        Some(401) | Some(403) => ProbeVerdict::CredsRejected,
        Some(400) | Some(404) => ProbeVerdict::CredsValidModelBad,
        _ => ProbeVerdict::Unreachable,
    }
}

/// Port of `_body_is_error_envelope` — True when a 200 probe body is an
/// error, not a completion. Two families of shape count: the
/// `{"code": <non-zero>, "msg": …}` envelope, and the dialect error bodies
/// (`{"type": "error", "error": {...}}` / `{"error": {...}}`) which decode
/// into an empty-but-successful turn (AUDIT #269). A force-stream probe
/// receives the envelope inside an SSE `data:` frame, so SSE payloads are
/// parsed when the body is not a bare JSON object. Deliberately shape-based
/// rather than adapter-based.
pub fn body_is_error_envelope(body: Option<&[u8]>, allow_unframed: bool) -> bool {
    let Some(body) = body else { return false };
    let text = String::from_utf8_lossy(body);

    fn is_error(data: &Value) -> bool {
        let Some(obj) = data.as_object() else {
            return false;
        };
        match obj.get("code") {
            Some(Value::Bool(_)) => false,
            Some(Value::Number(n)) => n.as_i64() != Some(0),
            _ => false,
        }
    }

    fn is_error_object(data: &Value) -> bool {
        let Some(obj) = data.as_object() else {
            return false;
        };
        if obj.get("type") == Some(&Value::String("error".into()))
            && obj.get("error").map(|e| e.is_object()).unwrap_or(false)
        {
            return true;
        }
        match obj.get("error") {
            Some(Value::Object(err)) if !err.is_empty() => {
                // OpenAI's `{"error": {"message": …, "type": …}}`. Require a
                // marker so a content body that merely carries an "error"
                // key is not misread.
                ["message", "type", "code", "param"]
                    .iter()
                    .any(|k| err.contains_key(*k))
            }
            _ => false,
        }
    }

    fn is_error_payload(payload: &str) -> bool {
        match serde_json::from_str::<Value>(payload) {
            Ok(data) => is_error(&data) || is_error_object(&data),
            Err(_) => false,
        }
    }

    if let Ok(data) = serde_json::from_str::<Value>(&text) {
        if is_error(&data) || is_error_object(&data) {
            return true;
        }
    }

    // force_stream providers return SSE even for HTTP 200 business errors.
    // Parse complete frames (including a final frame without a trailing
    // blank line) before classifying as healthy. `split_sse_lines`, not a
    // generic line splitter: U+2028/U+2029/U+0085 are legal unescaped inside
    // a JSON string, and splitting on them tears the frame (AUDIT #566).
    let mut parser = LineSSEParser::new(allow_unframed);
    for line in wiwi_streaming::split_sse_lines(&text) {
        if let Some(SSEEvent { data, .. }) = parser.feed_line(&line) {
            if is_error_payload(&data) {
                return true;
            }
        }
    }
    match parser.flush() {
        Some(SSEEvent { data, .. }) => is_error_payload(&data),
        None => false,
    }
}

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
        return Some((ts - wall_clock()).max(0.0));
    }
    for fmt in [
        "%d %b %Y %H:%M:%S %Z",
        "%d-%b-%y %H:%M:%S %Z",
        "%b %e %H:%M:%S %Y",
    ] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            let ts = naive.and_utc().timestamp() as f64;
            return Some((ts - wall_clock()).max(0.0));
        }
    }
    None
}

/// Consecutive creds-valid/model-bad probes before the escalation is logged
/// as an error. The circuit keeps escalating its (capped) backoff rather than
/// going permanently dead (AUDIT #537).
pub const MODEL_BAD_DEAD_STREAK: i64 = 3;
pub const PROBE_MAX_TOKENS: i64 = 1;
pub const PROBE_CONCURRENCY: usize = 4;

/// Port of `_probe_request` — minimal 1-token completion request; cheap on
/// every provider. `model_id` should be the deployment's native model id;
/// no adapter reads `ir.Request.model` for its wire body.
pub fn probe_request(stream: bool, model_id: &str) -> wiwi_ir::Request {
    let mut req = wiwi_ir::Request::new(model_id);
    req.messages.push(wiwi_ir::Message {
        role: wiwi_ir::Role::User,
        parts: vec![wiwi_ir::Part::Text(wiwi_ir::TextPart {
            text: "ping".to_string(),
            cache_control: None,
        })],
    });
    req.gen_params.max_tokens = Some(PROBE_MAX_TOKENS);
    req.stream = stream;
    req
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_matches_python_finite_clamp_and_dates() {
        assert_eq!(parse_retry_after(Some("nan")), None);
        assert_eq!(parse_retry_after(Some("inf")), None);
        assert_eq!(parse_retry_after(Some("-inf")), None);
        assert_eq!(parse_retry_after(Some("Infinity")), None);
        assert_eq!(parse_retry_after(Some("-5")), Some(0.0));
        assert_eq!(parse_retry_after(Some(" 2.5 ")), Some(2.5));
        assert_eq!(parse_retry_after(None), None);
        assert_eq!(parse_retry_after(Some("garbage")), None);
        // Past HTTP-date clamps to 0.
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct 1992 07:28:00 GMT")),
            Some(0.0)
        );
        assert!(parse_retry_after(Some("Sun, 06 Nov 2094 08:49:37 GMT")).is_some());
    }

    #[test]
    fn backoff_math() {
        let b = Backoff::new(0.5, 30.0);
        assert_eq!(b.delay(0, None), 0.5);
        assert_eq!(b.delay(2, None), 2.0);
        // retry_after competes with the exponential floor and is capped.
        assert_eq!(b.delay(0, Some(5.0)), 5.0);
        assert_eq!(b.delay(10, Some(5.0)), 30.0); // exp floor (512) wins, capped
        assert_eq!(b.delay(1, Some(500.0)), 30.0); // capped
        assert_eq!(b.delay(0, Some(0.0)), 0.5); // zero retry_after ignored
        assert_eq!(b.delay(0, Some(-1.0)), 0.5); // negative ignored
                                                 // Jitter only adds.
        let bj = Backoff::with_jitter(1.0, 10.0, 0.25);
        let d = bj.delay(0, None);
        assert!((1.0..=1.25).contains(&d));
    }

    #[test]
    fn circuit_breaker_windows_escalate() {
        let now = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(100));
        let n = now.clone();
        let mut cb = CircuitBreaker::with_clock(
            1.0,
            60.0,
            Box::new(move || n.load(std::sync::atomic::Ordering::Relaxed) as f64),
        );
        assert!(!cb.blocked("t"));
        cb.trip("t");
        assert_eq!(cb.streak("t"), 1);
        assert!(cb.blocked("t"));
        // Window elapses: unblocked, streak persists.
        now.store(102, std::sync::atomic::Ordering::Relaxed);
        assert!(!cb.blocked("t"));
        assert_eq!(cb.streak("t"), 1);
        // Next trip waits longer.
        cb.trip("t");
        now.store(103, std::sync::atomic::Ordering::Relaxed);
        assert!(cb.blocked("t"), "second window is 2s, still blocked at +1");
        // Dead is permanent until clear.
        cb.mark_dead("t");
        assert!(cb.blocked("t"));
        assert!(cb.dead("t"));
        cb.clear("t");
        assert!(!cb.blocked("t") && !cb.dead("t") && cb.streak("t") == 0);
    }

    #[test]
    fn verdicts() {
        assert_eq!(probe_verdict(Some(200), None, false), ProbeVerdict::Healthy);
        assert_eq!(
            probe_verdict(Some(429), None, false),
            ProbeVerdict::AliveThrottled
        );
        assert_eq!(
            probe_verdict(Some(401), None, false),
            ProbeVerdict::CredsRejected
        );
        assert_eq!(
            probe_verdict(Some(403), None, false),
            ProbeVerdict::CredsRejected
        );
        assert_eq!(
            probe_verdict(Some(400), None, false),
            ProbeVerdict::CredsValidModelBad
        );
        assert_eq!(
            probe_verdict(Some(404), None, false),
            ProbeVerdict::CredsValidModelBad
        );
        assert_eq!(
            probe_verdict(Some(500), None, false),
            ProbeVerdict::Unreachable
        );
        assert_eq!(probe_verdict(None, None, false), ProbeVerdict::Unreachable);
    }

    #[test]
    fn envelope_detection() {
        // Bare {"code": 0} is not an error.
        assert!(!body_is_error_envelope(
            Some(br#"{"code": 0, "msg": "ok"}"#),
            false
        ));
        // Non-zero code envelope on 200 = dead session (AUDIT #96).
        assert!(body_is_error_envelope(
            Some(br#"{"code": 401, "msg": "expired"}"#),
            false
        ));
        // Anthropic/OpenAI dialect error bodies (AUDIT #269).
        assert!(body_is_error_envelope(
            Some(br#"{"type": "error", "error": {"type": "overloaded_error"}}"#),
            false
        ));
        assert!(body_is_error_envelope(
            Some(br#"{"error": {"message": "bad key", "type": "invalid"}}"#),
            false
        ));
        // A content body that merely carries an "error" key is NOT one.
        assert!(!body_is_error_envelope(Some(br#"{"error": null}"#), false));
        // SSE-wrapped envelope in a 200 body.
        let sse = b"data: {\"code\": 500, \"msg\": \"credits\"}\n\n";
        assert!(body_is_error_envelope(Some(sse), false));
        // Unframed single-line JSON envelope: it parses as a bare dict, so it
        // is an error in BOTH modes; allow_unframed only matters for
        // multi-line non-SSE bodies, which json.loads cannot parse whole.
        let unframed = b"{\"code\": 500, \"msg\": \"credits\"}";
        assert!(body_is_error_envelope(Some(unframed), false));
        assert!(body_is_error_envelope(Some(unframed), true));
        // A multi-line envelope body needs the unframed parser (round 194).
        let multi = b"{\"delta\": \"x\"}\n{\"code\": 401, \"msg\": \"expired\"}\n";
        assert!(body_is_error_envelope(Some(multi), true));
        assert!(!body_is_error_envelope(Some(multi), false));
        // A frame carrying U+2028 inside a JSON string is not torn (AUDIT #566).
        let evil = format!("data: {{\"code\": 500, \"msg\": \"a{}b\"}}\n\n", '\u{2028}');
        assert!(body_is_error_envelope(Some(evil.as_bytes()), false));
        assert!(!body_is_error_envelope(None, false));
    }

    #[test]
    fn retry_after_parsing() {
        assert_eq!(parse_retry_after(Some("30")), Some(30.0));
        assert_eq!(parse_retry_after(Some(" 7.5 ")), Some(7.5));
        assert_eq!(parse_retry_after(Some("garbage")), None);
        assert_eq!(parse_retry_after(Some("")), None);
        assert_eq!(parse_retry_after(None), None);
        // An HTTP-date in the past clamps to 0.
        let past = chrono::DateTime::parse_from_rfc2822("Wed, 21 Oct 2015 07:28:00 GMT")
            .unwrap()
            .to_rfc2822();
        assert_eq!(parse_retry_after(Some(&past)), Some(0.0));
    }

    #[test]
    fn probe_request_shape() {
        let r = probe_request(false, "claude-4");
        assert_eq!(r.model, "claude-4");
        assert!(!r.stream);
        assert_eq!(r.gen_params.max_tokens, Some(1));
        assert!(matches!(r.messages[0].parts[0], wiwi_ir::Part::Text(_)));
    }
}
