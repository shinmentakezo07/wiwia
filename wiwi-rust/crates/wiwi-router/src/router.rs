//! Port of `wiwi/router/router.py`'s `Router`, `_CrossProviderWRR` and the
//! built-in provider catalog.
//!
//! Binding rule from the Python: routing decisions (health filter, rpm/tpm
//! admission, lane shedding, affinity, strategy) all happen at one synchronous
//! point so a check-and-reserve cannot be interleaved. The port keeps that
//! shape: every method here is synchronous, and its locks are `std::sync`
//! guards held only for the duration of the decision.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexMap;
use rand::Rng;
use serde_json::{json, Value};

use wiwi_auth::{AuthInfo, KeyType};
use wiwi_config::models::{
    AliasValue, DeploymentParams, ModelAliasEntry, ProviderDef, RouterSettings, RoutingStrategy,
    WiwiConfig,
};
use wiwi_context::RequestContext;

use crate::clock::monotonic;
use crate::deployment::Deployment;
use crate::key::{FailoverMode, ProviderAccount, ProviderKey};

/// Built-in provider types that ship with wiwi and can be selected by name in
/// the admin UI. Mirrors `registry.get_adapter`'s recognized types.
pub fn builtin_provider_types() -> Vec<Value> {
    vec![
        json!({
            "provider_type": "openai",
            "label": "OpenAI",
            "default_base_url": "https://api.openai.com/v1",
            "description": "GPT-5.6 family models via the OpenAI Chat Completions and \
                            Responses APIs. Supports reasoning effort, tool use, \
                            structured outputs, and vision.",
            "latest_models": ["gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna"],
            "context_window": "1.05M tokens",
            "docs_url": "https://developers.openai.com/api/docs/models"
        }),
        json!({
            "provider_type": "anthropic",
            "label": "Anthropic",
            "default_base_url": "https://api.anthropic.com/v1",
            "description": "Claude models via the Anthropic Messages API. Features adaptive \
                            thinking, tool use, vision, and 1M-token context windows on \
                            Opus and Sonnet.",
            "latest_models": ["claude-fable-5", "claude-opus-5", "claude-sonnet-5",
                              "claude-haiku-4-5"],
            "context_window": "1M tokens",
            "docs_url": "https://platform.claude.com/docs/en/about-claude/models/overview"
        }),
        json!({
            "provider_type": "gemini",
            "label": "Google Gemini",
            "default_base_url": "https://generativelanguage.googleapis.com/v1beta",
            "description": "Gemini models via the Google Generative Language API. \
                            Multimodal input (text, images, video, audio), structured \
                            output, function calling, and the Interactions API.",
            "latest_models": ["gemini-3.1-pro-preview", "gemini-3.7-flash",
                              "gemini-3.5-flash-lite"],
            "context_window": "1M+ tokens",
            "docs_url": "https://ai.google.dev/gemini-api/docs"
        }),
        json!({
            "provider_type": "openrouter",
            "label": "OpenRouter",
            "default_base_url": "https://openrouter.ai/api/v1",
            "description": "Unified gateway to 400+ models from 60+ providers via a single \
                            OpenAI-compatible endpoint. Automatic fallbacks, reasoning \
                            parameter translation, and a latest-alias system.",
            "latest_models": ["~openai/gpt-latest", "~anthropic/claude-sonnet-latest",
                              "google/gemini-3.1-pro-preview", "minimax/minimax-m3"],
            "context_window": "varies per model",
            "docs_url": "https://openrouter.ai/docs/quickstart"
        }),
        json!({
            "provider_type": "openai-compatible",
            "label": "OpenAI-compatible",
            "default_base_url": "",
            "description": "Any endpoint that speaks the OpenAI Chat Completions wire \
                            format (e.g. vLLM, Ollama, Together, Groq, DeepSeek). \
                            Provide a custom base URL.",
            "latest_models": [],
            "context_window": "varies by endpoint",
            "docs_url": ""
        }),
        json!({
            "provider_type": "cline",
            "label": "Cline",
            "default_base_url": "https://api.cline.bot/api/v1",
            "description": "Cline's provider gateway (api.cline.bot) via an OpenAI-compatible \
                            Chat Completions API with streaming-only responses. Authenticates \
                            with a Cline account OAuth token (WorkOS) and requires Cline \
                            client-identification headers, which wiwi sends automatically.",
            "latest_models": ["z-ai/glm-5.2", "claude-sonnet-5", "gpt-5.5"],
            "context_window": "varies per model",
            "docs_url": "https://cline.bot"
        }),
        json!({
            "provider_type": "gmicloud",
            "label": "GMI Cloud",
            "default_base_url": "https://api.gmi-serving.com/v1",
            "description": "Serverless and dedicated GPU inference for 70+ open-source \
                            and frontier models (DeepSeek, GLM, Llama, Qwen, Claude, \
                            GPT, Gemini, Kimi) via an OpenAI-compatible Chat Completions \
                            API. Supports streaming, tool use, vision, and reasoning \
                            models with reasoning_content.",
            "latest_models": ["deepseek-ai/DeepSeek-V3.2", "zai-org/GLM-5-FP8",
                              "meta-llama/Llama-4-Maverick-17B-128E-Instruct-FP8",
                              "Qwen/Qwen3.6-Plus", "openai/gpt-5.5",
                              "google/gemini-3.1-pro-preview", "anthropic/claude-opus-4.7",
                              "moonshotai/Kimi-K2.6"],
            "context_window": "varies per model",
            "docs_url": "https://docs.gmicloud.ai/quickstart"
        }),
        json!({
            "provider_type": "bai",
            "label": "B.AI",
            "default_base_url": "https://api.b.ai/v1",
            "description": "B.AI's unified LLM service (api.b.ai): one API key across the \
                            OpenAI Chat Completions, OpenAI Responses, and Anthropic \
                            Messages protocols. wiwi speaks Chat Completions and re-encodes \
                            any inbound dialect. Hosts DeepSeek thinking-mode models — the \
                            adapter replays reasoning_content on tool-call turns so their \
                            documented 400 round-trip requirement never fires.",
            "latest_models": ["deepseek-v4-flash-vision-exp", "deepseek-v4-flash"],
            "context_window": "varies per model",
            "docs_url": "https://docs.b.ai/llmservice/api/"
        }),
        json!({
            "provider_type": "nvidia-nim",
            "label": "NVIDIA NIM",
            "default_base_url": "https://integrate.api.nvidia.com/v1",
            "description": "NVIDIA NIM hosts 50+ open and frontier models (Nemotron, \
                            DeepSeek, GLM, Llama, Qwen, Kimi, MiniMax, StepFun) on \
                            optimized GPU infrastructure via an OpenAI-compatible Chat \
                            Completions API. Supports streaming, tool use, reasoning \
                            via chat_template_kwargs, and reasoning_content.",
            "latest_models": ["nvidia/nemotron-3-super-120b-a12b",
                              "nvidia/nemotron-3.5-lightning-30b-a3b",
                              "deepseek-ai/deepseek-v4-pro", "zai-org/glm-5.2",
                              "moonshotai/kimi-k2.6", "minimaxai/minimax-m3",
                              "stepfun-ai/step-3.7-flash"],
            "context_window": "varies per model",
            "docs_url": "https://docs.nvidia.com/nim/large-language-models/latest/"
        }),
        json!({
            "provider_type": "opencode",
            "label": "OpenCode Zen",
            // Must track the adapter's canonical bases: the admin UI offers this
            // as the base a new deployment gets, so a stale value here would
            // create a provider on a root the adapter no longer publishes.
            "default_base_url": "https://opencode.ai/inference/openai/v1",
            "description": "OpenCode Zen gateway (opencode.ai/zen) — curated coding models \
                            over four upstream protocols routed per model: Responses API \
                            for GPT/Grok/Muse, Messages API for Claude/Qwen, Gemini \
                            generateContent for Gemini, Chat Completions for the rest. \
                            Authenticates with a Zen API key and sends a live \
                            User-Agent: opencode/<version> (refreshed every 5 min) so \
                            Cloudflare/version gates never restrict traffic.",
            "latest_models": ["gpt-5.5", "claude-sonnet-5", "gemini-3.1-pro",
                              "deepseek-v4-pro", "glm-5.2", "kimi-k2.6",
                              "moonshotai-kimi-k3.1-pro-trial"],
            "context_window": "varies per model",
            "docs_url": "https://opencode.ai/docs/zen"
        }),
        json!({
            "provider_type": "hermes",
            "label": "Hermes (Nous Portal)",
            "default_base_url": "https://inference-api.nousresearch.com/v1",
            "description": "Nous Portal inference API (OpenAI-compatible). Authenticate with \
                            a Nous API key or an OAuth token from Hermes Agent.",
            "latest_models": ["Hermes-4-405B", "Hermes-4-70B", "Hermes-4.3-36B"],
            "context_window": "varies per model",
            "docs_url": "https://hermes-agent.nousresearch.com/docs/"
        }),
        json!({
            "provider_type": "ifm",
            "label": "IFM (MBZUAI)",
            "default_base_url": "https://api.ifm.ai/v1",
            "description": "MBZUAI's Institute of Foundation Models hosted API: K2 Horizon \
                            and Jais 3 reasoning models (512K context) over an \
                            OpenAI-compatible Chat Completions endpoint. The adapter replays \
                            reasoning_content on every assistant turn (an empty trace \
                            included), sends reasoning_effort through chat_template_kwargs, \
                            and pins conversation affinity with X-Session-ID.",
            "latest_models": ["IFM/K2-Horizon-375B-A23B",
                              "IFM/Jais-3-MoVA-36B-A4B"],
            "context_window": "512K tokens",
            "docs_url": "https://docs.ifm.ai/"
        }),
    ]
}

