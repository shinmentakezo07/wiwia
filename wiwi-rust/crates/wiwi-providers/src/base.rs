//! Port of `wiwi/providers/base.py` — provider layer contracts: requests,
//! errors, credential seam, adapter trait.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use wiwi_ir::{AssistantTurn, Request as IRRequest};
use wiwi_streaming::IRStreamDelta;

/// Port of `WiwiError` — the normalized gateway error; rendered per-surface
/// by wire codecs. In Python this is an Exception; here it is a plain struct
/// (implementing std::error::Error) so it can travel in Results.
#[derive(Debug, Clone)]
pub struct WiwiError {
    pub status: u16,
    /// invalid_request_error | authentication_error | permission_error |
    /// not_found_error | rate_limit_error | budget_exceeded |
    /// api_connection_error | timeout | service_unavailable |
    /// context_window_exceeded | content_policy_violation | api_error
    pub etype: String,
    pub message: String,
    pub retryable: bool,
    pub retry_after: Option<f64>,
    /// The upstream's own error type, verbatim ("FreeTierError",
    /// "CreditsError", "RegionError", ...), when the body named one. wiwi's
    /// own `etype` classification is lossy in exactly the place that hurts
    /// (docs/UPSTREAM_DIAGNOSIS.md).
    pub upstream_type: Option<String>,
    /// True when the refusal names the *egress address* rather than the
    /// credential, the account or the request (AUDIT #557).
    pub egress_scoped: bool,
}

impl std::fmt::Display for WiwiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.etype, self.message)
    }
}

impl std::error::Error for WiwiError {}

impl WiwiError {
    pub fn new(status: u16, etype: &str, message: impl Into<String>) -> Self {
        WiwiError {
            status,
            etype: etype.to_string(),
            message: message.into(),
            retryable: false,
            retry_after: None,
            upstream_type: None,
            egress_scoped: false,
        }
    }

    pub fn retryable(status: u16, etype: &str, message: impl Into<String>) -> Self {
        WiwiError {
            retryable: true,
            ..WiwiError::new(status, etype, message)
        }
    }
}

pub const RETRYABLE_STATUS: &[u16] = &[408, 429, 500, 502, 503, 504, 529];

fn is_retryable_status(s: u16) -> bool {
    RETRYABLE_STATUS.contains(&s)
}

/// Port of `status_for_key_pool` — the HTTP status a WiwiError should report
/// to the key pool, if any. A 401/403 is only a key-health signal when it is
/// a credential rejection (entitlement/policy refusals are reported as
/// `permission_error` and must not cool the pool); a 429 that names a quota
/// marker renders as 402 and reports None (AUDIT #469).
pub fn status_for_key_pool(e: &WiwiError) -> Option<u16> {
    if e.status == 429 {
        return Some(429);
    }
    if e.status == 401 || e.status == 403 {
        return if e.etype == "permission_error" {
            None
        } else {
            Some(e.status)
        };
    }
    if is_retryable_status(e.status) {
        return Some(e.status);
    }
    None
}

// Credential shapes that providers routinely echo back inside an error body.
// Redacted at the source so every caller benefits (one tenant's provider
// secret must never reach another tenant).
static CREDENTIAL_PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        (Regex::new(r"\bsk-[A-Za-z0-9_\-]{8,}").unwrap(), "sk-***"),
        (Regex::new(r"\bAIza[A-Za-z0-9_\-]{8,}").unwrap(), "AIza***"),
        (Regex::new(r"\bya29\.[A-Za-z0-9_\-]{8,}").unwrap(), "ya29.***"),
        (Regex::new(r"\bgh[pousr]_[A-Za-z0-9]{16,}").unwrap(), "gh*_***"),
        (Regex::new(r"(?i)\bbearer\s+[A-Za-z0-9._\-]{12,}").unwrap(), "Bearer ***"),
        (
            Regex::new(
                r#"(?i)\b((?:api[_-]?key|access[_-]?token|auth[_-]?token|secret|password|key|token)\s*[=:]\s*)"?([A-Za-z0-9_\-\.]{8,})"?"#,
            )
            .unwrap(),
            "${1}***",
        ),
    ]
});

/// Port of `_scrub_credentials` — strip credential-shaped substrings from
/// text bound for a client. Deliberately pattern-based rather than
/// value-based; over-redacting an error message is a far better failure mode
/// than leaking a key.
pub fn scrub_credentials(text: &str) -> String {
    let mut out = text.to_string();
    for (pattern, repl) in CREDENTIAL_PATTERNS.iter() {
        out = pattern.replace_all(&out, *repl).to_string();
    }
    out
}

