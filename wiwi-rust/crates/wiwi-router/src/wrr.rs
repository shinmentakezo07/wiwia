//! Picking math shared by `Router::pick_deployment`/`choose`: tie-broken
//! minimum selection, lane-aware concurrency ceilings, and cross-provider
//! smooth weighted round-robin.
//!
//! Split out of `router.rs`: this is the runtime picking algorithm, distinct
//! from `Router`'s bookkeeping (group/provider CRUD, resolve_group, logging).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexMap;
use rand::Rng;

use wiwi_auth::{AuthInfo, KeyType};
use wiwi_config::models::RouterSettings;

use crate::deployment::Deployment;

/// Port of `_min_with_tiebreak` — a tie is broken at random, because equal
/// metrics are the normal state (an idle gateway has `inflight == 0`
/// everywhere) and a bare `min` starved every sibling after the first.
pub fn min_with_tiebreak(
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
pub fn lane_ceiling(
    d: &Deployment,
    settings: &RouterSettings,
    auth: Option<&AuthInfo>,
) -> Option<i64> {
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
        let mut best = avail_providers
            .keys()
            .next()
            .expect("avail_providers non-empty (checked above)")
            .clone();
        let mut best_state = f64::NEG_INFINITY;
        for pname in avail_providers.keys() {
            let s = *self.state.get(pname).unwrap_or(&0.0);
            if s > best_state {
                best_state = s;
                best = pname.clone();
            }
        }
        *self.state.entry(best.clone()).or_insert(0.0) -= total as f64;
        // Second level: rotate within the chosen provider's own deployments
        // using the same smooth-WRR cursor, keyed by deployment id.
        let mut cands: Vec<&Arc<Deployment>> =
            avail.iter().filter(|d| d.provider.name == best).collect();
        if cands.is_empty() {
            return None;
        }
        let dep_total: i64 = cands.iter().map(|d| d.weight).sum();
        for d in &cands {
            *self.dep_cursors.entry(d.id).or_insert(0.0) += d.weight as f64;
        }
        cands.sort_by_key(|a| a.id);
        let mut chosen = cands[0].clone();
        let mut chosen_state = f64::NEG_INFINITY;
        for d in &cands {
            let s = *self.dep_cursors.get(&d.id).unwrap_or(&0.0);
            if s > chosen_state {
                chosen_state = s;
                chosen = (*d).clone();
            }
        }
        *self.dep_cursors.entry(chosen.id).or_insert(0.0) -= dep_total as f64;
        Some(chosen)
    }
}
