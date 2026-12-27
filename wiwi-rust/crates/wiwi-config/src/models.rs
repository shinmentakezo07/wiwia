//! Port of the Pydantic v2 config models from `wiwi/config.py`:
//! `PROVIDER_TYPES`, `KeyDef`, `ProviderDef`, `DeploymentParams`,
//! `ModelEntry`, `ModelAliasEntry` + the `model_group_alias` coercion
//! helpers, `RouterSettings`, `RealtimeSettings`, `CacheSettings`,
//! `HealerSettings`, `GeneralSettings`, `WiwiSettings`, `TelemetrySettings`
//! and `WiwiConfig` itself.
//!
//! Porting conventions (binding for this crate):
//! * Pydantic `field_validator` → post-load `validate()` methods called by
//!   `WiwiConfig::validate` (which `load_config` runs after
//!   deserialization). Errors are `ConfigError`s carrying the Pydantic-style
//!   `invalid config at '<loc>': <msg>` location prefix.
//! * `model_validator(mode="after")` → the same `validate()` pass; the
//!   mutating ones (`_fill_provider_timeouts`, `alias_id` normalization,
//!   `probation_weight` clamp, `database_url` default) take `&mut self`.
//! * `Literal[...]` → enums with serde renames; every defaulted struct has a
//!   manual `Default` impl (the derive would give 0/""/false).
//! * The one `mode="before"` coercion (`trusted_proxies` from a
//!   comma/whitespace string) is a custom serde deserializer.

use std::collections::{HashMap, HashSet};
use std::fmt;

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value as JsonValue};

use crate::error::ConfigError;
use crate::interpolate::split_env_list;

// Every provider type that ships with wiwi. This is the single source of
// truth — the router (catalog), the admin API (add/patch validation), and the
// config schema all reference this list so a new provider type can't be added
// in one place without the others noticing. Mirrors registry.get_adapter().
pub const PROVIDER_TYPES: &[&str] = &[
    "openai",
    "anthropic",
    "gemini",
    "openai-compatible",
    "openrouter",
    "gmicloud",
    "bai",
    "nvidia-nim",
    "cline",
    "opencode",
    "hermes",
    "ifm",
];

/// Port of `Literal[PROVIDER_TYPES]` — the `provider:` field of a provider
/// account definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProviderType {
    #[serde(rename = "openai")]
    Openai,
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "gemini")]
    Gemini,
    #[serde(rename = "openai-compatible")]
    OpenaiCompatible,
    #[serde(rename = "openrouter")]
    Openrouter,
    #[serde(rename = "gmicloud")]
    Gmicloud,
    #[serde(rename = "bai")]
    Bai,
    #[serde(rename = "nvidia-nim")]
    NvidiaNim,
    #[serde(rename = "cline")]
    Cline,
    #[serde(rename = "opencode")]
    Opencode,
    #[serde(rename = "hermes")]
    Hermes,
    #[serde(rename = "ifm")]
    Ifm,
}

impl ProviderType {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProviderType::Openai => "openai",
            ProviderType::Anthropic => "anthropic",
            ProviderType::Gemini => "gemini",
            ProviderType::OpenaiCompatible => "openai-compatible",
            ProviderType::Openrouter => "openrouter",
            ProviderType::Gmicloud => "gmicloud",
            ProviderType::Bai => "bai",
            ProviderType::NvidiaNim => "nvidia-nim",
            ProviderType::Cline => "cline",
            ProviderType::Opencode => "opencode",
            ProviderType::Hermes => "hermes",
            ProviderType::Ifm => "ifm",
        }
    }

    /// Parse a wire spelling; `None` for anything unknown (the admin API's
    /// add/patch validation surfaces the error).
    pub fn parse(s: &str) -> Option<ProviderType> {
        Some(match s {
            "openai" => ProviderType::Openai,
            "anthropic" => ProviderType::Anthropic,
            "gemini" => ProviderType::Gemini,
            "openai-compatible" => ProviderType::OpenaiCompatible,
            "openrouter" => ProviderType::Openrouter,
            "gmicloud" => ProviderType::Gmicloud,
            "bai" => ProviderType::Bai,
            "nvidia-nim" => ProviderType::NvidiaNim,
            "cline" => ProviderType::Cline,
            "opencode" => ProviderType::Opencode,
            "hermes" => ProviderType::Hermes,
            "ifm" => ProviderType::Ifm,
            _ => return None,
        })
    }
}

/// `dict[str, str]` (insertion-ordered, matching Python dict ordering; the
/// JSON `Map` only carries `serde_json::Value`s, so typed dicts use
/// IndexMap).
pub type StringMap = IndexMap<String, String>;
/// `dict[str, list[str]]`.
pub type StringListMap = IndexMap<String, Vec<String>>;
/// `dict[str, str | ModelAliasEntry]` (`router_settings.model_group_alias`).
pub type AliasMap = IndexMap<String, AliasValue>;
/// `dict[str, Any]`.
pub type JsonMap = Map<String, JsonValue>;

// -- serde default helpers (manual where the derive is wrong) ----------------

fn default_true() -> bool {
    true
}

fn default_int_one() -> i64 {
    1
}

fn default_key_label() -> String {
    "default".to_string()
}

/// Build the Pydantic-style error: `invalid config at '<loc>': <msg>`.
fn at(loc: &str, msg: impl fmt::Display) -> ConfigError {
    ConfigError::new(format!("invalid config at '{loc}': {msg}"))
}

/// `at("<root>", ...)` — what a `model_validator` failure wraps as.
fn at_root(msg: impl fmt::Display) -> ConfigError {
    at("<root>", msg)
}

/// Python's `{s!r}` formatting (single quotes) for operator-facing messages.
fn py_repr(s: &str) -> String {
    format!("'{s}'")
}

/// Port of `KeyDef`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyDef {
    #[serde(default = "default_key_label")]
    pub label: String,
    pub key: String,
    #[serde(default = "default_int_one")]
    pub weight: i64,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl KeyDef {
    /// Field validators `_key_required` + `_weight_positive`.
    fn validate(&self, loc: &str) -> Result<(), ConfigError> {
        if self.key.trim().is_empty() {
            return Err(at(
                &format!("{loc}.key"),
                "provider key entry needs a non-empty 'key'",
            ));
        }
        // Reject a non-positive weight. Smooth WRR adds every candidate's
        // weight to its deficit each round, so a `0` or negative entry turns
        // a whole pool's traffic into "whoever the max lands on" — at
        // `weight: -1` the healthy peer's deficit goes *negative* and it is
        // starved forever while the negative key absorbs 100% of traffic
        // (AUDIT #306). The admin API already clamps to `>= 1`; the config
        // path was the inconsistent one.
        if self.weight < 1 {
            return Err(at(&format!("{loc}.weight"), "key weight must be >= 1"));
        }
        Ok(())
    }
}

/// Port of `ProviderDef`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderDef {
    pub name: String,
    pub provider: ProviderType,
    #[serde(default)]
    pub base_url: Option<String>,
    /// `None` = not set here; `WiwiConfig`'s `_fill_provider_timeouts`
    /// resolves it to `router_settings.timeout` before anything reads it.
    #[serde(default)]
    pub timeout_s: Option<f64>,
    #[serde(default)]
    pub extra_headers: StringMap,
    /// When `true` (default), keys are selected via smooth weighted
    /// round-robin. When `false`, keys are used sequentially (first
    /// available, in label order).
    #[serde(default = "default_true")]
    pub round_robin: bool,
    /// `false` takes the whole account out of rotation without deleting it
    /// or touching its keys: every deployment backed by this provider
    /// reports unavailable and pick_key refuses it. The admin PATCH
    /// persists the flag, so a disabled account stays disabled across a
    /// restart.
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub keys: Vec<KeyDef>,
    /// Optional caller-facing alias for this account. When set, clients can
    /// request a model by the alias id and the router will resolve it to a
    /// model_name the same way `model_group_alias` does. Multiple providers
    /// that share an alias automatically pool into a single cross-provider
    /// weighted round-robin for any model_name they both serve.
    #[serde(default)]
    pub alias_id: Option<String>,
}

impl ProviderDef {
    /// Field validators `_need_keys` + `_alias_id_format` (the latter
    /// mutates: trimmed-empty → `None`).
    fn validate(&mut self, loc: &str) -> Result<(), ConfigError> {
        if self.keys.is_empty() {
            return Err(at(
                &format!("{loc}.keys"),
                "provider needs at least one key entry",
            ));
        }
        for (j, k) in self.keys.iter().enumerate() {
            k.validate(&format!("{loc}.keys.{j}"))?;
        }
        // alias_id: strip; empty → None; whitespace inside → error.
        if let Some(alias) = self.alias_id.take() {
            let trimmed = alias.trim();
            if trimmed.is_empty() {
                self.alias_id = None;
            } else if trimmed.chars().any(char::is_whitespace) {
                self.alias_id = Some(alias);
                return Err(at(
                    &format!("{loc}.alias_id"),
                    "alias_id must not contain whitespace",
                ));
            } else {
                self.alias_id = Some(trimmed.to_string());
            }
        }
        Ok(())
    }
}

/// Port of `DeploymentParams`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeploymentParams {
    /// provider account name from `providers:`
    pub provider: String,
    /// provider-native model id, e.g. "gpt-4o" or "anthropic/claude-..."
    /// style id
    pub model: String,
    #[serde(default = "default_int_one")]
    pub weight: i64,
    #[serde(default)]
    pub max_tokens: Option<i64>,
    #[serde(default)]
    pub rpm: Option<i64>,
    #[serde(default)]
    pub tpm: Option<i64>,
    /// Concurrency ceiling for deployments of this model. Overrides
    /// `router_settings.max_inflight` for this model alone, so one expensive
    /// model can be capped harder than its siblings on the same provider.
    #[serde(default)]
    pub max_inflight: Option<i64>,
    #[serde(default)]
    pub timeout: Option<f64>,
    #[serde(default)]
    pub extra_headers: StringMap,
    /// Extra JSON fields merged into the upstream request body at encode
    /// time. Used for provider-specific routing knobs, e.g. OpenRouter's
    /// `provider` object: `extra_body: {provider: {only: ["gmicloud"]}}`.
    #[serde(default)]
    pub extra_body: JsonMap,
    /// Anthropic prompt caching: opt-in injection of `cache_control`
    /// breakpoints on the STABLE prefix (last tool def + last system block).
    /// The trailing user turn is deliberately never marked — it varies per
    /// request, and a breakpoint on changing content writes a new cache
    /// entry every call and never reads one (you pay the 1.25x write
    /// premium forever). Only worth enabling when the prefix is genuinely
    /// reused across calls.
    #[serde(default)]
    pub prompt_cache: bool,
    /// Minimum estimated prefix tokens before a breakpoint is added.
    /// Anthropic silently skips caching below a model-specific minimum
    /// (512-4096), so marking a short prefix is a write that will never be
    /// read. `None` = the adapter default (1024).
    #[serde(default)]
    pub prompt_cache_min_tokens: Option<i64>,
    /// OpenCode Zen free-tier fingerprint: inject the client's inert
    /// `read`/`shell` decoy tools into `*-free` requests and filter out any
    /// call that comes back aimed at one. **On by default** — the upstream
    /// gate is real, and a free-model request without them answers
    /// `403 FreeTierError`. Set `false` for a deployment that serves only
    /// paid models.
    #[serde(default = "default_true")]
    pub opencode_free_tier_cloak: bool,
}