/// Port of `_default_base_url` — derived from the catalog so there is a
/// single source of truth.
pub fn default_base_url(provider_type: &str) -> String {
    builtin_provider_types()
        .iter()
        .find(|p| p["provider_type"] == json!(provider_type))
        .and_then(|p| p["default_base_url"].as_str())
        .unwrap_or("")
        .to_string()
}

/// Port of `_alias_target`.
fn alias_target(value: Option<&AliasValue>) -> Option<String> {
    match value {
        Some(AliasValue::Str(s)) => Some(s.clone()),
        Some(AliasValue::Entry(ModelAliasEntry { target, .. })) => Some(target.clone()),
        None => None,
    }
}

/// Port of `_min_with_tiebreak` — a tie is broken at random, because equal
/// metrics are the normal state (an idle gateway has `inflight == 0`
/// everywhere) and a bare `min` starved every sibling after the first.
fn min_with_tiebreak(
    cands: &[Arc<Deployment>],
    key: impl Fn(&Deployment) -> f64,
) -> Arc<Deployment> {
    let mut best = f64::INFINITY;
    for d in cands {
        let v = key(d);
        if v < best {
            best = v;
        }
    }
    let tied: Vec<&Arc<Deployment>> = cands.iter().filter(|d| key(d) == best).collect();
    if tied.len() == 1 {
        return tied[0].clone();
    }
    let idx = rand::thread_rng().gen_range(0..tied.len());
    tied[idx].clone()
}

/// Concurrency a request authenticated as *auth* may hold on *d*.
fn lane_ceiling(d: &Deployment, settings: &RouterSettings, auth: Option<&AuthInfo>) -> Option<i64> {
    let cap = d.effective_max_inflight(settings)?;
    let lanes = &settings.priority_lanes;
    let Some(auth) = auth else {
        return Some(cap);
    };
    if lanes.is_empty() {
        return Some(cap);
    }
    // An operator's request outranks every lane: a human is waiting on a
    // console, and a lane boundary must never be what refuses it.
    if auth.key_type == KeyType::Master {
        return Some(cap);
    }
    let lane = auth
        .priority
        .clone()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| settings.default_lane.clone());
    let share = lanes
        .get(&lane)
        .or_else(|| lanes.get(&settings.default_lane))
        .copied();
    match share {
        None => Some(cap),
        Some(share) => Some(1.max((cap as f64 * share).ceil() as i64)),
    }
}

/// Port of `_CrossProviderWRR` — smooth weighted round-robin over provider
/// accounts within one model group, with a second level over the chosen
/// provider's deployments.
#[derive(Debug, Default)]
pub struct CrossProviderWRR {
    state: HashMap<String, f64>,
    dep_cursors: HashMap<u64, f64>,
}

impl CrossProviderWRR {
    pub fn pick(
        &mut self,
        avail: &[Arc<Deployment>],
        group_deps: Option<&[Arc<Deployment>]>,
    ) -> Option<Arc<Deployment>> {
        // Reconcile the cursor state against the group's *current* membership
        // before picking. Pruning makes the object self-healing instead of
        // trusting that every membership change rebuilt it.
        if let Some(group_deps) = group_deps {
            let live_ids: HashSet<u64> = group_deps.iter().map(|d| d.id).collect();
            self.dep_cursors.retain(|k, _| live_ids.contains(k));
            let live_providers: HashSet<&str> = group_deps
                .iter()
                .map(|d| d.provider.name.as_str())
                .collect();
            self.state
                .retain(|k, _| live_providers.contains(k.as_str()));
        }
        // Only consider providers with at least one available deployment.
        let mut avail_providers: IndexMap<String, i64> = IndexMap::new();
        for d in avail {
            *avail_providers.entry(d.provider.name.clone()).or_insert(0) += d.weight;
        }
        if avail_providers.is_empty() {
            return None;
        }
        let total: i64 = avail_providers.values().sum();
        for (pname, weight) in &avail_providers {
            *self.state.entry(pname.clone()).or_insert(0.0) += *weight as f64;
        }
        let mut best = avail_providers.keys().next().unwrap().clone();
        let mut best_state = f64::NEG_INFINITY;
        for pname in avail_providers.keys() {
            let s = *self.state.get(pname).unwrap_or(&0.0);
            if s > best_state {
                best_state = s;
                best = pname.clone();
            }
        }
        *self.state.entry(best.clone()).or_insert(0.0) -= total as f64;
        // Second level: rotate across the chosen provider's deployments by
        // their weights, keyed by the deployment's stable id.
        let mine: Vec<&Arc<Deployment>> =
            avail.iter().filter(|d| d.provider.name == best).collect();
        if mine.len() == 1 {
            return Some(mine[0].clone());
        }
        let dep_total: i64 = mine.iter().map(|d| d.weight).sum();
        for d in &mine {
            *self.dep_cursors.entry(d.id).or_insert(0.0) += d.weight as f64;
        }
        let mut chosen = mine[0];
        let mut chosen_state = f64::NEG_INFINITY;
        for d in &mine {
            let s = *self.dep_cursors.get(&d.id).unwrap_or(&0.0);
            if s > chosen_state {
                chosen_state = s;
                chosen = d;
            }
        }
        *self.dep_cursors.entry(chosen.id).or_insert(0.0) -= dep_total as f64;
        Some(chosen.clone())
    }
}

/// Gateway-op proxy-log emitter: `(level, event, request_id)`.
pub type LogProxy = Arc<dyn Fn(&str, &str, &str) + Send + Sync>;

/// Port of `Router`.
pub struct Router {
    pub settings: RouterSettings,
    /// WRR multiplier for keys in probation status (from `HealerSettings`).
    pub probation_weight: f64,
    providers: Mutex<IndexMap<String, Arc<ProviderAccount>>>,
    groups: Mutex<IndexMap<String, Vec<Arc<Deployment>>>>,
    /// Proxy-log emitter for gateway-op events. No-op by default.
    log_proxy: Mutex<Option<LogProxy>>,
    /// alias_id -> provider_name (per-provider alias registry).
    alias_to_provider: Mutex<IndexMap<String, String>>,
    /// group_name -> per-provider WRR cursor for cross-provider rotation.
    group_provider_rr: Mutex<HashMap<String, CrossProviderWRR>>,
    /// Live alias overlay applied by `PATCH /admin/aliases` over the
    /// YAML-built `settings.model_group_alias`.
    alias_override: Mutex<Option<IndexMap<String, wiwi_config::models::AliasValue>>>,
    /// Live routing-strategy overlay from `PATCH /admin/model-groups/{name}`.
    strategy_override: Mutex<Option<wiwi_config::models::RoutingStrategy>>,
    /// session id -> (deployment id, expiry). Per-process by design.
    affinity: Mutex<HashMap<String, (u64, f64)>>,
    /// Longest-prefix prompt-cache affinity index (wiwi/cache/prefix_index.py):
    /// maps cumulative prefix hashes (system+tools, then each body message) to
    /// up to 4 serving deployments, looked up longest prefix first.
    prefix_affinity: wiwi_cache::PrefixAffinityIndex,
    /// Consecutive-success counters for `cycle_every_n` (AUDIT #78).
    provider_consec: Mutex<HashMap<String, i64>>,
    key_consec: Mutex<HashMap<(String, String), i64>>,
}

impl std::fmt::Debug for Router {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Router")
            .field("providers", &self.provider_names())
            .field("groups", &self.group_names())
            .finish()
    }
}

