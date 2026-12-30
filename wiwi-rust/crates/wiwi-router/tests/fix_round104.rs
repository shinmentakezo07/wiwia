//! Round 104 — router defects (AUDIT #303-#307): retry_after horizon from the
//! saturated window, long alias chains, provider-level cycle_every_n cadence,
//! non-positive weight rejection, and duplicate (provider, model) rotation.
//!
//! Skipped Python case: seeding an old event into the private tpm window
//! requires Python-internal window mutation (plus a 50 s wall-clock advance);
//! the saturated-rpm horizon invariant is pinned via the public API below.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use wiwi_config::loader::load_config_from_string;
use wiwi_context::{RequestContext, Surface};
use wiwi_ir::Request;
use wiwi_providers::base::{ProviderKeyRef, WiwiError};
use wiwi_router::{execute_with_retries, Deployment, Router};

fn config(weights: (i64, i64), cycle: i64) -> wiwi_config::models::WiwiConfig {
    let raw = format!(
        concat!(
        "providers:\n",
        "  - name: pA\n    provider: openai\n    keys: [{{label: ka, key: sk-aaaaaaaaaaaaaaaa}}]\n",
        "  - name: pB\n    provider: openai\n    keys: [{{label: kb, key: sk-bbbbbbbbbbbbbbbb}}]\n",
        "model_list:\n",
        "  - model_name: g\n    wiwi_params: {{provider: pA, model: mA, weight: {}}}\n",
        "  - model_name: g\n    wiwi_params: {{provider: pB, model: mB, weight: {}}}\n",
        "router_settings:\n  num_retries: 0\n  cycle_every_n: {}\n"
        ),
        weights.0, weights.1, cycle
    );
    load_config_from_string(&raw).expect("config parses")
}

fn ctx(i: usize) -> RequestContext {
    let mut c = RequestContext::new(Surface::Chat, Request::new("g"));
    c.request_id = format!("r{i}");
    c.group = Some("g".into());
    c
}

struct NameCall;

impl wiwi_router::CallOne<String> for NameCall {
    fn call<'a>(
        &'a self,
        dep: Arc<Deployment>,
        _key: ProviderKeyRef,
        _ctx: &'a mut RequestContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, WiwiError>> + Send + 'a>> {
        let name = dep.provider.name.clone();
        Box::pin(async move { Ok(name) })
    }
}

async fn provider_sequence(
    weights: (i64, i64),
    cycle: i64,
    n: usize,
) -> (Vec<String>, Arc<Router>) {
    let router = Arc::new(Router::new(&config(weights, cycle)).expect("router builds"));
    let mut seq = Vec::with_capacity(n);
    for i in 0..n {
        let out = execute_with_retries(&router, &mut ctx(i), &NameCall)
            .await
            .expect("call succeeds");
        seq.push(out);
    }
    (seq, router)
}

fn max_run(seq: &[String]) -> HashMap<String, usize> {
    let mut runs: HashMap<String, usize> = HashMap::new();
    let mut cur = 1;
    for w in seq.windows(2) {
        if w[0] == w[1] {
            cur += 1;
        } else {
            let e = runs.entry(w[0].clone()).or_insert(0);
            *e = (*e).max(cur);
            cur = 1;
        }
    }
    if let Some(last) = seq.last() {
        let e = runs.entry(last.clone()).or_insert(0);
        *e = (*e).max(cur);
    }
    runs
}

#[tokio::test]
async fn provider_cycle_cadence_fires_under_skewed_weights() {
    let (seq, _router) = provider_sequence((20, 1), 2, 120).await;
    let runs = max_run(&seq);
    assert!(runs["pA"] <= 2, "provider cadence did not fire: {runs:?}");
}

#[tokio::test]
async fn provider_cycle_counters_do_not_saturate() {
    let (_seq, router) = provider_sequence((50, 1), 3, 120).await;
    let counters = router.provider_consec();
    assert!(
        !counters.is_empty(),
        "expected the provider cadence to have run"
    );
    assert!(
        *counters.values().max().unwrap_or(&0) <= 3,
        "provider counters saturated: {counters:?}"
    );
}

#[tokio::test]
async fn provider_cadence_is_not_a_no_op() {
    let (off, _) = provider_sequence((20, 1), 0, 120).await;
    let (on, _) = provider_sequence((20, 1), 3, 120).await;
    assert!(
        max_run(&on)["pA"] < max_run(&off)["pA"],
        "cycle_every_n had no effect: off={:?} on={:?}",
        max_run(&off),
        max_run(&on)
    );
}