impl DeploymentParams {
    /// Field validators `_limits_must_be_positive` + `_weight_positive`.
    fn validate(&self, loc: &str) -> Result<(), ConfigError> {
        // Reject a non-positive cap instead of silently ignoring it.
        // `rpm: 0` reads as "no requests allowed" but the enforcement check
        // treats a falsy limit as "no cap", so a zero slipped through as an
        // unlimited deployment — the exact silent no-op AUDIT #101 is about.
        // A negative value has no sensible meaning at all.
        for (field, v) in [
            ("rpm", self.rpm),
            ("tpm", self.tpm),
            ("max_inflight", self.max_inflight),
        ] {
            if let Some(v) = v {
                if v <= 0 {
                    return Err(at(
                        &format!("{loc}.{field}"),
                        format!("{field} must be a positive integer"),
                    ));
                }
            }
        }
        // `weight` feeds the same smooth-WRR arithmetic as a key weight: a
        // `0` or negative entry does not merely go unserved, it *starves its
        // peers* while absorbing 100% of the group's traffic (AUDIT #306).
        // The admin Combos API clamps to `>= 1`; this keeps the YAML path
        // from accepting what the API rejects.
        if self.weight < 1 {
            return Err(at(&format!("{loc}.weight"), "weight must be >= 1"));
        }
        Ok(())
    }
}

/// Port of `ModelEntry`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub model_name: String,
    pub wiwi_params: DeploymentParams,
}

/// Port of `ModelAliasEntry` — rich-form entry in `model_group_alias`.
/// Modelled on shinway's `OAuthModelAlias`: `target` is the resolved group,
/// `force_mapping` controls whether the response echoes the client alias
/// (`true` — the wiwi/LiteLLM default) or reveals the resolved group
/// (`false`), `display_name` is an optional human label surfaced by the
/// admin UI and the public catalog, and `fork` is accepted for config parity
/// but is rejected by the admin endpoint until implemented.
///
/// `extra="forbid"` → `deny_unknown_fields`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelAliasEntry {
    pub target: String,
    #[serde(default = "default_true")]
    pub force_mapping: bool,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub fork: bool,
}

/// Port of the `str | ModelAliasEntry` union in
/// `router_settings.model_group_alias`. Values exist in three shapes
/// depending on where they came from: a plain string in YAML, a
/// `ModelAliasEntry` in the live router, and a JSON object in JSON and in
/// the DB overlay. Every consumer converts between them via the coercion
/// helpers below ([`coerce_alias_value`], [`alias_value_to_json`],
/// [`alias_value_eq`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AliasValue {
    Str(String),
    Entry(ModelAliasEntry),
}

/// Port of `coerce_alias_value` — normalize a `model_group_alias` value to
/// `str | ModelAliasEntry`.
///
/// * JSON string → `Str` (back-compat for plain YAML aliases).
/// * JSON object (from JSON / DB overlay) → validated as
///   `ModelAliasEntry`; returns `None` if the object is malformed (caller
///   treats as error).
/// * Anything else returns `None` (caller treats as error).
///
/// (Python also passes through an already-constructed `ModelAliasEntry`;
/// in the Rust port the parsed form *is* [`AliasValue::Entry`], so the JSON
/// object input is the raw counterpart.)
pub fn coerce_alias_value(v: &JsonValue) -> Option<AliasValue> {
    match v {
        JsonValue::String(s) => Some(AliasValue::Str(s.clone())),
        JsonValue::Object(_) => serde_json::from_value::<ModelAliasEntry>(v.clone())
            .ok()
            .map(AliasValue::Entry),
        _ => None,
    }
}

/// Port of `alias_value_to_json` — serialize a `model_group_alias` value for
/// JSON output. Plain strings pass through; `ModelAliasEntry` values are
/// dumped via serde so `/admin/models` and `/public/models` always emit a
/// consistent shape for clients to parse.
pub fn alias_value_to_json(v: &AliasValue) -> JsonValue {
    match v {
        AliasValue::Str(s) => JsonValue::String(s.clone()),
        AliasValue::Entry(e) => serde_json::to_value(e).unwrap_or(JsonValue::Null),
    }
}

/// Port of `alias_value_eq` — compare two alias values regardless of form
/// (str vs entry). Used to compute the overlay diff at write time without
/// spuriously re-persisting values that didn't change form. (Python also
/// accepts raw dicts here; a raw dict is exactly `alias_value_to_json` of
/// the entry it represents, so comparing the JSON forms covers it.)
pub fn alias_value_eq(a: &AliasValue, b: &AliasValue) -> bool {
    alias_value_to_json(a) == alias_value_to_json(b)
}

/// Port of `Literal["simple-shuffle", "least-busy", "latency-based"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RoutingStrategy {
    #[serde(rename = "simple-shuffle")]
    #[default]
    SimpleShuffle,
    #[serde(rename = "least-busy")]
    LeastBusy,
    #[serde(rename = "latency-based")]
    LatencyBased,
}

impl RoutingStrategy {
    pub fn as_str(&self) -> &'static str {
        match self {
            RoutingStrategy::SimpleShuffle => "simple-shuffle",
            RoutingStrategy::LeastBusy => "least-busy",
            RoutingStrategy::LatencyBased => "latency-based",
        }
    }
}

/// Port of `Literal["off", "content_only", "enabled"]` (mid-stream resume).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum StreamResume {
    #[serde(rename = "off")]
    #[default]
    Off,
    #[serde(rename = "content_only")]
    ContentOnly,
    #[serde(rename = "enabled")]
    Enabled,
}

impl StreamResume {
    pub fn as_str(&self) -> &'static str {
        match self {
            StreamResume::Off => "off",
            StreamResume::ContentOnly => "content_only",
            StreamResume::Enabled => "enabled",
        }
    }
}

/// Port of `Literal["any_error", "standard"]` (failover policy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum FailoverMode {
    #[serde(rename = "any_error")]
    #[default]
    AnyError,
    #[serde(rename = "standard")]
    Standard,
}

impl FailoverMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            FailoverMode::AnyError => "any_error",
            FailoverMode::Standard => "standard",
        }
    }
}

/// Port of `Literal["warn", "admit", "reject"]` — what a virtual key's
/// max_budget means when the resolved model has no pricing row (AUDIT #323).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UnpricedModelPolicy {
    #[default]
    Warn,
    Admit,
    Reject,
}

impl UnpricedModelPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            UnpricedModelPolicy::Warn => "warn",
            UnpricedModelPolicy::Admit => "admit",
            UnpricedModelPolicy::Reject => "reject",
        }
    }
}

/// Port of `RouterSettings`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RouterSettings {
    pub routing_strategy: RoutingStrategy,
    pub num_retries: i64,
    /// Gateway-wide per-request timeout, used for any provider that does
    /// not set its own `timeout_s` (resolved by
    /// `WiwiConfig::validate`'s `_fill_provider_timeouts`). A deployment's
    /// `wiwi_params.timeout` still overrides both.
    pub timeout: f64,
    pub allowed_fails: i64,
    pub cooldown_time: f64,
    pub fallbacks: StringListMap,
    pub context_window_fallbacks: StringListMap,
    pub model_group_alias: AliasMap,
    pub global_rpm: Option<i64>,
    pub global_tpm: Option<i64>,
    /// Streaming resilience: max seconds between upstream chunks.
    pub stream_idle_timeout_s: f64,
    /// Separate, much larger budget for the phase *before* the upstream
    /// produces its first content-bearing delta. Silence there is normal —
    /// a reasoning model (or a cache-miss prompt) can queue and think for
    /// minutes before the first token — so charging it against the
    /// inter-chunk watchdog cut healthy long generations at
    /// `stream_idle_timeout_s` (AUDIT #356). Once content has flowed the
    /// tight watchdog applies again: a gap that long mid-stream really is a
    /// dead connection. `<= 0` falls back to `stream_idle_timeout_s` (the
    /// pre-#356 behaviour).
    pub stream_first_chunk_timeout_s: f64,
    /// SSE keep-alive. Anthropic's wire has a named `ping` event for exactly
    /// this: a long thinking phase produces no upstream bytes, and an idle
    /// proxy/ALB reaps the connection mid-turn. Claude Code's SSE reader
    /// skips pings, and the official SDKs do too. 0 disables. Must stay
    /// below `stream_idle_timeout_s` to be useful — the gateway itself
    /// aborts the stream once the upstream has been silent that long.
    pub stream_ping_interval_s: f64,
    pub stream_loop_detection: bool,
    /// identical consecutive chunks before abort
    pub stream_loop_limit: i64,
    /// coalesce TextDeltas under backpressure
    pub stream_coalesce: bool,
    pub stream_coalesce_max_bytes: i64,
    pub stream_coalesce_max_ms: f64,
    /// Mid-stream failover: when an upstream dies after content has
    /// flowed, retry on a fallback deployment with the partial output
    /// prepended.
    pub stream_resume: StreamResume,
    /// how many mid-stream resume attempts
    pub stream_resume_max_retries: i64,
    /// SSE Last-Event-ID: assign monotonic event ids for client-side
    /// resumption. ON by default: the stream journal is on by default too,
    /// and a journal whose cursor the client cannot express is useless —
    /// with no `id:` line on the wire a reconnecting client cannot name the
    /// frame it stopped at, so the whole response is replayed and the
    /// client applies content it already has a second time (AUDIT #494).
    /// The ids cost ~8 bytes a frame.
    pub stream_event_ids: bool,
    /// Client-gone grace drain: on disconnect, keep pumping upstream for
    /// accurate billing. 0 = cancel immediately (current behavior).
    pub stream_grace_drain_s: f64,
    /// Concurrency ceiling per deployment. `None` (the default) is uncapped,
    /// which is today's behaviour; a deployment's own
    /// `wiwi_params.max_inflight` overrides this.
    pub max_inflight: Option<i64>,
    /// Retry-After advertised when every candidate is shedding.
    /// Deliberately short: a slot frees as soon as any in-flight request
    /// returns.
    pub inflight_retry_after_s: f64,
    /// Lane name -> share of a deployment's concurrency that lane may
    /// hold. Shares partition concurrency, so they must sum to at most 1.0.
    pub priority_lanes: IndexMap<String, f64>,
    pub default_lane: String,
    /// Pin a client session (x-wiwi-session-id) to the deployment that
    /// served it, so upstream prompt caches stay warm. Per-process, like
    /// the in-memory rate limiter and response cache.
    pub session_affinity: bool,
    pub session_affinity_ttl_s: f64,
    /// Prompt-prefix affinity: pin a stable (system prompt + tools) prefix
    /// to the deployment that served it, so the provider's own prompt cache
    /// keeps hitting. A preference, never a hard binding — cooldown,
    /// saturation and an empty pool all fall back to normal WRR.
    pub prefix_affinity: bool,
    pub prefix_affinity_ttl_s: f64,
    // Prometheus /metrics endpoint
    pub prometheus_enabled: bool,
    pub prometheus_path: String,
    /// Cycle rotation: every N successful requests served by the same
    /// provider or the same key, force the WRR cursor to advance so
    /// traffic actually rotates, not just spreads by weight. Set to 0 to
    /// disable the cadence and keep weight-driven WRR only.
    pub cycle_every_n: i64,
    /// Failover policy: "any_error" rotates to the next key on any non-200
    /// (counting consecutive fails so we can still permanently retire a
    /// key after a sustained auth failure); "standard" keeps the
    /// historical 429/5xx-only cooldown behaviour.
    pub failover_mode: FailoverMode,
    /// Consecutive failures before a key is permanently retired. Only
    /// relevant in "any_error" mode. 401/403 count twice.
    pub key_max_consecutive_fails: i64,
    /// Durable stream journal: encoded SSE frames are appended to a
    /// per-request JSONL file so a client that reconnects with
    /// `x-wiwi-stream-id` + `Last-Event-ID` can replay content even after
    /// a wiwi restart. Journals older than the TTL are swept at startup and
    /// opportunistically at finish.
    pub stream_journal_enabled: bool,
    pub stream_journal_dir: String,
    /// per docs: a few minutes per request id
    pub stream_journal_ttl_s: f64,
    /// per-journal byte cap
    pub stream_journal_max_bytes: i64,
}

