//! Config-to-runtime construction: resolving a model-group alias entry, and
//! building a `ProviderAccount` / `Deployment` from their config models.
//!
//! Split out of `router.rs`: these are one-shot builders invoked from config
//! loading, not part of the picking/runtime path.

use std::sync::Arc;

use wiwi_config::models::{AliasValue, DeploymentParams, ModelAliasEntry, ProviderDef};

use crate::catalog::default_base_url;
use crate::deployment::Deployment;
use crate::key::{ProviderAccount, ProviderKey};

/// Port of `_alias_target`.
pub fn alias_target(value: Option<&AliasValue>) -> Option<String> {
    match value {
        Some(AliasValue::Str(s)) => Some(s.clone()),
        Some(AliasValue::Entry(ModelAliasEntry { target, .. })) => Some(target.clone()),
        None => None,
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