/// Port of `_extract_error_message` — the most useful human-readable message
/// from a provider error body. Many OpenAI-compatible providers nest the
/// real error text inside `error.message` or `error.metadata.raw` (the raw
/// body is often hundreds of bytes of JSON scaffolding). Not every upstream
/// returns a JSON object — probing a non-dict for an "error" key must not
/// blow up the classifier.
pub fn extract_error_message(body_text: &str) -> String {
    let data: Value = match serde_json::from_str(body_text) {
        Ok(v) => v,
        Err(_) => return scrub_credentials(&body_text.chars().take(500).collect::<String>()),
    };
    let Some(obj) = data.as_object() else {
        return scrub_credentials(&body_text.chars().take(500).collect::<String>());
    };
    // OpenAI shape: {"error": {"message": "..."}}
    match obj.get("error") {
        Some(Value::Object(err)) => {
            if let Some(Value::String(msg)) = err.get("message") {
                if !msg.is_empty() {
                    // OpenRouter sometimes wraps a useless top-level message
                    // around a more specific metadata.raw.
                    if let Some(Value::Object(meta)) = err.get("metadata") {
                        if let Some(Value::String(raw)) = meta.get("raw") {
                            if !raw.is_empty() && raw != msg {
                                let provider_name = match meta.get("provider_name") {
                                    Some(Value::String(p)) => p.clone(),
                                    _ => "upstream".to_string(),
                                };
                                return scrub_credentials(&format!(
                                    "{msg} ({provider_name}: {raw})"
                                ));
                            }
                        }
                    }
                    return scrub_credentials(msg);
                }
            }
        }
        // Some providers put the message at error level as a string.
        Some(Value::String(err)) if !err.is_empty() => {
            return scrub_credentials(err);
        }
        _ => {}
    }
    // Anthropic shape: {"type": "error", "error": {"message": "..."}}
    if obj.get("type") == Some(&Value::String("error".into())) {
        if let Some(Value::Object(inner)) = obj.get("error") {
            if let Some(Value::String(m)) = inner.get("message") {
                return scrub_credentials(m);
            }
        }
    }
    // Generic: fall back to the whole body if it's small enough.
    scrub_credentials(&body_text.chars().take(500).collect::<String>())
}

/// Port of `_extract_error_type` — an upstream error's machine `type`/`code`
/// marker. Zen/Anthropic use `{"type":"error","error":{"type":"FreeTierError"}}`;
/// OpenAI-style bodies put it at `error.type` or `error.code`. Returns ""
/// when the body carries no marker.
pub fn extract_error_type(body_text: &str) -> String {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(body_text) else {
        return String::new();
    };
    if let Some(Value::Object(err)) = obj.get("error") {
        for key in ["type", "code"] {
            if let Some(Value::String(val)) = err.get(key) {
                if !val.is_empty() {
                    return val.clone();
                }
            }
        }
    }
    for key in ["type", "code"] {
        if let Some(Value::String(val)) = obj.get(key) {
            if !val.is_empty() && val != "error" {
                return val.clone();
            }
        }
    }
    String::new()
}

// Reset windows that ride in the error BODY rather than in a header. The
// AI-SDK family (OpenCode Zen among them) states "come back in N" as a JSON
// field: `retryAfterMs` in milliseconds, `retryAfter`/`retry_after` in
// seconds. Measured on Zen: `retryAfterMs: 32217000` (~9 h) on the
// `429 FreeUsageLimitError` that a spent free allowance produces.
/// Port of `_extract_retry_window` — the reset window an error body states,
/// in seconds, or `None`. Looks at the top level and inside `error` for
/// `retryAfterMs`/`retry_after_ms` (ms) or `retryAfter`/`retry_after`/
/// `retryAfterSeconds` (s); booleans and non-numbers never count.
pub fn extract_retry_window(body_text: &str) -> Option<f64> {
    let Ok(Value::Object(data)) = serde_json::from_str::<Value>(body_text) else {
        return None;
    };
    let mut scopes: Vec<&Map<String, Value>> = vec![&data];
    if let Some(Value::Object(inner)) = data.get("error") {
        scopes.push(inner);
    }
    for scope in scopes {
        for (key, value) in scope {
            let num = match value {
                Value::Bool(_) => continue,
                Value::Number(n) => n.as_f64(),
                _ => continue,
            };
            let Some(num) = num else { continue };
            let name = key.to_ascii_lowercase();
            if name == "retryafterms" || name == "retry_after_ms" {
                return Some((num / 1000.0).max(0.0));
            }
            if name == "retryafter" || name == "retry_after" || name == "retryafterseconds" {
                return Some(num.max(0.0));
            }
        }
    }
    None
}