impl Default for RouterSettings {
    fn default() -> Self {
        RouterSettings {
            routing_strategy: RoutingStrategy::SimpleShuffle,
            num_retries: 2,
            timeout: 120.0,
            allowed_fails: 3,
            cooldown_time: 30.0,
            fallbacks: StringListMap::new(),
            context_window_fallbacks: StringListMap::new(),
            model_group_alias: AliasMap::new(),
            global_rpm: None,
            global_tpm: None,
            stream_idle_timeout_s: 30.0,
            stream_first_chunk_timeout_s: 300.0,
            stream_ping_interval_s: 15.0,
            stream_loop_detection: true,
            stream_loop_limit: 100,
            stream_coalesce: false,
            stream_coalesce_max_bytes: 8192,
            stream_coalesce_max_ms: 50.0,
            stream_resume: StreamResume::Off,
            stream_resume_max_retries: 1,
            stream_event_ids: true,
            stream_grace_drain_s: 0.0,
            max_inflight: None,
            inflight_retry_after_s: 1.0,
            priority_lanes: IndexMap::new(),
            default_lane: "bulk".to_string(),
            session_affinity: false,
            session_affinity_ttl_s: 600.0,
            prefix_affinity: false,
            prefix_affinity_ttl_s: 600.0,
            prometheus_enabled: false,
            prometheus_path: "/metrics".to_string(),
            cycle_every_n: 3,
            failover_mode: FailoverMode::AnyError,
            key_max_consecutive_fails: 5,
            stream_journal_enabled: true,
            stream_journal_dir: ".wiwi/journals".to_string(),
            stream_journal_ttl_s: 600.0,
            stream_journal_max_bytes: 1_048_576,
        }
    }
}

impl RouterSettings {
    /// Field validators: `_lane_shares_are_sane`,
    /// `_resilience_knobs_must_not_be_negative`,
    /// `_prometheus_path_is_literal`.
    fn validate(&self) -> Result<(), ConfigError> {
        // Reject lane shares that partition nothing or over-subscribe.
        // A share of 0 or >1 is a typo that would read as "no capacity" or
        // "more than all of it". Shares summing above 1.0 is the more
        // dangerous shape: it reads like a weighting scheme, so every lane
        // would be admitted at full capacity and the lane boundary would
        // silently never bind. Under-subscription is legitimate — it
        // leaves the top lane headroom for burst.
        if !self.priority_lanes.is_empty() {
            for (name, share) in &self.priority_lanes {
                if name.is_empty() || !(*share > 0.0 && *share <= 1.0) {
                    return Err(at(
                        "router_settings.priority_lanes",
                        format!(
                            "priority_lanes[{}]{}: share must be in (0, 1]",
                            py_repr(name),
                            share
                        ),
                    ));
                }
            }
            let total: f64 = self.priority_lanes.values().sum();
            if total > 1.0 + 1e-9 {
                return Err(at(
                    "router_settings.priority_lanes",
                    format!(
                        "priority_lanes shares sum to {total:.3} > 1.0: lanes partition \
                         concurrency, they do not create it"
                    ),
                ));
            }
        }
        // Reject a NEGATIVE resilience knob instead of silently degrading
        // (AUDIT #382): each one names a count of attempts or failures, and
        // `num_retries: -1` for one makes the retry loop empty — a 503 on
        // every call from a single typo in the YAML. Zero is NOT rejected:
        // it is a legitimate setting for every one of them
        // (`num_retries: 0` still runs `max(num_retries + 1, 2)` attempts,
        // AUDIT #597; `stream_loop_limit: 0` disables loop detection; ...).
        // The sibling validators on DeploymentParams and KeyDef reject zero
        // as well — but those knobs are LIMITS, where zero means "no
        // requests allowed" and the code treats a falsy limit as "no cap",
        // so zero there is a silent no-op (AUDIT #101).
        for (field, v) in [
            ("num_retries", self.num_retries),
            ("allowed_fails", self.allowed_fails),
            ("key_max_consecutive_fails", self.key_max_consecutive_fails),
            ("stream_resume_max_retries", self.stream_resume_max_retries),
            ("stream_loop_limit", self.stream_loop_limit),
        ] {
            if v < 0 {
                return Err(at(
                    &format!("router_settings.{field}"),
                    format!(
                        "{field} must not be negative (got {v}); 0 is a valid value for this knob"
                    ),
                ));
            }
        }
        // Reject a path the router cannot register as a literal route: a
        // path parameter (`/metrics/{job}`), a duplicate param, an unknown
        // convertor, or a missing leading slash either raises at route
        // registration — the whole gateway fails to boot on a config typo —
        // or silently serves something other than `/metrics`. Validate
        // here, where the operator still gets a readable error naming the
        // offending value (AUDIT #172). (Python raises ConfigError
        // directly inside the validator, so these two carry no loc prefix.)
        if !self.prometheus_path.starts_with('/') {
            return Err(ConfigError::new(format!(
                "router_settings.prometheus_path must start with '/': {} \
                 (e.g. \"/metrics\"); the router cannot register it as a route",
                py_repr(&self.prometheus_path)
            )));
        }
        if self.prometheus_path.contains('{') || self.prometheus_path.contains('}') {
            return Err(ConfigError::new(format!(
                "router_settings.prometheus_path must be a literal path with no path \
                 parameters: {}",
                py_repr(&self.prometheus_path)
            )));
        }
        Ok(())
    }
}

/// Port of `RealtimeSettings` — realtime WebSocket surface (`WS
/// /v1/realtime`, spec E).
///
/// Off by default: a gateway that has never been asked to carry a
/// bidirectional session should not be holding one open. Turning it on
/// grants nothing by itself — a provider must also declare `realtime_url`,
/// so a chat-only deployment is unaffected either way.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RealtimeSettings {
    pub enabled: bool,
    /// Accept the virtual key as a `?key=` query parameter. Off by
    /// default: a query string lands in proxy logs, browser history and
    /// access logs, so this trades credential hygiene for compatibility
    /// with clients (notably browser WebSocket) that cannot set an
    /// Authorization header.
    pub allow_key_in_query: bool,
    /// Close a session that has seen no traffic in either direction for
    /// this long. A realtime session is idle far more often than it is
    /// busy.
    pub idle_timeout_s: f64,
    /// Absolute lifetime cap. A forgotten socket must not hold a
    /// deployment's concurrency slot forever; the client is expected to
    /// reconnect.
    pub max_session_s: f64,
}

impl Default for RealtimeSettings {
    fn default() -> Self {
        RealtimeSettings {
            enabled: false,
            allow_key_in_query: false,
            idle_timeout_s: 300.0,
            max_session_s: 3600.0,
        }
    }
}