impl Router {
    pub fn new(config: &WiwiConfig) -> Result<Router, String> {
        let router = Router {
            settings: config.router_settings.clone(),
            probation_weight: config.healer.probation_weight,
            providers: Mutex::new(IndexMap::new()),
            groups: Mutex::new(IndexMap::new()),
            log_proxy: Mutex::new(None),
            alias_to_provider: Mutex::new(IndexMap::new()),
            group_provider_rr: Mutex::new(HashMap::new()),
            alias_override: Mutex::new(None),
            strategy_override: Mutex::new(None),
            affinity: Mutex::new(HashMap::new()),
            prefix_affinity: wiwi_cache::PrefixAffinityIndex::new(4096),
            provider_consec: Mutex::new(HashMap::new()),
            key_consec: Mutex::new(HashMap::new()),
        };
        router.build(config)?;
        Ok(router)
    }

    /// Install the gateway-op proxy-log emitter (wired by the app at startup).
    pub fn set_log_proxy(&self, f: LogProxy) {
        *self.log_proxy.lock() = Some(f);
    }

    fn proxy_log(&self, level: &str, message: &str, request_id: &str) {
        if let Some(f) = self.log_proxy.lock().as_ref() {
            f(level, message, request_id);
        }
    }

    /// Port of `_build`.
    fn build(&self, config: &WiwiConfig) -> Result<(), String> {
        {
            let mut providers = self.providers.lock();
            let mut aliases = self.alias_to_provider.lock();
            for p in &config.providers {
                let acct = provider_account_from_def(p, config.router_settings.timeout);
                if let Some(alias) = acct.alias_id.lock().clone() {
                    // Pre-existing alias_id wins; config validation already
                    // rejects duplicates so this assignment is unambiguous.
                    aliases.entry(alias).or_insert_with(|| p.name.clone());
                }
                providers.insert(p.name.clone(), Arc::new(acct));
            }
        }
        {
            let providers = self.providers.lock();
            let mut groups = self.groups.lock();
            for entry in &config.model_list {
                let wp = &entry.wiwi_params;
                let Some(acct) = providers.get(&wp.provider).cloned() else {
                    return Err(format!(
                        "model {:?} references unknown provider {:?}",
                        entry.model_name, wp.provider
                    ));
                };
                let dep = deployment_from_params(&entry.model_name, acct, wp);
                groups
                    .entry(entry.model_name.clone())
                    .or_default()
                    .push(Arc::new(dep));
            }
        }
        self.rebuild_cross_provider_pools();
        Ok(())
    }

    /// The live provider-alias registry (`alias_id -> provider_name`).
    pub fn alias_map(&self) -> IndexMap<String, String> {
        self.alias_to_provider.lock().clone()
    }

    /// The *effective* model-group alias table: the live admin overlay when one
    /// has been applied, else the YAML-built `settings.model_group_alias`.
    ///
    /// `set_aliases` installs the overlay; this is its read counterpart, used
    /// by the backup export's alias-overlay diff (`_export_aliases` in
    /// `wiwi/server/backup.py`).
    pub fn aliases_snapshot(&self) -> IndexMap<String, wiwi_config::models::AliasValue> {
        match self.alias_override.lock().clone() {
            Some(live) => live,
            None => self.settings.model_group_alias.clone(),
        }
    }

    /// Replace the live model-group alias table (the admin PATCH path).
    pub fn set_aliases(&self, live: IndexMap<String, wiwi_config::models::AliasValue>) {
        let mut guard = self.alias_override.lock();
        // Materialise the effective table as the source of truth for later
        // delta persistence.
        *guard = Some(live);
    }

    /// Apply a live routing-strategy change.
    pub fn set_strategy(&self, strategy: wiwi_config::models::RoutingStrategy) {
        *self.strategy_override.lock() = Some(strategy);
    }

    /// The routing strategy currently in effect (live override, else settings).
    pub fn current_strategy(&self) -> wiwi_config::models::RoutingStrategy {
        self.strategy_override
            .lock()
            .unwrap_or(self.settings.routing_strategy)
    }

    /// The model-group alias table currently in effect (live overlay, else settings).
    pub fn effective_aliases(&self) -> IndexMap<String, wiwi_config::models::AliasValue> {
        self.aliases_snapshot()
    }

    pub fn provider_names(&self) -> Vec<String> {
        self.providers.lock().keys().cloned().collect()
    }

    pub fn group_names(&self) -> Vec<String> {
        self.groups.lock().keys().cloned().collect()
    }

    pub fn provider(&self, name: &str) -> Option<Arc<ProviderAccount>> {
        self.providers.lock().get(name).cloned()
    }

    pub fn providers_snapshot(&self) -> Vec<Arc<ProviderAccount>> {
        self.providers.lock().values().cloned().collect()
    }