// Account/entitlement error markers: the upstream accepted the credential
// but refused the *request* on a policy or billing ground. These apply to
// every key on the account, so they must never be charged to key health.
// Billing refusals are reported as 402 so a client does not render them as
// "re-enter your API key"; policy refusals stay 403 but keep the non-auth
// `permission_error` etype.
const BILLING_ERROR_TYPES: &[&str] = &[
    "FreeTierError", // OpenCode Zen: "free tier can only be used from within OpenCode"
    "CreditsError",  // no payment method / insufficient balance
    "MonthlyLimitError",
    "UserLimitError",
    "FreeUsageLimitError",
    "GoUsageLimitError",
    "BlackUsageLimitError",
];

const POLICY_ERROR_TYPES: &[&str] = &[
    "RegionError",     // model not available in the caller's country
    "DataPolicyError", // model requires explicit training opt-in
    "ModelError",      // model unsupported / disabled for this workspace
];

// Phrase fallbacks for upstreams that send a refusal without a type marker.
const BILLING_MESSAGE_MARKERS: &[&str] = &[
    "free tier can only be used",
    "no payment method",
    "insufficient balance",
    "spending limit",
    "usage limit reached",
    "subscription quota exceeded",
];

const POLICY_MESSAGE_MARKERS: &[&str] = &[
    "not available in your country",
    "requires explicit opt in",
    "model is disabled",
    "model is not supported",
];

// The vendor refused the *network* the request left from, not the credential
// (OpenCode's free tier answers 403 naming abusive traffic from the IP). It
// is an account/exit-level refusal, so it belongs with the entitlement
// refusals — and it must never be answered by retrying the same egress.
const NETWORK_BLOCK_MARKERS: &[&str] = &[
    "abusive traffic",
    "abuse traffic",
    "abuse of traffic",
    "from your current network",
];

// Phrase fallbacks for upstreams that refuse on the *shape* of the request
// rather than on the account — a property of this deployment, not of the
// key; another deployment in the same model group can serve the very same
// request (AUDIT #487).
const CHANNEL_REFUSAL_MARKERS: &[&str] = &["unapproved channel", "illegal api invocation"];

/// Port of `_entitlement_kind` — classify a 401/403 as an account-level
/// refusal ("billing" | "policy" | "network"), else None (genuine auth
/// failure).
fn entitlement_kind(body_text: &str, msg: &str) -> Option<&'static str> {
    let etype = extract_error_type(body_text);
    if BILLING_ERROR_TYPES.contains(&etype.as_str()) {
        return Some("billing");
    }
    if POLICY_ERROR_TYPES.contains(&etype.as_str()) {
        return Some("policy");
    }
    let low = msg.to_ascii_lowercase();
    if NETWORK_BLOCK_MARKERS.iter().any(|m| low.contains(m)) {
        return Some("network");
    }
    if BILLING_MESSAGE_MARKERS.iter().any(|m| low.contains(m)) {
        return Some("billing");
    }
    if POLICY_MESSAGE_MARKERS.iter().any(|m| low.contains(m)) {
        return Some("policy");
    }
    None
}

/// Port of `is_quota_refusal` — True when a refusal names an
/// account/network quota condition. The same markers that turn a 401/403
/// into an entitlement refusal also arrive on 429 (OpenCode's
/// `429 FreeUsageLimitError`); that is a statement about an allowance, not
/// about the credential's health. Public because the OpenCode adapter makes
/// the same call on a refusal that arrives *inside* a 200 event stream.
pub fn is_quota_refusal(body_text: &str, message: &str) -> bool {
    let msg = if message.is_empty() {
        extract_error_message(body_text)
    } else {
        message.to_string()
    };
    entitlement_kind(body_text, &msg) == Some("billing")
}

/// Port of `error_from_provider_status` — classify an upstream refusal,
/// tagging it with the vendor's own label (`upstream_type`), set here in one
/// place rather than at each exit of the classifier.
pub fn error_from_provider_status(status: u16, body_text: &str, provider: &str) -> WiwiError {
    let mut err = classify_provider_status(status, body_text, provider);
    // `or None` so the contract is honestly `str | None`: the extractor
    // returns "" for a body with no type.
    err.upstream_type = match extract_error_type(body_text) {
        t if t.is_empty() => None,
        t => Some(t),
    };
    if status == 402 || status == 429 {
        // A body-borne reset window: OpenCode Zen states the window ONLY
        // there (`429 FreeUsageLimitError` with `retryAfterMs`, no header at
        // all; measured: 32217000 ms, ~9 h).
        if let Some(window) = extract_retry_window(body_text) {
            err.retry_after = Some(window);
        }
    }
    err
}