/// Port of `CacheSettings` — exact-match response cache (docs/CORE.md §6).
/// Non-streaming requests only; keyed on normalized IR so dialect
/// differences that decode to the same canonical request share entries.
/// Off by default.
///
/// `max_entries` was 256: small enough that a shared gateway evicted live
/// entries almost immediately under any real traffic. 1024 keeps the memory
/// footprint bounded (an entry is the encoded response body) while giving a
/// multi-tenant deployment a usable hit rate; operators with a tighter
/// memory budget can lower it, and a Redis backend ignores the cap
/// entirely.
///
/// Unknown keys are ignored, matching Pydantic's default (`extra="ignore"`;
/// `CacheSettings` sets no `ConfigDict`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheSettings {
    pub enabled: bool,
    pub ttl_s: f64,
    pub max_entries: i64,
    /// Request header that forces a cache bypass for one call (and skips
    /// singleflight and the semantic cache for that call too).
    pub bypass_header: String,
    /// Byte budget for the in-memory backend (0 = only max_entries
    /// applies). Bounds RAM when cached completions are long. Oversized
    /// single entries above max_bytes are not stored.
    pub max_bytes: i64,
    /// Stale-while-revalidate grace window in seconds (0 = off). Entries
    /// older than ttl_s but within ttl_s + stale_grace_s are served
    /// immediately as `x-wiwi-cache: STALE` and refreshed once in the
    /// background.
    pub stale_grace_s: f64,
    /// XFetch probabilistic early refresh (off by default). Recomputes a
    /// fresh entry shortly before TTL expiry instead of letting a hot key
    /// expire synchronously for everyone; uses the observed average fill
    /// latency.
    pub xfetch_enabled: bool,
    pub xfetch_beta: f64,
    /// Compress Redis payload bodies >= this many bytes with zlib (0
    /// disables). Pure stdlib — no new dependency; uncompressed entries
    /// still decode.
    pub compress_min_bytes: i64,
    /// Semantic cache (off by default): serves a cached answer when an
    /// incoming prompt's embedding is at least semantic_threshold
    /// cosine-similar to a previous prompt's, scoped to the same virtual
    /// key + surface + group and admitted by is_cacheable_request. Requires
    /// an OpenAI-compatible /embeddings endpoint and response caching
    /// enabled.
    pub semantic_enabled: bool,
    pub semantic_threshold: f64,
    pub semantic_max_entries: i64,
    pub semantic_base_url: String,
    pub semantic_api_key: String,
    pub semantic_embedding_model: String,
    pub semantic_timeout_s: f64,
}

impl Default for CacheSettings {
    fn default() -> Self {
        CacheSettings {
            enabled: false,
            ttl_s: 3600.0,
            max_entries: 1024,
            bypass_header: "x-wiwi-no-cache".to_string(),
            max_bytes: 0,
            stale_grace_s: 0.0,
            xfetch_enabled: false,
            xfetch_beta: 1.0,
            compress_min_bytes: 1024,
            semantic_enabled: false,
            semantic_threshold: 0.96,
            semantic_max_entries: 256,
            semantic_base_url: String::new(),
            semantic_api_key: String::new(),
            semantic_embedding_model: String::new(),
            semantic_timeout_s: 10.0,
        }
    }
}

/// Port of `HealerSettings` — HealthHealer (`wiwi/core/recovery.py`):
/// background service that probes cooling/invalid keys and cooled deployments
/// with a 1-token completion and restores them early into a probation
/// state. Probes spend real provider money, so this is off by default (same
/// opt-in ethos as CacheSettings).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HealerSettings {
    pub enabled: bool,
    /// sweep cadence
    pub tick_s: f64,
    pub probe_timeout_s: f64,
    /// blast-radius cap per tick
    pub max_probes_per_sweep: i64,
    /// earliest re-probe of the same target
    pub min_probe_interval_s: f64,
    /// per-target circuit base on failed probes
    pub probe_backoff_base_s: f64,
    pub probe_backoff_cap_s: f64,
    /// consecutive healthy probes before restore
    pub probes_to_restore: i64,
    /// WRR weight multiplier applied while a key is on probation. It is
    /// unvalidated by design *except* for the degenerate range: at `0` the
    /// key accumulates a zero increment every round and can never be
    /// picked, so it can never graduate (graduation is driven by
    /// `on_result(key, 200)`); a negative value is worse and actively
    /// deprioritises it. Clamp to (0, 1] so a healer-restored key is
    /// always reachable (AUDIT #238).
    pub probation_weight: f64,
}

impl Default for HealerSettings {
    fn default() -> Self {
        HealerSettings {
            enabled: false,
            tick_s: 30.0,
            probe_timeout_s: 10.0,
            max_probes_per_sweep: 8,
            min_probe_interval_s: 30.0,
            probe_backoff_base_s: 60.0,
            probe_backoff_cap_s: 3600.0,
            probes_to_restore: 2,
            probation_weight: 0.5,
        }
    }
}

impl HealerSettings {
    /// Field validators: `_healer_timing_must_be_positive`,
    /// `_healer_counts_must_be_at_least_one`,
    /// `_healer_intervals_must_not_be_negative`,
    /// `_probation_weight_reachable` (clamping, mutates).
    fn validate(&mut self) -> Result<(), ConfigError> {
        // These gate real provider spend, so the degenerate values are
        // refused rather than clamped (AUDIT #383). `tick_s: 0` makes the
        // sweeper return immediately every iteration — a tight busy-loop
        // that probes every cooling deployment with a paid 1-token
        // completion as fast as the loop runs, starting the instant the
        // process boots. A non-positive `probe_timeout_s` makes every probe
        // time out, which reads as "still sick" forever.
        for (field, v) in [
            ("tick_s", self.tick_s),
            ("probe_timeout_s", self.probe_timeout_s),
        ] {
            // `is_nan() || <= 0.0`, not `<= 0.0`: a NaN is refused too.
            if v.is_nan() || v <= 0.0 {
                return Err(at(
                    &format!("healer.{field}"),
                    format!(
                        "{field} must be greater than 0 (got {v}); the healer probes \
                         spend real provider money, so a zero cadence or timeout is never \
                         meaningful"
                    ),
                ));
            }
        }
        // Reject a count that disables its own guard.
        // `max_probes_per_sweep: 0` silently probes nothing (the healer
        // looks dead while `enabled`); `probes_to_restore: 0` satisfies
        // `streak >= probes_to_restore` on the FIRST healthy probe, so a
        // key that intermittently 401s returns to rotation on one lucky
        // probe — the premature restore the streak exists to prevent
        // (AUDIT #383).
        for (field, v) in [
            ("max_probes_per_sweep", self.max_probes_per_sweep),
            ("probes_to_restore", self.probes_to_restore),
        ] {
            if v < 1 {
                return Err(at(
                    &format!("healer.{field}"),
                    format!("{field} must be at least 1 (got {v}); 0 disables the guard it exists to provide"),
                ));
            }
        }
        // Reject a negative interval. Zero stays legal — it means "no
        // minimum interval", a coherent choice for a fast environment (and
        // what the tests use) — but a negative window is meaningless
        // arithmetic inside the circuit breaker and would make every
        // target immediately due again.
        for (field, v) in [
            ("min_probe_interval_s", self.min_probe_interval_s),
            ("probe_backoff_base_s", self.probe_backoff_base_s),
            ("probe_backoff_cap_s", self.probe_backoff_cap_s),
        ] {
            if v < 0.0 {
                return Err(at(
                    &format!("healer.{field}"),
                    format!("{field} must not be negative (got {v}); 0 means no minimum interval"),
                ));
            }
        }
        if self.probation_weight.is_nan() || self.probation_weight <= 0.0 {
            self.probation_weight = 0.01;
        } else if self.probation_weight > 1.0 {
            self.probation_weight = 1.0;
        }
        Ok(())
    }
}

/// Port of `_proxies_from_string` (`mode="before"`): accept a
/// comma/whitespace-separated string as a list.
///
/// This is how the setting is declared in `wiwi.yaml.example`
/// (`trusted_proxies: os.environ/WIWI_TRUSTED_PROXIES`), matching every
/// other env-backed scalar, so a container can turn the TLS-proxy handling
/// on without shipping its own config file. Unset or blank yields `[]` —
/// the fail-closed default.
fn deserialize_trusted_proxies<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct ProxiesVisitor;

    impl<'de> serde::de::Visitor<'de> for ProxiesVisitor {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a string or a list of strings")
        }

        fn visit_str<E>(self, v: &str) -> Result<Vec<String>, E> {
            Ok(split_env_list(v))
        }

        fn visit_seq<A>(self, seq: A) -> Result<Vec<String>, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            Vec::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
        }
    }

    d.deserialize_any(ProxiesVisitor)
}

/// Port of `GeneralSettings`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralSettings {
    pub master_key: String,
    pub database_url: String,
    pub redis_url: String,
    /// Ceiling on live virtual keys per owner. Without it a user can mint
    /// unbounded keys and rotate around any per-key budget or rate limit,
    /// making those controls advisory. Applies to every real account,
    /// admins included; only the synthetic master (no `users` row) mints
    /// un-owned keys.
    pub max_keys_per_user: i64,
    /// Postgres connection pool. The defaults used to be hard-coded at
    /// 5/10, which is small once the log pump, spend settlement, stats
    /// reads and request admission all share the pool. Kept configurable so
    /// a busy deployment can raise it without a code change; SQLite
    /// ignores these.
    pub db_pool_size: i64,
    pub db_max_overflow: i64,
    pub db_pool_recycle_s: f64,
    /// Set when several gateway processes share one database. Startup
    /// normally clears every `budget_reserved` row to reclaim a crashed
    /// process's stranded reservation; in a shared database that also
    /// erases a *live* sibling's in-flight reservations, inflating
    /// headroom. In shared mode the reset is limited to rows older than
    /// `reservation_stale_s`.
    pub shared_database: bool,
    pub reservation_stale_s: f64,
    /// Reverse-proxy peers whose `X-Forwarded-*` headers may be trusted:
    /// the `X-Forwarded-For` used to key rate-limit/abuse throttles *and*
    /// the `X-Forwarded-Proto` that decides the session cookie's `Secure`
    /// flag and the scheme of OAuth callback URLs, for TLS that terminates
    /// at an external proxy (e.g. ["127.0.0.1/32", "10.0.0.0/8"]). Empty
    /// (default) trusts neither, so an attacker cannot mint a fresh
    /// throttle bucket by rotating the header (AUDIT #73).
    #[serde(deserialize_with = "deserialize_trusted_proxies")]
    pub trusted_proxies: Vec<String>,
    /// What a virtual key's max_budget means when the resolved model has
    /// no pricing row (AUDIT #323). The cost engine prices a missing entry
    /// at $0, and `update_spend` treats a non-positive charge as success —
    /// so on the default, every unpriced model bypassed every budget
    /// forever, silently.
    ///   "warn"   back-compat: serve, mark unpriced (metadata + request log)
    ///   "admit"  serve with no signal at all — pre-#323 behaviour, but named
    ///   "reject" fail closed: 503 until an admin prices the model
    pub unpriced_model_policy: UnpricedModelPolicy,
}

