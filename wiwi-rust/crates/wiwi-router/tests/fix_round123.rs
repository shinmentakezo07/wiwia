//! Round 123 — cross-provider WRR cursor self-heals against stale deployment
//! ids: pruning detached members, retaining deficits for cooling members,
//! steady-state distribution, and fresh cursors for reattached deployments.
//!
//! Adaptation: Rust exposes CrossProviderWRR::pick(avail, group_deps) but its
//! dep_cursors map is private, so the invariants are pinned behaviourally
//! (membership pruning, prompt recovery after cooldown, share stability)
//! rather than by inspecting private cursor keys.

use std::collections::HashMap;
use std::sync::Arc;

use wiwi_router::key::{ProviderAccount, ProviderKey};
use wiwi_router::{CrossProviderWRR, Deployment};

fn account(name: &str) -> Arc<ProviderAccount> {
    Arc::new(ProviderAccount::new(
        name,
        "openai",
        "https://example.test",
        30.0,
        HashMap::new(),
        true,
        true,
        vec![ProviderKey::new("k", "sk-k", 1, true)],
        None,
    ))
}

fn dep(group: &str, provider: Arc<ProviderAccount>, model_id: &str) -> Arc<Deployment> {
    Arc::new(Deployment::new(
        group,
        provider,
        model_id,
        1,
        None,
        None,
        None,
        None,
        Default::default(),
        Default::default(),
        false,
        None,
        false,
        None,
    ))
}

fn combo() -> (
    Arc<ProviderAccount>,
    Arc<ProviderAccount>,
    Vec<Arc<Deployment>>,
) {
    let p1 = account("p1");
    let p2 = account("p2");
    let deps = vec![
        dep("combo", p1.clone(), "m-a"),
        dep("combo", p1.clone(), "m-b"),
        dep("combo", p2.clone(), "m-c"),
    ];
    (p1, p2, deps)
}

fn picked_ids(
    rr: &mut CrossProviderWRR,
    avail: &[Arc<Deployment>],
    group_deps: Option<&[Arc<Deployment>]>,
    n: usize,
) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for _ in 0..n {
        let picked = rr
            .pick(avail, group_deps)
            .expect("a deployment is available");
        *counts.entry(picked.model_id.clone()).or_insert(0) += 1;
    }
    counts
}

#[test]
fn detached_deployment_cursor_key_is_pruned() {
    let (_p1, _p2, deps) = combo();
    let mut rr = CrossProviderWRR::default();
    let _ = picked_ids(&mut rr, &deps, Some(&deps), 50);

    let surviving = vec![deps[0].clone(), deps[2].clone()];
    let counts = picked_ids(&mut rr, &surviving, Some(&surviving), 100);
    assert_eq!(counts.get("m-b").copied().unwrap_or(0), 0, "{counts:?}");
    assert!(counts.get("m-a").copied().unwrap_or(0) > 0, "{counts:?}");
    assert!(counts.get("m-c").copied().unwrap_or(0) > 0, "{counts:?}");
}

#[test]
fn cooling_member_retains_its_deficit_after_pruning() {
    let (_p1, _p2, deps) = combo();
    let mut rr = CrossProviderWRR::default();
    let m_a = deps[0].clone();
    m_a.record_fail(1, 60.0);
    assert!(m_a.cooldown_until() > 0.0);

    // m-a is still a group member but not available: pruning must use
    // group_deps (all members), not avail.
    let avail = vec![deps[1].clone(), deps[2].clone()];
    let _ = picked_ids(&mut rr, &avail, Some(&deps), 60);

    m_a.mark_recovered();
    let counts = picked_ids(&mut rr, &deps, Some(&deps), 30);
    assert!(counts.get("m-a").copied().unwrap_or(0) > 0, "{counts:?}");
}

#[test]
fn steady_state_distribution_unchanged_by_pruning() {
    let (_p1, _p2, deps) = combo();
    let mut rr = CrossProviderWRR::default();
    let counts = picked_ids(&mut rr, &deps, Some(&deps), 3000);
    let total: usize = counts.values().sum();
    for mid in ["m-a", "m-b", "m-c"] {
        let share = counts.get(mid).copied().unwrap_or(0) as f64 / total as f64;
        assert!(
            (0.28..=0.37).contains(&share),
            "distribution drifted: {counts:?} ({mid}={share:.3})"
        );
    }
}

#[test]
fn reattached_deployment_gets_a_fresh_cursor() {
    let (p1, _p2, deps) = combo();
    let mut rr = CrossProviderWRR::default();
    let _ = picked_ids(&mut rr, &deps, Some(&deps), 20);

    let surviving = vec![deps[1].clone(), deps[2].clone()];
    let _ = picked_ids(&mut rr, &surviving, Some(&surviving), 10);

    let fresh = dep("combo", p1, "m-a");
    let mut group = surviving;
    group.push(fresh);
    let counts = picked_ids(&mut rr, &group, Some(&group), 400);
    assert!(counts.get("m-a").copied().unwrap_or(0) > 0, "{counts:?}");
    // A fresh pool starts empty, matching rebuild_cross_provider_pools.
    let mut fresh_rr = CrossProviderWRR::default();
    let counts = picked_ids(&mut fresh_rr, &group, Some(&group), 400);
    assert!(counts.get("m-a").copied().unwrap_or(0) > 0, "{counts:?}");
}