/// Port of `_classify_provider_status` — status code → `WiwiError` table
/// without `upstream_type` / body retry-window decoration (see
/// [`error_from_provider_status`] for the full entry point).
pub fn classify_provider_status(status: u16, body_text: &str, provider: &str) -> WiwiError {
    let msg = {
        let m = extract_error_message(body_text);
        if m.is_empty() {
            format!("{provider} returned HTTP {status}")
        } else {
            m
        }
    };
    if status == 401 || status == 403 {
        // Distinguish a rejected credential from an account-level refusal:
        // entitlement refusals become `permission_error` (so
        // `status_for_key_pool` leaves the key alone) and billing ones carry
        // 402 so clients do not tell the user to re-enter a working key; the
        // request still fails over because the error stays retryable.
        match entitlement_kind(body_text, &msg) {
            Some("billing") => WiwiError::retryable(
                402,
                "permission_error",
                format!("{provider} requires billing ({status}): {msg}"),
            ),
            Some("policy") => WiwiError::retryable(
                403,
                "permission_error",
                format!("{provider} denied access ({status}): {msg}"),
            ),
            Some("network") => {
                // The egress address was flagged, not the key. Retrying the
                // SAME exit cannot succeed, but a fallback group on another
                // provider can, so it stays retryable; `egress_scoped` marks
                // it as the one class an egress pool can answer (AUDIT #557).
                let mut e = WiwiError::retryable(
                    403,
                    "permission_error",
                    format!("{provider} blocked this network ({status}): {msg}"),
                );
                e.egress_scoped = true;
                e
            }
            _ => WiwiError::retryable(
                status,
                "authentication_error",
                format!("{provider} rejected credentials ({status}): {msg}"),
            ),
        }
    } else if status == 429 {
        // A 429 that names a quota/billing condition is a statement about an
        // allowance, not this credential's health (the sibling of AUDIT
        // #469, which only covered a 429 that states no window at all).
        if is_quota_refusal(body_text, "") {
            WiwiError::retryable(
                402,
                "permission_error",
                format!("{provider} quota exhausted ({status}): {msg}"),
            )
        } else {
            WiwiError::retryable(
                429,
                "rate_limit_error",
                format!("{provider} rate limited: {msg}"),
            )
        }
    } else if status == 504 {
        WiwiError::retryable(504, "timeout", format!("{provider} timed out: {msg}"))
    } else if status == 529 {
        // 529 is Anthropic's own overload signal, NOT a generic 5xx. It used
        // to share an arm with 500/502/503 and destroyed BOTH the status and
        // the vendor's own type. Stays retryable (AUDIT #476).
        WiwiError::retryable(
            529,
            "overloaded_error",
            format!("{provider} overloaded ({status}): {msg}"),
        )
    } else if status == 408 || status == 500 || status == 502 || status == 503 {
        WiwiError::retryable(
            502,
            "api_connection_error",
            format!("{provider} error {status}: {msg}"),
        )
    } else if status == 400
        && (msg.to_ascii_lowercase().contains("context")
            || msg.to_ascii_lowercase().contains("maximum")
            || msg.to_ascii_lowercase().contains("too long"))
    {
        WiwiError::new(400, "context_window_exceeded", msg)
    } else if status == 400
        && CHANNEL_REFUSAL_MARKERS
            .iter()
            .any(|m| msg.to_ascii_lowercase().contains(m))
    {
        // A channel refusal is not a malformed request: the same body sails
        // through on a different deployment. permission_error (not
        // authentication_error) so the key pool is left alone, retryable so
        // the router drains its fallback queue (AUDIT #487).
        WiwiError::retryable(
            400,
            "permission_error",
            format!("{provider} refused this client/channel: {msg}"),
        )
    } else if status == 400 {
        WiwiError::new(400, "invalid_request_error", format!("{provider}: {msg}"))
    } else {
        WiwiError {
            retryable: status >= 500,
            ..WiwiError::new(
                502,
                "api_error",
                format!("{provider} error {status}: {msg}"),
            )
        }
    }
}

/// Port of `ProviderKeyRef`.
#[derive(Debug, Clone)]
pub struct ProviderKeyRef {
    pub label: String,
    pub secret: String,
}

impl ProviderKeyRef {
    pub fn new(label: impl Into<String>, secret: impl Into<String>) -> Self {
        ProviderKeyRef {
            label: label.into(),
            secret: secret.into(),
        }
    }
}

/// Port of `recovery.build_url` — resolve the upstream URL for a call,
/// appending the credential for providers that need it in the querystring
/// (Gemini) and honoring an adapter-declared `build_url_for_key` override.
pub fn build_request_url(
    adapter: &dyn ProviderAdapter,
    base_url: &str,
    model_id: &str,
    provider_type: &str,
    stream: bool,
    key: &ProviderKeyRef,
) -> String {
    if let Some(url) = adapter.build_url_for_key(base_url, model_id, stream, key) {
        return url;
    }
    let mut url = adapter.build_url(base_url, model_id, stream);
    if provider_type == "gemini" && (url.ends_with("?key=") || url.ends_with("&key=")) {
        url.push_str(&key.secret);
    }
    url
}