    pub fn groups_snapshot(&self) -> Vec<(String, Vec<Arc<Deployment>>)> {
        self.groups
            .lock()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Deployments registered under a group name (not alias-resolved).
    pub fn group(&self, name: &str) -> Vec<Arc<Deployment>> {
        self.groups.lock().get(name).cloned().unwrap_or_default()
    }

    /// Insert or replace a provider account (admin writes), rebinding existing
    /// deployments so live gateway traffic sees the new account fields while
    /// keeping each deployment's identity and mutable state.
    pub fn upsert_provider(&self, acct: Arc<ProviderAccount>) {
        let alias = acct.alias_id.lock().clone().filter(|a| !a.is_empty());
        let old = self
            .providers
            .lock()
            .insert(acct.name.clone(), acct.clone());
        {
            let mut groups = self.groups.lock();
            for deps in groups.values_mut() {
                for slot in deps.iter_mut() {
                    if slot.provider.name == acct.name
                        || old.as_ref().is_some_and(|o| Arc::ptr_eq(&slot.provider, o))
                    {
                        *slot = slot.with_provider(acct.clone());
                    }
                }
            }
        }
        {
            let mut aliases = self.alias_to_provider.lock();
            aliases.retain(|k, v| v != &acct.name || alias.as_deref().is_some_and(|a| k == a));
            if let Some(a) = alias {
                aliases.entry(a).or_insert_with(|| acct.name.clone());
            }
        }
        self.rebuild_cross_provider_pools();
    }

    /// Atomically rename a provider account, rebinding deployments and
    /// rewriting `alias_to_provider` values that point at it.
    pub fn rename_provider(&self, old_name: &str, new_name: &str) -> Result<(), String> {
        if new_name.is_empty() {
            return Err("new provider name must not be empty".to_string());
        }
        {
            let providers = self.providers.lock();
            if !providers.contains_key(old_name) {
                return Err(format!("unknown provider '{old_name}'"));
            }
            if providers.contains_key(new_name) && old_name != new_name {
                return Err(format!("provider '{new_name}' already exists"));
            }
        }
        if old_name == new_name {
            return Ok(());
        }
        {
            let aliases = self.alias_to_provider.lock();
            if let Some(owner) = aliases.get(new_name) {
                if owner != old_name {
                    return Err(format!(
                        "alias_id '{new_name}' already used by provider '{owner}'"
                    ));
                }
            }
        }

        let (new_acct, old_acct) = {
            let mut providers = self.providers.lock();
            let old_acct = providers
                .get(old_name)
                .cloned()
                .expect("provider existence checked above");
            let new_acct = Arc::new(old_acct.clone_renamed(new_name));
            match providers.get_index_of(old_name) {
                Some(idx) => {
                    providers.shift_remove(old_name);
                    providers.shift_insert(idx, new_name.to_string(), new_acct.clone());
                }
                None => {
                    providers.insert(new_name.to_string(), new_acct.clone());
                }
            }
            (new_acct, old_acct)
        };

        {
            let mut groups = self.groups.lock();
            for deps in groups.values_mut() {
                for slot in deps.iter_mut() {
                    if slot.provider.name == old_name || Arc::ptr_eq(&slot.provider, &old_acct) {
                        *slot = slot.with_provider(new_acct.clone());
                    }
                }
            }
        }
        {
            let mut aliases = self.alias_to_provider.lock();
            for v in aliases.values_mut() {
                if v == old_name {
                    *v = new_name.to_string();
                }
            }
        }
        self.rebuild_cross_provider_pools();
        Ok(())
    }

    /// Remove a provider (admin delete). Detached deployments go with it.
    pub fn remove_provider(&self, name: &str) -> bool {
        let removed = self.providers.lock().shift_remove(name).is_some();
        if removed {
            let mut groups = self.groups.lock();
            for deps in groups.values_mut() {
                deps.retain(|d| d.provider.name != name);
            }
            groups.retain(|_, deps| !deps.is_empty());
            drop(groups);
            self.alias_to_provider
                .lock()
                .retain(|_, provider| provider != name);
            self.rebuild_cross_provider_pools();
        }
        removed
    }

    /// Add a deployment to a group (admin attach).
    pub fn add_deployment(&self, dep: Arc<Deployment>) {
        self.groups
            .lock()
            .entry(dep.group.clone())
            .or_default()
            .push(dep);
        self.rebuild_cross_provider_pools();
    }

    /// Remove matching deployments from a group; returns how many were removed.
    pub fn remove_deployments(
        &self,
        group: &str,
        mut predicate: impl FnMut(&Deployment) -> bool,
    ) -> usize {
        let mut groups = self.groups.lock();
        let Some(deps) = groups.get_mut(group) else {
            return 0;
        };
        let before = deps.len();
        deps.retain(|d| !predicate(d));
        let removed = before - deps.len();
        if deps.is_empty() {
            groups.shift_remove(group);
        }
        drop(groups);
        self.rebuild_cross_provider_pools();
        removed
    }

    /// Remove matching deployments from a group and return the removed Arcs
    /// (so callers can inspect provider/model before deleting DB rows).
    pub fn take_deployments_matching(
        &self,
        group: &str,
        predicate: &dyn Fn(&Deployment) -> bool,
    ) -> Vec<Arc<Deployment>> {
        let mut groups = self.groups.lock();
        let Some(deps) = groups.get_mut(group) else {
            return Vec::new();
        };
        let mut removed = Vec::new();
        let mut kept = Vec::with_capacity(deps.len());
        for d in deps.drain(..) {
            if predicate(&d) {
                removed.push(d);
            } else {
                kept.push(d);
            }
        }
        *deps = kept;
        if deps.is_empty() {
            groups.shift_remove(group);
        }
        drop(groups);
        if !removed.is_empty() {
            self.rebuild_cross_provider_pools();
        }
        removed
    }

    /// Update one deployment's weight in place, preserving its `id`, list
    /// position, and `DepState`.
    pub fn update_deployment_weight(
        &self,
        group: &str,
        provider_name: &str,
        model_id: &str,
        weight: i64,
    ) -> bool {
        let updated = {
            let mut groups = self.groups.lock();
            let Some(deps) = groups.get_mut(group) else {
                return false;
            };
            let Some(idx) = deps
                .iter()
                .position(|d| d.provider.name == provider_name && d.model_id == model_id)
            else {
                return false;
            };
            deps[idx] = deps[idx].with_weight(weight);
            true
        };
        if updated {
            self.rebuild_cross_provider_pools();
        }
        updated
    }

    /// Update one deployment's limits in place, preserving its `id`, list
    /// position, and `DepState`.
    #[allow(clippy::too_many_arguments)]
    pub fn update_deployment_limits(
        &self,
        group: &str,
        provider_name: &str,
        model_id: &str,
        rpm: Option<i64>,
        tpm: Option<i64>,
        timeout: Option<f64>,
        max_tokens: Option<i64>,
        prompt_cache: bool,
    ) -> bool {
        let mut groups = self.groups.lock();
        let Some(deps) = groups.get_mut(group) else {
            return false;
        };
        let Some(idx) = deps
            .iter()
            .position(|d| d.provider.name == provider_name && d.model_id == model_id)
        else {
            return false;
        };
        deps[idx] = deps[idx].with_limits(rpm, tpm, timeout, max_tokens, prompt_cache);
        true
    }

    /// Replace a group's deployment list wholesale.
    pub fn set_group(&self, group: &str, deps: Vec<Arc<Deployment>>) {
        let mut groups = self.groups.lock();
        if deps.is_empty() {
            groups.shift_remove(group);
        } else {
            groups.insert(group.to_string(), deps);
        }
        drop(groups);
        self.rebuild_cross_provider_pools();
    }

    /// Port of `resolve_group`.
    ///
    /// `seen` already terminates an alias cycle (AUDIT #304 removed the 8-hop
    /// budget, which cut off legitimate chains).
    pub fn resolve_group(&self, requested: &str) -> (Option<String>, Vec<Arc<Deployment>>) {
        let mut name = requested.to_string();
        let mut seen: HashSet<String> = HashSet::new();
        seen.insert(name.clone());
        loop {
            let aliases = self.alias_override.lock().clone();
            let entry = match &aliases {
                Some(m) => m.get(&name).cloned(),
                None => self.settings.model_group_alias.get(&name).cloned(),
            };
            let nxt = alias_target(entry.as_ref());
            let Some(nxt) = nxt else { break };
            if nxt == name {
                break;
            }
            if seen.contains(&nxt) {
                // Alias cycle (a -> b -> a): fail closed (AUDIT #109).
                tracing::warn!(
                    requested = %requested,
                    group = %nxt,
                    chain = ?seen,
                    "model_group_alias_cycle"
                );
                return (None, Vec::new());
            }
            seen.insert(nxt.clone());
            name = nxt;
        }
        let deps = self.group(&name);
        if !deps.is_empty() {
            return (Some(name), deps);
        }
        // Last resort: `requested` may be a provider alias_id. Runs *after* the
        // group and model_group_alias lookups so it cannot capture a real group
        // (AUDIT #293).
        let pname = self.alias_to_provider.lock().get(requested).cloned();
        if let Some(pname) = pname {
            let groups = self.groups.lock();
            let deps: Vec<Arc<Deployment>> = groups
                .values()
                .flat_map(|deps| deps.iter().cloned())
                .filter(|d| d.provider.name == pname)
                .collect();
            if deps.is_empty() {
                return (None, Vec::new());
            }
            return (Some(requested.to_string()), deps);
        }
        (None, Vec::new())
    }

    fn auth_of(ctx: &RequestContext) -> Option<AuthInfo> {
        ctx.auth
            .as_ref()
            .and_then(|a| a.downcast_ref::<AuthInfo>())
            .cloned()
    }

    /// Port of `pick_deployment`.
    ///
    /// Picks a healthy deployment; `exclude` holds ids of deployments that
    /// already failed this request. A deployment whose rpm/tpm window is full
    /// is skipped so traffic diverts to a sibling; when every candidate is
    /// saturated this returns `None` (the caller turns that into a 429).
    /// The picked deployment's slot is reserved here, at admission.
    pub fn pick_deployment(
        &self,
        deps: &[Arc<Deployment>],
        ctx: &mut RequestContext,
        exclude: &HashSet<u64>,
    ) -> Option<Arc<Deployment>> {
        let mut avail: Vec<Arc<Deployment>> = deps
            .iter()
            .filter(|d| d.available() && !exclude.contains(&d.id))
            .cloned()
            .collect();
        if avail.is_empty() {
            // nothing fresh left: reuse allowed
            avail = deps.iter().filter(|d| d.available()).cloned().collect();
        }
        if avail.is_empty() {
            return None;
        }
        let est = ctx.est_tokens;
        let mut avail: Vec<Arc<Deployment>> = avail
            .into_iter()
            .filter(|d| !d.rate_limited(None, est))
            .collect();
        if avail.is_empty() {
            // Every candidate is at its cap: refuse rather than exceed it.
            return None;
        }
        // Concurrency shedding, lane-aware.
        let settings = &self.settings;
        let auth = Self::auth_of(ctx);
        let mut kept: Vec<Arc<Deployment>> = Vec::new();
        let mut shed: Vec<Arc<Deployment>> = Vec::new();
        for d in avail.drain(..) {
            match lane_ceiling(&d, settings, auth.as_ref()) {
                Some(ceiling) if d.inflight() >= ceiling => shed.push(d),
                _ => kept.push(d),
            }
        }
        if kept.is_empty() && !shed.is_empty() {
            // Record why, so the caller's 503 names the bound that refused it.
            ctx.metadata
                .insert("shed_reason".to_string(), json!("inflight"));
            return None;
        }
        let mut avail = if kept.is_empty() { shed } else { kept };

        // Prompt-prefix affinity, then session affinity: both are evaluated
        // after every health/cap/lane filter.
        if let Some(pinned) = self.prefix_pin(&avail, exclude, auth.as_ref(), ctx) {
            pinned.reserve_slot(&ctx.request_id, est);
            return Some(pinned);
        }
        if let Some(pinned) = self.affinity_pin(&avail, exclude, auth.as_ref(), ctx) {
            pinned.reserve_slot(&ctx.request_id, est);
            return Some(pinned);
        }
        // Prefer fully-healthy deployments; probation ones only serve when no
        // fresh sibling exists (the healer restored them on a trial basis).
        let fresh: Vec<Arc<Deployment>> =
            avail.iter().filter(|d| !d.probation()).cloned().collect();
        if !fresh.is_empty() {
            avail = fresh;
        }
        let chosen = self.choose(&avail, deps);
        self.pin_affinity(ctx, &chosen);
        // Reserve at the single exit point.
        chosen.reserve_slot(&ctx.request_id, est);
        Some(chosen)
    }

    /// The deployment this session is pinned to, if the pin is still valid.
    fn affinity_pin(
        &self,
        avail: &[Arc<Deployment>],
        exclude: &HashSet<u64>,
        auth: Option<&AuthInfo>,
        ctx: &RequestContext,
    ) -> Option<Arc<Deployment>> {
        if !self.settings.session_affinity {
            return None;
        }
        let session = ctx.session_id.as_ref().filter(|s| !s.is_empty())?;
        let entry = self.affinity.lock().get(session).copied();
        let (dep_id, expiry) = entry?;
        if expiry <= monotonic() {
            // Drop on read, so a map nobody touches again cannot grow forever.
            self.affinity.lock().remove(session);
            return None;
        }
        for d in avail {
            if d.id == dep_id && !exclude.contains(&d.id) && d.available() {
                match lane_ceiling(d, &self.settings, auth) {
                    None => return Some(d.clone()),
                    Some(ceiling) if d.inflight() < ceiling => return Some(d.clone()),
                    _ => {}
                }
            }
        }
        None
    }

    /// Record *chosen* as this session's deployment for the TTL window.
    fn pin_affinity(&self, ctx: &RequestContext, chosen: &Arc<Deployment>) {
        if !self.settings.session_affinity {
            return;
        }
        let Some(session) = ctx.session_id.as_ref().filter(|s| !s.is_empty()) else {
            return;
        };
        self.affinity.lock().insert(
            session.clone(),
            (
                chosen.id,
                monotonic() + self.settings.session_affinity_ttl_s,
            ),
        );
    }

    /// Cumulative prefix hashes (base system+tools, then each successive body
    /// message). Cached on the context: `pick_deployment` runs once per attempt
    /// and the prefix chain does not change across retries.
    fn prefix_hashes_for(&self, ctx: &mut RequestContext) -> Vec<String> {
        if let Some(cached) = ctx.metadata.get("_prefix_hashes").and_then(Value::as_array) {
            return cached
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
        }
        let hashes = wiwi_cache::prefix_hashes(&ctx.ir_req, 64);
        ctx.metadata.insert(
            "_prefix_hashes".to_string(),
            Value::Array(hashes.iter().cloned().map(Value::String).collect()),
        );
        hashes
    }

    fn prefix_pin(
        &self,
        avail: &[Arc<Deployment>],
        exclude: &HashSet<u64>,
        auth: Option<&AuthInfo>,
        ctx: &mut RequestContext,
    ) -> Option<Arc<Deployment>> {
        if !self.settings.prefix_affinity {
            return None;
        }
        let hashes = self.prefix_hashes_for(ctx);
        if hashes.is_empty() {
            return None;
        }
        // Walk longest shared prefix first so a multi-turn conversation pins
        // to the deployment serving its closest earlier turn, not just its
        // system prompt; fall back to shorter shared prefixes when the
        // closest deployment is cooling down, excluded or lane-saturated.
        for dep_id in self.prefix_affinity.iter_candidates(&hashes) {
            for d in avail {
                if d.id == dep_id && !exclude.contains(&d.id) && d.available() {
                    match lane_ceiling(d, &self.settings, auth) {
                        None => return Some(d.clone()),
                        Some(ceiling) if d.inflight() < ceiling => return Some(d.clone()),
                        _ => {}
                    }
                }
            }
        }
        None
    }

    fn pin_prefix(&self, ctx: &mut RequestContext, chosen: &Arc<Deployment>) {
        if !self.settings.prefix_affinity {
            return;
        }
        let hashes = self.prefix_hashes_for(ctx);
        if !hashes.is_empty() {
            self.prefix_affinity
                .record(&hashes, chosen.id, self.settings.prefix_affinity_ttl_s);
        }
    }

    /// Public pin used by the retry loop after a successful attempt: only a
    /// SUCCESSFUL attempt pins the prompt prefix.
    pub fn pin_prefix_after_success(&self, ctx: &mut RequestContext, chosen: &Arc<Deployment>) {
        self.pin_prefix(ctx, chosen);
    }

    /// Port of `_choose` — apply the routing strategy to a filtered candidate
    /// list.
    fn choose(&self, avail: &[Arc<Deployment>], deps: &[Arc<Deployment>]) -> Arc<Deployment> {
        let strategy = self
            .strategy_override
            .lock()
            .unwrap_or(self.settings.routing_strategy);
        match strategy {
            RoutingStrategy::LeastBusy => {
                return min_with_tiebreak(avail, |d| d.inflight() as f64);
            }
            RoutingStrategy::LatencyBased => {
                let cold: Vec<Arc<Deployment>> = avail
                    .iter()
                    .filter(|d| d.p95_latency() == 0.0)
                    .cloned()
                    .collect();
                if !cold.is_empty() && cold.len() == avail.len() {
                    let idx = rand::thread_rng().gen_range(0..cold.len());
                    return cold[idx].clone();
                }
                return min_with_tiebreak(avail, |d| d.p95_latency());
            }
            RoutingStrategy::SimpleShuffle => {}
        }
        // Cross-provider weighted round-robin when the group spans 2+ providers
        // among the available candidates.
        if let Some(group) = deps.first().map(|d| d.group.clone()) {
            let providers: HashSet<&str> = avail.iter().map(|d| d.provider.name.as_str()).collect();
            let mut pools = self.group_provider_rr.lock();
            if let Some(rr) = pools.get_mut(&group) {
                if providers.len() >= 2 {
                    if let Some(picked) = rr.pick(avail, Some(deps)) {
                        return picked;
                    }
                }
            }
        }
        // simple-shuffle: weight-weighted random
        let total: i64 = avail.iter().map(|d| d.weight).sum();
        let mut r = rand::thread_rng().gen::<f64>() * total as f64;
        for d in avail {
            r -= d.weight as f64;
            if r <= 0.0 {
                return d.clone();
            }
        }
        avail.last().cloned().expect("avail is non-empty")
    }

    /// Port of `fallback_targets`.
    pub fn fallback_targets(&self, failed_group: &str, table: &str) -> Vec<String> {
        let map = match table {
            "context_window_fallbacks" => &self.settings.context_window_fallbacks,
            _ => &self.settings.fallbacks,
        };
        map.get(failed_group).cloned().unwrap_or_default()
    }

    /// Port of `set_provider_alias` — validate first, then swap atomically.
    pub fn set_provider_alias(&self, name: &str, alias_id: Option<String>) -> Result<(), String> {
        let acct = self
            .provider(name)
            .ok_or_else(|| format!("unknown provider '{name}'"))?;
        let alias = alias_id.filter(|a| !a.is_empty());
        if let Some(a) = alias.as_deref() {
            {
                let aliases = self.alias_to_provider.lock();
                if let Some(prior) = aliases.get(a) {
                    if prior != name {
                        return Err(format!("alias_id '{a}' already used by provider '{prior}'"));
                    }
                }
            }
            if a != name && self.providers.lock().contains_key(a) {
                return Err(format!(
                    "alias_id '{a}' is the name of an existing provider — pick a different alias"
                ));
            }
        }

        let mut aliases = self.alias_to_provider.lock();
        aliases.retain(|_, v| v != name);
        if let Some(a) = alias {
            aliases.insert(a.clone(), name.to_string());
            *acct.alias_id.lock() = Some(a);
        } else {
            *acct.alias_id.lock() = None;
        }
        Ok(())
    }

    /// Port of `rebuild_cross_provider_pools`.
    pub fn rebuild_cross_provider_pools(&self) {
        let groups = self.groups.lock();
        let mut pools: HashMap<String, CrossProviderWRR> = HashMap::new();
        for (gname, deps) in groups.iter() {
            let providers: HashSet<&str> = deps.iter().map(|d| d.provider.name.as_str()).collect();
            if providers.len() >= 2 {
                pools.insert(gname.clone(), CrossProviderWRR::default());
            }
        }
        drop(groups);
        *self.group_provider_rr.lock() = pools;
    }

    /// Cycle counters, read by the retry loop.
    pub fn provider_consec(&self) -> parking_lot::MutexGuard<'_, HashMap<String, i64>> {
        self.provider_consec.lock()
    }