impl Default for GeneralSettings {
    fn default() -> Self {
        GeneralSettings {
            master_key: String::new(),
            database_url: "sqlite+aiosqlite:///wiwi.db".to_string(),
            redis_url: String::new(),
            max_keys_per_user: 50,
            db_pool_size: 10,
            db_max_overflow: 20,
            db_pool_recycle_s: 300.0,
            shared_database: false,
            reservation_stale_s: 600.0,
            trusted_proxies: Vec::new(),
            unpriced_model_policy: UnpricedModelPolicy::Warn,
        }
    }
}

impl GeneralSettings {
    /// Field validators `_key_cap_sane` + `_db_url_default` (the latter
    /// mutates).
    fn validate(&mut self) -> Result<(), ConfigError> {
        if self.max_keys_per_user < 1 {
            return Err(at(
                "general_settings.max_keys_per_user",
                "max_keys_per_user must be >= 1",
            ));
        }
        // Treat empty string as unset so the SQLite default applies.
        if self.database_url.is_empty() {
            self.database_url = "sqlite+aiosqlite:///wiwi.db".to_string();
        }
        Ok(())
    }
}

/// Port of `WiwiSettings`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WiwiSettings {
    pub drop_params: bool,
    pub max_request_body_mb: i64,
    pub store_prompts_in_spend_logs: bool,
    /// Batched spend settlement. A virtual-key request used to issue two
    /// DB writes (release the admission reservation, then charge). The
    /// buffer aggregates both per key and flushes on a bounded interval;
    /// the reservation stays in the DB until the flush, so a crash fails
    /// closed (the unflushed charge is lost, bounded by the interval and
    /// caps below). Off by default: it changes the failure model and makes
    /// spend visible to admission up to one flush interval late.
    pub spend_batching_enabled: bool,
    pub spend_flush_interval_ms: i64,
    pub spend_flush_max_pending: i64,
    pub spend_flush_max_dollars_per_key: f64,
    /// Concurrent identical non-streaming requests share one upstream
    /// call. Off by default: it changes billing (one charge for N served
    /// requests) and should only be enabled once the operator accepts that
    /// trade.
    pub singleflight_enabled: bool,
    pub singleflight_max_flights: i64,
    pub singleflight_max_waiters: i64,
    /// Encoded tool-schema memoization (CPU on the request path).
    pub tool_schema_cache_entries: i64,
    /// Outbound HTTP pool. httpx's defaults (100 total / 20 keepalive) are
    /// low for a gateway fanning many concurrent streams to one provider.
    pub http_max_connections: i64,
    pub http_max_keepalive_connections: i64,
    pub http_keepalive_expiry_s: f64,
    /// Emit `x-wiwi-timings` (per-stage milliseconds) on responses so
    /// bench.py can attribute latency instead of guessing. Off by default:
    /// the marks cost a handful of monotonic() calls per request.
    pub perf_timings: bool,
    /// Responses-API state. With `store_responses` false the surface
    /// behaves as it did before persistence existed: the field is
    /// accepted, nothing is saved, and `previous_response_id` 404s.
    /// `ttl_s <= 0` keeps rows forever.
    pub store_responses: bool,
    pub response_store_ttl_s: f64,
    /// Seconds between stored-responses TTL sweeps. 0 disables the
    /// background sweeper entirely (expiry stays enforced on read). An
    /// idle store issues no SQL between puts, so on a scale-to-zero
    /// Postgres (Neon) this cadence only costs compute while rows are
    /// actually expiring (AUDIT #604).
    pub response_store_sweep_interval_s: f64,
    /// Prune request_logs older than this many days. 0 = keep forever.
    /// Pruning rolls the doomed rows into `request_rollups` first, so
    /// totals, token counts, cost and percentiles survive the delete.
    pub log_retention_days: i64,
    /// Hard cap on raw `request_logs` rows. 0 = unlimited. The newest N
    /// rows are kept verbatim (the log table the console shows) and
    /// everything older is rolled into `request_rollups` and deleted, so
    /// the per-request detail is bounded while every aggregate stays
    /// complete. This is the knob that actually bounds storage on a busy
    /// gateway: the day-based retention above can still leave millions of
    /// rows in one day.
    pub log_max_rows: i64,
    /// Seconds between cap/retention sweeps. 0 disables the periodic
    /// sweep, in which case both run only at startup.
    pub log_prune_interval_s: f64,
    pub host: String,
    pub port: i64,
    /// Absolute public base URL (scheme + host, no trailing slash) when
    /// the gateway sits behind a proxy — e.g. "https://wiwi.example.com".
    /// When set, it is the ONLY origin used to build OAuth callback URLs
    /// and X-Forwarded-* headers are ignored. Unset falls back to the
    /// request's own Host header (never X-Forwarded-Host) so an attacker
    /// cannot point an OAuth callback at their own origin.
    pub public_url: String,
}

impl Default for WiwiSettings {
    fn default() -> Self {
        WiwiSettings {
            drop_params: true,
            max_request_body_mb: 50,
            store_prompts_in_spend_logs: false,
            spend_batching_enabled: false,
            spend_flush_interval_ms: 250,
            spend_flush_max_pending: 1000,
            spend_flush_max_dollars_per_key: 1.0,
            singleflight_enabled: false,
            singleflight_max_flights: 2048,
            singleflight_max_waiters: 64,
            tool_schema_cache_entries: 256,
            http_max_connections: 200,
            http_max_keepalive_connections: 40,
            http_keepalive_expiry_s: 30.0,
            perf_timings: false,
            store_responses: true,
            response_store_ttl_s: 86400.0,
            response_store_sweep_interval_s: 300.0,
            log_retention_days: 30,
            log_max_rows: 10000,
            log_prune_interval_s: 3600.0,
            host: "0.0.0.0".to_string(),
            port: 4000,
            public_url: String::new(),
        }
    }
}

impl WiwiSettings {
    /// Field validator `_response_sweep_interval_must_not_be_negative`: 0
    /// is the documented "no background sweeper" switch; a negative
    /// interval would make the sweep loop's sleep misbehave.
    fn validate(&self) -> Result<(), ConfigError> {
        if self.response_store_sweep_interval_s < 0.0 {
            return Err(at(
                "wiwi_settings.response_store_sweep_interval_s",
                format!(
                    "response_store_sweep_interval_s must not be negative (got {}); \
                     0 disables the background sweeper",
                    self.response_store_sweep_interval_s
                ),
            ));
        }
        Ok(())
    }
}

/// Port of `TelemetrySettings` — OTLP trace export. Off unless a collector
/// is configured.
///
/// Free when disabled: the facade degrades to a no-op when `enabled` is
/// false, so tracing can never become a serving dependency.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TelemetrySettings {
    pub enabled: bool,
    /// e.g. http://localhost:4318/v1/traces
    pub endpoint: String,
    pub service_name: String,
    /// 0..1, applied to trace roots only
    pub sample_ratio: f64,
    /// Per-export bound. The OTLP/HTTP exporter is synchronous and
    /// retries a dead collector; without a cap a single unreachable
    /// endpoint can hold a batch for tens of seconds and delay process
    /// shutdown.
    pub export_timeout_s: f64,
    pub headers: StringMap,
}

impl Default for TelemetrySettings {
    fn default() -> Self {
        TelemetrySettings {
            enabled: false,
            endpoint: String::new(),
            service_name: "wiwi".to_string(),
            sample_ratio: 1.0,
            export_timeout_s: 10.0,
            headers: StringMap::new(),
        }
    }
}

/// Port of `WiwiConfig` — the whole `wiwi.yaml` document.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WiwiConfig {
    pub providers: Vec<ProviderDef>,
    pub model_list: Vec<ModelEntry>,
    pub router_settings: RouterSettings,
    pub general_settings: GeneralSettings,
    pub wiwi_settings: WiwiSettings,
    pub cache_settings: CacheSettings,
    pub healer: HealerSettings,
    pub telemetry: TelemetrySettings,
    pub realtime: RealtimeSettings,
}

impl WiwiConfig {
    /// Run every field validator and model validator (Pydantic ran them at
    /// `model_validate` time; `load_config` calls this right after
    /// deserialization). Mutating validators normalize in place, exactly
    /// like Pydantic's `mode="after"` model validators returning `self`.
    pub fn validate(&mut self) -> Result<(), ConfigError> {
        for (i, p) in self.providers.iter_mut().enumerate() {
            p.validate(&format!("providers.{i}"))?;
        }
        for (i, entry) in self.model_list.iter().enumerate() {
            entry
                .wiwi_params
                .validate(&format!("model_list.{i}.wiwi_params"))?;
        }
        self.router_settings.validate()?;
        self.general_settings.validate()?;
        self.wiwi_settings.validate()?;
        self.healer.validate()?;
        self.fill_provider_timeouts();
        self.model_refs_exist()?;
        Ok(())
    }

    /// Port of `_fill_provider_timeouts` — resolve unset per-provider
    /// timeouts from `router_settings.timeout`.
    ///
    /// `Router` copies `ProviderDef.timeout_s` into `ProviderAccount`,
    /// which the gateway reads as `dep.timeout or dep.provider.timeout_s`.
    /// Left optional, the gateway's `or` would pass `None` to the HTTP
    /// client — "no timeout at all" — so the fallback is resolved here,
    /// once, rather than at every call site.
    fn fill_provider_timeouts(&mut self) {
        let timeout = self.router_settings.timeout;
        for p in self.providers.iter_mut() {
            if p.timeout_s.is_none() {
                p.timeout_s = Some(timeout);
            }
        }
    }