/// Port of `coerce_args_fragment` — normalize a provider's tool-args fragment
/// to the `str` the contract requires (a non-string fragment crashed the
/// stream after the client had already received a 200, AUDIT #124).
/// Args-as-object gateways send a real dict, which is re-serialized; every
/// other non-string shape is unparseable and becomes "".
pub fn coerce_args_fragment(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Object(o) => serde_json::to_string(o).unwrap_or_default(),
        _ => String::new(),
    }
}

/// Port of `as_dict` — return *value* when it is a dict, else `{}`. An
/// explicit JSON null passes `data.get("usage") or {}` straight through in
/// Python and the next `.get` raises; `_decode_response_guarded` would turn
/// that into a retryable 502 charged to key health (AUDIT #247).
pub fn as_dict(value: &Value) -> &Map<String, Value> {
    static EMPTY: LazyLock<Map<String, Value>> = LazyLock::new(Map::new);
    match value {
        Value::Object(m) => m,
        _ => &EMPTY,
    }
}

/// Port of `as_list` — return *value* when it is a list, else `[]`
/// (AUDIT #247/#224).
pub fn as_list(value: &Value) -> &[Value] {
    static EMPTY: LazyLock<Vec<Value>> = LazyLock::new(Vec::new);
    match value {
        Value::Array(a) => a,
        _ => &EMPTY,
    }
}

/// Port of `as_str` — return *value* when it is a `str`, else *default*
/// (AUDIT #232: an explicit JSON null reached the IR as None and the client
/// received `"name": null`).
pub fn as_str(value: &Value, default: &str) -> String {
    match value {
        Value::String(s) => s.clone(),
        _ => default.to_string(),
    }
}

/// Port of `take_adapter_warnings` — drain an adapter's advisory translation
/// warnings. Some IR constructs have no representation on a given provider;
/// the adapter logs those for operators, and this channel surfaces them to
/// the CALLER who set the constraint (AUDIT #498).
pub fn take_adapter_warnings(warnings: &mut Vec<String>) -> Vec<String> {
    std::mem::take(warnings)
}

/// Port of `WarningMixin` — the caller-visible translation-warning channel.
/// A previous request's warning must never ride along on the next one (the
/// singleton is handed out reset; a stale warning would be attributed to a
/// request that never hit the condition).
pub trait WarningChannel {
    fn translation_warnings(&mut self) -> &mut Vec<String>;

    fn reset_warnings(&mut self) {
        self.translation_warnings().clear();
    }

    fn warn(&mut self, message: impl Into<String>) {
        let message = message.into();
        if message.is_empty() {
            return;
        }
        self.translation_warnings().push(message);
    }
}

/// Port of `ProviderAdapter` (Protocol → trait). Adapters are stateful (the
/// Python adapters hold per-stream decode state across awaits and a
/// translation-warning list), so the encode/decode methods take `&mut self`
/// and the registry hands out fresh instances per request (`fresh_adapter`
/// semantics).
pub trait ProviderAdapter: Send {
    fn provider_type(&self) -> &'static str;

    /// WebSocket endpoint for a Realtime-style session, or None. A method,
    /// not an attribute: the answer depends on the deployment's configured
    /// `base_url`; None means the provider has no such surface and the
    /// /v1/realtime route refuses it with a 501.
    fn realtime_url(&self, _base_url: &str) -> Option<String> {
        None
    }

    fn headers(&self, key: &ProviderKeyRef) -> HashMap<String, String>;

    fn build_url(&self, base_url: &str, model_id: &str, stream: bool) -> String;

    /// `deployment_params` carries the DeploymentParams fields the gateway
    /// merged (max_tokens override, extra_headers, extra_body, drop_params,
    /// provider_type, ...).
    fn encode_request(
        &mut self,
        req: &IRRequest,
        model_id: &str,
        deployment_params: &Map<String, Value>,
    ) -> Map<String, Value>;

    fn decode_response(&mut self, status: u16, body: &[u8]) -> AssistantTurn;

    fn decode_stream_event(&mut self, event: &str, data: &str) -> Vec<IRStreamDelta>;

    /// Reset per-request state (the Python `reset()`; the shared singleton
    /// is handed out reset).
    fn reset(&mut self);

    /// Optional per-key URL hook (Gemini appends the credential; adapters
    /// with a `build_url_for_key` override own it). Mirrors
    /// `getattr(adapter, "build_url_for_key", None)`.
    fn build_url_for_key(
        &self,
        _base_url: &str,
        _model_id: &str,
        _stream: bool,
        _key: &ProviderKeyRef,
    ) -> Option<String> {
        None
    }

    /// Streaming-only upstreams (force_stream adapters, e.g. OpenCode).
    fn force_stream(&self) -> bool {
        false
    }