    pub fn key_consec(&self) -> parking_lot::MutexGuard<'_, HashMap<(String, String), i64>> {
        self.key_consec.lock()
    }

    /// Proxy-log shim exposed for the retry loop.
    pub fn log_proxy_event(&self, level: &str, message: &str, request_id: &str) {
        self.proxy_log(level, message, request_id);
    }
}

/// Build a `ProviderAccount` from config (mirrors `Router._build`).
pub fn provider_account_from_def(p: &ProviderDef, default_timeout: f64) -> ProviderAccount {
    let base = p
        .base_url
        .clone()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| default_base_url(p.provider.as_str()));
    let keys = p
        .keys
        .iter()
        .map(|k| ProviderKey::new(k.label.clone(), k.key.clone(), k.weight, k.enabled))
        .collect();
    ProviderAccount::new(
        p.name.clone(),
        p.provider.as_str(),
        base,
        p.timeout_s.unwrap_or(default_timeout),
        p.extra_headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        p.round_robin,
        p.enabled,
        keys,
        p.alias_id.clone(),
    )
}

/// Build a `Deployment` from a config model entry.
pub fn deployment_from_params(
    group: &str,
    provider: Arc<ProviderAccount>,
    wp: &DeploymentParams,
) -> Deployment {
    Deployment::new(
        group,
        provider,
        wp.model.clone(),
        wp.weight,
        wp.rpm,
        wp.tpm,
        wp.timeout,
        wp.max_tokens,
        wp.extra_headers.clone(),
        wp.extra_body.clone(),
        wp.prompt_cache,
        wp.prompt_cache_min_tokens,
        wp.opencode_free_tier_cloak,
        wp.max_inflight,
    )
}