    /// Port of `_model_refs_exist` — alias_id uniqueness/conflict rules and
    /// model_list provider references must resolve.
    fn model_refs_exist(&self) -> Result<(), ConfigError> {
        let names: HashSet<&str> = self.providers.iter().map(|p| p.name.as_str()).collect();
        // alias_id must be unique across providers so cross-provider pool
        // resolution is unambiguous.
        let mut seen_alias: HashMap<&str, &str> = HashMap::new();
        for p in &self.providers {
            let Some(alias) = p.alias_id.as_deref() else {
                continue;
            };
            if let Some(prior) = seen_alias.get(alias) {
                return Err(at_root(format!(
                    "alias_id {} is used by both provider {} and {}",
                    py_repr(alias),
                    py_repr(prior),
                    py_repr(&p.name)
                )));
            }
            // An alias that equals another provider's *name* would capture
            // it: `resolve_group` resolves a literal group name to the
            // alias target, and the deps view exposes providers under their
            // own names, so `alias_id: p2` on p1 made p2 unreachable by
            // name. Aliasing yourself is legal (both spellings mean the
            // same account).
            if alias != p.name && names.contains(alias) {
                return Err(at_root(format!(
                    "alias_id {} on provider {} equals the name of another provider — \
                     rename one of them",
                    py_repr(alias),
                    py_repr(&p.name)
                )));
            }
            seen_alias.insert(alias, p.name.as_str());
        }
        for entry in &self.model_list {
            if !names.contains(entry.wiwi_params.provider.as_str()) {
                return Err(at_root(format!(
                    "model {} references unknown provider {}",
                    py_repr(&entry.model_name),
                    py_repr(&entry.wiwi_params.provider)
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! Ports of the Python config-model test contracts: provider types,
    //! weight validation (AUDIT #306), deployment limits (AUDIT #101),
    //! alias_id rules, `_fill_provider_timeouts`, the resilience-knob /
    //! prometheus-path / lane-share / healer validators, defaults, and the
    //! `model_group_alias` coercion helpers.

    use super::*;
    use crate::load_config_from_string;

    fn load(yaml: &str) -> Result<WiwiConfig, ConfigError> {
        load_config_from_string(yaml)
    }

    fn err_of(yaml: &str) -> String {
        load(yaml)
            .expect_err("expected a config error")
            .message()
            .to_string()
    }

    /// A minimal valid config: one provider `p1` (key `k1`) serving one model
    /// group `m`. *body* is spliced in as top-level YAML.
    fn one_provider(body: &str) -> String {
        format!(
            "providers:\n  - name: p1\n    provider: openai\n    keys: [{{label: a, key: k1}}]\n\
             model_list:\n  - model_name: m\n    wiwi_params:\n      provider: p1\n      model: m\n{body}"
        )
    }

    /// The same base config with *body* spliced into the PROVIDER block
    /// (4-space indent — e.g. `    timeout_s: 7.0\n`).
    fn provider_with(body: &str) -> String {
        format!(
            "providers:\n  - name: p1\n    provider: openai\n{body}    keys: [{{label: a, key: k1}}]\n\
             model_list:\n  - model_name: m\n    wiwi_params:\n      provider: p1\n      model: m\n"
        )
    }

    /// The same base config with *body* spliced into the deployment's
    /// `wiwi_params` (6-space indent — e.g. `      rpm: 5\n`).
    fn deployment_with(body: &str) -> String {
        format!(
            "providers:\n  - name: p1\n    provider: openai\n    keys: [{{label: a, key: k1}}]\n\
             model_list:\n  - model_name: m\n    wiwi_params:\n      provider: p1\n      model: m\n{body}"
        )
    }

    // -- PROVIDER_TYPES ------------------------------------------------------

    #[test]
    fn provider_types_roundtrip() {
        assert_eq!(PROVIDER_TYPES.len(), 12);
        for name in PROVIDER_TYPES {
            let t = ProviderType::parse(name).expect(name);
            assert_eq!(t.as_str(), *name);
        }
        assert_eq!(ProviderType::parse("nope"), None);
    }

    #[test]
    fn provider_types_serde_renames() {
        let t: ProviderType = serde_yaml::from_str("\"openai-compatible\"").unwrap();
        assert_eq!(t, ProviderType::OpenaiCompatible);
        assert_eq!(
            serde_yaml::to_value(t).unwrap(),
            serde_yaml::Value::String("openai-compatible".to_string())
        );
    }

    // -- KeyDef / DeploymentParams weights (AUDIT #306) ----------------------

    #[test]
    fn nonpositive_key_weight_rejected() {
        for weight in [0, -1] {
            let msg = err_of(&format!(
                "providers:\n  - name: p1\n    provider: openai\n    keys:\n      - \
                 {{label: a, key: k, weight: {weight}}}\n"
            ));
            assert!(msg.contains("key weight must be >= 1"), "{msg}");
            assert!(msg.contains("providers.0.keys.0.weight"), "{msg}");
        }
    }

    #[test]
    fn nonpositive_deployment_weight_rejected() {
        for weight in [0, -3] {
            let msg = err_of(&format!(
                "model_list:\n  - model_name: m\n    wiwi_params: \
                 {{provider: p, model: m, weight: {weight}}}\n"
            ));
            assert!(msg.contains("weight must be >= 1"), "{msg}");
        }
    }

    #[test]
    fn default_weights_still_accepted() {
        let cfg = load(&one_provider("")).unwrap();
        assert_eq!(cfg.providers[0].keys[0].weight, 1);
        assert_eq!(cfg.model_list[0].wiwi_params.weight, 1);
    }

    #[test]
    fn empty_key_string_rejected() {
        // Every key blank: the pre-validation filter drops the provider
        // (Python's `_filter_empty_key_providers`) and logs
        // `provider_dropped_no_key` rather than raising — the config loads
        // with no providers, so a mistyped `os.environ/NAME` never turns a
        // routing problem into a startup failure (AUDIT #182).
        let cfg = load(
            "providers:\n  - name: p1\n    provider: openai\n    keys: [{label: a, key: '  '}]\n",
        )
        .unwrap();
        assert!(cfg.providers.is_empty());
        // A blank entry beside a real one is filtered; the real one survives.
        let cfg = load(
            "providers:\n  - name: p1\n    provider: openai\n    \
             keys: [{label: a, key: '  '}, {label: b, key: k2}]\n",
        )
        .unwrap();
        assert_eq!(cfg.providers[0].keys.len(), 1);
        assert_eq!(cfg.providers[0].keys[0].key, "k2");
    }

    #[test]
    fn deployment_limits_must_be_positive() {
        // `rpm: 0` reads "no requests allowed" but the enforcement check
        // treats a falsy limit as "no cap" (AUDIT #101).
        for field in ["rpm", "tpm", "max_inflight"] {
            let msg = err_of(&deployment_with(&format!("      {field}: 0\n")));
            assert!(
                msg.contains(&format!("{field} must be a positive integer")),
                "{msg}"
            );
        }
        // None (unset) and positive values are fine.
        let cfg = load(&one_provider("")).unwrap();
        assert_eq!(cfg.model_list[0].wiwi_params.rpm, None);
        let cfg = load(&deployment_with("      rpm: 5\n")).unwrap();
        assert_eq!(cfg.model_list[0].wiwi_params.rpm, Some(5));
    }

    // -- ProviderDef: keys + alias_id -----------------------------------------

    #[test]
    fn alias_id_default_is_none() {
        let cfg = load(&one_provider("")).unwrap();
        assert_eq!(cfg.providers[0].alias_id, None);
    }

    #[test]
    fn alias_id_is_normalized() {
        // Empty / whitespace strings are treated as "not set".
        let cfg = load(&provider_with("    alias_id: '   '\n")).unwrap();
        assert_eq!(cfg.providers[0].alias_id, None);
        // Trimmed on load.
        let cfg = load(&provider_with("    alias_id: '  shared '\n")).unwrap();
        assert_eq!(cfg.providers[0].alias_id.as_deref(), Some("shared"));
    }

    #[test]
    fn alias_id_rejects_whitespace_inside() {
        // Whitespace inside the alias is invalid (slashes etc. are allowed
        // but spaces aren't, since aliases are used as-is in model names).
        let msg = err_of(&provider_with("    alias_id: has space\n"));
        assert!(msg.contains("alias_id"), "{msg}");
        assert!(msg.contains("whitespace"), "{msg}");
    }

    #[test]
    fn alias_id_must_be_unique_across_providers() {
        // Two providers sharing the same alias_id is a config error
        // (ported from tests/test_fix_alias_pool.py, which goes through
        // load_config so the validation error is rewrapped as the domain
        // ConfigError).
        let msg = err_of(
            "providers:\n\
             - {name: p1, provider: openai, alias_id: dup, keys: [{label: a, key: k1}]}\n\
             - {name: p2, provider: anthropic, alias_id: dup, keys: [{label: b, key: k2}]}\n\
             model_list: []\n",
        );
        assert!(msg.contains("alias_id"), "{msg}");
        assert!(
            msg.contains("is used by both provider 'p1' and 'p2'"),
            "{msg}"
        );
    }

    #[test]
    fn alias_id_equals_other_provider_name_rejected() {
        // `alias_id: p2` on p1 made p2 unreachable by name.
        let msg = err_of(
            "providers:\n\
             - {name: p1, provider: openai, alias_id: p2, keys: [{label: a, key: k1}]}\n\
             - {name: p2, provider: anthropic, keys: [{label: b, key: k2}]}\n\
             model_list: []\n",
        );
        assert!(msg.contains("equals the name of another provider"), "{msg}");
    }

    #[test]
    fn alias_id_equal_to_own_name_is_legal() {
        let cfg = load(
            "providers:\n\
             - {name: p1, provider: openai, alias_id: p1, keys: [{label: a, key: k1}]}\n\
             model_list: []\n",
        )
        .unwrap();
        assert_eq!(cfg.providers[0].alias_id.as_deref(), Some("p1"));
    }

    #[test]
    fn alias_id_loaded_from_yaml() {
        // YAML -> WiwiConfig round-trips the alias_id field.
        let cfg = load(
            "providers:\n  - name: p1\n    provider: openai\n    alias_id: shared-openai\n    \
             keys: [{label: a, key: k1}]\nmodel_list: []\n",
        )
        .unwrap();
        assert_eq!(cfg.providers[0].alias_id.as_deref(), Some("shared-openai"));
    }

    #[test]
    fn provider_requires_keys() {
        let msg = err_of("providers:\n  - {name: x, provider: openai, keys: []}\n");
        assert!(
            msg.contains("provider needs at least one key entry"),
            "{msg}"
        );
        // Missing `keys:` entirely is the same error.
        let msg = err_of("providers:\n  - {name: x, provider: openai}\n");
        assert!(
            msg.contains("provider needs at least one key entry"),
            "{msg}"
        );
    }

    // -- _fill_provider_timeouts ----------------------------------------------

    #[test]
    fn unset_provider_timeouts_resolve_from_router_settings() {
        // Left None, the gateway's `dep.timeout or provider.timeout_s` would
        // pass "no timeout at all" to the HTTP client — so the fallback is
        // resolved once, here.
        let cfg = load(&one_provider("")).unwrap();
        assert_eq!(cfg.providers[0].timeout_s, Some(120.0));
        // A custom gateway-wide timeout propagates.
        let cfg = load(&one_provider("router_settings:\n  timeout: 45.5\n")).unwrap();
        assert_eq!(cfg.providers[0].timeout_s, Some(45.5));
        // An explicit per-provider timeout is preserved.
        let cfg = load(&provider_with("    timeout_s: 7.0\n")).unwrap();
        assert_eq!(cfg.providers[0].timeout_s, Some(7.0));
    }

    // -- RouterSettings validators ----------------------------------------------

    #[test]
    fn lane_shares_must_be_sane() {
        // share of 0 / >1 is a typo; sum > 1.0 reads like a weighting
        // scheme and silently never binds.
        for bad in ["0", "1.5", "-0.1"] {
            let msg = err_of(&format!(
                "router_settings:\n  priority_lanes:\n    bulk: {bad}\n"
            ));
            assert!(msg.contains("share must be in (0, 1]"), "{msg}");
        }
        let msg = err_of("router_settings:\n  priority_lanes:\n    a: 0.7\n    b: 0.7\n");
        assert!(
            msg.contains("shares sum to 1.400 > 1.0: lanes partition concurrency"),
            "{msg}"
        );
        // Empty lane map is legal; under-subscription is legitimate.
        assert!(load(&one_provider("")).is_ok());
        assert!(load(&one_provider(
            "router_settings:\n  priority_lanes:\n    a: 0.5\n"
        ))
        .is_ok());
        // Exactly 1.0 partitions cleanly.
        assert!(load(&one_provider(
            "router_settings:\n  priority_lanes:\n    a: 0.5\n    b: 0.5\n"
        ))
        .is_ok());
    }

    #[test]
    fn resilience_knobs_must_not_be_negative() {
        for field in [
            "num_retries",
            "allowed_fails",
            "key_max_consecutive_fails",
            "stream_resume_max_retries",
            "stream_loop_limit",
        ] {
            let msg = err_of(&one_provider(&format!("router_settings:\n  {field}: -1\n")));
            assert!(
                msg.contains(&format!("{field} must not be negative")),
                "{msg}"
            );
        }
        // Zero is a legitimate value for every one of them (AUDIT #382):
        // num_retries 0, stream_loop_limit 0 (detection off) load cleanly.
        let cfg = load(&one_provider(
            "router_settings:\n  num_retries: 0\n  stream_loop_limit: 0\n",
        ))
        .unwrap();
        assert_eq!(cfg.router_settings.num_retries, 0);
        assert_eq!(cfg.router_settings.stream_loop_limit, 0);
    }

    #[test]
    fn prometheus_path_must_be_literal() {
        // A non-literal or leading-slash-less path either fails route
        // registration — the whole gateway fails to boot on a config typo
        // — or silently serves something other than /metrics (AUDIT #172).
        let msg = err_of(&one_provider(
            "router_settings:\n  prometheus_path: metrics\n",
        ));
        assert!(msg.contains("must start with '/'"), "{msg}");
        let msg = err_of(&one_provider(
            "router_settings:\n  prometheus_path: /metrics/{job}\n",
        ));
        assert!(msg.contains("no path parameters"), "{msg}");
        // Default is a valid literal.
        assert_eq!(RouterSettings::default().prometheus_path, "/metrics");
    }

    // -- GeneralSettings --------------------------------------------------------

    #[test]
    fn max_keys_per_user_must_be_at_least_one() {
        let msg = err_of(&one_provider("general_settings:\n  max_keys_per_user: 0\n"));
        assert!(msg.contains("max_keys_per_user must be >= 1"), "{msg}");
        assert_eq!(GeneralSettings::default().max_keys_per_user, 50);
    }

    #[test]
    fn empty_database_url_falls_back_to_sqlite() {
        let cfg = load(&one_provider("general_settings:\n  database_url: ''\n")).unwrap();
        assert_eq!(
            cfg.general_settings.database_url,
            "sqlite+aiosqlite:///wiwi.db"
        );
        // Unset keeps the default too.
        assert_eq!(
            GeneralSettings::default().database_url,
            "sqlite+aiosqlite:///wiwi.db"
        );
    }

    #[test]
    fn trusted_proxies_accept_string_or_list() {
        // `_proxies_from_string`: the wiwi.yaml.example spelling declares a
        // comma/whitespace-separated string (env-backed scalar form).
        let cfg = load(&one_provider(
            "general_settings:\n  trusted_proxies: 127.0.0.1/32, 10.0.0.0/8\n",
        ))
        .unwrap();
        assert_eq!(
            cfg.general_settings.trusted_proxies,
            vec!["127.0.0.1/32".to_string(), "10.0.0.0/8".to_string()]
        );
        let cfg = load(&one_provider(
            "general_settings:\n  trusted_proxies: [10.0.0.0/8]\n",
        ))
        .unwrap();
        assert_eq!(cfg.general_settings.trusted_proxies, vec!["10.0.0.0/8"]);
        // Unset or blank yields [] — the fail-closed default (AUDIT #73).
        let cfg = load(&one_provider("general_settings:\n  trusted_proxies: ''\n")).unwrap();
        assert!(cfg.general_settings.trusted_proxies.is_empty());
        assert!(GeneralSettings::default().trusted_proxies.is_empty());
    }

    // -- WiwiSettings -------------------------------------------------------------

    #[test]
    fn response_sweep_interval_zero_ok_negative_rejected() {
        let msg = err_of(&one_provider(
            "wiwi_settings:\n  response_store_sweep_interval_s: -1\n",
        ));
        assert!(msg.contains("must not be negative"), "{msg}");
        assert!(load(&one_provider(
            "wiwi_settings:\n  response_store_sweep_interval_s: 0\n"
        ))
        .is_ok());
    }

    // -- HealerSettings -------------------------------------------------------------

    #[test]
    fn healer_degenerate_values_rejected() {
        // Probes spend real provider money: tick_s 0 busy-loops probing with
        // paid completions; probe_timeout_s <= 0 makes every probe time out
        // (AUDIT #383).
        for field in ["tick_s", "probe_timeout_s"] {
            let msg = err_of(&one_provider(&format!("healer:\n  {field}: 0\n")));
            assert!(
                msg.contains(&format!("{field} must be greater than 0")),
                "{msg}"
            );
        }
        // Counts that disable their own guard.
        for field in ["max_probes_per_sweep", "probes_to_restore"] {
            let msg = err_of(&one_provider(&format!("healer:\n  {field}: 0\n")));
            assert!(msg.contains("must be at least 1"), "{msg}");
        }
        // Negative intervals are meaningless; zero means "no minimum".
        let msg = err_of(&one_provider("healer:\n  min_probe_interval_s: -1\n"));
        assert!(msg.contains("must not be negative"), "{msg}");
        assert!(load(&one_provider("healer:\n  min_probe_interval_s: 0\n")).is_ok());
    }

    #[test]
    fn probation_weight_clamps_to_reachable_range() {
        // At 0 the key can never be picked, so it can never graduate
        // (AUDIT #238).
        let cfg = load(&one_provider("healer:\n  probation_weight: 0\n")).unwrap();
        assert_eq!(cfg.healer.probation_weight, 0.01);
        let cfg = load(&one_provider("healer:\n  probation_weight: 2\n")).unwrap();
        assert_eq!(cfg.healer.probation_weight, 1.0);
        assert_eq!(HealerSettings::default().probation_weight, 0.5);
    }

    // -- model_group_alias: ModelAliasEntry + coercion helpers -------------------

    #[test]
    fn model_group_alias_accepts_both_shapes() {
        let cfg = load(&one_provider(
            "router_settings:\n  model_group_alias:\n    gpt4: {target: gpt-4o, display_name: GPT-4o}\n    plain: gpt-4o\n",
        ))
        .unwrap();
        let alias = &cfg.router_settings.model_group_alias;
        match &alias["gpt4"] {
            AliasValue::Entry(e) => {
                assert_eq!(e.target, "gpt-4o");
                assert!(e.force_mapping, "force_mapping defaults to true");
                assert_eq!(e.display_name.as_deref(), Some("GPT-4o"));
                assert!(!e.fork);
            }
            other => panic!("expected Entry, got {other:?}"),
        }
        assert_eq!(alias["plain"], AliasValue::Str("gpt-4o".to_string()));
    }

    #[test]
    fn model_alias_entry_forbids_unknown_fields() {
        // Python's `extra="forbid"`: a malformed dict fails validation
        // instead of being silently narrowed.
        let msg = err_of(&one_provider(
            "router_settings:\n  model_group_alias:\n    bad: {target: x, typo: 1}\n",
        ));
        assert!(msg.contains("invalid config"), "{msg}");
        // A missing `target` is rejected too (required field).
        let msg = err_of(&one_provider(
            "router_settings:\n  model_group_alias:\n    bad: {force_mapping: true}\n",
        ));
        assert!(msg.contains("invalid config"), "{msg}");
    }

    #[test]
    fn coerce_alias_value_accepts_str_and_validated_dict() {
        // str → as-is (back-compat for plain YAML aliases).
        assert_eq!(
            coerce_alias_value(&JsonValue::String("x".into())),
            Some(AliasValue::Str("x".into()))
        );
        // dict (from JSON / DB overlay) → validated via ModelAliasEntry.
        let v = serde_json::json!({"target": "gpt-4o", "display_name": "GPT"});
        assert_eq!(
            coerce_alias_value(&v),
            Some(AliasValue::Entry(ModelAliasEntry {
                target: "gpt-4o".to_string(),
                force_mapping: true,
                display_name: Some("GPT".to_string()),
                fork: false,
            }))
        );
        // A malformed dict returns None (caller treats as error).
        assert_eq!(
            coerce_alias_value(&serde_json::json!({"target": "x", "junk": 1})),
            None
        );
        // Anything else returns None.
        assert_eq!(coerce_alias_value(&serde_json::json!(42)), None);
        assert_eq!(coerce_alias_value(&serde_json::json!(null)), None);
    }

    #[test]
    fn alias_value_json_roundtrip_and_eq() {
        let entry = AliasValue::Entry(ModelAliasEntry {
            target: "gpt-4o".to_string(),
            force_mapping: true,
            display_name: None,
            fork: false,
        });
        let j = alias_value_to_json(&entry);
        // model_dump shape: all four fields, display_name as null.
        assert_eq!(
            j,
            serde_json::json!({"target": "gpt-4o", "force_mapping": true, "display_name": null, "fork": false})
        );
        // A dict is exactly to_json of the entry it represents, so eq holds
        // across forms; a plain string never equals an entry.
        assert!(alias_value_eq(&entry, &coerce_alias_value(&j).unwrap()));
        assert!(!alias_value_eq(&entry, &AliasValue::Str("gpt-4o".into())));
        assert!(alias_value_eq(
            &AliasValue::Str("a".into()),
            &AliasValue::Str("a".into())
        ));
    }

    // -- defaults ------------------------------------------------------------

    #[test]
    fn python_defaults_are_reproduced() {
        let rs = RouterSettings::default();
        assert_eq!(rs.routing_strategy, RoutingStrategy::SimpleShuffle);
        assert_eq!(rs.num_retries, 2);
        assert_eq!(rs.timeout, 120.0);
        assert_eq!(rs.allowed_fails, 3);
        assert_eq!(rs.cooldown_time, 30.0);
        assert_eq!(rs.stream_idle_timeout_s, 30.0);
        assert_eq!(rs.stream_first_chunk_timeout_s, 300.0);
        assert_eq!(rs.stream_ping_interval_s, 15.0);
        assert!(rs.stream_loop_detection);
        assert_eq!(rs.stream_loop_limit, 100);
        assert_eq!(rs.stream_coalesce_max_bytes, 8192);
        assert_eq!(rs.stream_coalesce_max_ms, 50.0);
        assert_eq!(rs.stream_resume, StreamResume::Off);
        assert_eq!(rs.stream_resume_max_retries, 1);
        assert!(rs.stream_event_ids);
        assert_eq!(rs.inflight_retry_after_s, 1.0);
        assert_eq!(rs.default_lane, "bulk");
        assert_eq!(rs.session_affinity_ttl_s, 600.0);
        assert_eq!(rs.prefix_affinity_ttl_s, 600.0);
        assert!(!rs.prometheus_enabled);
        assert_eq!(rs.cycle_every_n, 3);
        assert_eq!(rs.failover_mode, FailoverMode::AnyError);
        assert_eq!(rs.key_max_consecutive_fails, 5);
        assert!(rs.stream_journal_enabled);
        assert_eq!(rs.stream_journal_dir, ".wiwi/journals");
        assert_eq!(rs.stream_journal_ttl_s, 600.0);
        assert_eq!(rs.stream_journal_max_bytes, 1_048_576);

        let ws = WiwiSettings::default();
        assert!(ws.drop_params);
        assert_eq!(ws.max_request_body_mb, 50);
        assert!(!ws.spend_batching_enabled);
        assert_eq!(ws.spend_flush_interval_ms, 250);
        assert_eq!(ws.singleflight_max_flights, 2048);
        assert!(ws.store_responses);
        assert_eq!(ws.response_store_ttl_s, 86400.0);
        assert_eq!(ws.response_store_sweep_interval_s, 300.0);
        assert_eq!(ws.log_retention_days, 30);
        assert_eq!(ws.log_max_rows, 10000);
        assert_eq!(ws.host, "0.0.0.0");
        assert_eq!(ws.port, 4000);

        let cs = CacheSettings::default();
        assert!(!cs.enabled);
        assert_eq!(cs.ttl_s, 3600.0);
        assert_eq!(cs.max_entries, 1024);
        assert_eq!(cs.bypass_header, "x-wiwi-no-cache");
        assert_eq!(cs.max_bytes, 0);
        assert_eq!(cs.stale_grace_s, 0.0);
        assert!(!cs.xfetch_enabled);
        assert_eq!(cs.xfetch_beta, 1.0);
        assert_eq!(cs.compress_min_bytes, 1024);
        assert!(!cs.semantic_enabled);
        assert_eq!(cs.semantic_threshold, 0.96);
        assert_eq!(cs.semantic_max_entries, 256);
        assert_eq!(cs.semantic_base_url, "");
        assert_eq!(cs.semantic_api_key, "");
        assert_eq!(cs.semantic_embedding_model, "");
        assert_eq!(cs.semantic_timeout_s, 10.0);

        let ts = TelemetrySettings::default();
        assert!(!ts.enabled);
        assert_eq!(ts.service_name, "wiwi");
        assert_eq!(ts.sample_ratio, 1.0);

        let rt = RealtimeSettings::default();
        assert!(!rt.enabled);
        assert!(!rt.allow_key_in_query);
        assert_eq!(rt.idle_timeout_s, 300.0);
        assert_eq!(rt.max_session_s, 3600.0);
    }

    #[test]
    fn empty_config_loads_with_all_defaults() {
        let cfg = load("{}").unwrap();
        assert!(cfg.providers.is_empty());
        assert!(cfg.model_list.is_empty());
        assert_eq!(cfg.general_settings.master_key, "");
        assert_eq!(
            cfg.general_settings.unpriced_model_policy,
            UnpricedModelPolicy::Warn
        );
    }

    #[test]
    fn yaml_snake_case_keys_bind_without_renames() {
        // The YAML keys are snake_case and so are the Rust field names —
        // no rename attributes needed; this pins a sample of the mapping.
        let cfg = load(
            "wiwi_settings:\n  store_prompts_in_spend_logs: true\n\
             general_settings:\n  unpriced_model_policy: reject\n",
        )
        .unwrap();
        assert!(cfg.wiwi_settings.store_prompts_in_spend_logs);
        assert_eq!(
            cfg.general_settings.unpriced_model_policy,
            UnpricedModelPolicy::Reject
        );
    }

    // -- CacheSettings (AUDIT #729) -------------------------------------------

    #[test]
    fn cache_settings_all_sixteen_fields_parse() {
        // Every field Python's CacheSettings accepts must bind to the same
        // value here — a config that works on one backend must work on the
        // other (AUDIT #729: 12 of these 16 used to be silently dropped).
        let cfg = load(
            "cache_settings:\n  enabled: true\n  ttl_s: 120.0\n  max_entries: 64\n  \
             bypass_header: x-other-bypass\n  max_bytes: 4096\n  stale_grace_s: 30.0\n  \
             xfetch_enabled: true\n  xfetch_beta: 2.5\n  compress_min_bytes: 512\n  \
             semantic_enabled: true\n  semantic_threshold: 0.9\n  semantic_max_entries: 128\n  \
             semantic_base_url: https://emb.test/v1\n  semantic_api_key: sk-emb\n  \
             semantic_embedding_model: text-embed-3\n  semantic_timeout_s: 4.5\n",
        )
        .unwrap();
        let cs = cfg.cache_settings;
        assert!(cs.enabled);
        assert_eq!(cs.ttl_s, 120.0);
        assert_eq!(cs.max_entries, 64);
        assert_eq!(cs.bypass_header, "x-other-bypass");
        assert_eq!(cs.max_bytes, 4096);
        assert_eq!(cs.stale_grace_s, 30.0);
        assert!(cs.xfetch_enabled);
        assert_eq!(cs.xfetch_beta, 2.5);
        assert_eq!(cs.compress_min_bytes, 512);
        assert!(cs.semantic_enabled);
        assert_eq!(cs.semantic_threshold, 0.9);
        assert_eq!(cs.semantic_max_entries, 128);
        assert_eq!(cs.semantic_base_url, "https://emb.test/v1");
        assert_eq!(cs.semantic_api_key, "sk-emb");
        assert_eq!(cs.semantic_embedding_model, "text-embed-3");
        assert_eq!(cs.semantic_timeout_s, 4.5);
    }

    #[test]
    fn cache_settings_unknown_field_is_ignored_like_pydantic() {
        // Python CacheSettings uses Pydantic's default extra="ignore".
        let cfg = load("cache_settings:\n  enabled: true\n  unknown_knob: 1\n")
            .expect("unknown cache_settings keys are ignored");
        assert!(cfg.cache_settings.enabled);
    }

    #[test]
    fn stream_resume_and_failover_mode_lowercase_literals() {
        let cfg = load(&one_provider(
            "router_settings:\n  stream_resume: enabled\n  failover_mode: standard\n",
        ))
        .unwrap();
        assert_eq!(cfg.router_settings.stream_resume, StreamResume::Enabled);
        assert_eq!(cfg.router_settings.failover_mode, FailoverMode::Standard);
        let off = load(&one_provider(
            "router_settings:\n  stream_resume: off\n  failover_mode: any_error\n",
        ))
        .unwrap();
        assert_eq!(off.router_settings.stream_resume, StreamResume::Off);
        assert_eq!(off.router_settings.failover_mode, FailoverMode::AnyError);
        assert!(serde_yaml::from_str::<StreamResume>("\"Off\"").is_err());
        assert!(serde_yaml::from_str::<FailoverMode>("\"Standard\"").is_err());
    }

    #[test]
    fn cache_settings_empty_section_loads_python_defaults() {
        // An empty/partial cache_settings block is exactly Python's default surface.
        let cfg = load("cache_settings:\n  enabled: true\n").unwrap();
        let cs = cfg.cache_settings;
        assert!(cs.enabled);
        assert_eq!(cs.ttl_s, 3600.0);
        assert_eq!(cs.max_entries, 1024);
        assert_eq!(cs.bypass_header, "x-wiwi-no-cache");
        assert_eq!(cs.max_bytes, 0);
        assert_eq!(cs.stale_grace_s, 0.0);
        assert!(!cs.xfetch_enabled);
        assert_eq!(cs.xfetch_beta, 1.0);
        assert_eq!(cs.compress_min_bytes, 1024);
        assert!(!cs.semantic_enabled);
        assert_eq!(cs.semantic_threshold, 0.96);
        assert_eq!(cs.semantic_max_entries, 256);
        assert_eq!(cs.semantic_base_url, "");
        assert_eq!(cs.semantic_api_key, "");
        assert_eq!(cs.semantic_embedding_model, "");
        assert_eq!(cs.semantic_timeout_s, 10.0);
    }

    #[test]
    fn cache_settings_serde_roundtrip_preserves_all_fields() {
        // Config export/backup may serialize and re-read CacheSettings;
        // the round-trip must stay lossless.
        let cs = CacheSettings {
            enabled: true,
            ttl_s: 90.0,
            max_entries: 7,
            bypass_header: "x-b".to_string(),
            max_bytes: 999,
            stale_grace_s: 12.0,
            xfetch_enabled: true,
            xfetch_beta: 0.5,
            compress_min_bytes: 32,
            semantic_enabled: true,
            semantic_threshold: 0.7,
            semantic_max_entries: 3,
            semantic_base_url: "https://e.test/v1".to_string(),
            semantic_api_key: "sk".to_string(),
            semantic_embedding_model: "m".to_string(),
            semantic_timeout_s: 2.0,
        };
        let v = serde_yaml::to_value(&cs).unwrap();
        let back: CacheSettings = serde_yaml::from_value(v).unwrap();
        assert_eq!(back, cs);
    }
}