    /// Drain the caller-visible translation warnings the adapter collected
    /// (`take_adapter_warnings` in the Python).
    fn take_warnings(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// Whether the upstream honours a top-level `top_k` sampling parameter.
    fn supports_top_k(&self) -> bool {
        false
    }

    /// Whether this provider, serving `model_id`, natively speaks the
    /// Anthropic Messages dialect (`ProviderAdapter.speaks_messages`).
    /// Default False; adapters that speak Messages override it.
    fn speaks_messages(&self, _model_id: &str) -> bool {
        false
    }

    /// Hand the encoded request body to adapters whose DECODE path needs it
    /// (NIM's native-tool parser reads the tool schemas back out). The Python
    /// calls this through `getattr(adapter, "set_tool_context", None)`.
    fn set_tool_context(&mut self, _body: &Map<String, Value>) {}
}

// The OpenAI-2026 platform params that ride `Request.extras` (the IR does not
// model them) and that an OpenAI-shaped upstream honours and bills for.
// Kept here rather than in one adapter because BOTH layers need it: the
// OpenAI-shaped adapters forward them, and the Anthropic/Gemini adapters must
// report that they cannot (AUDIT #501).
pub fn openai_platform_params() -> &'static HashSet<&'static str> {
    static PARAMS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
        [
            "user",
            "frequency_penalty",
            "presence_penalty",
            "logit_bias",
            "service_tier",
            "store",
            "prediction",
            "modalities",
            "verbosity",
            "safety_identifier",
            "prompt_cache_key",
            "web_search_options",
            "logprobs",
            "top_logprobs",
        ]
        .into_iter()
        .collect()
    });
    &PARAMS
}