fn bare_dep(rpm: Option<i64>, tpm: Option<i64>) -> Arc<Deployment> {
    let acct = Arc::new(wiwi_router::ProviderAccount::new(
        "p",
        "openai",
        "https://example.test",
        30.0,
        HashMap::new(),
        true,
        true,
        vec![wiwi_router::key::ProviderKey::new("k", "sk-k", 1, true)],
        None,
    ));
    Arc::new(Deployment::new(
        "g",
        acct,
        "m",
        1,
        rpm,
        tpm,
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

#[test]
fn retry_after_uses_saturated_rpm_window_horizon() {
    let dep = bare_dep(Some(3), Some(10_000));
    for i in 0..3 {
        dep.reserve_slot(&format!("r{i}"), 5);
    }
    assert!(dep.rate_limited(None, 5));
    assert!(dep.retry_after_s(None) > 30, "{}", dep.retry_after_s(None));
}

#[test]
fn retry_after_uses_tpm_window_when_tpm_is_the_saturated_one() {
    let dep = bare_dep(Some(10), Some(100));
    dep.reserve_slot("a", 100);
    assert!(dep.rate_limited(None, 1));
    assert!(dep.retry_after_s(None) > 30);
}

#[test]
fn retry_after_is_one_when_no_window_is_saturated() {
    let dep = bare_dep(Some(10), Some(1000));
    dep.reserve_slot("a", 5);
    assert_eq!(dep.retry_after_s(None), 1);
}

fn alias_router(alias_yaml: &str) -> Arc<Router> {
    let raw = format!(
        concat!(
        "providers:\n  - name: p\n    provider: openai\n    keys: [{{label: k, key: sk-aaaaaaaaaaaaaaaa}}]\n",
        "model_list:\n  - model_name: real\n    wiwi_params: {{provider: p, model: m}}\n",
        "router_settings:\n  model_group_alias:\n{}"
        ),
        alias_yaml
    );
    let cfg = load_config_from_string(&raw).expect("alias config parses");
    Arc::new(Router::new(&cfg).expect("router builds"))
}

#[test]
fn long_alias_chain_resolves() {
    for hops in [7, 8, 12] {
        let mut lines = String::new();
        for i in 0..hops {
            lines.push_str(&format!("    a{i}: a{}\n", i + 1));
        }
        lines.push_str(&format!("    a{hops}: real\n"));
        let (name, deps) = alias_router(&lines).resolve_group("a0");
        assert_eq!(name.as_deref(), Some("real"), "{hops}-hop chain");
        assert_eq!(deps.len(), 1);
    }
}

#[test]
fn long_alias_cycle_still_fails_closed() {
    let mut lines = String::new();
    for i in 0..4 {
        lines.push_str(&format!("    c{i}: c{}\n", i + 1));
    }
    lines.push_str("    c4: c0\n");
    let (name, deps) = alias_router(&lines).resolve_group("c0");
    assert_eq!(name, None);
    assert!(deps.is_empty());
}

#[test]
fn nonpositive_weights_rejected_at_config_load() {
    for weight in [0, -1] {
        let key_yaml = format!(
            "providers:\n  - name: p\n    provider: openai\n    keys: [{{label: a, key: sk-aaaaaaaaaaaaaaaa, weight: {weight}}}]\n"
        );
        let err = load_config_from_string(&key_yaml).expect_err("key weight rejected");
        assert!(err.message().contains("weight"), "{err}");
        let dep_yaml = format!(
            "{key_yaml}model_list:\n  - model_name: g\n    wiwi_params: {{provider: p, model: m, weight: {weight}}}\n"
        );
        let err = load_config_from_string(&dep_yaml).expect_err("dep weight rejected");
        assert!(err.message().contains("weight"), "{err}");
    }
}

#[test]
fn default_weights_still_accepted() {
    let raw = concat!(
        "providers:\n  - name: p\n    provider: openai\n    keys: [{label: a, key: sk-aaaaaaaaaaaaaaaa}]\n",
        "model_list:\n  - model_name: g\n    wiwi_params: {provider: p, model: m}\n",
    );
    let cfg = load_config_from_string(raw).expect("valid config");
    assert_eq!(cfg.providers[0].keys[0].weight, 1);
    assert_eq!(cfg.model_list[0].wiwi_params.weight, 1);
}

#[test]
fn duplicate_provider_model_pair_rotates() {
    let raw = [
        "providers:\n",
        "  - name: pA\n    provider: openai\n    keys: [{label: ka, key: sk-aaaaaaaaaaaaaaaa}]\n",
        "  - name: pB\n    provider: openai\n    keys: [{label: kb, key: sk-bbbbbbbbbbbbbbbb}]\n",
        "model_list:\n",
        "  - model_name: g\n    wiwi_params: {provider: pA, model: m, weight: 3}\n",
        "  - model_name: g\n    wiwi_params: {provider: pA, model: m, weight: 1}\n",
        "  - model_name: g\n    wiwi_params: {provider: pB, model: mB, weight: 1}\n",
    ]
    .concat();
    let cfg = load_config_from_string(&raw).expect("config parses");
    let router = Router::new(&cfg).expect("router builds");
    let group = router.group("g");
    assert_eq!(group.len(), 3);
    let first = group[0].clone();
    let second = group[1].clone();
    assert_eq!(first.model_id, second.model_id);
    assert!(Arc::ptr_eq(&first.provider, &second.provider));
    assert_ne!(first.id, second.id, "expected two distinct deployments");
    let mut seen: HashMap<u64, usize> = HashMap::new();
    for i in 0..200 {
        let picked = router
            .pick_deployment(&group, &mut ctx(i), &HashSet::new())
            .unwrap();
        *seen.entry(picked.id).or_insert(0) += 1;
    }
    assert!(seen.get(&first.id).copied().unwrap_or(0) > 0, "{seen:?}");
    assert!(seen.get(&second.id).copied().unwrap_or(0) > 0, "{seen:?}");
}