/// Failover mode from router settings.
pub fn failover_mode_of(settings: &RouterSettings) -> FailoverMode {
    match settings.failover_mode {
        wiwi_config::models::FailoverMode::AnyError => FailoverMode::AnyError,
        wiwi_config::models::FailoverMode::Standard => FailoverMode::Standard,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiwi_config::models::{
        CacheSettings, GeneralSettings, HealerSettings, RealtimeSettings, TelemetrySettings,
        WiwiSettings,
    };

    fn key_def(label: &str, weight: i64) -> wiwi_config::models::KeyDef {
        wiwi_config::models::KeyDef {
            label: label.to_string(),
            key: format!("sk-{label}"),
            weight,
            enabled: true,
        }
    }

    fn provider(
        name: &str,
        ptype: &str,
        base: &str,
        keys: Vec<wiwi_config::models::KeyDef>,
    ) -> ProviderDef {
        ProviderDef {
            name: name.to_string(),
            provider: wiwi_config::models::ProviderType::parse(ptype).unwrap(),
            base_url: Some(base.to_string()),
            timeout_s: None,
            extra_headers: Default::default(),
            round_robin: true,
            enabled: true,
            keys,
            alias_id: None,
        }
    }

    fn params(provider: &str, model: &str) -> DeploymentParams {
        let mut p: DeploymentParams = serde_json::from_value(json!({
            "provider": provider,
            "model": model,
        }))
        .unwrap();
        p.extra_headers = Default::default();
        p.extra_body = Default::default();
        p
    }

    fn config(providers: Vec<ProviderDef>, models: Vec<(&str, &str, &str)>) -> WiwiConfig {
        let model_list = models
            .into_iter()
            .map(|(group, provider, model)| wiwi_config::models::ModelEntry {
                model_name: group.to_string(),
                wiwi_params: params(provider, model),
            })
            .collect();
        WiwiConfig {
            providers,
            model_list,
            router_settings: RouterSettings::default(),
            general_settings: GeneralSettings::default(),
            wiwi_settings: WiwiSettings::default(),
            cache_settings: CacheSettings::default(),
            healer: HealerSettings::default(),
            telemetry: TelemetrySettings::default(),
            realtime: RealtimeSettings::default(),
        }
    }

    fn ctx(model: &str) -> RequestContext {
        RequestContext::new(
            wiwi_context::Surface::Chat,
            wiwi_ir::Request {
                model: model.to_string(),
                ..Default::default()
            },
        )
    }

    #[test]
    fn catalog_and_config_agree_on_provider_types() {
        let catalog: HashSet<String> = builtin_provider_types()
            .iter()
            .map(|p| p["provider_type"].as_str().unwrap().to_string())
            .collect();
        let types: HashSet<String> = wiwi_config::models::PROVIDER_TYPES
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(catalog, types);
        assert_eq!(
            default_base_url("opencode"),
            "https://opencode.ai/inference/openai/v1"
        );
        assert_eq!(default_base_url("openai-compatible"), "");
    }

    #[test]
    fn build_registers_groups_and_aliases() {
        let cfg = config(
            vec![provider(
                "p1",
                "openai",
                "https://a/v1",
                vec![key_def("k", 1)],
            )],
            vec![("gpt", "p1", "gpt-4")],
        );
        let router = Router::new(&cfg).unwrap();
        let (name, deps) = router.resolve_group("gpt");
        assert_eq!(name.as_deref(), Some("gpt"));
        assert_eq!(deps[0].model_id, "gpt-4");
        assert_eq!(deps[0].provider.base_url, "https://a/v1");
        assert!(router.resolve_group("nope").0.is_none());
    }

    #[test]
    fn unknown_provider_is_a_build_error() {
        let cfg = config(
            vec![provider(
                "p1",
                "openai",
                "https://a/v1",
                vec![key_def("k", 1)],
            )],
            vec![("gpt", "missing", "gpt-4")],
        );
        assert!(Router::new(&cfg).is_err());
    }

    #[test]
    fn alias_chains_resolve_and_cycles_fail_closed() {
        let mut cfg = config(
            vec![provider("p1", "openai", "", vec![key_def("k", 1)])],
            vec![("base", "p1", "m")],
        );
        cfg.router_settings
            .model_group_alias
            .insert("a".into(), AliasValue::Str("b".into()));
        cfg.router_settings
            .model_group_alias
            .insert("b".into(), AliasValue::Str("base".into()));
        let router = Router::new(&cfg).unwrap();
        assert_eq!(router.resolve_group("a").0.as_deref(), Some("base"));

        let mut cfg = config(
            vec![provider("p1", "openai", "", vec![key_def("k", 1)])],
            vec![("base", "p1", "m")],
        );
        cfg.router_settings
            .model_group_alias
            .insert("a".into(), AliasValue::Str("b".into()));
        cfg.router_settings
            .model_group_alias
            .insert("b".into(), AliasValue::Str("a".into()));
        let router = Router::new(&cfg).unwrap();
        assert!(router.resolve_group("a").0.is_none());
    }

    #[test]
    fn provider_alias_resolves_to_its_deployments() {
        let mut cfg = config(
            vec![provider("p1", "openai", "", vec![key_def("k", 1)])],
            vec![("g1", "p1", "m1")],
        );
        cfg.providers[0].alias_id = Some("acct".into());
        let router = Router::new(&cfg).unwrap();
        let (name, deps) = router.resolve_group("acct");
        assert_eq!(name.as_deref(), Some("acct"));
        assert_eq!(deps.len(), 1);
        // A real group name still wins over a same-named provider alias.
        let mut cfg = config(
            vec![provider("p1", "openai", "", vec![key_def("k", 1)])],
            vec![("acct", "p1", "m1")],
        );
        cfg.providers[0].alias_id = Some("acct".into());
        let router = Router::new(&cfg).unwrap();
        assert_eq!(router.resolve_group("acct").0.as_deref(), Some("acct"));
    }

    #[test]
    fn pick_reserves_and_respects_caps() {
        let mut cfg = config(
            vec![provider("p1", "openai", "", vec![key_def("k", 1)])],
            vec![("g", "p1", "m")],
        );
        cfg.model_list[0].wiwi_params.rpm = Some(1);
        let router = Router::new(&cfg).unwrap();
        let (_, deps) = router.resolve_group("g");
        let mut c = ctx("g");
        assert!(router
            .pick_deployment(&deps, &mut c, &HashSet::new())
            .is_some());
        // The reservation now saturates the rpm cap.
        let mut c2 = ctx("g");
        assert!(router
            .pick_deployment(&deps, &mut c2, &HashSet::new())
            .is_none());
        // Refunding reopens it.
        deps[0].release_slot(&c.request_id);
        assert!(router
            .pick_deployment(&deps, &mut c2, &HashSet::new())
            .is_some());
    }

    #[test]
    fn lane_shedding_records_the_reason() {
        let mut cfg = config(
            vec![provider("p1", "openai", "", vec![key_def("k", 1)])],
            vec![("g", "p1", "m")],
        );
        cfg.router_settings.max_inflight = Some(1);
        cfg.router_settings
            .priority_lanes
            .insert("bulk".into(), 1.0);
        cfg.router_settings.default_lane = "bulk".into();
        let router = Router::new(&cfg).unwrap();
        let (_, deps) = router.resolve_group("g");
        deps[0].increment_inflight();
        let mut c = ctx("g");
        assert!(router
            .pick_deployment(&deps, &mut c, &HashSet::new())
            .is_none());
        assert_eq!(c.metadata["shed_reason"], json!("inflight"));
    }

    #[test]
    fn least_busy_prefers_the_idle_sibling() {
        let mut cfg = config(
            vec![provider("p1", "openai", "", vec![key_def("k", 1)])],
            vec![("g", "p1", "m1"), ("g", "p1", "m2")],
        );
        cfg.router_settings.routing_strategy = RoutingStrategy::LeastBusy;
        let router = Router::new(&cfg).unwrap();
        let (_, deps) = router.resolve_group("g");
        deps[0].increment_inflight();
        for _ in 0..20 {
            let mut c = ctx("g");
            let picked = router
                .pick_deployment(&deps, &mut c, &HashSet::new())
                .unwrap();
            assert_eq!(picked.model_id, "m2");
            picked.decrement_inflight();
        }
    }

    #[test]
    fn session_affinity_pins_the_same_deployment() {
        let mut cfg = config(
            vec![provider("p1", "openai", "", vec![key_def("k", 1)])],
            vec![("g", "p1", "m1"), ("g", "p1", "m2")],
        );
        cfg.router_settings.session_affinity = true;
        let router = Router::new(&cfg).unwrap();
        let (_, deps) = router.resolve_group("g");
        let mut c = ctx("g");
        c.session_id = Some("s1".into());
        let first = router
            .pick_deployment(&deps, &mut c, &HashSet::new())
            .unwrap();
        for _ in 0..20 {
            let mut c2 = ctx("g");
            c2.session_id = Some("s1".into());
            let again = router
                .pick_deployment(&deps, &mut c2, &HashSet::new())
                .unwrap();
            assert_eq!(again.id, first.id);
            again.decrement_inflight();
        }
    }

    #[test]
    fn prefix_affinity_pins_the_shared_conversation_prefix() {
        let mut cfg = config(
            vec![provider("p1", "openai", "", vec![key_def("k", 1)])],
            vec![("g", "p1", "m1"), ("g", "p1", "m2")],
        );
        cfg.router_settings.prefix_affinity = true;
        let router = Router::new(&cfg).unwrap();
        let (_, deps) = router.resolve_group("g");

        let mk_ctx = |extra_turn: bool| {
            use wiwi_ir::{Message, Part, Role, TextPart};
            let mut msgs = vec![
                Message {
                    role: Role::System,
                    parts: vec![Part::Text(TextPart {
                        text: "you are a helpful assistant".into(),
                        cache_control: Default::default(),
                    })],
                },
                Message {
                    role: Role::User,
                    parts: vec![Part::Text(TextPart {
                        text: "first user message".into(),
                        cache_control: Default::default(),
                    })],
                },
                Message {
                    role: Role::Assistant,
                    parts: vec![Part::Text(TextPart {
                        text: "assistant answer".into(),
                        cache_control: Default::default(),
                    })],
                },
            ];
            if extra_turn {
                msgs.push(Message {
                    role: Role::User,
                    parts: vec![Part::Text(TextPart {
                        text: "follow-up question".into(),
                        cache_control: Default::default(),
                    })],
                });
            }
            let mut c = ctx("g");
            c.ir_req.messages = msgs;
            c
        };

        let mut c1 = mk_ctx(false);
        let first = router
            .pick_deployment(&deps, &mut c1, &HashSet::new())
            .expect("first turn picks");
        router.pin_prefix_after_success(&mut c1, &first);
        first.release_slot(&c1.request_id);

        // The next turn extends the conversation by one message; its longest
        // shared prefix is still pinned to `first`.
        for _ in 0..12 {
            let mut c2 = mk_ctx(true);
            let pinned = router
                .pick_deployment(&deps, &mut c2, &HashSet::new())
                .expect("second turn picks");
            assert_eq!(pinned.id, first.id, "prefix affinity must pin turn 2");
            pinned.release_slot(&c2.request_id);
        }

        // A request with a different system prompt shares NO prefix (not even
        // the base hash) and is not pinned.
        use wiwi_ir::{Message, Part, Role, TextPart};
        let mut other = ctx("g");
        other.ir_req.messages = vec![
            Message {
                role: Role::System,
                parts: vec![Part::Text(TextPart {
                    text: "you are a pirate".into(),
                    cache_control: Default::default(),
                })],
            },
            Message {
                role: Role::User,
                parts: vec![Part::Text(TextPart {
                    text: "completely unrelated opening".into(),
                    cache_control: Default::default(),
                })],
            },
        ];
        let other_dep = router
            .pick_deployment(&deps, &mut other, &HashSet::new())
            .expect("unrelated request picks");
        other_dep.release_slot(&other.request_id);
        // With round-robin strategy the unrelated request alternates away from
        // `first` rather than always sticking to the prefix pin.
        let mut hits_first = 0;
        for _ in 0..4 {
            let mut o2 = ctx("g");
            o2.ir_req.messages = other.ir_req.messages.clone();
            let d = router
                .pick_deployment(&deps, &mut o2, &HashSet::new())
                .unwrap();
            if d.id == first.id {
                hits_first += 1;
            }
            d.release_slot(&o2.request_id);
        }
        assert!(hits_first < 4, "unrelated prompts must not share the pin");
    }

    #[test]
    fn prefix_affinity_falls_back_to_a_shorter_shared_prefix_when_closest_is_excluded() {
        fn tmsg(role: wiwi_ir::Role, text: &str) -> wiwi_ir::Message {
            wiwi_ir::Message {
                role,
                parts: vec![wiwi_ir::Part::Text(wiwi_ir::TextPart {
                    text: text.to_string(),
                    cache_control: Default::default(),
                })],
            }
        }
        let mut cfg = config(
            vec![provider("p1", "openai", "", vec![key_def("k", 1)])],
            vec![("g", "p1", "m1"), ("g", "p1", "m2"), ("g", "p1", "m3")],
        );
        cfg.router_settings.prefix_affinity = true;
        let router = Router::new(&cfg).unwrap();
        let (_, deps) = router.resolve_group("g");

        // turn 1 = [user "u1"], turn 2 = [user "u1", assistant "a1", user "u2"].
        let turn1_req = wiwi_ir::Request {
            model: "g".into(),
            messages: vec![tmsg(wiwi_ir::Role::User, "u1")],
            ..Default::default()
        };
        let turn2_req = wiwi_ir::Request {
            model: "g".into(),
            messages: vec![
                tmsg(wiwi_ir::Role::User, "u1"),
                tmsg(wiwi_ir::Role::Assistant, "a1"),
                tmsg(wiwi_ir::Role::User, "u2"),
            ],
            ..Default::default()
        };
        let h1 = wiwi_cache::prefix_hashes(&turn1_req, 64);
        let h2 = wiwi_cache::prefix_hashes(&turn2_req, 64);
        assert_eq!(h1.len(), 2);
        assert_eq!(&h2[..2], &h1[..], "turn 1 prefixes are a prefix of turn 2");

        router.prefix_affinity.record(&h1, deps[1].id, 600.0);
        router.prefix_affinity.record(&h2, deps[0].id, 600.0);

        // Closest-prefix deployment is available: longest prefix wins.
        let mut c = ctx("g");
        c.ir_req = turn2_req.clone();
        let closest = router
            .pick_deployment(&deps, &mut c, &HashSet::new())
            .expect("closest picks");
        assert_eq!(closest.id, deps[0].id);
        closest.release_slot(&c.request_id);

        // Closest-prefix deployment excluded: falls back to the shorter
        // prefix's deployment rather than a deployment with no shared prefix.
        let mut exclude = HashSet::new();
        exclude.insert(deps[0].id);
        let fallback = router
            .pick_deployment(&deps, &mut c, &exclude)
            .expect("fallback picks");
        assert_eq!(fallback.id, deps[1].id);
        fallback.release_slot(&c.request_id);
    }

    #[test]
    fn alias_assignment_rejects_collisions() {
        let cfg = config(
            vec![
                provider("p1", "openai", "", vec![key_def("k", 1)]),
                provider("p2", "openai", "", vec![key_def("k", 1)]),
            ],
            vec![("g", "p1", "m")],
        );
        let router = Router::new(&cfg).unwrap();
        router
            .set_provider_alias("p1", Some("shared".to_string()))
            .unwrap();
        assert!(router
            .set_provider_alias("p2", Some("shared".to_string()))
            .is_err());
        router.set_provider_alias("p1", None).unwrap();
        assert!(router
            .set_provider_alias("p2", Some("shared".to_string()))
            .is_ok());
        assert!(router
            .set_provider_alias("nope", Some("x".to_string()))
            .is_err());
    }

    #[test]
    fn cross_provider_rotation_visits_both_providers() {
        let cfg = config(
            vec![
                provider("p1", "openai", "", vec![key_def("k", 1)]),
                provider("p2", "openai", "", vec![key_def("k", 1)]),
            ],
            vec![("g", "p1", "m1"), ("g", "p2", "m2")],
        );
        let router = Router::new(&cfg).unwrap();
        let (_, deps) = router.resolve_group("g");
        let mut seen: HashSet<String> = HashSet::new();
        for _ in 0..6 {
            let mut c = ctx("g");
            let picked = router
                .pick_deployment(&deps, &mut c, &HashSet::new())
                .unwrap();
            seen.insert(picked.provider.name.clone());
            picked.release_slot(&c.request_id);
        }
        assert_eq!(seen.len(), 2, "{seen:?}");
    }

    #[test]
    fn removing_a_provider_drops_its_deployments() {
        let cfg = config(
            vec![provider("p1", "openai", "", vec![key_def("k", 1)])],
            vec![("g", "p1", "m")],
        );
        let router = Router::new(&cfg).unwrap();
        assert!(router.remove_provider("p1"));
        assert!(router.group("g").is_empty());
        assert!(!router.remove_provider("p1"));
    }

    #[test]
    fn upsert_provider_rebinds_live_deployments_and_preserves_state() {
        let cfg = config(
            vec![
                provider("p1", "openai", "https://old", vec![key_def("k", 1)]),
                provider("p2", "openai", "https://p2", vec![key_def("k", 1)]),
            ],
            vec![("g", "p1", "m1"), ("g", "p2", "m2")],
        );
        let router = Router::new(&cfg).unwrap();
        let before = router.group("g");
        before[0].increment_inflight();
        before[0].record_latency(0.25);

        let updated = Arc::new(ProviderAccount::new(
            "p1",
            "openai",
            "https://new",
            120.0,
            Default::default(),
            true,
            false,
            vec![ProviderKey::new("k", "sk2", 1, true)],
            Some("al-new".to_string()),
        ));
        router
            .set_provider_alias("p1", Some("al-old".to_string()))
            .unwrap();
        router.upsert_provider(updated.clone());

        let after = router.group("g");
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].id, before[0].id);
        assert_eq!(after[1].provider.name, "p2");
        assert!(Arc::ptr_eq(&after[0].provider, &updated));
        assert_eq!(after[0].provider.base_url, "https://new");
        assert!(!after[0].provider.enabled);
        assert_eq!(after[0].inflight(), 1);
        assert!((after[0].p95_latency() - 0.25).abs() < 1e-9);
        after[0].decrement_inflight();

        let aliases = router.alias_map();
        assert!(!aliases.contains_key("al-old"));
        assert_eq!(aliases.get("al-new").map(String::as_str), Some("p1"));

        // Clearing alias_id on upsert drops the old mapping too.
        let cleared = Arc::new(ProviderAccount::new(
            "p1",
            "openai",
            "https://newer",
            120.0,
            Default::default(),
            true,
            true,
            vec![ProviderKey::new("k", "sk3", 1, true)],
            None,
        ));
        router.upsert_provider(cleared);
        assert!(!router.alias_map().contains_key("al-new"));
        assert_eq!(router.group("g")[0].provider.base_url, "https://newer");
    }

    #[test]
    fn set_provider_alias_validates_before_mutating() {
        let cfg = config(
            vec![
                provider("p1", "openai", "", vec![key_def("k", 1)]),
                provider("p2", "openai", "", vec![key_def("k", 1)]),
            ],
            vec![("g", "p1", "m")],
        );
        let router = Router::new(&cfg).unwrap();
        router.set_provider_alias("p1", Some("a".into())).unwrap();
        router.set_provider_alias("p1", Some("b".into())).unwrap();
        assert_eq!(router.alias_map().get("b").map(String::as_str), Some("p1"));
        assert!(!router.alias_map().contains_key("a"));
        assert_eq!(
            router.provider("p1").unwrap().alias_id.lock().clone(),
            Some("b".to_string())
        );

        // Conflict with another provider's alias: old mapping must survive.
        router
            .set_provider_alias("p2", Some("taken".into()))
            .unwrap();
        assert!(router
            .set_provider_alias("p1", Some("taken".into()))
            .is_err());
        assert_eq!(router.alias_map().get("b").map(String::as_str), Some("p1"));

        // Conflict with another provider's name: old mapping must survive.
        let err = router
            .set_provider_alias("p1", Some("p2".into()))
            .unwrap_err();
        assert!(err.contains("is the name of an existing provider"));
        assert_eq!(router.alias_map().get("b").map(String::as_str), Some("p1"));
        assert_eq!(
            router.provider("p1").unwrap().alias_id.lock().clone(),
            Some("b".to_string())
        );

        router.set_provider_alias("p1", None).unwrap();
        assert!(!router.alias_map().contains_key("b"));
        assert_eq!(router.provider("p1").unwrap().alias_id.lock().clone(), None);
    }

    #[test]
    fn rename_provider_shares_pool_and_rebinds_deployments() {
        let mut cfg_p = provider("p1", "openai", "https://p1", vec![key_def("k1", 1)]);
        cfg_p.alias_id = Some("al1".to_string());
        let cfg = config(
            vec![
                cfg_p,
                provider("p2", "openai", "https://p2", vec![key_def("k", 1)]),
            ],
            vec![("g", "p1", "m")],
        );
        let router = Router::new(&cfg).unwrap();
        router
            .provider("p1")
            .unwrap()
            .update_key("k1", |k| k.mark_cooling(60.0));
        let dep_id = router.group("g")[0].id;

        assert!(router.rename_provider("p1", "").is_err());
        assert!(router.rename_provider("p1", "p2").is_err());
        assert!(router.rename_provider("nope", "p3").is_err());

        router.rename_provider("p1", "p1-new").unwrap();
        assert!(router.provider("p1").is_none());
        let renamed = router.provider("p1-new").unwrap();
        assert!(renamed.get_key("k1").unwrap().cooldown_until > 0.0);
        let deps = router.group("g");
        assert_eq!(deps[0].id, dep_id);
        assert_eq!(deps[0].provider.name, "p1-new");
        assert!(Arc::ptr_eq(&deps[0].provider, &renamed));
        assert_eq!(
            router.alias_map().get("al1").map(String::as_str),
            Some("p1-new")
        );
        assert!(router.resolve_group("al1").1.len() == 1);
    }

    #[test]
    fn update_deployment_weight_and_limits_preserve_identity_and_state() {
        let cfg = config(
            vec![
                provider("p1", "openai", "", vec![key_def("k", 1)]),
                provider("p2", "openai", "", vec![key_def("k", 1)]),
            ],
            vec![("g", "p1", "m1"), ("g", "p2", "m2")],
        );
        let router = Router::new(&cfg).unwrap();
        let orig = router.group("g");
        orig[1].record_latency(0.5);
        orig[1].record_fail(1, 30.0);
        orig[1].increment_inflight();

        assert!(router.update_deployment_weight("g", "p2", "m2", 42));
        assert!(!router.update_deployment_weight("g", "p2", "missing", 1));
        assert!(router.update_deployment_limits(
            "g",
            "p2",
            "m2",
            Some(10),
            Some(100),
            Some(5.0),
            Some(512),
            true
        ));
        assert!(!router.update_deployment_limits("g", "p1", "m2", None, None, None, None, false));

        let deps = router.group("g");
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].weight, orig[0].weight);
        assert_eq!(deps[1].weight, 42);
        assert_eq!(deps[1].id, orig[1].id);
        assert_eq!(deps[1].inflight(), 1);
        assert!(deps[1].cooldown_until() > 0.0);
        assert!((deps[1].p95_latency() - 0.5).abs() < 1e-9);
        assert_eq!(deps[1].rpm, Some(10));
        assert_eq!(deps[1].tpm, Some(100));
        assert_eq!(deps[1].timeout, Some(5.0));
        assert_eq!(deps[1].max_tokens, Some(512));
        assert!(deps[1].prompt_cache);
        deps[1].decrement_inflight();

        let removed = router.take_deployments_matching("g", &|d| d.weight == 42);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].provider.name, "p2");
        assert_eq!(router.group("g").len(), 1);
        let rest = router.take_deployments_matching("g", &|_| true);
        assert_eq!(rest.len(), 1);
        assert!(router.group_names().is_empty());
    }

    #[test]
    fn strategy_and_alias_overrides_reflect_immediately() {
        let mut cfg = config(
            vec![provider("p1", "openai", "", vec![key_def("k", 1)])],
            vec![("g", "p1", "m")],
        );
        cfg.router_settings
            .model_group_alias
            .insert("yaml-alias".into(), AliasValue::Str("g".into()));
        let router = Router::new(&cfg).unwrap();

        assert_eq!(router.current_strategy(), router.settings.routing_strategy);
        assert_eq!(
            router.effective_aliases(),
            cfg.router_settings.model_group_alias
        );

        router.set_strategy(RoutingStrategy::LeastBusy);
        assert_eq!(router.current_strategy(), RoutingStrategy::LeastBusy);

        let mut live = IndexMap::new();
        live.insert("live-alias".to_string(), AliasValue::Str("g".to_string()));
        router.set_aliases(live.clone());
        assert_eq!(router.effective_aliases(), live);
        assert_eq!(router.resolve_group("live-alias").0.as_deref(), Some("g"));
        assert_eq!(router.resolve_group("yaml-alias").0, None);
    }
}