/// Port of `unhonoured_platform_params` — the OpenAI-2026 platform params in
/// *extras* that a non-OpenAI backend drops. Returns the sorted names, so a
/// caller-facing message is deterministic.
pub fn unhonoured_platform_params(extras: &Map<String, Value>) -> Vec<String> {
    let params = openai_platform_params();
    let mut names: Vec<String> = extras
        .keys()
        .filter(|k| params.contains(k.as_str()))
        .cloned()
        .collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scrubs_credentials() {
        assert_eq!(
            scrub_credentials("Invalid API key: sk-live-abcdefgh12345"),
            "Invalid API key: sk-***"
        );
        assert_eq!(
            scrub_credentials("bad AIzaSyD-12345678 token"),
            "bad AIza*** token"
        );
        assert_eq!(scrub_credentials("ya29.A0asdfghjklzxcv"), "ya29.***");
        assert_eq!(scrub_credentials("bearer abcdef123456xyz"), "Bearer ***");
        // Query-param/assignment forms scrub (group 1 preserved).
        assert_eq!(scrub_credentials("key=supersecret123"), "key=***");
        assert_eq!(scrub_credentials("api_key: supersecret123"), "api_key: ***");
        // A JSON-quoted key name has a quote between name and colon, which
        // the pattern does not span — parity with the Python (verified).
        assert_eq!(
            scrub_credentials(r#"{"api_key": "supersecret123"}"#),
            r#"{"api_key": "supersecret123"}"#
        );
        // Non-credential text passes through.
        assert_eq!(scrub_credentials("plain old error"), "plain old error");
    }

    #[test]
    fn extracts_nested_error_messages() {
        // OpenAI shape.
        let b = r#"{"error": {"message": "bad key"}}"#;
        assert_eq!(extract_error_message(b), "bad key");
        // OpenRouter metadata.raw wins over the useless wrapper.
        let b = r#"{"error": {"message": "Provider returned error",
            "metadata": {"provider_name": "acme", "raw": "oom"}}}"#;
        assert_eq!(
            extract_error_message(b),
            "Provider returned error (acme: oom)"
        );
        // Anthropic shape.
        let b = r#"{"type": "error", "error": {"message": "overloaded"}}"#;
        assert_eq!(extract_error_message(b), "overloaded");
        // Non-object bodies degrade to the raw text.
        assert_eq!(extract_error_message("null"), "null");
        assert_eq!(extract_error_message("Gateway Timeout"), "Gateway Timeout");
        // Message string at error level.
        let b = r#"{"error": "nope"}"#;
        assert_eq!(extract_error_message(b), "nope");
    }

    #[test]
    fn extracts_error_types() {
        assert_eq!(
            extract_error_type(r#"{"type":"error","error":{"type":"FreeTierError"}}"#),
            "FreeTierError"
        );
        assert_eq!(
            extract_error_type(r#"{"error":{"code":"EQuota"}}"#),
            "EQuota"
        );
        assert_eq!(extract_error_type("not json"), "");
        assert_eq!(extract_error_type(r#"{"type":"error"}"#), "");
        assert_eq!(extract_error_type(r#"{"other":1}"#), "");
    }

    #[test]
    fn retry_window_extraction() {
        let b =
            r#"{"type":"error","error":{"type":"FreeUsageLimitError","retryAfterMs":32217000}}"#;
        assert_eq!(extract_retry_window(b), Some(32217.0));
        let b = r#"{"retryAfter": 30}"#;
        assert_eq!(extract_retry_window(b), Some(30.0));
        // Booleans are not numbers here.
        assert_eq!(extract_retry_window(r#"{"retryAfter": true}"#), None);
        assert_eq!(extract_retry_window("garbage"), None);
    }

    #[test]
    fn classification_401_403() {
        // Genuine auth failure.
        let e = error_from_provider_status(401, r#"{"error":{"message":"bad key"}}"#, "p");
        assert_eq!(
            (e.status, e.etype.as_str(), e.retryable),
            (401, "authentication_error", true)
        );
        assert_eq!(status_for_key_pool(&e), Some(401));
        // Billing refusal → 402 permission_error, key pool untouched.
        let e = error_from_provider_status(
            403,
            r#"{"type":"error","error":{"type":"FreeTierError","message":"free tier can only be used from within OpenCode"}}"#,
            "p",
        );
        assert_eq!((e.status, e.etype.as_str()), (402, "permission_error"));
        assert_eq!(e.upstream_type.as_deref(), Some("FreeTierError"));
        assert_eq!(status_for_key_pool(&e), None);
        // Policy refusal → 403 permission_error.
        let e = error_from_provider_status(403, r#"{"error":{"type":"RegionError"}}"#, "p");
        assert_eq!((e.status, e.etype.as_str()), (403, "permission_error"));
        // Network refusal → egress_scoped.
        let e = error_from_provider_status(
            403,
            r#"{"error":{"message":"we've detected abusive traffic from this IP"}}"#,
            "p",
        );
        assert!(e.egress_scoped);
        assert_eq!(e.etype, "permission_error");
    }

    #[test]
    fn classification_429_529_400s() {
        // Quota-marker 429 → 402 with body window.
        let e = error_from_provider_status(
            429,
            r#"{"type":"error","error":{"type":"FreeUsageLimitError","retryAfterMs":32217000}}"#,
            "p",
        );
        assert_eq!((e.status, e.etype.as_str()), (402, "permission_error"));
        assert_eq!(e.retry_after, Some(32217.0));
        // Plain 429.
        let e = error_from_provider_status(429, r#"{"error":{"message":"slow down"}}"#, "p");
        assert_eq!((e.status, e.etype.as_str()), (429, "rate_limit_error"));
        assert_eq!(status_for_key_pool(&e), Some(429));
        // 529 keeps Anthropic's own overload signal (AUDIT #476).
        let e = error_from_provider_status(
            529,
            r#"{"type":"error","error":{"type":"overloaded_error"}}"#,
            "p",
        );
        assert_eq!((e.status, e.etype.as_str()), (529, "overloaded_error"));
        // Context-window 400.
        let e =
            error_from_provider_status(400, r#"{"error":{"message":"prompt is too long"}}"#, "p");
        assert_eq!(e.etype, "context_window_exceeded");
        // Channel refusal 400: retryable permission_error (AUDIT #487).
        let e =
            error_from_provider_status(400, r#"{"error":{"message":"unapproved channel"}}"#, "p");
        assert_eq!((e.etype.as_str(), e.retryable), ("permission_error", true));
        // Generic 400.
        let e = error_from_provider_status(400, r#"{"error":{"message":"bad shape"}}"#, "p");
        assert_eq!(
            (e.etype.as_str(), e.retryable),
            ("invalid_request_error", false)
        );
    }

    #[test]
    fn retry_window_edge_cases() {
        // Snake-case ms key and mixed-case keys are matched case-insensitively.
        assert_eq!(
            extract_retry_window(r#"{"retry_after_ms": 2500}"#),
            Some(2.5)
        );
        assert_eq!(
            extract_retry_window(r#"{"RetryAfterSeconds": 1.5}"#),
            Some(1.5)
        );
        // Top-level scope wins over nested `error` scope.
        assert_eq!(
            extract_retry_window(r#"{"retryAfter": 5, "error": {"retryAfterMs": 1000}}"#),
            Some(5.0)
        );
        // Negative windows clamp to 0.0; strings/null/bools are ignored.
        assert_eq!(extract_retry_window(r#"{"retryAfter": -3}"#), Some(0.0));
        assert_eq!(
            extract_retry_window(r#"{"retryAfter": "30", "error": {"retry_after": 7}}"#),
            Some(7.0)
        );
        assert_eq!(extract_retry_window(r#"[{"retryAfter": 5}]"#), None);
        assert_eq!(extract_retry_window(""), None);
    }

    #[test]
    fn classification_full_status_table() {
        let body = r#"{"error":{"message":"nope"}}"#;
        for status in [402u16, 404, 409, 422] {
            let e = classify_provider_status(status, body, "prov");
            assert_eq!(
                (e.status, e.etype.as_str(), e.retryable),
                (502, "api_error", false),
                "{status}"
            );
            assert_eq!(e.message, format!("prov error {status}: nope"));
        }
        for status in [501u16, 599] {
            let e = classify_provider_status(status, body, "prov");
            assert_eq!(
                (e.status, e.etype.as_str(), e.retryable),
                (502, "api_error", true)
            );
        }
        for status in [408u16, 500, 502, 503] {
            let e = classify_provider_status(status, body, "prov");
            assert_eq!(
                (e.status, e.etype.as_str(), e.retryable),
                (502, "api_connection_error", true)
            );
        }
        let e = classify_provider_status(504, body, "prov");
        assert_eq!((e.status, e.etype.as_str()), (504, "timeout"));
        // Empty extraction falls back to "<provider> returned HTTP <status>".
        let e = classify_provider_status(503, "", "prov");
        assert_eq!(e.message, "prov error 503: prov returned HTTP 503");
        // Non-dict JSON body uses raw text as message.
        let e = classify_provider_status(404, "null", "prov");
        assert_eq!(e.message, "prov error 404: null");
        // 402 body retry window decorates retry_after via full entry point.
        let e = error_from_provider_status(402, r#"{"retry_after": 12}"#, "prov");
        assert_eq!(e.retry_after, Some(12.0));
        // 400 context keyword precedence and case-insensitive match.
        for m in [
            "maximum tokens exceeded",
            "CONTEXT length",
            "input too long",
        ] {
            let b = serde_json::json!({"error": {"message": m}}).to_string();
            let e = classify_provider_status(400, &b, "p");
            assert_eq!(
                (e.etype.as_str(), e.retryable),
                ("context_window_exceeded", false)
            );
        }
        let e = classify_provider_status(
            400,
            r#"{"error":{"message":"ILLEGAL API INVOCATION"}}"#,
            "p",
        );
        assert_eq!((e.etype.as_str(), e.retryable), ("permission_error", true));
    }

    #[test]
    fn message_extraction_edge_cases() {
        // Truncates to 500 characters (Unicode-safe code points).
        let long = "é".repeat(600);
        assert_eq!(extract_error_message(&long).chars().count(), 500);
        // metadata.raw equal to msg does not duplicate; missing provider_name -> upstream.
        let b = r#"{"error":{"message":"same","metadata":{"raw":"same"}}}"#;
        assert_eq!(extract_error_message(b), "same");
        let b = r#"{"error":{"message":"outer","metadata":{"raw":"inner"}}}"#;
        assert_eq!(extract_error_message(b), "outer (upstream: inner)");
        // Non-string provider_name falls back to upstream.
        let b = r#"{"error":{"message":"outer","metadata":{"raw":"inner","provider_name":7}}}"#;
        assert_eq!(extract_error_message(b), "outer (upstream: inner)");
        // Empty error.message with metadata does not emit metadata; falls back to body.
        let b = r#"{"error":{"message":"","metadata":{"raw":"inner"}}}"#;
        assert_eq!(extract_error_message(b), b);
        // `detail` arrays are NOT special-cased in Python: whole body is returned.
        let b = r#"{"detail":[{"msg":"field required"}]}"#;
        assert_eq!(extract_error_message(b), b);
        // Credentials inside extracted message are scrubbed.
        let b = r#"{"error":"Invalid key sk-live-abcdef123456789"}"#;
        assert_eq!(extract_error_message(b), "Invalid key sk-***");
    }

    #[test]
    fn total_helpers() {
        assert_eq!(as_dict(&json!(null)).len(), 0);
        assert_eq!(as_dict(&json!({"a": 1})).len(), 1);
        assert!(as_list(&json!(null)).is_empty());
        assert_eq!(as_list(&json!([1, 2])).len(), 2);
        assert_eq!(as_str(&json!(null), "x"), "x");
        assert_eq!(as_str(&json!("y"), "x"), "y");
        assert_eq!(coerce_args_fragment(&json!({"a": 1})), r#"{"a":1}"#);
        assert_eq!(coerce_args_fragment(&json!(true)), "");
    }

    #[test]
    fn platform_params() {
        let mut extras = Map::new();
        extras.insert("logit_bias".to_string(), json!(1));
        extras.insert("zzz_custom".to_string(), json!(2));
        extras.insert("user".to_string(), json!("u"));
        assert_eq!(
            unhonoured_platform_params(&extras),
            vec!["logit_bias".to_string(), "user".to_string()]
        );
        assert!(unhonoured_platform_params(&Map::new()).is_empty());
    }
}
